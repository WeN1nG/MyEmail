//! 邮件 AI 分析（邮件助理 + 智能分析提示合并为一次模型调用）集成测试。
//!
//! 不联网：用脚本化 `MockProvider` 记录每次请求；时间窗口用 `with_mail_ai_timing`
//! 注入毫秒级参数，不真等 15 秒。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use me_core::ai::{
    AiChatRequest, AiDelta, AiDeltaSink, AiFuture, AiModel, AiProvider, AiProviderKind,
    AiTurnResult, AiWireMessage, CancelFlag,
};
use me_core::calendar::{
    CalendarEvent, CalendarEventDraft, CalendarEventId, CalendarException, CalendarSource,
};
use me_core::command::AccountDraft;
use me_core::mail_assistant::{
    CalendarDeleteProposal, CalendarUpdateProposal, MailProposalAction, MailProposalKind,
};
use me_core::model::{
    Account, Address, AuthMethod, DateSource, Endpoint, Flags, Folder, MessageSummary, NewMessage,
    TlsMode, now_unix,
};
use me_core::port::{
    AccountRepo, AiRepo, CalendarRepo, FolderInfo, FolderRepo, MessageRepo, MetaRepo, ReadOnlyRepo,
};
use me_core::{AiErrorKind, CoreError, Event, settings_key};
use me_store::Store;
use me_sync::SyncService;
use me_sync::events::EventSender;
use tokio::sync::mpsc;

/// 一次被记录下来的模型请求（只留断言需要的字段）。
struct RecordedRequest {
    system: String,
    user: String,
    tools: usize,
    max_output_tokens: u32,
}

/// 脚本化的一次回复。
struct ScriptedReply {
    text: String,
    stop_reason: Option<String>,
    fail: bool,
}

struct MockProvider {
    queue: Mutex<VecDeque<ScriptedReply>>,
    calls: AtomicUsize,
    requests: Mutex<Vec<RecordedRequest>>,
    delay_ms: AtomicU64,
}

impl MockProvider {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(VecDeque::new()),
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
            delay_ms: AtomicU64::new(0),
        })
    }

    /// 正常结束（`stop_reason = end_turn`）的文本回复。
    fn push_text(&self, text: &str) {
        self.queue.lock().unwrap().push_back(ScriptedReply {
            text: text.to_string(),
            stop_reason: Some("end_turn".to_string()),
            fail: false,
        });
    }

    /// 因长度被截断的回复（`stop_reason = max_tokens`）。
    fn push_truncated(&self, text: &str) {
        self.queue.lock().unwrap().push_back(ScriptedReply {
            text: text.to_string(),
            stop_reason: Some("max_tokens".to_string()),
            fail: false,
        });
    }

    fn push_fail(&self) {
        self.queue.lock().unwrap().push_back(ScriptedReply {
            text: String::new(),
            stop_reason: None,
            fail: true,
        });
    }

    fn set_delay_ms(&self, delay_ms: u64) {
        self.delay_ms.store(delay_ms, Ordering::SeqCst);
    }
}

