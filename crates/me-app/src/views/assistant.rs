//! 邮件助理的全局确认弹窗。
//!
//! 弹窗与页面无关：不管用户停在邮件、日历还是天气页，只要有待确认提议就浮在最上面。
//! 一次只问一条（最新的在前），处理完自动露出下一条。
//!
//! 按动作分三种：新增日程 / 修改日程 / 删除日程；修改与删除会展示原值快照，
//! 重复日程额外标注「作用于整条系列」。
//!
//! 弹窗只发 `Command`、不改数据：确认/忽略的真相在后端，界面收到
//! `MailProposalsChanged` / `MailProposalResolved` 后重读待确认列表。

use eframe::egui::{self, Color32, RichText};

use me_core::Command;
use me_core::mail_assistant::{MailProposal, MailProposalAction, format_event_when};

use crate::state::UiState;

/// 一条待确认提议 + 来源邮件摘要（弹窗上要让用户认出「是哪封邮件」）。
#[derive(Debug, Clone)]
pub struct MailProposalView {
    pub proposal: MailProposal,
    pub subject: String,
    pub from: String,
    /// 目标日程是否带重复规则（`rrule` 非空）：修改 / 删除会作用于整条系列。
    pub recurring: bool,
}

/// 一条日程的只读展示字段（新增 / 修改前 / 修改后 / 删除目标共用）。
struct EventDetails<'a> {
    title: &'a str,
    start_utc: i64,
    end_utc: i64,
    all_day: bool,
    location: Option<&'a str>,
    description: Option<&'a str>,
}

impl EventDetails<'_> {
    fn show(&self, ui: &mut egui::Ui, show_description: bool) {
        ui.label(RichText::new(me_core::truncate_chars(self.title, 80)).strong());
        ui.label(format_event_when(
            self.start_utc,
            self.end_utc,
            self.all_day,
        ));
        if let Some(location) = self.location {
            let location = location.trim();
            if !location.is_empty() {
                ui.label(format!("地点：{}", me_core::truncate_chars(location, 120)));
            }
        }
        if show_description && let Some(description) = self.description {
            let text = description.trim();
            if !text.is_empty() {
                ui.label(
                    RichText::new(me_core::truncate_chars(text, 300))
                        .small()
                        .color(Color32::from_gray(180)),
                );
            }
        }
    }
}

