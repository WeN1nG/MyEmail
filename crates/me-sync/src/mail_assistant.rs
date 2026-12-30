//! 邮件助理用例层：提议确认与执行。
//!
//! 新邮件分析已并入统一的 `mail_ai` 管线（[`crate::mail_ai`]）：一次模型调用同时
//! 产出摘要与日程动作（新增 / 修改 / 删除），动作落 `ai_mail_proposals` 后在这里
//! 等用户确认：
//!
//! - 「添加到日程」→ 查重后 `create_event`；
//! - 「修改日程」→ 快照冲突检测 → 以当前日程的日历/时区/重复规则/提醒为底更新；
//! - 「删除日程」→ 快照冲突检测 → 软删除（重复日程作用于整条系列）；
//! - 「忽略」只改状态，不碰日历。
//!
//! 邮件是外部输入：模型只提议，确认弹窗点确认才真正写日历。

use me_core::mail_assistant::{
    CalendarDeleteProposal, CalendarUpdateProposal, MailProposalAction, MailProposalId,
    MailProposalStatus,
};
use me_core::model::{MessageId, now_unix};
use me_core::port::StorePort;
use me_core::{CalendarEventDraft, CoreError, Event};

use crate::SyncService;
use crate::calendar::Actor;

impl<S, F, M> SyncService<S, F, M>
where
    S: StorePort + Clone,
    F: me_core::port::ImapSessionFactory + 'static,
    M: me_core::port::SmtpSender + 'static,
{
    #[doc(hidden)]
    pub async fn handle_accept_mail_proposal(&self, id: MailProposalId) {
        match self.accept_mail_proposal(id).await {
            Ok(Some((title, already_exists))) => {
                self.emit(Event::MailProposalResolved {
                    id,
                    accepted: true,
                    title,
                    already_exists,
                })
                .await;
            }
            Ok(None) => {
                // 不是 pending（可能已被处理或随邮件删除）：让界面重读列表收敛。
                self.emit(Event::MailProposalsChanged).await;
            }
            Err(err) => {
                self.emit_ai_error(err).await;
                // 无论失败原因（时间已过 / 快照冲突 / 写库失败），都让界面重读，避免按钮卡住。
                self.emit(Event::MailProposalsChanged).await;
            }
        }
    }

    #[doc(hidden)]
    pub async fn handle_dismiss_mail_proposal(&self, id: MailProposalId) {
        let now = now_unix();
        let result = self
            .db(move |s| {
                let Some(proposal) = s.get_mail_proposal(id)? else {
                    return Ok(None);
                };
                if proposal.status != MailProposalStatus::Pending {
                    return Ok(None);
                }
                s.resolve_mail_proposal(id, MailProposalStatus::Dismissed, now)?;
                Ok(Some(proposal.action.title().to_string()))
            })
            .await;
        match result {
            Ok(Some(title)) => {
                self.emit(Event::MailProposalResolved {
                    id,
                    accepted: false,
                    title,
                    already_exists: false,
                })
                .await;
            }
            Ok(None) => {
                self.emit(Event::MailProposalsChanged).await;
            }
            Err(err) => {
                self.emit_ai_error(err).await;
                self.emit(Event::MailProposalsChanged).await;
            }
        }
    }

    async fn dismiss_proposal(&self, id: MailProposalId, now: i64) {
        let _ = self
            .db(move |s| s.resolve_mail_proposal(id, MailProposalStatus::Dismissed, now))
            .await;
    }

    /// 返回 `Some((标题, 是否已有相同日程))`；`None` = 提议不存在或已不是待确认。
    async fn accept_mail_proposal(
        &self,
        id: MailProposalId,
    ) -> Result<Option<(String, bool)>, CoreError> {
        let Some(proposal) = self.db(move |s| s.get_mail_proposal(id)).await? else {
            return Ok(None);
        };
        if proposal.status != MailProposalStatus::Pending {
            return Ok(None);
        }
        let now = now_unix();
        match proposal.action.clone() {
            MailProposalAction::CalendarEvent(event) => {
                self.accept_calendar_event(id, proposal.message, event, now)
                    .await
            }
            MailProposalAction::CalendarUpdate(update) => {
                self.accept_calendar_update(id, update, now).await
            }
            MailProposalAction::CalendarDelete(delete) => {
                self.accept_calendar_delete(id, delete, now).await
            }
        }
    }

    async fn accept_calendar_event(
        &self,
        id: MailProposalId,
        message: MessageId,
        event: me_core::mail_assistant::CalendarEventProposal,
        now: i64,
    ) -> Result<Option<(String, bool)>, CoreError> {
        let expired = if event.all_day {
            event.start_utc.saturating_add(86_400) <= now
        } else {
            event.start_utc.saturating_add(300) < now
        };
        if expired {
            // 过期的建议留在列表里只会反复被点：直接标 dismissed。
            self.dismiss_proposal(id, now).await;
            return Err(CoreError::validation(
                "这条建议的日程时间已经过去，已自动忽略",
            ));
        }

        let subject = self
            .db(move |s| s.get_message(message))
            .await?
            .and_then(|summary| summary.subject)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "(无主题)".to_string());
        let calendar = self.db(|s| s.ensure_default_calendar()).await?.id;
        if let Some(_existing) = self
            .find_duplicate_event(Some(calendar), &event.title, event.start_utc)
            .await?
        {
            self.db(move |s| s.resolve_mail_proposal(id, MailProposalStatus::Accepted, now))
                .await?;
            return Ok(Some((event.title, true)));
        }

        let mut description = event.description.unwrap_or_default();
        if !description.is_empty() {
            description.push_str("\n\n");
        }
        description.push_str(&format!(
            "来自邮件《{}》",
            me_core::truncate_chars(&subject, 80)
        ));
        let draft = CalendarEventDraft {
            calendar_id: calendar,
            summary: event.title.clone(),
            description: Some(me_core::truncate_chars(&description, 2000)),
            location: event.location,
            start_utc: event.start_utc,
            end_utc: event.end_utc,
            all_day: event.all_day,
            timezone: None,
            rrule: None,
            exdates: Vec::new(),
            // 与日历页新建日程的默认提醒保持一致：普通日程提前 15 分钟。
            reminders: if event.all_day { Vec::new() } else { vec![15] },
        };
        let created = self.create_event(draft, Actor::Assistant).await?;
        self.db(move |s| s.resolve_mail_proposal(id, MailProposalStatus::Accepted, now))
            .await?;
        tracing::info!(
            proposal = id.0,
            event = created.id.0,
            title = %created.summary,
            "用户在确认弹窗中接受邮件助理提议，已创建日程"
        );
        Ok(Some((created.summary, false)))
    }

    async fn accept_calendar_update(
        &self,
        id: MailProposalId,
        update: CalendarUpdateProposal,
        now: i64,
    ) -> Result<Option<(String, bool)>, CoreError> {
        let Some(current) = self.db(move |s| s.get_event(update.event_id)).await? else {
            self.dismiss_proposal(id, now).await;
            return Err(CoreError::validation("目标日程已不存在"));
        };
        if current.deleted_at.is_some() {
            self.dismiss_proposal(id, now).await;
            return Err(CoreError::validation("目标日程已不存在"));
        }
        // 快照冲突：生成提议后用户手动改过 → 自动作废，不静默覆盖。
        if !update.snapshot_matches(&current) {
            self.dismiss_proposal(id, now).await;
            tracing::info!(
                proposal = id.0,
                event = update.event_id.0,
                "目标日程在提议后已变化，提议已失效"
            );
            return Err(CoreError::validation(
                "目标日程在提议后已变化，请重新分析该邮件",
            ));
        }
        // 修改后的日程已经结束 → 自动忽略（允许修改进行中的日程）。
        if update.end_utc <= now {
            self.dismiss_proposal(id, now).await;
            return Err(CoreError::validation(
                "这条建议的日程时间已经过去，已自动忽略",
            ));
        }
        // 保留当前日程的日历 / 时区 / 重复规则 / 例外 / 提醒，只替换模型给出的字段。
        let draft = CalendarEventDraft {
            calendar_id: current.calendar_id,
            summary: update.title.clone(),
            description: update.description.clone(),
            location: update.location.clone(),
            start_utc: update.start_utc,
            end_utc: update.end_utc,
            all_day: update.all_day,
            timezone: current.timezone.clone(),
            rrule: current.rrule.clone(),
            exdates: current.exdates.clone(),
            reminders: current.reminders.clone(),
        };
        let updated = self
            .update_event(update.event_id, draft, Actor::Assistant)
            .await?;
        self.db(move |s| s.resolve_mail_proposal(id, MailProposalStatus::Accepted, now))
            .await?;
        tracing::info!(
            proposal = id.0,
            event = update.event_id.0,
            old_title = %current.summary,
            new_title = %updated.summary,
            "用户在确认弹窗中接受邮件助理提议，已修改日程"
        );
        Ok(Some((updated.summary, false)))
    }

    async fn accept_calendar_delete(
        &self,
        id: MailProposalId,
        delete: CalendarDeleteProposal,
        now: i64,
    ) -> Result<Option<(String, bool)>, CoreError> {
        let Some(current) = self.db(move |s| s.get_event(delete.event_id)).await? else {
            self.dismiss_proposal(id, now).await;
            return Err(CoreError::validation("目标日程已不存在"));
        };
        if current.deleted_at.is_some() {
            self.dismiss_proposal(id, now).await;
            return Err(CoreError::validation("目标日程已不存在"));
        }
        if !delete.snapshot_matches(&current) {
            self.dismiss_proposal(id, now).await;
            tracing::info!(
                proposal = id.0,
                event = delete.event_id.0,
                "目标日程在提议后已变化，提议已失效"
            );
            return Err(CoreError::validation(
                "目标日程在提议后已变化，请重新分析该邮件",
            ));
        }
        self.delete_event(delete.event_id, Actor::Assistant).await?;
        self.db(move |s| s.resolve_mail_proposal(id, MailProposalStatus::Accepted, now))
            .await?;
        tracing::info!(
            proposal = id.0,
            event = delete.event_id.0,
            title = %delete.target_title,
            "用户在确认弹窗中接受邮件助理提议，已删除日程"
        );
        Ok(Some((delete.target_title, false)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use me_core::calendar::{CalendarEvent, CalendarEventId, CalendarSource};
    use me_core::mail_assistant::{
        CalendarDeleteProposal, CalendarEventProposal, CalendarUpdateProposal, NewMailProposal,
    };
    use me_core::model::{Address, AuthMethod, DateSource, Endpoint, Flags, NewMessage, TlsMode};
    use me_core::port::{
        AccountRepo, AiRepo, CalendarRepo, FolderInfo, FolderRepo, MessageRepo, ReadOnlyRepo,
    };
    use me_store::Store;

    fn seed_mail(store: &Store, now: i64) -> MessageId {
        let writable = store.writable();
        let account = writable
            .create_account(&me_core::command::AccountDraft {
                email: "alice@example.com".into(),
                display_name: Some("测试用户".into()),
                imap: Endpoint::new("imap.example.com", 993, TlsMode::Implicit),
                smtp: Endpoint::new("smtp.example.com", 465, TlsMode::Implicit),
                auth_user: "alice@example.com".into(),
                auth_secret: Some("secret".into()),
                auth_method: AuthMethod::Password,
                oauth_provider: None,
                oauth_subject: None,
                plaintext_tls_ack: false,
            })
            .expect("account");
        let folder = writable
            .upsert_folder(
                account.id,
                &FolderInfo {
                    name: "INBOX".into(),
                    delimiter: Some('/'),
                    attributes: vec!["\\Inbox".into()],
                },
            )
            .expect("folder");
        let inserted = writable
            .insert_messages(
                account.id,
                folder.id,
                &[NewMessage {
                    uid: Some(1),
                    message_id: Some("invite@example.com".into()),
                    subject: Some("项目评审会议邀请".into()),
                    from: Some(Address::new(Some("王经理".into()), "manager@example.com")),
                    to: vec![Address::new(Some("我".into()), "alice@example.com")],
                    cc: vec![],
                    date: Some(now),
                    date_source: DateSource::Header,
                    size: Some(2048),
                    flags: Flags::NONE,
                    has_attachment: false,
                    in_reply_to: None,
                    references: vec![],
                }],
                1,
            )
            .expect("insert");
        inserted[0].id
    }

    fn seed_event(
        store: &Store,
        summary: &str,
        start_utc: i64,
        end_utc: i64,
        rrule: Option<&str>,
        reminders: Vec<u32>,
    ) -> CalendarEvent {
        let writable = store.writable();
        let calendar = writable.ensure_default_calendar().expect("calendar");
        let draft = CalendarEventDraft {
            calendar_id: calendar.id,
            summary: summary.into(),
            description: Some("原备注".into()),
            location: Some("3 楼会议室".into()),
            start_utc,
            end_utc,
            all_day: false,
            timezone: None,
            rrule: rrule.map(str::to_string),
            exdates: Vec::new(),
            reminders,
        };
        let until = me_core::recurrence_until(draft.rrule.as_deref(), start_utc, None)
            .ok()
            .flatten();
        writable
            .create_event(&draft, until, CalendarSource::Local)
            .expect("create event")
    }

    struct Harness {
        _dir: tempfile::TempDir,
        store: Store,
        service: SyncService<me_store::WritableStore, me_proto::ProtoFactory, me_proto::ProtoSmtp>,
        events: tokio::sync::mpsc::Receiver<Event>,
    }

    fn harness() -> Harness {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(dir.path()).expect("open");
        let (tx, rx) = tokio::sync::mpsc::channel::<Event>(256);
        let events = crate::events::EventSender::new(tx, Arc::new(|| {}));
        let service = SyncService::new(
            store.writable(),
            me_proto::ProtoFactory,
            me_proto::ProtoSmtp,
            store.paths(),
            events,
            Arc::new(crate::NoopBrowser),
        );
        Harness {
            _dir: dir,
            store,
            service,
            events: rx,
        }
    }

    fn drain(rx: &mut tokio::sync::mpsc::Receiver<Event>) -> Vec<Event> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    fn insert_proposal(
        store: &Store,
        message: MessageId,
        action: MailProposalAction,
    ) -> MailProposalId {
        let new = NewMailProposal {
            message,
            reason: "测试".into(),
            action,
            created_at: now_unix(),
        };
        store.writable().insert_mail_proposal(&new).expect("insert");
        store
            .read_only()
            .list_pending_mail_proposals_readonly(20)
            .expect("list")
            .into_iter()
            .max_by_key(|proposal| proposal.id)
            .expect("pending")
            .id
    }

    fn add_action(title: &str, start: i64, end: i64) -> MailProposalAction {
        MailProposalAction::CalendarEvent(CalendarEventProposal {
            title: title.into(),
            start_utc: start,
            end_utc: end,
            all_day: false,
            location: Some("3 楼会议室".into()),
            description: Some("评审 Q4 方案".into()),
        })
    }

    #[tokio::test]
    async fn accepting_add_proposal_creates_calendar_event_with_source_note() {
        let mut h = harness();
        let now = now_unix();
        let message = seed_mail(&h.store, now);
        let start = now + 86_400;
        let id = insert_proposal(
            &h.store,
            message,
            add_action("项目评审会议", start, start + 3600),
        );

        h.service.handle_accept_mail_proposal(id).await;

        let events = drain(&mut h.events);
        assert!(events.iter().any(|event| matches!(
            event,
            Event::MailProposalResolved {
                accepted: true,
                already_exists: false,
                ..
            }
        )));
        let calendar = h.store.writable().ensure_default_calendar().unwrap();
        let series = h
            .store
            .writable()
            .list_series_in_range(&[calendar.id], 0, 10_000_000_000, 20)
            .unwrap();
        assert_eq!(series.len(), 1, "日程应已写入默认日历");
        assert_eq!(series[0].summary, "项目评审会议");
        assert_eq!(series[0].source, CalendarSource::Ai, "来源应标记为 AI 创建");
        let event = h
            .store
            .writable()
            .get_event(series[0].id)
            .unwrap()
            .expect("event row");
        let description = event.description.unwrap_or_default();
        assert!(description.contains("评审 Q4 方案"), "{description}");
        assert!(
            description.contains("来自邮件《项目评审会议邀请》"),
            "{description}"
        );
        assert_eq!(event.reminders, vec![15]);
        let resolved = h.store.writable().get_mail_proposal(id).unwrap().unwrap();
        assert_eq!(resolved.status, MailProposalStatus::Accepted);
    }

    #[tokio::test]
    async fn dismissing_proposal_does_not_touch_calendar() {
        let mut h = harness();
        let now = now_unix();
        let message = seed_mail(&h.store, now);
        let start = now + 86_400;
        let id = insert_proposal(
            &h.store,
            message,
            add_action("项目评审会议", start, start + 3600),
        );

        h.service.handle_dismiss_mail_proposal(id).await;

        let events = drain(&mut h.events);
        assert!(events.iter().any(|event| matches!(
            event,
            Event::MailProposalResolved {
                accepted: false,
                ..
            }
        )));
        let resolved = h.store.writable().get_mail_proposal(id).unwrap().unwrap();
        assert_eq!(resolved.status, MailProposalStatus::Dismissed);
        let calendar = h.store.writable().ensure_default_calendar().unwrap();
        assert!(
            h.store
                .writable()
                .list_series_in_range(&[calendar.id], 0, 10_000_000_000, 20)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn accepting_update_proposal_modifies_event_and_keeps_rrule_and_reminders() {
        let mut h = harness();
        let now = now_unix();
        let message = seed_mail(&h.store, now);
        let start = now + 86_400;
        let event = seed_event(
            &h.store,
            "周会",
            start,
            start + 3600,
            Some("FREQ=WEEKLY;COUNT=4"),
            vec![30, 60],
        );
        let action = MailProposalAction::CalendarUpdate(CalendarUpdateProposal {
            event_id: event.id,
            title: "周会（改期）".into(),
            start_utc: start + 3600,
            end_utc: start + 7200,
            all_day: false,
            location: Some("5 楼会议室".into()),
            description: Some("改到 5 楼".into()),
            original_title: event.summary.clone(),
            original_start_utc: event.start_utc,
            original_end_utc: event.end_utc,
            original_all_day: event.all_day,
            original_location: event.location.clone(),
            original_description: event.description.clone(),
        });
        let id = insert_proposal(&h.store, message, action);
        let _ = drain(&mut h.events);

        h.service.handle_accept_mail_proposal(id).await;

        let events = drain(&mut h.events);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::MailProposalResolved { accepted: true, .. }))
        );
        let updated = h.store.writable().get_event(event.id).unwrap().unwrap();
        assert_eq!(updated.summary, "周会（改期）");
        assert_eq!(updated.start_utc, start + 3600);
        assert_eq!(updated.end_utc, start + 7200);
        assert_eq!(updated.location.as_deref(), Some("5 楼会议室"));
        assert_eq!(updated.description.as_deref(), Some("改到 5 楼"));
        assert_eq!(updated.rrule.as_deref(), Some("FREQ=WEEKLY;COUNT=4"));
        assert_eq!(updated.reminders, vec![30, 60]);
        let resolved = h.store.writable().get_mail_proposal(id).unwrap().unwrap();
        assert_eq!(resolved.status, MailProposalStatus::Accepted);
    }

    #[tokio::test]
    async fn accepting_delete_proposal_soft_deletes_event() {
        let mut h = harness();
        let now = now_unix();
        let message = seed_mail(&h.store, now);
        let start = now + 86_400;
        let event = seed_event(&h.store, "到闻凝家", start, start + 3600, None, vec![15]);
        let action = MailProposalAction::CalendarDelete(CalendarDeleteProposal {
            event_id: event.id,
            target_title: event.summary.clone(),
            target_start_utc: event.start_utc,
            target_end_utc: event.end_utc,
            target_all_day: event.all_day,
            target_location: event.location.clone(),
            target_description: event.description.clone(),
        });
        let id = insert_proposal(&h.store, message, action);
        let _ = drain(&mut h.events);

        h.service.handle_accept_mail_proposal(id).await;

        let resolved = h.store.writable().get_mail_proposal(id).unwrap().unwrap();
        assert_eq!(resolved.status, MailProposalStatus::Accepted);
        let calendar = h.store.writable().ensure_default_calendar().unwrap();
        assert!(
            h.store
                .writable()
                .list_series_in_range(&[calendar.id], 0, 10_000_000_000, 20)
                .unwrap()
                .is_empty(),
            "列表里不应再出现已删日程"
        );
        // `get_event` 过滤了 `deleted_at`，返回 None；能 restore 回来才说明是软删除而非物理删除。
        assert!(h.store.writable().get_event(event.id).unwrap().is_none());
        let restored = h.store.writable().restore_event(event.id).unwrap();
        assert_eq!(restored.summary, "到闻凝家");
    }

    #[tokio::test]
    async fn snapshot_conflict_dismisses_update_without_overwriting() {
        let h = harness();
        let now = now_unix();
        let message = seed_mail(&h.store, now);
        let start = now + 86_400;
        let event = seed_event(&h.store, "周会", start, start + 3600, None, vec![15]);
        let action = MailProposalAction::CalendarUpdate(CalendarUpdateProposal {
            event_id: event.id,
            title: "周会（改期）".into(),
            start_utc: start + 3600,
            end_utc: start + 7200,
            all_day: false,
            location: event.location.clone(),
            description: event.description.clone(),
            original_title: event.summary.clone(),
            original_start_utc: event.start_utc,
            original_end_utc: event.end_utc,
            original_all_day: event.all_day,
            original_location: event.location.clone(),
            original_description: event.description.clone(),
        });
        let id = insert_proposal(&h.store, message, action);

        // 用户手动改了标题 → 快照不一致。
        let draft = CalendarEventDraft {
            calendar_id: event.calendar_id,
            summary: "用户手动改过".into(),
            description: event.description.clone(),
            location: event.location.clone(),
            start_utc: event.start_utc,
            end_utc: event.end_utc,
            all_day: event.all_day,
            timezone: None,
            rrule: None,
            exdates: Vec::new(),
            reminders: event.reminders.clone(),
        };
        h.store
            .writable()
            .update_event(event.id, &draft, None)
            .unwrap();

        h.service.handle_accept_mail_proposal(id).await;

        let current = h.store.writable().get_event(event.id).unwrap().unwrap();
        assert_eq!(current.summary, "用户手动改过", "不应覆盖用户的手动修改");
        assert_eq!(current.start_utc, start, "时间不应被改");
        let resolved = h.store.writable().get_mail_proposal(id).unwrap().unwrap();
        assert_eq!(resolved.status, MailProposalStatus::Dismissed);
    }

    #[tokio::test]
    async fn in_progress_event_can_still_be_updated() {
        let h = harness();
        let now = now_unix();
        let message = seed_mail(&h.store, now);
        // 进行中：开始已过 30 分钟，结束还有 30 分钟。
        let start = now - 1800;
        let end = now + 1800;
        let event = seed_event(&h.store, "评审会", start, end, None, vec![15]);
        let action = MailProposalAction::CalendarUpdate(CalendarUpdateProposal {
            event_id: event.id,
            title: "评审会（延长）".into(),
            start_utc: start,
            end_utc: end + 3600,
            all_day: false,
            location: event.location.clone(),
            description: event.description.clone(),
            original_title: event.summary.clone(),
            original_start_utc: event.start_utc,
            original_end_utc: event.end_utc,
            original_all_day: event.all_day,
            original_location: event.location.clone(),
            original_description: event.description.clone(),
        });
        let id = insert_proposal(&h.store, message, action);

        h.service.handle_accept_mail_proposal(id).await;

        let updated = h.store.writable().get_event(event.id).unwrap().unwrap();
        assert_eq!(updated.summary, "评审会（延长）");
        assert_eq!(updated.end_utc, end + 3600);
        let resolved = h.store.writable().get_mail_proposal(id).unwrap().unwrap();
        assert_eq!(resolved.status, MailProposalStatus::Accepted);
    }

    #[tokio::test]
    async fn missing_target_event_dismisses_update() {
        let h = harness();
        let now = now_unix();
        let message = seed_mail(&h.store, now);
        let start = now + 86_400;
        let action = MailProposalAction::CalendarDelete(CalendarDeleteProposal {
            event_id: CalendarEventId(9999),
            target_title: "不存在".into(),
            target_start_utc: start,
            target_end_utc: start + 3600,
            target_all_day: false,
            target_location: None,
            target_description: None,
        });
        let id = insert_proposal(&h.store, message, action);

        h.service.handle_accept_mail_proposal(id).await;

        let resolved = h.store.writable().get_mail_proposal(id).unwrap().unwrap();
        assert_eq!(resolved.status, MailProposalStatus::Dismissed);
    }
}