impl AiProvider for MockProvider {
    fn stream_chat(
        &self,
        request: AiChatRequest,
        sink: AiDeltaSink,
        _cancel: CancelFlag,
    ) -> AiFuture<Result<AiTurnResult, CoreError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let user = request
            .messages
            .iter()
            .filter_map(|message| match message {
                AiWireMessage::User { content } => Some(content.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.requests.lock().unwrap().push(RecordedRequest {
            system: request.system.clone(),
            user,
            tools: request.tools.len(),
            max_output_tokens: request.max_output_tokens,
        });
        let script = self
            .queue
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(ScriptedReply {
                text: String::new(),
                stop_reason: None,
                fail: true,
            });
        let delay_ms = self.delay_ms.load(Ordering::SeqCst);
        Box::pin(async move {
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            if script.fail {
                return Err(CoreError::ai(
                    AiErrorKind::Limit,
                    None::<String>,
                    "mock failure",
                ));
            }
            sink(AiDelta::Text(script.text.clone()));
            Ok(AiTurnResult {
                text: script.text,
                tool_calls: Vec::new(),
                input_tokens: Some(100),
                output_tokens: Some(20),
                stop_reason: script.stop_reason,
            })
        })
    }
}

struct Harness {
    _dir: tempfile::TempDir,
    store: Store,
    service: SyncService<me_store::WritableStore, me_proto::ProtoFactory, me_proto::ProtoSmtp>,
    provider: Arc<MockProvider>,
    events: mpsc::Receiver<Event>,
}

/// 构造服务：按参数写入两个开关与 since=now，短窗口 150ms / 80ms。
async fn harness_with(
    assistant: bool,
    summary: bool,
    with_models: bool,
    privacy_ack: bool,
) -> Harness {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(dir.path()).expect("open");
    let writable = store.writable();
    let now = now_unix().to_string();
    writable
        .set_setting(
            settings_key::AI_MAIL_ASSISTANT,
            if assistant { "1" } else { "0" },
        )
        .expect("set assistant");
    writable
        .set_setting(settings_key::AI_MAIL_ASSISTANT_SINCE, &now)
        .expect("set assistant since");
    writable
        .set_setting(
            settings_key::AI_SMART_SUMMARY,
            if summary { "1" } else { "0" },
        )
        .expect("set summary");
    writable
        .set_setting(settings_key::AI_SMART_SUMMARY_SINCE, &now)
        .expect("set summary since");
    let (tx, rx) = mpsc::channel::<Event>(256);
    let events = EventSender::new(tx, Arc::new(|| {}));
    let provider = MockProvider::new();
    let mut profile = AiModel::preset(
        AiProviderKind::Anthropic,
        "m1".to_string(),
        "测试模型".to_string(),
    );
    profile.api_key = "sk-test".to_string();
    let mut service = SyncService::new(
        store.writable(),
        me_proto::ProtoFactory,
        me_proto::ProtoSmtp,
        store.paths(),
        events,
        Arc::new(me_sync::NoopBrowser),
    )
    .with_ai_provider(provider.clone())
    .with_mail_ai_timing(Duration::from_millis(150), Duration::from_millis(80));
    if with_models {
        service = service.with_ai_models(vec![profile], Some("m1".to_string()));
    } else {
        service = service.with_ai_models(Vec::new(), None);
    }
    if privacy_ack {
        service = service.with_ai_privacy_ack();
    }
    // 同步内存原子开关：assistant 默认 false → 显式打开（此刻还没邮件，补扫为空）；
    // summary 默认 true → 关闭时显式写一次。
    if assistant {
        service.handle_set_ai_mail_assistant(true).await;
    }
    if !summary {
        service.handle_set_ai_smart_summary(false).await;
    }
    Harness {
        _dir: dir,
        store,
        service,
        provider,
        events: rx,
    }
}

async fn harness(assistant: bool, summary: bool) -> Harness {
    harness_with(assistant, summary, true, true).await
}

fn seed_account(store: &Store, folder_name: &str, inbox: bool) -> (Account, Folder) {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let writable = store.writable();
    let number = NEXT.fetch_add(1, Ordering::SeqCst);
    let email = format!("alice{number}@example.com");
    let account = writable
        .create_account(&AccountDraft {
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
                name: folder_name.into(),
                delimiter: Some('/'),
                attributes: if inbox {
                    vec!["\\Inbox".into()]
                } else {
                    Vec::new()
                },
            },
        )
        .expect("folder");
    (account, folder)
}

#[allow(clippy::too_many_arguments)]
fn seed_mail_in(
    store: &Store,
    account: &Account,
    folder: &Folder,
    uid: u32,
    subject: &str,
    body: &str,
    date: i64,
    seen: bool,
    cached: bool,
) -> MessageSummary {
    let inserted = store
        .writable()
        .insert_messages(
            account.id,
            folder.id,
            &[NewMessage {
                uid: Some(uid),
                message_id: Some(format!("msg-{uid}@example.com")),
                subject: Some(subject.into()),
                from: Some(Address::new(Some("王经理".into()), "manager@example.com")),
                to: vec![Address::new(Some("我".into()), "alice@example.com")],
                cc: vec![],
                date: Some(date),
                date_source: DateSource::Header,
                size: Some(2048),
                flags: if seen { Flags::SEEN } else { Flags::NONE },
                has_attachment: false,
                in_reply_to: None,
                references: vec![],
            }],
            uid,
        )
        .expect("insert");
    let summary = inserted[0].clone();
    if cached {
        let paths = store.paths();
        let path = me_store::cache::write_body(&paths, summary.id, body).expect("write body");
        store
            .writable()
            .set_body_cached(summary.id, &path.to_string_lossy(), body, Some("snippet"))
            .expect("cache body");
    }
    summary
}

fn seed_mail(
    store: &Store,
    uid: u32,
    subject: &str,
    date: i64,
    seen: bool,
    cached: bool,
) -> (Folder, MessageSummary) {
    let (account, folder) = seed_account(store, "INBOX", true);
    let body = format!("{subject} 的正文内容。");
    let summary = seed_mail_in(
        store, &account, &folder, uid, subject, &body, date, seen, cached,
    );
    (folder, summary)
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
        description: Some(format!("{summary} 的备注")),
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

async fn collect_events(rx: &mut mpsc::Receiver<Event>, wait: Duration) -> Vec<Event> {
    let mut out = Vec::new();
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(event)) => out.push(event),
            Ok(None) | Err(_) => break,
        }
    }
    out
}

fn has_summary(events: &[Event]) -> Option<(String, String)> {
    events.iter().find_map(|event| match event {
        Event::AiSummaryReady { title, body } => Some((title.clone(), body.clone())),
        _ => None,
    })
}

fn has_proposals_changed(events: &[Event]) -> bool {
    events
        .iter()
        .any(|event| matches!(event, Event::MailProposalsChanged))
}

fn done_ids(store: &Store) -> Vec<i64> {
    store
        .writable()
        .get_setting(settings_key::AI_SMART_SUMMARY_DONE)
        .expect("get done")
        .map(|raw| me_core::parse_done_ids(&raw))
        .unwrap_or_default()
}

fn pending(store: &Store) -> Vec<me_core::mail_assistant::MailProposal> {
    store
        .read_only()
        .list_pending_mail_proposals_readonly(50)
        .expect("list pending")
}

async fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut cond: F) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

const ADD_JSON: &str = r#"{"mail":1,"action":"add_calendar_event","reason":"邮件里约了评审会","title":"项目评审会议","start":"2099-01-01T15:00:00+08:00","end":"2099-01-01T16:00:00+08:00","location":"3 楼会议室","description":"评审 Q4 方案"}"#;

// ---------------------------------------------------------------------------
// 1. 两个开关都开、1 封新邮件 → 模型只被调用 1 次，同时产出摘要与动作
// ---------------------------------------------------------------------------

#[tokio::test]
async fn both_enabled_one_mail_one_call_returns_summary_and_add_action() {
    let mut h = harness(true, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let mail = seed_mail_in(
        &h.store,
        &account,
        &folder,
        1,
        "项目评审邀请",
        "明天下午三点在 3 楼会议室评审。",
        now,
        false,
        true,
    );
    let reply = format!(r#"{{"summary":"王经理邀请你明天下午三点评审。","actions":[{ADD_JSON}]}}"#);
    h.provider.push_text(&reply);

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);

    assert!(
        wait_until(Duration::from_secs(2), || {
            !pending(&h.store).is_empty() && !done_ids(&h.store).is_empty()
        })
        .await,
        "应同时产出摘要与提议"
    );
    let events = collect_events(&mut h.events, Duration::from_millis(150)).await;
    assert_eq!(
        h.provider.calls.load(Ordering::SeqCst),
        1,
        "两个功能共用一次调用"
    );
    {
        let requests = h.provider.requests.lock().unwrap();
        let request = &requests[0];
        assert_eq!(request.tools, 0, "必须是无工具调用");
        assert!(
            (1024..=4096).contains(&request.max_output_tokens),
            "输出预算应夹在 1024..=4096：{}",
            request.max_output_tokens
        );
        assert!(request.system.contains("摘要规则"), "{}", request.system);
        assert!(
            request.system.contains("日程动作（actions）"),
            "{}",
            request.system
        );
        assert!(request.user.contains("项目评审邀请"), "{}", request.user);
        assert!(request.user.contains("需要摘要：是"), "{}", request.user);
        assert!(
            request.user.contains("需要日程动作：是"),
            "{}",
            request.user
        );
    }
    let (title, body) = has_summary(&events).expect("应发摘要通知事件");
    assert_eq!(title, "智能分析提示（1 封新邮件）");
    assert_eq!(body, "王经理邀请你明天下午三点评审。");
    assert!(has_proposals_changed(&events), "应通知界面刷新待确认列表");
    assert_eq!(done_ids(&h.store), vec![mail.id.0]);
    assert!(h.store.writable().is_mail_scanned(mail.id).unwrap());
    let pending = pending(&h.store);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].action.title(), "项目评审会议");
    assert_eq!(pending[0].message, mail.id);
    assert!(
        h.store
            .writable()
            .list_conversations(None, 100)
            .unwrap()
            .is_empty(),
        "不写入任何 AI 会话"
    );
}