pub fn show(state: &mut UiState, commands: &mut Vec<Command>, ctx: &egui::Context) {
    let Some(view) = state.mail_proposals.first().cloned() else {
        state.mail_proposal_busy = false;
        return;
    };
    let remaining = state.mail_proposals.len().saturating_sub(1);
    let busy = state.mail_proposal_busy;
    let mut accept = false;
    let mut dismiss = false;

    let (heading, accept_label) = match &view.proposal.action {
        MailProposalAction::CalendarEvent(_) => {
            ("发现一个日程安排，要添加到日历吗？", "添加到日程")
        }
        MailProposalAction::CalendarUpdate(_) => ("发现日程变更，要修改日程吗？", "修改日程"),
        MailProposalAction::CalendarDelete(_) => ("发现日程取消，要删除日程吗？", "删除日程"),
    };

    egui::Window::new("AI 助手建议")
        .id(egui::Id::new("me_mail_proposal"))
        .collapsible(false)
        .resizable(false)
        .default_width(460.0)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, -40.0])
        .show(ctx, |ui| {
            ui.set_max_width(460.0);
            ui.label(RichText::new(heading).strong());
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "来自邮件：{} · {}",
                    me_core::truncate_chars(&view.subject, 40),
                    me_core::truncate_chars(&view.from, 40)
                ))
                .small()
                .color(Color32::GRAY),
            );
            ui.add_space(6.0);
            match &view.proposal.action {
                MailProposalAction::CalendarEvent(event) => {
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        EventDetails {
                            title: &event.title,
                            start_utc: event.start_utc,
                            end_utc: event.end_utc,
                            all_day: event.all_day,
                            location: event.location.as_deref(),
                            description: event.description.as_deref(),
                        }
                        .show(ui, true);
                    });
                }
                MailProposalAction::CalendarUpdate(update) => {
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(RichText::new("原日程").small().color(Color32::GRAY));
                        EventDetails {
                            title: &update.original_title,
                            start_utc: update.original_start_utc,
                            end_utc: update.original_end_utc,
                            all_day: update.original_all_day,
                            location: update.original_location.as_deref(),
                            description: update.original_description.as_deref(),
                        }
                        .show(ui, false);
                        ui.separator();
                        ui.label(RichText::new("新日程").small().color(Color32::GRAY));
                        EventDetails {
                            title: &update.title,
                            start_utc: update.start_utc,
                            end_utc: update.end_utc,
                            all_day: update.all_day,
                            location: update.location.as_deref(),
                            description: update.description.as_deref(),
                        }
                        .show(ui, true);
                        if view.recurring {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("重复日程：将修改整条系列")
                                    .small()
                                    .color(Color32::from_rgb(214, 140, 40)),
                            );
                        }
                    });
                }
                MailProposalAction::CalendarDelete(delete) => {
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        EventDetails {
                            title: &delete.target_title,
                            start_utc: delete.target_start_utc,
                            end_utc: delete.target_end_utc,
                            all_day: delete.target_all_day,
                            location: delete.target_location.as_deref(),
                            description: delete.target_description.as_deref(),
                        }
                        .show(ui, false);
                        if view.recurring {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("重复日程：将删除整条系列")
                                    .small()
                                    .color(Color32::from_rgb(214, 140, 40)),
                            );
                        }
                    });
                }
            }
            if !view.proposal.reason.trim().is_empty() {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "理由：{}",
                        me_core::truncate_chars(view.proposal.reason.trim(), 120)
                    ))
                    .small()
                    .color(Color32::GRAY),
                );
            }
            ui.label(
                RichText::new("AI 只提出建议；点确认后才会写入日历。")
                    .small()
                    .color(Color32::GRAY),
            );
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.add_enabled_ui(!busy, |ui| {
                    if ui.button(accept_label).clicked() {
                        accept = true;
                    }
                    if ui.button("忽略").clicked() {
                        dismiss = true;
                    }
                });
                if busy {
                    ui.label(RichText::new("正在处理…").small().color(Color32::GRAY));
                }
                if remaining > 0 {
                    ui.label(
                        RichText::new(format!("还有 {remaining} 条待确认"))
                            .small()
                            .color(Color32::GRAY),
                    );
                }
            });
        });

    if accept {
        state.mail_proposal_busy = true;
        commands.push(Command::AcceptMailProposal {
            id: view.proposal.id,
        });
    } else if dismiss {
        state.mail_proposal_busy = true;
        commands.push(Command::DismissMailProposal {
            id: view.proposal.id,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use me_core::mail_assistant::{
        CalendarDeleteProposal, CalendarEventProposal, CalendarUpdateProposal, MailProposalAction,
        MailProposalId, MailProposalStatus,
    };
    use me_core::model::MessageId;

    fn sample_view() -> MailProposalView {
        MailProposalView {
            proposal: MailProposal {
                id: MailProposalId(3),
                message: MessageId(7),
                action: MailProposalAction::CalendarEvent(CalendarEventProposal {
                    title: "项目评审会议".into(),
                    start_utc: 1_766_000_000,
                    end_utc: 1_766_003_600,
                    all_day: false,
                    location: Some("3 楼会议室".into()),
                    description: Some("评审 Q4 方案".into()),
                }),
                reason: "邮件里约了评审会".into(),
                status: MailProposalStatus::Pending,
                created_at: 1_766_000_000,
                decided_at: None,
            },
            subject: "项目评审会议邀请".into(),
            from: "王经理 <manager@example.com>".into(),
            recurring: false,
        }
    }

    fn sample_update_view(recurring: bool) -> MailProposalView {
        MailProposalView {
            proposal: MailProposal {
                id: MailProposalId(4),
                message: MessageId(8),
                action: MailProposalAction::CalendarUpdate(CalendarUpdateProposal {
                    event_id: me_core::CalendarEventId(11),
                    title: "周会（改期）".into(),
                    start_utc: 1_766_100_000,
                    end_utc: 1_766_103_600,
                    all_day: false,
                    location: Some("5 楼会议室".into()),
                    description: Some("改到 5 楼".into()),
                    original_title: "周会".into(),
                    original_start_utc: 1_766_000_000,
                    original_end_utc: 1_766_003_600,
                    original_all_day: false,
                    original_location: Some("3 楼会议室".into()),
                    original_description: Some("原备注".into()),
                }),
                reason: "邮件通知改期".into(),
                status: MailProposalStatus::Pending,
                created_at: 1_766_000_000,
                decided_at: None,
            },
            subject: "周会改期".into(),
            from: "李四 <li@example.com>".into(),
            recurring,
        }
    }

    fn sample_delete_view(recurring: bool) -> MailProposalView {
        MailProposalView {
            proposal: MailProposal {
                id: MailProposalId(5),
                message: MessageId(9),
                action: MailProposalAction::CalendarDelete(CalendarDeleteProposal {
                    event_id: me_core::CalendarEventId(12),
                    target_title: "到闻凝家".into(),
                    target_start_utc: 1_766_000_000,
                    target_end_utc: 1_766_003_600,
                    target_all_day: false,
                    target_location: Some("闻凝家".into()),
                    target_description: Some("原安排".into()),
                }),
                reason: "邮件说明原安排取消".into(),
                status: MailProposalStatus::Pending,
                created_at: 1_766_000_000,
                decided_at: None,
            },
            subject: "取消通知".into(),
            from: "王经理 <manager@example.com>".into(),
            recurring,
        }
    }

    fn proposal_texts(state: &mut UiState) -> Vec<String> {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            ..Default::default()
        };
        let mut texts = Vec::new();
        for _ in 0..6 {
            let output = ctx.run(input.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |_| {
                    show(state, &mut Vec::new(), ctx);
                });
            });
            for clipped in &output.shapes {
                collect_texts(&clipped.shape, &mut texts);
            }
        }
        texts
    }

    fn collect_texts(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => out.push(text.galley.text().to_string()),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_texts(shape, out);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn hidden_without_pending_proposals() {
        let mut state = UiState::default();
        let texts = proposal_texts(&mut state);
        assert!(!texts.iter().any(|text| text.contains("AI 助手建议")));
    }

    #[test]
    fn shows_source_mail_event_details_and_actions() {
        let mut state = UiState {
            mail_proposals: vec![sample_view()],
            ..UiState::default()
        };
        let texts = proposal_texts(&mut state);
        let joined = texts.join("\n");
        assert!(joined.contains("AI 助手建议"), "{joined}");
        assert!(
            joined.contains("发现一个日程安排，要添加到日历吗？"),
            "{joined}"
        );
        assert!(joined.contains("来自邮件：项目评审会议邀请"), "{joined}");
        assert!(joined.contains("项目评审会议"), "{joined}");
        assert!(joined.contains("地点：3 楼会议室"), "{joined}");
        assert!(joined.contains("评审 Q4 方案"), "{joined}");
        assert!(joined.contains("邮件里约了评审会"), "{joined}");
        assert!(joined.contains("添加到日程"), "{joined}");
        assert!(joined.contains("忽略"), "{joined}");
        assert!(
            joined.contains("AI 只提出建议；点确认后才会写入日历。"),
            "{joined}"
        );
        assert!(!joined.contains("重复日程"), "{joined}");
    }

    #[test]
    fn update_proposal_shows_old_and_new_details() {
        let mut state = UiState {
            mail_proposals: vec![sample_update_view(false)],
            ..UiState::default()
        };
        let texts = proposal_texts(&mut state);
        let joined = texts.join("\n");
        assert!(joined.contains("发现日程变更，要修改日程吗？"), "{joined}");
        assert!(joined.contains("原日程"), "{joined}");
        assert!(joined.contains("周会"), "{joined}");
        assert!(joined.contains("地点：3 楼会议室"), "{joined}");
        assert!(joined.contains("新日程"), "{joined}");
        assert!(joined.contains("周会（改期）"), "{joined}");
        assert!(joined.contains("地点：5 楼会议室"), "{joined}");
        assert!(joined.contains("改到 5 楼"), "{joined}");
        assert!(joined.contains("邮件通知改期"), "{joined}");
        assert!(joined.contains("修改日程"), "{joined}");
        assert!(joined.contains("忽略"), "{joined}");
        assert!(!joined.contains("重复日程：将修改整条系列"), "{joined}");
    }

    #[test]
    fn update_proposal_marks_recurring_series_change() {
        let mut state = UiState {
            mail_proposals: vec![sample_update_view(true)],
            ..UiState::default()
        };
        let texts = proposal_texts(&mut state);
        let joined = texts.join("\n");
        assert!(joined.contains("重复日程：将修改整条系列"), "{joined}");
    }

    #[test]
    fn delete_proposal_shows_target_and_confirm_button() {
        let mut state = UiState {
            mail_proposals: vec![sample_delete_view(false)],
            ..UiState::default()
        };
        let texts = proposal_texts(&mut state);
        let joined = texts.join("\n");
        assert!(joined.contains("发现日程取消，要删除日程吗？"), "{joined}");
        assert!(joined.contains("到闻凝家"), "{joined}");
        assert!(joined.contains("地点：闻凝家"), "{joined}");
        assert!(joined.contains("邮件说明原安排取消"), "{joined}");
        assert!(joined.contains("删除日程"), "{joined}");
        assert!(joined.contains("忽略"), "{joined}");
        assert!(!joined.contains("重复日程：将删除整条系列"), "{joined}");
    }

    #[test]
    fn delete_proposal_marks_recurring_series_change() {
        let mut state = UiState {
            mail_proposals: vec![sample_delete_view(true)],
            ..UiState::default()
        };
        let texts = proposal_texts(&mut state);
        let joined = texts.join("\n");
        assert!(joined.contains("重复日程：将删除整条系列"), "{joined}");
    }
}
