//! 邮件助理的全局确认弹窗。
//!
//! 弹窗与页面无关：不管用户停在邮件、日历还是天气页，只要有待确认提议就浮在最上面。
//! 一次只问一条（最新的在前），处理完自动露出下一条。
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
}

pub fn show(state: &mut UiState, commands: &mut Vec<Command>, ctx: &egui::Context) {
    let Some(view) = state.mail_proposals.first().cloned() else {
        state.mail_proposal_busy = false;
        return;
    };
    let MailProposalAction::CalendarEvent(event) = &view.proposal.action;
    let remaining = state.mail_proposals.len().saturating_sub(1);
    let busy = state.mail_proposal_busy;
    let mut accept = false;
    let mut dismiss = false;

    egui::Window::new("AI 助手建议")
        .id(egui::Id::new("me_mail_proposal"))
        .collapsible(false)
        .resizable(false)
        .default_width(460.0)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, -40.0])
        .show(ctx, |ui| {
            ui.set_max_width(460.0);
            ui.label(RichText::new("发现一个日程安排，要添加到日历吗？").strong());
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
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(me_core::truncate_chars(&event.title, 80)).strong());
                ui.label(format_event_when(
                    event.start_utc,
                    event.end_utc,
                    event.all_day,
                ));
                if let Some(location) = event.location.as_deref() {
                    ui.label(format!(
                        "地点：{}",
                        me_core::truncate_chars(location.trim(), 120)
                    ));
                }
                if let Some(description) = event.description.as_deref() {
                    let text = description.trim();
                    if !text.is_empty() {
                        ui.label(
                            RichText::new(me_core::truncate_chars(text, 300))
                                .small()
                                .color(Color32::from_gray(180)),
                        );
                    }
                }
            });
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
                RichText::new("AI 只提出建议；点「添加到日程」后才会写入日历。")
                    .small()
                    .color(Color32::GRAY),
            );
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.add_enabled_ui(!busy, |ui| {
                    if ui.button("添加到日程").clicked() {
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
        CalendarEventProposal, MailProposalAction, MailProposalId, MailProposalStatus,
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
        assert!(joined.contains("来自邮件：项目评审会议邀请"), "{joined}");
        assert!(joined.contains("项目评审会议"), "{joined}");
        assert!(joined.contains("地点：3 楼会议室"), "{joined}");
        assert!(joined.contains("评审 Q4 方案"), "{joined}");
        assert!(joined.contains("邮件里约了评审会"), "{joined}");
        assert!(joined.contains("添加到日程"), "{joined}");
        assert!(joined.contains("忽略"), "{joined}");
    }
}