// ---------------------------------------------------------------------------
// 1.1 相对日期兜底：模型把「明天」写成后天时按邮件正文纠正
// ---------------------------------------------------------------------------

#[tokio::test]
async fn relative_date_guard_fixes_model_off_by_one_day() {
    use chrono::TimeZone;
    let h = harness(true, false).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let mail = seed_mail_in(
        &h.store,
        &account,
        &folder,
        1,
        "(无主题)",
        "明天来我家 带点吃的",
        now,
        false,
        true,
    );
    let today = chrono::Local
        .timestamp_opt(now, 0)
        .single()
        .unwrap()
        .date_naive();
    let tomorrow = (today + chrono::Duration::days(1))
        .format("%Y-%m-%d")
        .to_string();
    let day_after = (today + chrono::Duration::days(2))
        .format("%Y-%m-%d")
        .to_string();
    // 模拟模型算错：正文是「明天」，却写成后天。
    let reply = format!(
        r#"{{"summary":"闻凝邀你明天去她家。","actions":[{{"mail":1,"action":"add_calendar_event","reason":"邀约","title":"去闻凝家","start":"{day_after}","all_day":true}}]}}"#
    );
    h.provider.push_text(&reply);

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);

    assert!(
        wait_until(Duration::from_secs(2), || !pending(&h.store).is_empty()).await,
        "应产出提议"
    );
    let pending = pending(&h.store);
    assert_eq!(pending.len(), 1);
    let MailProposalAction::CalendarEvent(event) = &pending[0].action else {
        panic!("应为新增日程提议：{:?}", pending[0].action);
    };
    assert_eq!(
        event.start_utc,
        me_core::calendar::parse_datetime_input(&tomorrow, true).unwrap(),
        "应按正文「明天」纠正到 {tomorrow}"
    );
    assert_eq!(
        event.end_utc,
        me_core::calendar::parse_datetime_input(&day_after, true).unwrap()
    );
}

// ---------------------------------------------------------------------------
// 2. 取消邮件 → 删除提议 → 确认后日程被软删除
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cancel_mail_produces_delete_proposal_and_accept_soft_deletes_event() {
    let h = harness(true, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let event = seed_event(
        &h.store,
        "到闻凝家",
        now + 86_400,
        now + 90_000,
        None,
        vec![15],
    );
    let mail = seed_mail_in(
        &h.store,
        &account,
        &folder,
        1,
        "取消通知",
        "明天的安排取消了，不用过来了。",
        now,
        false,
        true,
    );
    let reply = format!(
        r#"{{"summary":"原定到闻凝家的安排已取消。","actions":[{{"mail":1,"action":"delete_calendar_event","reason":"邮件说明原安排取消","event_id":{}}}]}}"#,
        event.id.0
    );
    h.provider.push_text(&reply);

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);
    assert!(
        wait_until(Duration::from_secs(2), || !pending(&h.store).is_empty()).await,
        "应生成删除提议"
    );
    {
        let requests = h.provider.requests.lock().unwrap();
        let user = &requests[0].user;
        assert!(
            user.contains(&format!("【日程 event_id={}】到闻凝家", event.id.0)),
            "日程清单应包含目标日程：{user}"
        );
        assert!(user.contains("重复日程：否"), "{user}");
    }
    let pending = pending(&h.store);
    assert_eq!(pending.len(), 1);
    let MailProposalAction::CalendarDelete(proposal) = &pending[0].action else {
        panic!("应为删除提议：{:?}", pending[0].action);
    };
    assert_eq!(proposal.event_id, event.id);
    assert_eq!(proposal.target_title, "到闻凝家");

    h.service.handle_accept_mail_proposal(pending[0].id).await;
    assert!(
        h.store.writable().get_event(event.id).unwrap().is_none(),
        "确认后日程应被软删除（get_event 过滤已删行）"
    );
    let restored = h.store.writable().restore_event(event.id).unwrap();
    assert_eq!(restored.summary, "到闻凝家", "行还在，是软删除");
}

// ---------------------------------------------------------------------------
// 3. 改期邮件 → 修改提议 → 确认后字段更新、rrule / reminders 保留
// ---------------------------------------------------------------------------

