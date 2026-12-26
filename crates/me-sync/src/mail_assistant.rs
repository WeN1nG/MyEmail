//! 邮件助理用例层：新邮件正文落盘后，由 AI 先读一遍，必要时给出「待用户确认」的提议。
//!
//! 链路：
//! 1. 正文补全（或打开邮件时按需下载）成功后调用 [`SyncService::queue_mail_assistant`]；
//! 2. 资格判定：开关开、未分析过、收件箱、日期在生效起点之后且不超龄、正文已缓存；
//! 3. 串行（全局 1 路）调用模型，要求严格 JSON，解析成 `CalendarEventProposal`；
//! 4. 落 `ai_mail_proposals`（pending）并记 `ai_mail_scans`，发 `MailProposalsChanged`；
//! 5. 用户点「添加到日程」时才由这里真正写日历；「忽略」只改状态。
//!
//! 失败一律**不打断同步/补全**：分析是旁路，最坏的结果只是这封邮件没有建议。

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use me_core::ai::{
    AiChatRequest, AiDeltaSink, AiProviderKind, AiWireMessage, CancelFlag, resolve_model,
};
use me_core::mail_assistant::{
    MAIL_ASSISTANT_MAX_AGE_SECS, MAIL_ASSISTANT_SINCE_GRACE_SECS, MailAssistantAnalysis,
    MailProposalAction, MailProposalId, MailProposalStatus, NewMailProposal,
    build_mail_assistant_prompt, parse_mail_assistant_reply,
};
use me_core::model::{FolderRole, MessageId, now_unix};
use me_core::port::StorePort;
use me_core::{CalendarEventDraft, CoreError, Event, settings_key};

use crate::SyncService;
use crate::calendar::Actor;

/// 单次邮件分析的模型输出上限（token）。
const ASSISTANT_MAX_OUTPUT_TOKENS: u32 = 800;
/// 单次分析的总超时：邮件助理是后台旁路，不值得为它挂住队列太久。
const ASSISTANT_TIMEOUT: Duration = Duration::from_secs(90);