#[tokio::test]
async fn reschedule_mail_updates_event_and_keeps_rrule_and_reminders() {
    let h = harness(true, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let event = seed_event(
        &h.store,
        "周会",
        now + 86_400,
        now + 90_000,
        Some("FREQ=WEEKLY;COUNT=4"),
        vec![15, 30],
    );
    let mail = seed_mail_in(
        &h.store,
        &account,
        &folder,
        1,
        "周会改期",
        "周会改到 2099-02-01 10:00，地点改到 5 楼会议室。",
        now,
        false,
        true,
    );
    let reply = format!(
        r#"{{"summary":"周会改期到 2099-02-01 10:00。","actions":[{{"mail":1,"action":"update_calendar_event","reason":"邮件通知改期","event_id":{},"title":"周会（改期）","start":"2099-02-01T10:00:00+08:00","end":"2099-02-01T11:00:00+08:00","location":"5 楼会议室"}}]}}"#,
        event.id.0
    );
    h.provider.push_text(&reply);

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);
    assert!(
        wait_until(Duration::from_secs(2), || !pending(&h.store).is_empty()).await,
        "应生成修改提议"
    );
    let pending = pending(&h.store);
    let MailProposalAction::CalendarUpdate(proposal) = &pending[0].action else {
        panic!("应为修改提议：{:?}", pending[0].action);
    };
    assert_eq!(proposal.event_id, event.id);
    assert_eq!(proposal.title, "周会（改期）");
    assert_eq!(proposal.original_title, "周会");
    assert_eq!(proposal.original_start_utc, event.start_utc);
    assert_eq!(proposal.location.as_deref(), Some("5 楼会议室"));
    assert_eq!(
        proposal.description, event.description,
        "未给出的字段保留原值"
    );

    h.service.handle_accept_mail_proposal(pending[0].id).await;
    let updated = h.store.writable().get_event(event.id).unwrap().unwrap();
    assert_eq!(updated.summary, "周会（改期）");
    assert_eq!(updated.location.as_deref(), Some("5 楼会议室"));
    assert_eq!(updated.start_utc, proposal.start_utc);
    assert_eq!(updated.rrule.as_deref(), Some("FREQ=WEEKLY;COUNT=4"));
    assert_eq!(updated.reminders, vec![15, 30]);
}

// ---------------------------------------------------------------------------
// 4. 一封邮件多个动作 → 多条提议均落库（v11 唯一约束）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn one_mail_can_produce_multiple_proposals() {
    let h = harness(true, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let first = seed_event(&h.store, "会议一", now + 86_400, now + 90_000, None, vec![]);
    let second = seed_event(
        &h.store,
        "会议二",
        now + 2 * 86_400,
        now + 2 * 86_400 + 3600,
        None,
        vec![],
    );
    let mail = seed_mail_in(
        &h.store,
        &account,
        &folder,
        1,
        "两场会议取消",
        "会议一和会议二都取消了。",
        now,
        false,
        true,
    );
    let reply = format!(
        r#"{{"summary":"两场会议都取消了。","actions":[{{"mail":1,"action":"delete_calendar_event","reason":"取消会议一","event_id":{}}},{{"mail":1,"action":"delete_calendar_event","reason":"取消会议二","event_id":{}}}]}}"#,
        first.id.0, second.id.0
    );
    h.provider.push_text(&reply);

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);
    assert!(
        wait_until(Duration::from_secs(2), || pending(&h.store).len() == 2).await,
        "同一封邮件的两个动作应都落库：{:?}",
        pending(&h.store)
    );
    let ids: Vec<CalendarEventId> = pending(&h.store)
        .iter()
        .filter_map(|proposal| match &proposal.action {
            MailProposalAction::CalendarDelete(delete) => Some(delete.event_id),
            _ => None,
        })
        .collect();
    assert!(ids.contains(&first.id) && ids.contains(&second.id));
}

// ---------------------------------------------------------------------------
// 5. 只开一个功能：按开关裁剪提示词
// ---------------------------------------------------------------------------