impl<S, F, M> SyncService<S, F, M>
where
    S: StorePort + Clone,
    F: me_core::port::ImapSessionFactory + 'static,
    M: me_core::port::SmtpSender + 'static,
{
    /// 正文缓存成功后排队分析（非阻塞）。
    ///
    /// 开关关闭时直接返回（原子快路径）；真正的资格判定（收件箱 / 时间窗 /
    /// 是否已分析）在任务里查库，避免补全循环为每封历史邮件都等一次查询。
    pub(crate) fn queue_mail_assistant(&self, message: MessageId) {
        if !self.inner.mail_assistant_enabled.load(Ordering::Relaxed) {
            return;
        }
        let service = self.clone();
        tokio::spawn(async move {
            if let Err(err) = service.analyze_mail_for_assistant(message).await {
                tracing::warn!(
                    message = message.0,
                    error = %err.user_message(),
                    "邮件助理分析失败"
                );
            }
        });
    }

    pub(crate) async fn handle_set_ai_mail_assistant(&self, enabled: bool) {
        let was_enabled = self.inner.mail_assistant_enabled.load(Ordering::Relaxed);
        let now = now_unix();
        let result = self
            .db(move |s| {
                s.set_setting(
                    settings_key::AI_MAIL_ASSISTANT,
                    if enabled { "1" } else { "0" },
                )?;
                // 每次从关到开都重置生效起点：只处理这之后收到的邮件，
                // 不倒扫历史邮箱（也不会为开启前的老邮件产生模型费用）。
                if enabled && !was_enabled {
                    s.set_setting(settings_key::AI_MAIL_ASSISTANT_SINCE, &now.to_string())?;
                }
                Ok(())
            })
            .await;
        match result {
            Ok(()) => {
                self.inner
                    .mail_assistant_enabled
                    .store(enabled, Ordering::Relaxed);
                tracing::info!(enabled, "邮件助理开关已更新");
                if enabled && !was_enabled {
                    self.sweep_recent_mail_for_assistant().await;
                }
            }
            Err(err) => {
                tracing::warn!(error = %err.user_message(), "保存邮件助理开关失败");
                self.emit_ai_error(err).await;
            }
        }
    }

    /// 开启后立刻补扫「开启前 1 小时宽限内收到且正文已缓存」的邮件。
    ///
    /// 这几封本来就满足资格（`assistant_candidate` 的宽限窗口），但它们的正文缓存
    /// 发生在开关打开之前，不会再触发 `queue_mail_assistant`；不补扫的话，
    /// 用户刚收信就打开开关（或重开应用后才开开关）会一直等不到弹窗。
    pub(crate) async fn sweep_recent_mail_for_assistant(&self) {
        let now = now_unix();
        let candidates = self
            .db(move |s| {
                if s.get_setting(settings_key::AI_MAIL_ASSISTANT)?.as_deref() == Some("0") {
                    return Ok(Vec::new());
                }
                let Some(since) = s
                    .get_setting(settings_key::AI_MAIL_ASSISTANT_SINCE)?
                    .and_then(|value| value.trim().parse::<i64>().ok())
                else {
                    return Ok(Vec::new());
                };
                let floor = since
                    .saturating_sub(MAIL_ASSISTANT_SINCE_GRACE_SECS)
                    .max(now.saturating_sub(MAIL_ASSISTANT_MAX_AGE_SECS));
                let ceil = now.saturating_add(86_400);
                s.list_mail_assistant_candidates(floor, ceil, 20)
            })
            .await;
        let candidates = match candidates {
            Ok(list) => list,
            Err(err) => {
                tracing::warn!(
                    error = %err.user_message(),
                    "读取邮件助理补扫候选失败"
                );
                return;
            }
        };
        for message in candidates {
            if !self.inner.mail_assistant_enabled.load(Ordering::Relaxed) {
                return;
            }
            if let Err(err) = self.analyze_mail_for_assistant(message).await {
                tracing::warn!(
                    message = message.0,
                    error = %err.user_message(),
                    "邮件助理补扫失败"
                );
            }
        }
    }

    /// 资格判定：返回 Some 说明这封邮件应当被分析。
    async fn assistant_candidate(
        &self,
        message: MessageId,
    ) -> Result<Option<me_core::MessageSummary>, CoreError> {
        let now = now_unix();
        self.db(move |s| {
            if s.get_setting(settings_key::AI_MAIL_ASSISTANT)?.as_deref() == Some("0") {
                return Ok(None);
            }
            let Some(since) = s
                .get_setting(settings_key::AI_MAIL_ASSISTANT_SINCE)?
                .and_then(|value| value.trim().parse::<i64>().ok())
            else {
                return Ok(None);
            };
            if s.is_mail_scanned(message)? {
                return Ok(None);
            }
            let Some(summary) = s.get_message(message)? else {
                return Ok(None);
            };
            let Some(folder) = s.get_folder(summary.folder)? else {
                return Ok(None);
            };
            if folder.role != FolderRole::Inbox || !summary.body_cached {
                return Ok(None);
            }
            let date = summary.date.unwrap_or(0);
            let floor = since
                .saturating_sub(MAIL_ASSISTANT_SINCE_GRACE_SECS)
                .max(now.saturating_sub(MAIL_ASSISTANT_MAX_AGE_SECS));
            // 上限留一天时钟容差：发件人时钟超前的邮件不该被当成老邮件丢掉。
            if date < floor || date > now.saturating_add(86_400) {
                return Ok(None);
            }
            Ok(Some(summary))
        })
        .await
    }

    async fn record_assistant_scan(
        &self,
        message: MessageId,
        outcome: &'static str,
        model_id: String,
        scanned_at: i64,
    ) {
        let result = self
            .db(move |s| s.record_mail_scan(message, outcome, &model_id, scanned_at))
            .await;
        if let Err(err) = result {
            tracing::warn!(
                message = message.0,
                error = %err.user_message(),
                "写入邮件助理扫描记录失败"
            );
        }
    }

    async fn analyze_mail_for_assistant(&self, message: MessageId) -> Result<(), CoreError> {
        if !self.inner.mail_assistant_enabled.load(Ordering::Relaxed) {
            return Ok(());
        }
        let Some(summary) = self.assistant_candidate(message).await? else {
            return Ok(());
        };
        let now = now_unix();
        let paths = self.inner.paths.clone();
        let body = tokio::task::spawn_blocking(move || me_store::cache::read_body(&paths, message))
            .await
            .map_err(|join| CoreError::storage(format!("读取正文任务失败：{join}")))?
            .map_err(|err| CoreError::storage(format!("读取正文失败：{err}")))?;
        let Some(body) = body else {
            return Ok(());
        };

        // 模型 / 隐私确认 / 凭证：任何一项不满足就静默跳过，**不落扫描标记**——
        // 用户配置好模型后，这封邮件重新排队时还有机会被分析。
        let (models, active) = self.models_snapshot();
        let Some(model) = resolve_model(&models, None, active.as_deref()).cloned() else {
            return Ok(());
        };
        let acked = self
            .inner
            .ai_state
            .lock()
            .map(|state| state.privacy_ack(model.kind))
            .unwrap_or(false);
        if !acked {
            return Ok(());
        }
        let mut config = model.to_config();
        let budget = model
            .max_output_tokens
            .clamp(128, ASSISTANT_MAX_OUTPUT_TOKENS);
        config.max_output_tokens = budget;
        let credential = Self::ai_credential(&model);
        if credential.is_none()
            && !(model.kind == AiProviderKind::OpenAiCompatible && config.is_loopback())
        {
            return Ok(());
        }
        let Some(provider) = self.ai_provider() else {
            return Ok(());
        };

        let prompt = build_mail_assistant_prompt(&summary, &body, now);
        let request = AiChatRequest {
            config,
            credential,
            system: me_core::mail_assistant::MAIL_ASSISTANT_PROMPT.to_string(),
            messages: vec![AiWireMessage::User { content: prompt }],
            tools: Vec::new(),
            max_output_tokens: budget,
        };

        // 全局串行：后台读信不能抢对话的模型并发预算，也避免一堆新邮件同时打满限流。
        let _permit = match self.inner.mail_assistant_slots.acquire().await {
            Ok(permit) => permit,
            Err(_) => return Ok(()),
        };
        if !self.inner.mail_assistant_enabled.load(Ordering::Relaxed) {
            return Ok(());
        }
        // 等锁的这段时间里可能已被打开邮件的路径分析过：再查一次，避免重复计费。
        let already_scanned = self.db(move |s| s.is_mail_scanned(message)).await?;
        if already_scanned {
            return Ok(());
        }

        let sink: AiDeltaSink = Arc::new(|_| {});
        let result = tokio::time::timeout(
            ASSISTANT_TIMEOUT,
            provider.stream_chat(request, sink, CancelFlag::new()),
        )
        .await;
        let turn = match result {
            Ok(Ok(turn)) => turn,
            Ok(Err(err)) => {
                tracing::warn!(
                    message = message.0,
                    error = %err.user_message(),
                    "邮件助理分析请求失败"
                );
                let model_id = model.id.clone();
                let at = now_unix();
                self.record_assistant_scan(message, "failed", model_id, at)
                    .await;
                return Ok(());
            }
            Err(_) => {
                tracing::warn!(message = message.0, "邮件助理分析超时");
                let model_id = model.id.clone();
                let at = now_unix();
                self.record_assistant_scan(message, "failed", model_id, at)
                    .await;
                return Ok(());
            }
        };

        let decision_at = now_unix();
        let analysis = match parse_mail_assistant_reply(&turn.text, decision_at) {
            Ok(analysis) => analysis,
            Err(err) => {
                tracing::warn!(
                    message = message.0,
                    error = %err.user_message(),
                    "邮件助理输出无法解析"
                );
                let model_id = model.id.clone();
                self.record_assistant_scan(message, "failed", model_id, decision_at)
                    .await;
                return Ok(());
            }
        };

        match analysis {
            MailAssistantAnalysis::Nothing => {
                let model_id = model.id.clone();
                self.record_assistant_scan(message, "none", model_id, decision_at)
                    .await;
                tracing::debug!(message = message.0, "邮件助理：这封邮件没有可提议的事项");
            }
            MailAssistantAnalysis::Propose { action, reason } => {
                let title = action.title().to_string();
                let new = NewMailProposal {
                    message,
                    action,
                    reason,
                    created_at: decision_at,
                };
                let created = self.db(move |s| s.insert_mail_proposal(&new)).await?;
                let model_id = model.id.clone();
                self.record_assistant_scan(message, "proposed", model_id, decision_at)
                    .await;
                if created {
                    tracing::info!(
                        message = message.0,
                        title = %title,
                        "邮件助理提出一条待确认提议"
                    );
                    self.emit(Event::MailProposalsChanged).await;
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn handle_accept_mail_proposal(&self, id: MailProposalId) {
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
                // 无论失败原因（时间已过 / 写库失败），都让界面重读，避免按钮卡住。
                self.emit(Event::MailProposalsChanged).await;
            }
        }
    }

    pub(crate) async fn handle_dismiss_mail_proposal(&self, id: MailProposalId) {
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
        let MailProposalAction::CalendarEvent(event) = proposal.action;
        let now = now_unix();
        let expired = if event.all_day {
            event.start_utc.saturating_add(86_400) <= now
        } else {
            event.start_utc.saturating_add(300) < now
        };
        if expired {
            // 过期的建议留在列表里只会反复被点：直接标 dismissed。
            let _ = self
                .db(move |s| s.resolve_mail_proposal(id, MailProposalStatus::Dismissed, now))
                .await;
            return Err(CoreError::validation(
                "这条建议的日程时间已经过去，已自动忽略",
            ));
        }

        let message = proposal.message;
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    use me_core::ai::{AiDelta, AiDeltaSink, AiFuture, AiModel, AiProvider, AiTurnResult};
    use me_core::model::{Address, AuthMethod, DateSource, Endpoint, Flags, NewMessage, TlsMode};
    use me_core::port::{
        AccountRepo, AiRepo, CalendarRepo, FolderInfo, FolderRepo, MessageRepo, ReadOnlyRepo,
    };
    use me_store::Store;

    /// 脚本化模型：记录收到的请求，按固定文本返回。
    struct ScriptProvider {
        reply: String,
        calls: AtomicUsize,
        systems: Mutex<Vec<String>>,
        user_messages: Mutex<Vec<String>>,
        tool_counts: Mutex<Vec<usize>>,
    }

    impl ScriptProvider {
        fn new(reply: &str) -> Arc<Self> {
            Arc::new(Self {
                reply: reply.to_string(),
                calls: AtomicUsize::new(0),
                systems: Mutex::new(Vec::new()),
                user_messages: Mutex::new(Vec::new()),
                tool_counts: Mutex::new(Vec::new()),
            })
        }
    }

    impl AiProvider for ScriptProvider {
        fn stream_chat(
            &self,
            request: AiChatRequest,
            sink: AiDeltaSink,
            _cancel: CancelFlag,
        ) -> AiFuture<Result<AiTurnResult, CoreError>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut systems) = self.systems.lock() {
                systems.push(request.system.clone());
            }
            if let Ok(mut tools) = self.tool_counts.lock() {
                tools.push(request.tools.len());
            }
            if let Ok(mut users) = self.user_messages.lock() {
                for message in &request.messages {
                    if let AiWireMessage::User { content } = message {
                        users.push(content.clone());
                    }
                }
            }
            let reply = self.reply.clone();
            Box::pin(async move {
                sink(AiDelta::Text(reply.clone()));
                Ok(AiTurnResult {
                    text: reply,
                    tool_calls: Vec::new(),
                    input_tokens: Some(100),
                    output_tokens: Some(20),
                    stop_reason: Some("end_turn".to_string()),
                })
            })
        }
    }

    fn seed_mail(store: &Store, date: i64, inbox: bool) -> MessageId {
        use std::sync::atomic::AtomicU32;
        static NEXT_ACCOUNT: AtomicU32 = AtomicU32::new(1);
        let writable = store.writable();
        let email = format!(
            "alice{}@example.com",
            NEXT_ACCOUNT.fetch_add(1, Ordering::SeqCst)
        );
        let account = writable
            .create_account(&me_core::command::AccountDraft {
                email: email.clone(),
                display_name: Some("测试用户".into()),
                imap: Endpoint::new("imap.example.com", 993, TlsMode::Implicit),
                smtp: Endpoint::new("smtp.example.com", 465, TlsMode::Implicit),
                auth_user: email,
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
                    name: if inbox { "INBOX" } else { "Archive" }.into(),
                    delimiter: Some('/'),
                    attributes: if inbox {
                        vec!["\\Inbox".into()]
                    } else {
                        Vec::new()
                    },
                },
            )
            .expect("folder");
        let body = "王经理邀请你参加项目评审会：2026-12-16 15:00-16:00，3 楼会议室。";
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
                    date: Some(date),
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
        let id = inserted[0].id;
        let paths = store.paths();
        let path = me_store::cache::write_body(&paths, id, body).expect("write body");
        writable
            .set_body_cached(id, &path.to_string_lossy(), body, Some("snippet"))
            .expect("cache body");
        id
    }

    struct Harness {
        _dir: tempfile::TempDir,
        store: Store,
        service: SyncService<me_store::WritableStore, me_proto::ProtoFactory, me_proto::ProtoSmtp>,
        provider: Arc<ScriptProvider>,
        events: tokio::sync::mpsc::Receiver<Event>,
    }

    fn harness(reply: &str) -> Harness {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(dir.path()).expect("open");
        let (tx, rx) = tokio::sync::mpsc::channel::<Event>(256);
        let events = crate::events::EventSender::new(tx, Arc::new(|| {}));
        let provider = ScriptProvider::new(reply);
        let mut profile = AiModel::preset(
            AiProviderKind::Anthropic,
            "m1".to_string(),
            "测试模型".to_string(),
        );
        profile.api_key = "sk-test".to_string();
        let service = SyncService::new(
            store.writable(),
            me_proto::ProtoFactory,
            me_proto::ProtoSmtp,
            store.paths(),
            events,
            Arc::new(crate::NoopBrowser),
        )
        .with_ai_provider(provider.clone())
        .with_ai_models(vec![profile], Some("m1".to_string()))
        .with_ai_privacy_ack();
        Harness {
            _dir: dir,
            store,
            service,
            provider,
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

    const EVENT_REPLY: &str = r#"{"action":"add_calendar_event","reason":"邮件里约了项目评审会","title":"项目评审会议","start":"2099-01-01T15:00:00+08:00","end":"2099-01-01T16:00:00+08:00","location":"3 楼会议室","description":"评审 Q4 方案"}"#;

    #[tokio::test]
    async fn new_mail_becomes_pending_proposal_and_keeps_scan_marker() {
        let mut h = harness(EVENT_REPLY);
        let now = now_unix();
        let id = seed_mail(&h.store, now, true);
        h.service.handle_set_ai_mail_assistant(true).await;

        h.service
            .analyze_mail_for_assistant(id)
            .await
            .expect("analyze");

        assert_eq!(h.provider.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *h.provider.systems.lock().unwrap().first().unwrap(),
            me_core::mail_assistant::MAIL_ASSISTANT_PROMPT
        );
        assert_eq!(*h.provider.tool_counts.lock().unwrap().first().unwrap(), 0);
        let prompt = h
            .provider
            .user_messages
            .lock()
            .unwrap()
            .first()
            .cloned()
            .unwrap();
        assert!(prompt.contains("项目评审会议邀请"), "{prompt}");
        assert!(
            prompt.contains("项目评审会：2026-12-16 15:00-16:00"),
            "{prompt}"
        );

        let pending = h
            .store
            .read_only()
            .list_pending_mail_proposals_readonly(20)
            .unwrap();
        assert_eq!(pending.len(), 1, "应产生一条待确认提议");
        assert_eq!(pending[0].action.title(), "项目评审会议");
        assert_eq!(pending[0].message, id);
        assert!(h.store.writable().is_mail_scanned(id).unwrap());
        let events = drain(&mut h.events);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::MailProposalsChanged)),
            "应通知界面刷新待确认列表"
        );

        // 同一封邮件不会被分析第二次（不会重复计费）。
        h.service
            .analyze_mail_for_assistant(id)
            .await
            .expect("again");
        assert_eq!(h.provider.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn accepting_proposal_creates_calendar_event_with_source_note() {
        let mut h = harness(EVENT_REPLY);
        let now = now_unix();
        let id = seed_mail(&h.store, now, true);
        h.service.handle_set_ai_mail_assistant(true).await;
        h.service
            .analyze_mail_for_assistant(id)
            .await
            .expect("analyze");
        let pending = h
            .store
            .read_only()
            .list_pending_mail_proposals_readonly(20)
            .unwrap();
        let proposal_id = pending[0].id;
        let _ = drain(&mut h.events);

        h.service.handle_accept_mail_proposal(proposal_id).await;

        let events = drain(&mut h.events);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::CalendarEventsChanged { .. })),
            "应通知日历刷新"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::MailProposalResolved {
                    accepted: true,
                    already_exists: false,
                    ..
                }
            )),
            "应通知界面确认成功"
        );
        let calendar = h.store.writable().ensure_default_calendar().unwrap();
        let series = h
            .store
            .writable()
            .list_series_in_range(&[calendar.id], 0, 10_000_000_000, 20)
            .unwrap();
        assert_eq!(series.len(), 1, "日程应已写入默认日历");
        assert_eq!(series[0].summary, "项目评审会议");
        assert_eq!(
            series[0].source,
            me_core::calendar::CalendarSource::Ai,
            "来源应标记为 AI 创建"
        );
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
        let resolved = h
            .store
            .writable()
            .get_mail_proposal(proposal_id)
            .unwrap()
            .unwrap();
        assert_eq!(resolved.status, MailProposalStatus::Accepted);
        let pending = h
            .store
            .read_only()
            .list_pending_mail_proposals_readonly(20)
            .unwrap();
        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn dismissing_proposal_does_not_touch_calendar() {
        let mut h = harness(EVENT_REPLY);
        let now = now_unix();
        let id = seed_mail(&h.store, now, true);
        h.service.handle_set_ai_mail_assistant(true).await;
        h.service
            .analyze_mail_for_assistant(id)
            .await
            .expect("analyze");
        let pending = h
            .store
            .read_only()
            .list_pending_mail_proposals_readonly(20)
            .unwrap();
        let proposal_id = pending[0].id;
        let _ = drain(&mut h.events);

        h.service.handle_dismiss_mail_proposal(proposal_id).await;

        let events = drain(&mut h.events);
        assert!(events.iter().any(|event| matches!(
            event,
            Event::MailProposalResolved {
                accepted: false,
                ..
            }
        )));
        let resolved = h
            .store
            .writable()
            .get_mail_proposal(proposal_id)
            .unwrap()
            .unwrap();
        assert_eq!(resolved.status, MailProposalStatus::Dismissed);
        let calendar = h.store.writable().ensure_default_calendar().unwrap();
        let series = h
            .store
            .writable()
            .list_series_in_range(&[calendar.id], 0, 10_000_000_000, 20)
            .unwrap();
        assert!(series.is_empty(), "忽略不应写入任何日程");
    }

    #[tokio::test]
    async fn none_reply_records_scan_without_proposal() {
        let mut h = harness(r#"{"action":"none"}"#);
        let now = now_unix();
        let id = seed_mail(&h.store, now, true);
        h.service.handle_set_ai_mail_assistant(true).await;
        h.service
            .analyze_mail_for_assistant(id)
            .await
            .expect("analyze");

        assert_eq!(h.provider.calls.load(Ordering::SeqCst), 1);
        assert!(h.store.writable().is_mail_scanned(id).unwrap());
        assert!(
            h.store
                .read_only()
                .list_pending_mail_proposals_readonly(20)
                .unwrap()
                .is_empty()
        );
        let events = drain(&mut h.events);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::MailProposalsChanged))
        );
    }

    #[tokio::test]
    async fn enabling_assistant_sweeps_recent_cached_mail() {
        let h = harness(EVENT_REPLY);
        let now = now_unix();
        let id = seed_mail(&h.store, now, true);

        // 不显式调用 analyze：仅打开开关就应补扫开启前 1 小时宽限内的邮件。
        h.service.handle_set_ai_mail_assistant(true).await;

        assert_eq!(h.provider.calls.load(Ordering::SeqCst), 1);
        assert!(h.store.writable().is_mail_scanned(id).unwrap());
        let pending = h
            .store
            .read_only()
            .list_pending_mail_proposals_readonly(20)
            .unwrap();
        assert_eq!(pending.len(), 1, "启用时应立刻生成待确认提议");
    }

    #[tokio::test]
    async fn enabling_assistant_does_not_sweep_old_mail() {
        let h = harness(EVENT_REPLY);
        let old = now_unix() - MAIL_ASSISTANT_SINCE_GRACE_SECS - 600;
        let _ = seed_mail(&h.store, old, true);

        h.service.handle_set_ai_mail_assistant(true).await;

        assert_eq!(h.provider.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn skips_mail_outside_inbox_or_before_enable_window() {
        let h = harness(EVENT_REPLY);
        let now = now_unix();
        // 归档文件夹：不分析。
        let archived = seed_mail(&h.store, now, false);
        h.service.handle_set_ai_mail_assistant(true).await;
        h.service
            .analyze_mail_for_assistant(archived)
            .await
            .expect("archived");
        // 开关关闭：不分析。
        h.service.handle_set_ai_mail_assistant(false).await;
        let inbox = seed_mail(&h.store, now, true);
        h.service
            .analyze_mail_for_assistant(inbox)
            .await
            .expect("off");
        assert_eq!(h.provider.calls.load(Ordering::SeqCst), 0);
        assert!(!h.store.writable().is_mail_scanned(inbox).unwrap());
    }
}