#[tokio::test]
async fn only_assistant_prompt_has_no_summary_rules_and_no_done() {
    let mut h = harness(true, false).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let mail = seed_mail_in(
        &h.store,
        &account,
        &folder,
        1,
        "项目评审邀请",
        "明天下午三点评审。",
        now,
        false,
        true,
    );
    h.provider
        .push_text(&format!(r#"{{"actions":[{ADD_JSON}]}}"#));

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);
    assert!(wait_until(Duration::from_secs(2), || !pending(&h.store).is_empty()).await);
    let events = collect_events(&mut h.events, Duration::from_millis(150)).await;
    {
        let requests = h.provider.requests.lock().unwrap();
        let request = &requests[0];
        assert!(
            request.system.contains("日程动作（actions）"),
            "{}",
            request.system
        );
        assert!(!request.system.contains("摘要规则"), "{}", request.system);
        assert!(
            request.user.contains("未来 30 天日程清单"),
            "{}",
            request.user
        );
    }
    assert_eq!(h.provider.calls.load(Ordering::SeqCst), 1);
    assert!(done_ids(&h.store).is_empty(), "摘要开关关着，不写 done");
    assert!(has_summary(&events).is_none());
    assert!(h.store.writable().is_mail_scanned(mail.id).unwrap());
}

#[tokio::test]
async fn only_summary_prompt_has_no_action_rules_and_no_scan() {
    let mut h = harness(false, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let mail = seed_mail_in(
        &h.store,
        &account,
        &folder,
        1,
        "项目评审邀请",
        "明天下午三点评审。",
        now,
        false,
        true,
    );
    h.provider.push_text(r#"{"summary":"明天下午三点评审。"}"#);

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);
    assert!(wait_until(Duration::from_secs(2), || !done_ids(&h.store).is_empty()).await);
    let events = collect_events(&mut h.events, Duration::from_millis(150)).await;
    {
        let requests = h.provider.requests.lock().unwrap();
        let request = &requests[0];
        assert!(request.system.contains("摘要规则"), "{}", request.system);
        assert!(
            !request.system.contains("日程动作（actions）"),
            "{}",
            request.system
        );
        assert!(
            !request.user.contains("未来 30 天日程清单"),
            "{}",
            request.user
        );
    }
    assert_eq!(h.provider.calls.load(Ordering::SeqCst), 1);
    assert_eq!(done_ids(&h.store), vec![mail.id.0]);
    assert!(has_summary(&events).is_some());
    assert!(!h.store.writable().is_mail_scanned(mail.id).unwrap());
    assert!(pending(&h.store).is_empty());
}

// ---------------------------------------------------------------------------
// 6. 已读新邮件 → 只做助理动作，不生成摘要
// ---------------------------------------------------------------------------

#[tokio::test]
async fn read_new_mail_only_produces_assistant_actions() {
    let mut h = harness(true, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let mail = seed_mail_in(
        &h.store,
        &account,
        &folder,
        1,
        "已读的评审邀请",
        "明天下午三点评审。",
        now,
        true,
        true,
    );
    let reply = format!(r#"{{"summary":"不该出现","actions":[{ADD_JSON}]}}"#);
    h.provider.push_text(&reply);

    // 已读邮件不进 pending，只能走入口 B 的晚到批。
    h.service.note_mail_ai_body_ready(mail.id);
    assert!(
        wait_until(Duration::from_secs(2), || !pending(&h.store).is_empty()).await,
        "已读新邮件也应产生助理动作"
    );
    let events = collect_events(&mut h.events, Duration::from_millis(200)).await;
    {
        let requests = h.provider.requests.lock().unwrap();
        let user = &requests[0].user;
        assert!(user.contains("需要摘要：否"), "{user}");
        assert!(user.contains("需要日程动作：是"), "{user}");
    }
    assert!(done_ids(&h.store).is_empty(), "已读邮件不写摘要 done");
    assert!(has_summary(&events).is_none(), "不应发摘要通知");
    assert!(has_proposals_changed(&events));
    assert!(h.store.writable().is_mail_scanned(mail.id).unwrap());
}

// ---------------------------------------------------------------------------
// 7. 多封同批 → 只调用 1 次
// ---------------------------------------------------------------------------

#[tokio::test]
async fn multiple_mails_in_one_batch_use_one_call() {
    let mut h = harness(true, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let a = seed_mail_in(
        &h.store,
        &account,
        &folder,
        1,
        "第一封",
        "正文一",
        now,
        false,
        true,
    );
    let b = seed_mail_in(
        &h.store,
        &account,
        &folder,
        2,
        "第二封",
        "正文二",
        now,
        false,
        true,
    );
    h.provider
        .push_text(r#"{"summary":"· 王经理：第一封\n· 王经理：第二封","actions":[]}"#);

    h.service.note_mail_ai_new(&folder, &[a.clone(), b.clone()]);
    h.service.note_mail_ai_body_ready(a.id);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        h.provider.calls.load(Ordering::SeqCst),
        0,
        "还有一封没就绪，不该调用"
    );
    h.service.note_mail_ai_body_ready(b.id);

    assert!(wait_until(Duration::from_secs(2), || done_ids(&h.store).len() == 2).await);
    let events = collect_events(&mut h.events, Duration::from_millis(150)).await;
    assert_eq!(h.provider.calls.load(Ordering::SeqCst), 1);
    let (title, _) = has_summary(&events).expect("应发摘要");
    assert_eq!(title, "智能分析提示（2 封新邮件）");
    assert!(h.store.writable().is_mail_scanned(a.id).unwrap());
    assert!(h.store.writable().is_mail_scanned(b.id).unwrap());
}

// ---------------------------------------------------------------------------
// 8. 网络失败重试一次：成功 / 连续失败
// ---------------------------------------------------------------------------

#[tokio::test]
async fn network_failure_retries_once_then_succeeds() {
    let h = harness(true, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let mail = seed_mail_in(
        &h.store, &account, &folder, 1, "邀请", "正文", now, false, true,
    );
    h.provider.push_fail();
    h.provider.push_text(&format!(
        r#"{{"summary":"重试成功","actions":[{ADD_JSON}]}}"#
    ));

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);
    assert!(wait_until(Duration::from_secs(2), || !pending(&h.store).is_empty()).await);
    assert_eq!(h.provider.calls.load(Ordering::SeqCst), 2);
    assert_eq!(done_ids(&h.store), vec![mail.id.0]);
    assert!(h.store.writable().is_mail_scanned(mail.id).unwrap());
}

#[tokio::test]
async fn two_consecutive_failures_mark_assistant_failed_without_done() {
    let mut h = harness(true, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let mail = seed_mail_in(
        &h.store, &account, &folder, 1, "邀请", "正文", now, false, true,
    );
    h.provider.push_fail();
    h.provider.push_fail();

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);
    assert!(
        wait_until(Duration::from_secs(2), || {
            h.store.writable().is_mail_scanned(mail.id).unwrap()
        })
        .await,
        "两次失败后应记 failed"
    );
    let events = collect_events(&mut h.events, Duration::from_millis(200)).await;
    assert_eq!(h.provider.calls.load(Ordering::SeqCst), 2);
    assert!(done_ids(&h.store).is_empty());
    assert!(pending(&h.store).is_empty());
    assert!(has_summary(&events).is_none());
}

// ---------------------------------------------------------------------------
// 9. 不存在的 event_id → 动作被丢弃，不产生提议
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unknown_event_id_action_is_dropped() {
    let mut h = harness(true, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let mail = seed_mail_in(
        &h.store,
        &account,
        &folder,
        1,
        "取消通知",
        "取消",
        now,
        false,
        true,
    );
    h.provider.push_text(
        r#"{"summary":"取消通知","actions":[{"mail":1,"action":"delete_calendar_event","reason":"取消","event_id":999999}]}"#,
    );

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);
    assert!(wait_until(Duration::from_secs(2), || !done_ids(&h.store).is_empty()).await);
    assert!(
        wait_until(Duration::from_secs(1), || {
            h.store.writable().is_mail_scanned(mail.id).unwrap()
        })
        .await
    );
    let events = collect_events(&mut h.events, Duration::from_millis(150)).await;
    assert!(pending(&h.store).is_empty());
    assert!(!has_proposals_changed(&events));
    assert!(has_summary(&events).is_some(), "摘要不受坏动作影响");
}

// ---------------------------------------------------------------------------
// 10. 输出截断 → 精简提示重试；连续两次截断保留未扫描状态
// ---------------------------------------------------------------------------

#[tokio::test]
async fn truncated_output_retries_with_compact_prompt() {
    let mut h = harness(true, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let mail = seed_mail_in(
        &h.store, &account, &folder, 1, "邀请", "正文", now, false, true,
    );
    h.provider.push_truncated(
        r#"{"summary":"被截断的","actions":[{"mail":1,"action":"add_calendar_event","title":"会"#,
    );
    h.provider.push_text(&format!(
        r#"{{"summary":"精简后的摘要","actions":[{ADD_JSON}]}}"#
    ));

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);
    assert!(wait_until(Duration::from_secs(2), || !pending(&h.store).is_empty()).await);
    let events = collect_events(&mut h.events, Duration::from_millis(150)).await;
    assert_eq!(h.provider.calls.load(Ordering::SeqCst), 2);
    {
        let requests = h.provider.requests.lock().unwrap();
        assert!(
            requests[1].system.contains("上一次输出因长度被截断"),
            "第二次应带精简提示：{}",
            requests[1].system
        );
    }
    assert_eq!(done_ids(&h.store), vec![mail.id.0]);
    let (_, body) = has_summary(&events).expect("精简重试成功应发摘要");
    assert_eq!(body, "精简后的摘要");
}

#[tokio::test]
async fn repeated_truncation_keeps_mail_unscanned() {
    let mut h = harness(true, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let mail = seed_mail_in(
        &h.store, &account, &folder, 1, "邀请", "正文", now, false, true,
    );
    let partial = r#"{"summary":"被截断","actions":[{"mail":1,"action":"add_calendar_event""#;
    h.provider.push_truncated(partial);
    h.provider.push_truncated(partial);

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);
    assert!(
        wait_until(Duration::from_secs(2), || {
            h.provider.calls.load(Ordering::SeqCst) >= 2
        })
        .await
    );
    tokio::time::sleep(Duration::from_millis(250)).await;
    let events = collect_events(&mut h.events, Duration::from_millis(100)).await;
    assert_eq!(h.provider.calls.load(Ordering::SeqCst), 2);
    assert!(done_ids(&h.store).is_empty(), "截断失败不写 done");
    assert!(
        !h.store.writable().is_mail_scanned(mail.id).unwrap(),
        "截断失败不写 scan，留待下次触发"
    );
    assert!(pending(&h.store).is_empty());
    assert!(has_summary(&events).is_none());
}

// ---------------------------------------------------------------------------
// 11. 归属过滤：need_assistant=false 的邮件输出动作一律丢弃
// ---------------------------------------------------------------------------

#[tokio::test]
async fn actions_for_mail_without_assistant_need_are_dropped() {
    let mut h = harness(true, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let mail = seed_mail_in(
        &h.store,
        &account,
        &folder,
        1,
        "已扫描过的邀请",
        "正文",
        now,
        false,
        true,
    );
    // 已扫描过：need_actions=false；未读未总结：need_summary=true。
    h.store
        .writable()
        .record_mail_scan(mail.id, "none", "m1", now)
        .expect("record scan");
    h.provider
        .push_text(&format!(r#"{{"summary":"只总结","actions":[{ADD_JSON}]}}"#));

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);
    assert!(wait_until(Duration::from_secs(2), || !done_ids(&h.store).is_empty()).await);
    let events = collect_events(&mut h.events, Duration::from_millis(200)).await;
    {
        let requests = h.provider.requests.lock().unwrap();
        let user = &requests[0].user;
        assert!(user.contains("需要摘要：是"), "{user}");
        assert!(user.contains("需要日程动作：否"), "{user}");
    }
    assert!(pending(&h.store).is_empty(), "归属不符的动作不落库");
    assert!(!has_proposals_changed(&events));
    assert!(has_summary(&events).is_some());
}

// ---------------------------------------------------------------------------
// 12. 开关在途关闭：丢弃对应输出
// ---------------------------------------------------------------------------

#[tokio::test]
async fn summary_switch_closed_in_flight_discards_summary_but_keeps_actions() {
    let mut h = harness(true, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let mail = seed_mail_in(
        &h.store, &account, &folder, 1, "邀请", "正文", now, false, true,
    );
    h.provider.set_delay_ms(200);
    h.provider.push_text(&format!(
        r#"{{"summary":"不该出现","actions":[{ADD_JSON}]}}"#
    ));
    let service = h.service.clone();
    let provider = h.provider.clone();
    tokio::spawn(async move {
        let _ = wait_until(Duration::from_secs(2), || {
            provider.calls.load(Ordering::SeqCst) >= 1
        })
        .await;
        service.handle_set_ai_smart_summary(false).await;
    });

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);
    assert!(
        wait_until(Duration::from_secs(3), || !pending(&h.store).is_empty()).await,
        "动作仍应落库"
    );
    let events = collect_events(&mut h.events, Duration::from_millis(200)).await;
    assert!(done_ids(&h.store).is_empty(), "摘要开关已关，不写 done");
    assert!(has_summary(&events).is_none());
    assert!(h.store.writable().is_mail_scanned(mail.id).unwrap());
}

#[tokio::test]
async fn assistant_switch_closed_in_flight_discards_actions_but_keeps_summary() {
    let mut h = harness(true, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let mail = seed_mail_in(
        &h.store, &account, &folder, 1, "邀请", "正文", now, false, true,
    );
    h.provider.set_delay_ms(200);
    h.provider.push_text(&format!(
        r#"{{"summary":"摘要保留","actions":[{ADD_JSON}]}}"#
    ));
    let service = h.service.clone();
    let provider = h.provider.clone();
    tokio::spawn(async move {
        let _ = wait_until(Duration::from_secs(2), || {
            provider.calls.load(Ordering::SeqCst) >= 1
        })
        .await;
        service.handle_set_ai_mail_assistant(false).await;
    });

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);
    assert!(wait_until(Duration::from_secs(3), || !done_ids(&h.store).is_empty()).await);
    tokio::time::sleep(Duration::from_millis(250)).await;
    let events = collect_events(&mut h.events, Duration::from_millis(150)).await;
    assert!(has_summary(&events).is_some(), "摘要仍应发出");
    assert!(pending(&h.store).is_empty(), "助理开关已关，不落库动作");
    assert!(!h.store.writable().is_mail_scanned(mail.id).unwrap());
}

// ---------------------------------------------------------------------------
// 13. 日程清单：跨期重复日程、被取消的 occurrence、最多 50 条
// ---------------------------------------------------------------------------

#[tokio::test]
async fn calendar_list_includes_cross_period_recurring_and_skips_cancelled() {
    let h = harness(true, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    // 起点在 10 天前，但窗口内有 occurrence → 必须进清单。
    let recurring = seed_event(
        &h.store,
        "每日站会",
        now - 10 * 86_400,
        now - 10 * 86_400 + 1800,
        Some("FREQ=DAILY"),
        vec![],
    );
    // 唯一一次 occurrence 被 exception 取消 → 窗口内无 occurrence，不进清单。
    let cancelled = seed_event(
        &h.store,
        "被取消的日程",
        now + 3600,
        now + 7200,
        Some("FREQ=DAILY;COUNT=1"),
        vec![],
    );
    h.store
        .writable()
        .insert_exception(
            cancelled.id,
            &CalendarException {
                recurrence_at: cancelled.start_utc,
                cancelled: true,
                summary: None,
                description: None,
                location: None,
                start_utc: None,
                end_utc: None,
                all_day: None,
            },
        )
        .expect("insert exception");
    let mail = seed_mail_in(
        &h.store,
        &account,
        &folder,
        1,
        "随便一封",
        "正文",
        now,
        false,
        true,
    );
    h.provider
        .push_text(&format!(r#"{{"summary":"摘要","actions":[{ADD_JSON}]}}"#));

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);
    assert!(wait_until(Duration::from_secs(2), || !pending(&h.store).is_empty()).await);
    let requests = h.provider.requests.lock().unwrap();
    let user = &requests[0].user;
    assert!(
        user.contains(&format!("【日程 event_id={}】每日站会", recurring.id.0)),
        "跨期重复日程应进入清单：{user}"
    );
    assert!(user.contains("重复日程：是（FREQ=DAILY）"), "{user}");
    assert!(user.contains("修改 / 删除作用于整条系列"), "{user}");
    assert!(user.contains("地点：3 楼会议室"), "{user}");
    assert!(user.contains("备注：每日站会 的备注"), "{user}");
    assert!(
        !user.contains("被取消的日程"),
        "窗口内无 occurrence 的系列不进清单：{user}"
    );
}

#[tokio::test]
async fn calendar_list_takes_nearest_fifty() {
    let h = harness(true, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    for index in 0..55 {
        let start = now + (index + 1) * 3600;
        seed_event(
            &h.store,
            &format!("日程{index:02}"),
            start,
            start + 1800,
            None,
            vec![],
        );
    }
    let mail = seed_mail_in(
        &h.store,
        &account,
        &folder,
        1,
        "随便一封",
        "正文",
        now,
        false,
        true,
    );
    h.provider
        .push_text(&format!(r#"{{"summary":"摘要","actions":[{ADD_JSON}]}}"#));

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);
    assert!(wait_until(Duration::from_secs(2), || !pending(&h.store).is_empty()).await);
    let requests = h.provider.requests.lock().unwrap();
    let user = &requests[0].user;
    assert!(user.contains("日程00"), "最近的日程应在清单里");
    assert!(user.contains("日程49"), "第 50 条应在清单里");
    assert!(!user.contains("日程54"), "超过 50 条时更远的日程不应出现");
}

// ---------------------------------------------------------------------------
// 16. 批内去重：同邮件同目标重复动作只落一条
// ---------------------------------------------------------------------------

#[tokio::test]
async fn duplicate_actions_in_one_batch_are_deduped() {
    let h = harness(true, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let event = seed_event(&h.store, "周会", now + 86_400, now + 90_000, None, vec![]);
    let mail = seed_mail_in(
        &h.store,
        &account,
        &folder,
        1,
        "取消周会",
        "周会取消。",
        now,
        false,
        true,
    );
    let reply = format!(
        r#"{{"summary":"周会取消。","actions":[{{"mail":1,"action":"delete_calendar_event","reason":"取消","event_id":{}}},{{"mail":1,"action":"delete_calendar_event","reason":"再说一次","event_id":{}}}]}}"#,
        event.id.0, event.id.0
    );
    h.provider.push_text(&reply);

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);
    assert!(wait_until(Duration::from_secs(2), || !pending(&h.store).is_empty()).await);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(pending(&h.store).len(), 1, "重复动作只落一条");
    assert!(h.store.writable().is_mail_scanned(mail.id).unwrap());
}

// ---------------------------------------------------------------------------
// 其它原有覆盖：部分就绪超时 → 晚到批、开关关闭/重开补扫、无模型、过滤、重复就绪、空摘要
// ---------------------------------------------------------------------------

#[tokio::test]
async fn partial_ready_times_out_then_late_mail_is_processed_in_late_batch() {
    let mut h = harness(true, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let a = seed_mail_in(
        &h.store,
        &account,
        &folder,
        1,
        "第一封",
        "正文一",
        now,
        false,
        true,
    );
    let b = seed_mail_in(
        &h.store,
        &account,
        &folder,
        2,
        "第二封",
        "正文二",
        now,
        false,
        true,
    );
    h.provider.push_text(r#"{"summary":"摘要一","actions":[]}"#);
    h.provider.push_text(r#"{"summary":"摘要二","actions":[]}"#);

    h.service.note_mail_ai_new(&folder, &[a.clone(), b.clone()]);
    h.service.note_mail_ai_body_ready(a.id);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        h.provider.calls.load(Ordering::SeqCst),
        0,
        "窗口未到不该调用"
    );

    assert!(
        wait_until(Duration::from_secs(2), || done_ids(&h.store)
            == vec![a.id.0])
        .await
    );
    assert_eq!(h.provider.calls.load(Ordering::SeqCst), 1);
    {
        let requests = h.provider.requests.lock().unwrap();
        assert!(requests[0].user.contains("第一封"));
        assert!(!requests[0].user.contains("第二封"));
    }
    let _ = collect_events(&mut h.events, Duration::from_millis(100)).await;

    // 第二封正文随后就绪：已被丢弃出 pending → 晚到批，80ms 防抖后单独处理。
    h.service.note_mail_ai_body_ready(b.id);
    assert!(wait_until(Duration::from_secs(2), || done_ids(&h.store).len() == 2).await);
    assert_eq!(h.provider.calls.load(Ordering::SeqCst), 2);
    {
        let requests = h.provider.requests.lock().unwrap();
        assert!(requests[1].user.contains("第二封"));
    }
}

#[tokio::test]
async fn both_switches_off_block_queue_then_reenable_sweeps() {
    let h = harness(false, false).await;
    let (folder, mail) = seed_mail(&h.store, 1, "新邮件", now_unix(), false, true);
    h.provider
        .push_text(r#"{"summary":"补扫摘要","actions":[]}"#);

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.provider.calls.load(Ordering::SeqCst), 0);
    assert!(done_ids(&h.store).is_empty());

    // 只重新打开摘要：补扫时间窗内未读已缓存邮件。
    h.service.handle_set_ai_smart_summary(true).await;
    assert!(wait_until(Duration::from_secs(2), || !done_ids(&h.store).is_empty()).await);
    assert_eq!(h.provider.calls.load(Ordering::SeqCst), 1);
    assert_eq!(done_ids(&h.store), vec![mail.id.0]);
}

#[tokio::test]
async fn no_model_or_privacy_unacked_skips_without_done() {
    for (with_models, privacy_ack) in [(false, true), (true, false)] {
        let h = harness_with(true, true, with_models, privacy_ack).await;
        let (folder, mail) = seed_mail(&h.store, 1, "新邮件", now_unix(), false, true);
        h.provider.push_text(r#"{"summary":"摘要","actions":[]}"#);

        h.service
            .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
        h.service.note_mail_ai_body_ready(mail.id);
        tokio::time::sleep(Duration::from_millis(350)).await;

        assert_eq!(
            h.provider.calls.load(Ordering::SeqCst),
            0,
            "模型/隐私不满足时不应调用模型（with_models={with_models}, ack={privacy_ack}）"
        );
        assert!(done_ids(&h.store).is_empty());
        assert!(!h.store.writable().is_mail_scanned(mail.id).unwrap());
    }
}

#[tokio::test]
async fn ineligible_mail_is_filtered_out() {
    let h = harness(true, true).await;
    let now = now_unix();
    let (account, inbox) = seed_account(&h.store, "INBOX", true);
    let (_, archive) = seed_account(&h.store, "Archive", false);

    let archived = seed_mail_in(
        &h.store,
        &account,
        &archive,
        1,
        "归档邮件",
        "正文",
        now,
        false,
        true,
    );
    h.service
        .note_mail_ai_new(&archive, std::slice::from_ref(&archived));
    h.service.note_mail_ai_body_ready(archived.id);

    let uncached = seed_mail_in(
        &h.store,
        &account,
        &inbox,
        2,
        "未缓存正文",
        "正文",
        now,
        false,
        false,
    );
    h.service
        .note_mail_ai_new(&inbox, std::slice::from_ref(&uncached));
    h.service.note_mail_ai_body_ready(uncached.id);

    let old_date = now - 10 * 24 * 3600;
    let old = seed_mail_in(
        &h.store,
        &account,
        &inbox,
        3,
        "十天前的邮件",
        "正文",
        old_date,
        false,
        true,
    );
    h.service
        .note_mail_ai_new(&inbox, std::slice::from_ref(&old));
    h.service.note_mail_ai_body_ready(old.id);

    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(h.provider.calls.load(Ordering::SeqCst), 0);
    assert!(done_ids(&h.store).is_empty());
    assert!(pending(&h.store).is_empty());
}

#[tokio::test]
async fn repeated_body_ready_does_not_call_again() {
    let h = harness(true, true).await;
    let (folder, mail) = seed_mail(&h.store, 1, "已处理过的邮件", now_unix(), false, true);
    h.provider.push_text(r#"{"summary":"摘要","actions":[]}"#);

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);
    assert!(wait_until(Duration::from_secs(2), || !done_ids(&h.store).is_empty()).await);
    assert!(
        wait_until(Duration::from_secs(1), || {
            h.store.writable().is_mail_scanned(mail.id).unwrap()
        })
        .await
    );
    assert_eq!(h.provider.calls.load(Ordering::SeqCst), 1);

    // 再次打开邮件：正文就绪回调再触发一次（done 命中且已扫描 → 批次为空）。
    h.service.note_mail_ai_body_ready(mail.id);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        h.provider.calls.load(Ordering::SeqCst),
        1,
        "已处理邮件不应再调模型"
    );
}

#[tokio::test]
async fn empty_summary_skips_done_but_actions_still_processed() {
    let mut h = harness(true, true).await;
    let (account, folder) = seed_account(&h.store, "INBOX", true);
    let now = now_unix();
    let mail = seed_mail_in(
        &h.store, &account, &folder, 1, "邀请", "正文", now, false, true,
    );
    h.provider
        .push_text(&format!(r#"{{"summary":"   ","actions":[{ADD_JSON}]}}"#));

    h.service
        .note_mail_ai_new(&folder, std::slice::from_ref(&mail));
    h.service.note_mail_ai_body_ready(mail.id);
    assert!(wait_until(Duration::from_secs(2), || !pending(&h.store).is_empty()).await);
    let events = collect_events(&mut h.events, Duration::from_millis(200)).await;
    assert!(done_ids(&h.store).is_empty(), "空摘要不写 done");
    assert!(has_summary(&events).is_none());
    assert!(has_proposals_changed(&events));
    assert!(h.store.writable().is_mail_scanned(mail.id).unwrap());
    assert_eq!(pending(&h.store).len(), 1);
}

#[test]
fn proposal_kind_strings_are_stable() {
    // 持久化格式：kind 列的值不能漂移（旧数据是 calendar_event）。
    assert_eq!(MailProposalKind::CalendarEvent.as_str(), "calendar_event");
    assert_eq!(MailProposalKind::CalendarUpdate.as_str(), "calendar_update");
    assert_eq!(MailProposalKind::CalendarDelete.as_str(), "calendar_delete");
    let _ = CalendarDeleteProposal {
        event_id: CalendarEventId(1),
        target_title: "x".into(),
        target_start_utc: 0,
        target_end_utc: 0,
        target_all_day: false,
        target_location: None,
        target_description: None,
    };
    let _ = CalendarUpdateProposal {
        event_id: CalendarEventId(1),
        title: "x".into(),
        start_utc: 0,
        end_utc: 0,
        all_day: false,
        location: None,
        description: None,
        original_title: "x".into(),
        original_start_utc: 0,
        original_end_utc: 0,
        original_all_day: false,
        original_location: None,
        original_description: None,
    };
}
