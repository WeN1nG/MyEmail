//! 邮件 AI 分析（邮件助理 + 智能分析提示合并后的统一管线）：队列状态机 + 单次模型调用。
//!
//! 两个功能保持独立开关，但**同一批新邮件只调用一次模型**：一次请求同时产出
//! 摘要（`summary`）与日程动作（`actions[]`）。提示词、解析与截断判定在
//! `me-core/src/mail_ai.rs`；本模块负责队列、资格复检、日程清单查询、重试/降级与分发。
//!
//! 入口：
//! 1. 入口 A：同步插入新的收件箱未读邮件 → [`SyncService::note_mail_ai_new`] 登记进 `pending`；
//! 2. 入口 B：正文补全 / 打开邮件缓存正文后 → [`SyncService::note_mail_ai_body_ready`]；
//! 3. 入口 C：应用启动 / 任一开关由关到开 → [`SyncService::sweep_recent_mail_for_ai`]；
//! 4. 动态成批：主批在「正文全部就绪 / 就绪满 10 封 / 首个就绪后 15 秒」先到先触发；
//!    晚到批（主批超时后才就绪 / 补扫）5 秒防抖；无正文就绪的批 300 秒兜底过期。
//!
//! 失败一律不打断同步 / 补全：最坏结果只是这批邮件没有总结通知 / 没有日程提议。
//! 所有队列读写都在 `Mutex<MailAiQueue>` 内完成，**不持锁 await**。

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use me_core::ai::{
    AiChatRequest, AiDeltaSink, AiProviderKind, AiTurnResult, AiWireMessage, CancelFlag,
    resolve_model,
};
use me_core::mail_ai::{
    CALENDAR_LOOKAHEAD_SECS, MAX_BATCH, MAX_CALENDAR_DESCRIPTION_CHARS, MAX_CALENDAR_ENTRIES,
    MAX_CALENDAR_LOCATION_CHARS, MailAiAction, MailAiMail, build_compact_system_prompt,
    build_mail_ai_prompt, build_mail_ai_system_prompt, correct_relative_action_dates, is_truncated,
    output_token_budget, parse_mail_ai_reply, parse_mail_ai_reply_compact, summary_limit_for,
};
use me_core::mail_assistant::{
    CalendarDeleteProposal, CalendarUpdateProposal, MAIL_ASSISTANT_MAX_AGE_SECS,
    MAIL_ASSISTANT_SINCE_GRACE_SECS, MailProposalAction, MailProposalKind, NewMailProposal,
};
use me_core::model::{FolderRole, MessageId, now_unix};
use me_core::port::StorePort;
use me_core::smart_summary::{parse_done_ids, push_done_id};
use me_core::{
    CalendarEntry, CalendarEvent, CalendarEventId, CoreError, Event, MessageSummary,
    sanitize_summary_with_limit, settings_key,
};

use crate::SyncService;

/// 主批窗口：从首个正文就绪起最长等这么久。
pub(crate) const DEFAULT_BATCH_WAIT: Duration = Duration::from_secs(15);
/// 晚到批防抖窗口：从首个就绪起等这么久。
pub(crate) const DEFAULT_LATE_DEBOUNCE: Duration = Duration::from_secs(5);
/// 主批一直没有任何正文就绪时的兜底过期时间。
pub(crate) const BATCH_EXPIRE: Duration = Duration::from_secs(300);
/// 单次模型调用超时。
pub(crate) const MAIL_AI_TIMEOUT: Duration = Duration::from_secs(60);
/// 开启时生效起点的宽限（秒）：开启前一小时内收到的邮件也算「新到」。
pub(crate) const SINCE_GRACE_SECS: i64 = 3600;
/// 只总结最近这么多天内的邮件（秒）。
pub(crate) const MAX_AGE_SECS: i64 = 7 * 24 * 3600;
/// 补扫一次最多取多少封。
pub(crate) const SWEEP_LIMIT: u32 = 20;

/// 可注入的时间参数（测试用短窗口，避免真等 15 秒）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct MailAiTiming {
    pub batch_wait: Duration,
    pub late_debounce: Duration,
}

impl Default for MailAiTiming {
    fn default() -> Self {
        Self {
            batch_wait: DEFAULT_BATCH_WAIT,
            late_debounce: DEFAULT_LATE_DEBOUNCE,
        }
    }
}

/// 批次队列状态（全部在 `Mutex` 内读写）。
#[derive(Debug, Default)]
pub(crate) struct MailAiQueue {
    /// 入口 A 登记、等正文（去重，保持入队顺序）。
    pub pending: Vec<MessageId>,
    /// 来自 `pending` 转正的正文已就绪邮件。
    pub ready_main: Vec<MessageId>,
    /// 晚到 / 补扫的正文已就绪邮件。
    pub ready_late: Vec<MessageId>,
    /// 主批创建时刻（300 秒兜底过期用）。
    pub main_created_at: Option<Instant>,
    /// 主批首个正文就绪时刻（15 秒窗口起点）。
    pub main_first_ready_at: Option<Instant>,
    /// 晚到批首个就绪时刻（5 秒防抖起点）。
    pub late_first_ready_at: Option<Instant>,
    /// 防抖定时器代数，旧定时器醒来发现代数不符直接退出。
    pub timer_generation: u64,
    /// 当前已武装定时器的截止时刻；与重新评估算出的值相同则不重复武装。
    pub armed_deadline: Option<Instant>,
    /// 同一时刻只允许一个 flush 在途（另有 `mail_ai_slots` 串行）。
    pub flushing: bool,
    /// `meta.ai_smart_summary_done` 的内存镜像（FIFO 顺序，最旧在前）。
    pub done_ids: Vec<i64>,
}

impl MailAiQueue {
    fn contains(&self, id: MessageId) -> bool {
        self.pending.contains(&id) || self.ready_main.contains(&id) || self.ready_late.contains(&id)
    }

    /// 两个开关都关闭时清空待处理队列（保留 `done_ids` 与在途的 `flushing`）。
    fn clear_pending_state(&mut self) {
        self.pending.clear();
        self.ready_main.clear();
        self.ready_late.clear();
        self.main_created_at = None;
        self.main_first_ready_at = None;
        self.late_first_ready_at = None;
        self.timer_generation = self.timer_generation.wrapping_add(1);
        self.armed_deadline = None;
    }
}

/// 在锁内评估队列：满足条件就取出一批（返回 `Some(ids)`），否则返回 `None`。
fn evaluate_locked(
    queue: &mut MailAiQueue,
    timing: &MailAiTiming,
    now: Instant,
) -> Option<Vec<MessageId>> {
    if queue.flushing {
        return None;
    }
    // 兜底过期：主批一直没有任何正文就绪 → 丢弃 pending，不调模型。
    if !queue.pending.is_empty()
        && queue.ready_main.is_empty()
        && queue
            .main_created_at
            .is_some_and(|created| now.saturating_duration_since(created) >= BATCH_EXPIRE)
    {
        queue.pending.clear();
        queue.main_created_at = None;
    }
    // 主批：全部就绪 / 满 10 封 / 首个就绪后等满窗口，三者先到先触发。
    if !queue.ready_main.is_empty() {
        let total_ready = queue.ready_main.len() + queue.ready_late.len();
        let all_ready = queue.pending.is_empty();
        let full = total_ready >= MAX_BATCH;
        let timeout = queue
            .main_first_ready_at
            .is_some_and(|at| now.saturating_duration_since(at) >= timing.batch_wait);
        if all_ready || full || timeout {
            if timeout {
                // 窗口到时仍未就绪的从 pending 丢弃；它们之后正文就绪时走晚到路径。
                queue.pending.clear();
            }
            if queue.pending.is_empty() {
                queue.main_created_at = None;
            }
            return Some(take_batch(queue, now));
        }
        // 主批在等窗口时，晚到批也先攒着（下一轮合并取批）。
        return None;
    }
    // 晚到批：5 秒防抖或满 10 封。
    if !queue.ready_late.is_empty() {
        let full = queue.ready_late.len() >= MAX_BATCH;
        let timeout = queue
            .late_first_ready_at
            .is_some_and(|at| now.saturating_duration_since(at) >= timing.late_debounce);
        if full || timeout {
            return Some(take_batch(queue, now));
        }
    }
    None
}

/// 取一批（≤ [`MAX_BATCH`]）：主批先取、晚到批补足；剩余就绪邮件按各自时间戳重新计时。
fn take_batch(queue: &mut MailAiQueue, now: Instant) -> Vec<MessageId> {
    let mut batch = Vec::new();
    while batch.len() < MAX_BATCH {
        if let Some(id) = queue.ready_main.first().copied() {
            queue.ready_main.remove(0);
            batch.push(id);
        } else if let Some(id) = queue.ready_late.first().copied() {
            queue.ready_late.remove(0);
            batch.push(id);
        } else {
            break;
        }
    }
    if queue.ready_main.is_empty() {
        queue.main_first_ready_at = None;
    } else {
        queue.main_first_ready_at = Some(now);
    }
    if queue.ready_late.is_empty() {
        queue.late_first_ready_at = None;
    } else {
        queue.late_first_ready_at = Some(now);
    }
    if queue.pending.is_empty() {
        queue.main_created_at = None;
    }
    batch
}

/// 未来最近的截止时刻（用于武装防抖定时器）。
fn next_deadline_locked(queue: &MailAiQueue, timing: &MailAiTiming) -> Option<Instant> {
    if queue.flushing {
        return None;
    }
    let mut deadline: Option<Instant> = None;
    let mut consider = |candidate: Instant| {
        deadline = Some(match deadline {
            Some(current) if current <= candidate => current,
            _ => candidate,
        });
    };
    if !queue.pending.is_empty()
        && queue.ready_main.is_empty()
        && let Some(created) = queue.main_created_at
    {
        consider(created + BATCH_EXPIRE);
    }
    if !queue.ready_main.is_empty() {
        if let Some(at) = queue.main_first_ready_at {
            consider(at + timing.batch_wait);
        }
    } else if !queue.ready_late.is_empty()
        && let Some(at) = queue.late_first_ready_at
    {
        consider(at + timing.late_debounce);
    }
    deadline
}

/// 批次里一封通过资格复检的邮件。
struct MailItem {
    summary: MessageSummary,
    body: String,
    need_summary: bool,
    need_actions: bool,
}

fn action_reason(action: &MailAiAction) -> String {
    match action {
        MailAiAction::Add { reason, .. }
        | MailAiAction::Update { reason, .. }
        | MailAiAction::Delete { reason, .. } => reason.clone(),
    }
}

/// 调一次模型；把传输错误与超时统一成错误字符串。
async fn call_mail_ai_once(
    provider: &Arc<dyn me_core::ai::AiProvider>,
    config: &me_core::ai::AiProviderConfig,
    credential: &Option<me_core::ai::AiCredential>,
    system: String,
    prompt: &str,
    budget: u32,
) -> Result<AiTurnResult, String> {
    let request = AiChatRequest {
        config: config.clone(),
        credential: credential.clone(),
        system,
        messages: vec![AiWireMessage::User {
            content: prompt.to_string(),
        }],
        tools: Vec::new(),
        max_output_tokens: budget,
    };
    let sink: AiDeltaSink = Arc::new(|_| {});
    match tokio::time::timeout(
        MAIL_AI_TIMEOUT,
        provider.stream_chat(request, sink, CancelFlag::new()),
    )
    .await
    {
        Ok(Ok(turn)) => Ok(turn),
        Ok(Err(err)) => Err(err.user_message()),
        Err(_) => Err("请求超时".to_string()),
    }
}

impl<S, F, M> SyncService<S, F, M>
where
    S: StorePort + Clone,
    F: me_core::port::ImapSessionFactory + 'static,
    M: me_core::port::SmtpSender + 'static,
{
    fn mail_ai_any_enabled(&self) -> bool {
        self.inner.mail_assistant_enabled.load(Ordering::Relaxed)
            || self.inner.smart_summary_enabled.load(Ordering::Relaxed)
    }

    /// 注入测试用时间窗口（避免集成测试真等 15 秒）。
    #[doc(hidden)]
    pub fn with_mail_ai_timing(self, batch_wait: Duration, late_debounce: Duration) -> Self {
        if let Ok(mut timing) = self.inner.mail_ai_timing.lock() {
            timing.batch_wait = batch_wait;
            timing.late_debounce = late_debounce;
        }
        self
    }

    /// 旧名兼容别名。
    #[doc(hidden)]
    pub fn with_smart_summary_timing(self, batch_wait: Duration, late_debounce: Duration) -> Self {
        self.with_mail_ai_timing(batch_wait, late_debounce)
    }

    /// 入口 A：同步插入新的收件箱未读邮件后登记进 `pending`（非阻塞、不做 IO）。
    ///
    /// 只要任一功能开启就登记；已读邮件不进 `pending`，由入口 B 的晚到批处理
    /// （邮件助理不要求未读）。
    #[doc(hidden)]
    pub fn note_mail_ai_new(&self, folder: &me_core::Folder, inserted: &[MessageSummary]) {
        if !self.mail_ai_any_enabled() {
            return;
        }
        if folder.role != FolderRole::Inbox {
            return;
        }
        let now = Instant::now();
        {
            let mut queue = self
                .inner
                .mail_ai_queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut changed = false;
            for message in inserted {
                if message.flags.is_seen() {
                    continue;
                }
                if queue.contains(message.id) {
                    continue;
                }
                queue.pending.push(message.id);
                changed = true;
            }
            if changed && queue.main_created_at.is_none() {
                queue.main_created_at = Some(now);
            }
        }
        self.kick_mail_ai();
    }

    /// 入口 B：正文就绪（补全成功 / 打开邮件时已缓存 / 打开邮件时现下）。
    ///
    /// 在 `pending` 里的移到 `ready_main`；不在的进 `ready_late`（完整资格在 flush 查库过滤）。
    #[doc(hidden)]
    pub fn note_mail_ai_body_ready(&self, id: MessageId) {
        if !self.mail_ai_any_enabled() {
            return;
        }
        let now = Instant::now();
        {
            let mut queue = self
                .inner
                .mail_ai_queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if queue.ready_main.contains(&id) || queue.ready_late.contains(&id) {
                return;
            }
            if let Some(position) = queue.pending.iter().position(|pending| *pending == id) {
                queue.pending.remove(position);
                queue.ready_main.push(id);
                if queue.main_first_ready_at.is_none() {
                    queue.main_first_ready_at = Some(now);
                }
                if queue.main_created_at.is_none() {
                    queue.main_created_at = Some(now);
                }
            } else {
                queue.ready_late.push(id);
                if queue.late_first_ready_at.is_none() {
                    queue.late_first_ready_at = Some(now);
                }
            }
        }
        self.kick_mail_ai();
    }

    /// 评估队列：该 flush 就取批并 spawn；否则按需武装防抖定时器。
    pub(crate) fn kick_mail_ai(&self) {
        if !self.mail_ai_any_enabled() {
            return;
        }
        let now = Instant::now();
        let timing = *self
            .inner
            .mail_ai_timing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (batch, generation, deadline) = {
            let mut queue = self
                .inner
                .mail_ai_queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let batch = evaluate_locked(&mut queue, &timing, now);
            if batch.is_some() {
                queue.flushing = true;
            }
            let deadline = next_deadline_locked(&queue, &timing);
            let generation = if queue.armed_deadline != deadline {
                queue.armed_deadline = deadline;
                queue.timer_generation = queue.timer_generation.wrapping_add(1);
                Some(queue.timer_generation)
            } else {
                None
            };
            (batch, generation, deadline)
        };
        if let Some(ids) = batch {
            let service = self.clone();
            tokio::spawn(async move { service.flush_mail_ai_batch(ids).await });
        }
        if let (Some(generation), Some(deadline)) = (generation, deadline) {
            let service = self.clone();
            tokio::spawn(async move {
                let now = Instant::now();
                if deadline > now {
                    tokio::time::sleep(deadline - now).await;
                }
                let still_current = {
                    let mut queue = service
                        .inner
                        .mail_ai_queue
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if queue.timer_generation == generation
                        && queue.armed_deadline == Some(deadline)
                    {
                        // 清掉已到点的武装标记：flush 结束后的 kick 会重新评估并武装。
                        queue.armed_deadline = None;
                        true
                    } else {
                        false
                    }
                };
                if still_current {
                    service.kick_mail_ai();
                }
            });
        }
    }

    /// 关闭两个功能时清空待处理队列（保留 done 镜像与在途标记）。
    fn clear_mail_ai_queue(&self) {
        let mut queue = self
            .inner
            .mail_ai_queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.clear_pending_state();
    }

    /// 启动时加载智能分析提示的开关 / since / done 镜像；返回开关状态供 `SettingsLoaded` 回显。
    pub(crate) async fn load_mail_ai_summary_settings(&self) -> bool {
        let loaded = self
            .db(|s| {
                Ok((
                    s.get_setting(settings_key::AI_SMART_SUMMARY)?,
                    s.get_setting(settings_key::AI_SMART_SUMMARY_SINCE)?,
                    s.get_setting(settings_key::AI_SMART_SUMMARY_DONE)?,
                ))
            })
            .await
            .ok();
        let (flag, since, done) = loaded.unwrap_or_default();
        // 默认开启：没有显式写过 `0` 就按开处理。
        let enabled = flag.as_deref() != Some("0");
        let done_ids = done.as_deref().map(parse_done_ids).unwrap_or_default();
        if enabled
            && since
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .is_none()
        {
            // 老库升级 / 首次运行：since 补写为当前时刻（**不回填 24 小时**），
            // 避免升级后突然对一批旧邮件计费；只有 1 小时宽限内的会被补扫。
            let now = now_unix();
            let _ = self
                .db(move |s| s.set_setting(settings_key::AI_SMART_SUMMARY_SINCE, &now.to_string()))
                .await;
        }
        self.inner
            .smart_summary_enabled
            .store(enabled, Ordering::Relaxed);
        {
            let mut queue = self
                .inner
                .mail_ai_queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.done_ids = done_ids;
        }
        enabled
    }

    /// 邮件助理开关命令：写 meta；从关到开重置 since 并补扫；两个都关时清空队列。
    #[doc(hidden)]
    pub async fn handle_set_ai_mail_assistant(&self, enabled: bool) {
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
                    self.sweep_recent_mail_for_ai().await;
                } else if !enabled {
                    if self.inner.smart_summary_enabled.load(Ordering::Relaxed) {
                        // 只关助理：保留队列，让仍有摘要需求的邮件照常 flush。
                        self.kick_mail_ai();
                    } else {
                        self.clear_mail_ai_queue();
                    }
                }
            }
            Err(err) => {
                tracing::warn!(error = %err.user_message(), "保存邮件助理开关失败");
                self.emit_ai_error(err).await;
            }
        }
    }

    /// 智能分析提示开关命令：写 meta；从关到开重置 since 并补扫；两个都关时清空队列。
    #[doc(hidden)]
    pub async fn handle_set_ai_smart_summary(&self, enabled: bool) {
        let was_enabled = self.inner.smart_summary_enabled.load(Ordering::Relaxed);
        let now = now_unix();
        let result = self
            .db(move |s| {
                s.set_setting(
                    settings_key::AI_SMART_SUMMARY,
                    if enabled { "1" } else { "0" },
                )?;
                if enabled && !was_enabled {
                    s.set_setting(settings_key::AI_SMART_SUMMARY_SINCE, &now.to_string())?;
                }
                Ok(())
            })
            .await;
        match result {
            Ok(()) => {
                self.inner
                    .smart_summary_enabled
                    .store(enabled, Ordering::Relaxed);
                tracing::info!(enabled, "智能分析提示开关已更新");
                if enabled && !was_enabled {
                    self.sweep_recent_mail_for_ai().await;
                } else if !enabled {
                    if self.inner.mail_assistant_enabled.load(Ordering::Relaxed) {
                        // 只关摘要：保留队列，让仍有助理需求的邮件照常 flush。
                        self.kick_mail_ai();
                    } else {
                        self.clear_mail_ai_queue();
                    }
                }
            }
            Err(err) => {
                tracing::warn!(error = %err.user_message(), "保存智能分析提示开关失败");
                self.emit_ai_error(err).await;
            }
        }
    }

    /// 入口 C：按当前开启的功能补扫时间窗内正文已缓存、尚未处理完的收件箱邮件，
    /// 两个候选列表取并集去重后交 `ready_late`（5 秒防抖整批 flush），最多各 20 封。
    pub(crate) async fn sweep_recent_mail_for_ai(&self) {
        if !self.mail_ai_any_enabled() {
            return;
        }
        let now = now_unix();
        let done_ids = {
            let queue = self
                .inner
                .mail_ai_queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.done_ids.clone()
        };
        let result = self
            .db(move |s| {
                let mut out: Vec<MessageId> = Vec::new();
                let ceil = now.saturating_add(86_400);
                let assistant_on =
                    s.get_setting(settings_key::AI_MAIL_ASSISTANT)?.as_deref() != Some("0");
                if assistant_on
                    && let Some(since) = s
                        .get_setting(settings_key::AI_MAIL_ASSISTANT_SINCE)?
                        .and_then(|value| value.trim().parse::<i64>().ok())
                {
                    let floor = since
                        .saturating_sub(MAIL_ASSISTANT_SINCE_GRACE_SECS)
                        .max(now.saturating_sub(MAIL_ASSISTANT_MAX_AGE_SECS));
                    for id in s.list_mail_assistant_candidates(floor, ceil, SWEEP_LIMIT)? {
                        if !out.contains(&id) {
                            out.push(id);
                        }
                    }
                }
                let summary_on =
                    s.get_setting(settings_key::AI_SMART_SUMMARY)?.as_deref() != Some("0");
                if summary_on
                    && let Some(since) = s
                        .get_setting(settings_key::AI_SMART_SUMMARY_SINCE)?
                        .and_then(|value| value.trim().parse::<i64>().ok())
                {
                    let floor = since
                        .saturating_sub(SINCE_GRACE_SECS)
                        .max(now.saturating_sub(MAX_AGE_SECS));
                    for id in
                        s.list_smart_summary_candidates(floor, ceil, &done_ids, SWEEP_LIMIT)?
                    {
                        if !out.contains(&id) {
                            out.push(id);
                        }
                    }
                }
                Ok(out)
            })
            .await;
        let ids = match result {
            Ok(ids) => ids,
            Err(err) => {
                tracing::warn!(error = %err.user_message(), "读取邮件 AI 分析补扫候选失败");
                return;
            }
        };
        if ids.is_empty() {
            return;
        }
        let at = Instant::now();
        {
            let mut queue = self
                .inner
                .mail_ai_queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut changed = false;
            for id in ids {
                if queue.contains(id) {
                    continue;
                }
                queue.ready_late.push(id);
                changed = true;
            }
            if changed && queue.late_first_ready_at.is_none() {
                queue.late_first_ready_at = Some(at);
            }
        }
        self.kick_mail_ai();
    }

    /// 执行一批：查库复检 → 读正文 → 日程清单 → 一次模型调用（含重试/截断降级）→ 分发。
    async fn flush_mail_ai_batch(&self, ids: Vec<MessageId>) {
        if let Err(err) = self.run_mail_ai_batch(ids).await {
            tracing::warn!(error = %err.user_message(), "邮件 AI 分析批次处理失败");
        }
        {
            let mut queue = self
                .inner
                .mail_ai_queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.flushing = false;
        }
        self.kick_mail_ai();
    }

    async fn run_mail_ai_batch(&self, ids: Vec<MessageId>) -> Result<(), CoreError> {
        if !self.mail_ai_any_enabled() {
            return Ok(());
        }
        let now = now_unix();

        // 1. 查库复检资格并计算每封邮件的「需求」。
        let candidates = self
            .db(move |s| {
                let assistant_on =
                    s.get_setting(settings_key::AI_MAIL_ASSISTANT)?.as_deref() != Some("0");
                let summary_on =
                    s.get_setting(settings_key::AI_SMART_SUMMARY)?.as_deref() != Some("0");
                if !assistant_on && !summary_on {
                    return Ok(Vec::new());
                }
                let assistant_floor = s
                    .get_setting(settings_key::AI_MAIL_ASSISTANT_SINCE)?
                    .and_then(|value| value.trim().parse::<i64>().ok())
                    .map(|since| {
                        since
                            .saturating_sub(MAIL_ASSISTANT_SINCE_GRACE_SECS)
                            .max(now.saturating_sub(MAIL_ASSISTANT_MAX_AGE_SECS))
                    });
                let summary_floor = s
                    .get_setting(settings_key::AI_SMART_SUMMARY_SINCE)?
                    .and_then(|value| value.trim().parse::<i64>().ok())
                    .map(|since| {
                        since
                            .saturating_sub(SINCE_GRACE_SECS)
                            .max(now.saturating_sub(MAX_AGE_SECS))
                    });
                let done = s
                    .get_setting(settings_key::AI_SMART_SUMMARY_DONE)?
                    .map(|raw| parse_done_ids(&raw))
                    .unwrap_or_default();
                let ceil = now.saturating_add(86_400);
                let mut out = Vec::new();
                for id in ids {
                    let Some(summary) = s.get_message(id)? else {
                        continue;
                    };
                    let Some(folder) = s.get_folder(summary.folder)? else {
                        continue;
                    };
                    if folder.role != FolderRole::Inbox || !summary.body_cached {
                        continue;
                    }
                    if s.get_account(summary.account)?.is_none() {
                        continue;
                    }
                    let date = summary.date.unwrap_or(0);
                    if date > ceil {
                        continue;
                    }
                    let need_actions = assistant_on
                        && assistant_floor.is_some_and(|floor| date >= floor)
                        && !s.is_mail_scanned(id)?;
                    let need_summary = summary_on
                        && summary_floor.is_some_and(|floor| date >= floor)
                        && !summary.flags.is_seen()
                        && !done.contains(&id.0);
                    if !need_actions && !need_summary {
                        continue;
                    }
                    out.push((summary, need_summary, need_actions));
                }
                Ok(out)
            })
            .await?;
        if candidates.is_empty() {
            return Ok(());
        }

        // 2. 读正文（缓存文件）；读不到 / 空白的剔除。
        let paths = self.inner.paths.clone();
        let items = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            for (summary, need_summary, need_actions) in candidates {
                let body = me_store::cache::read_body(&paths, summary.id)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                if body.trim().is_empty() {
                    continue;
                }
                out.push(MailItem {
                    summary,
                    body,
                    need_summary,
                    need_actions,
                });
            }
            out
        })
        .await
        .map_err(|join| CoreError::storage(format!("读取正文任务失败：{join}")))?;
        if items.is_empty() {
            return Ok(());
        }

        let any_summary = items.iter().any(|item| item.need_summary);
        let any_actions = items.iter().any(|item| item.need_actions);

        // 3. 模型 / 隐私确认 / 凭证 / provider：任一不满足静默跳过（不写任何完成标记）。
        let (models, active) = self.models_snapshot();
        let Some(model) = resolve_model(&models, None, active.as_deref()).cloned() else {
            tracing::debug!("邮件 AI 分析：没有可用模型，跳过");
            return Ok(());
        };
        let acked = self
            .inner
            .ai_state
            .lock()
            .map(|state| state.privacy_ack(model.kind))
            .unwrap_or(false);
        if !acked {
            tracing::debug!("邮件 AI 分析：当前模型未确认隐私说明，跳过");
            return Ok(());
        }
        let mut config = model.to_config();
        let budget = output_token_budget(model.max_output_tokens);
        config.max_output_tokens = budget;
        let credential = Self::ai_credential(&model);
        if credential.is_none()
            && !(model.kind == AiProviderKind::OpenAiCompatible && config.is_loopback())
        {
            tracing::debug!("邮件 AI 分析：当前模型没有凭证，跳过");
            return Ok(());
        }
        let Some(provider) = self.ai_provider() else {
            tracing::debug!("邮件 AI 分析：AI 传输层尚未初始化，跳过");
            return Ok(());
        };

        // 4. 独立并发闸（全局 1 路，不与对话抢 permits）。
        let _permit = match self.inner.mail_ai_slots.acquire().await {
            Ok(permit) => permit,
            Err(_) => return Ok(()),
        };
        if !self.mail_ai_any_enabled() {
            return Ok(());
        }

        // 5. 拼提示词：邮件 + （开启助理时）未来 30 天日程清单。
        let calendar = if any_actions {
            self.load_calendar_entries(now).await?
        } else {
            Vec::new()
        };
        let refs: Vec<MailAiMail<'_>> = items
            .iter()
            .map(|item| MailAiMail {
                mail: &item.summary,
                body: &item.body,
                need_summary: item.need_summary,
                need_actions: item.need_actions,
            })
            .collect();
        let base_system = build_mail_ai_system_prompt(any_summary, any_actions);
        let user_prompt = build_mail_ai_prompt(&refs, &calendar, now);
        tracing::info!(
            count = items.len(),
            need_summary = items.iter().filter(|item| item.need_summary).count(),
            need_assistant = items.iter().filter(|item| item.need_actions).count(),
            "邮件 AI 分析：开始"
        );

        // 6. 调用模型：网络/超时/非截断解析失败原样重试一次；截断改精简提示重试一次。
        let first = call_mail_ai_once(
            &provider,
            &config,
            &credential,
            base_system.clone(),
            &user_prompt,
            budget,
        )
        .await;
        let (mut reply, compact_used, raw_output) = match first {
            Err(err) => {
                tracing::warn!(error = %err, "邮件 AI 分析：第 1 次调用失败，重试");
                match call_mail_ai_once(
                    &provider,
                    &config,
                    &credential,
                    base_system.clone(),
                    &user_prompt,
                    budget,
                )
                .await
                {
                    Ok(turn) => match parse_mail_ai_reply(&turn.text, now, items.len()) {
                        Ok(reply) => (reply, false, turn.text),
                        Err(parse_err) => {
                            tracing::warn!(
                                error = %parse_err.user_message(),
                                "邮件 AI 分析：第 2 次仍失败，放弃本批"
                            );
                            self.fail_mail_ai_batch(&items, &model.id).await;
                            return Ok(());
                        }
                    },
                    Err(err2) => {
                        tracing::warn!(error = %err2, "邮件 AI 分析：第 2 次仍失败，放弃本批");
                        self.fail_mail_ai_batch(&items, &model.id).await;
                        return Ok(());
                    }
                }
            }
            Ok(turn) if is_truncated(turn.stop_reason.as_deref(), &turn.text) => {
                tracing::warn!(
                    stop_reason = ?turn.stop_reason,
                    "邮件 AI 分析：输出被截断，改用精简提示重试"
                );
                let compact_system = build_compact_system_prompt(&base_system);
                match call_mail_ai_once(
                    &provider,
                    &config,
                    &credential,
                    compact_system,
                    &user_prompt,
                    budget,
                )
                .await
                {
                    Ok(turn2) => {
                        if is_truncated(turn2.stop_reason.as_deref(), &turn2.text) {
                            tracing::warn!("邮件 AI 分析：精简重试仍截断，保留未扫描状态");
                            return Ok(());
                        }
                        match parse_mail_ai_reply_compact(&turn2.text, now, items.len()) {
                            Ok(reply) => (reply, true, turn2.text),
                            Err(parse_err) => {
                                tracing::warn!(
                                    error = %parse_err.user_message(),
                                    "邮件 AI 分析：精简重试仍不合法，保留未扫描状态"
                                );
                                return Ok(());
                            }
                        }
                    }
                    Err(err2) => {
                        tracing::warn!(
                            error = %err2,
                            "邮件 AI 分析：精简重试失败，保留未扫描状态"
                        );
                        return Ok(());
                    }
                }
            }
            Ok(turn) => match parse_mail_ai_reply(&turn.text, now, items.len()) {
                Ok(reply) => (reply, false, turn.text),
                Err(err) => {
                    tracing::warn!(
                        error = %err.user_message(),
                        "邮件 AI 分析：输出无法解析，重试"
                    );
                    match call_mail_ai_once(
                        &provider,
                        &config,
                        &credential,
                        base_system.clone(),
                        &user_prompt,
                        budget,
                    )
                    .await
                    {
                        Ok(turn2) => match parse_mail_ai_reply(&turn2.text, now, items.len()) {
                            Ok(reply) => (reply, false, turn2.text),
                            Err(parse_err) => {
                                tracing::warn!(
                                    error = %parse_err.user_message(),
                                    "邮件 AI 分析：第 2 次仍失败，放弃本批"
                                );
                                self.fail_mail_ai_batch(&items, &model.id).await;
                                return Ok(());
                            }
                        },
                        Err(err2) => {
                            tracing::warn!(
                                error = %err2,
                                "邮件 AI 分析：第 2 次仍失败，放弃本批"
                            );
                            self.fail_mail_ai_batch(&items, &model.id).await;
                            return Ok(());
                        }
                    }
                }
            },
        };

        // 6.5 确定性兜底：正文里只有一个相对日期词时，把模型算错的「明天 → 后天」纠正回来。
        let bodies: Vec<&str> = items.iter().map(|item| item.body.as_str()).collect();
        let corrected = correct_relative_action_dates(&mut reply.actions, &bodies, now);
        if !corrected.is_empty() {
            tracing::warn!(
                mails = ?corrected,
                "邮件 AI 分析：模型日期与邮件相对日期不符，已按邮件修正"
            );
        }

        // 7. 分发：先重读开关；在途关闭的功能输出一律丢弃。
        let assistant_on = self.inner.mail_assistant_enabled.load(Ordering::Relaxed);
        let summary_on = self.inner.smart_summary_enabled.load(Ordering::Relaxed);
        let decision_at = now_unix();

        // 7.1 摘要：清洗非空 → 写 done（只写 need_summary 的邮件）→ 发通知事件。
        if summary_on && any_summary {
            let limit = summary_limit_for(compact_used);
            let body = reply
                .summary
                .as_deref()
                .map(|raw| sanitize_summary_with_limit(raw, limit))
                .unwrap_or_default();
            if body.is_empty() {
                tracing::warn!("邮件 AI 分析：摘要为空，不写完成标记也不发通知");
            } else {
                let summarized: Vec<i64> = items
                    .iter()
                    .filter(|item| item.need_summary)
                    .map(|item| item.summary.id.0)
                    .collect();
                let count = summarized.len();
                let persisted = self
                    .db(move |s| {
                        let mut done = s
                            .get_setting(settings_key::AI_SMART_SUMMARY_DONE)?
                            .map(|raw| parse_done_ids(&raw))
                            .unwrap_or_default();
                        for id in &summarized {
                            push_done_id(&mut done, *id);
                        }
                        let json = serde_json::to_string(&done).map_err(|err| {
                            CoreError::storage(format!("序列化已总结列表失败：{err}"))
                        })?;
                        s.set_setting(settings_key::AI_SMART_SUMMARY_DONE, &json)?;
                        Ok(done)
                    })
                    .await?;
                {
                    let mut queue = self
                        .inner
                        .mail_ai_queue
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    queue.done_ids = persisted;
                }
                let title = format!("智能分析提示（{count} 封新邮件）");
                tracing::info!(count, chars = body.chars().count(), "智能分析提示已生成");
                self.emit(Event::AiSummaryReady { title, body }).await;
            }
        }

        // 7.2 动作：仅当助理开关仍开启时校验目标并落库。
        if assistant_on && any_actions {
            self.dispatch_mail_ai_actions(
                &items,
                reply.actions,
                reply.dropped_actions,
                &raw_output,
                &model.id,
                decision_at,
            )
            .await?;
        }
        Ok(())
    }

    /// 失败语义（网络/超时/非截断解析失败重试后仍失败）：助理邮件记 `failed`，
    /// 摘要不写 done（由调用方保证没写过）。
    async fn fail_mail_ai_batch(&self, items: &[MailItem], model_id: &str) {
        if !self.inner.mail_assistant_enabled.load(Ordering::Relaxed) {
            return;
        }
        let ids: Vec<MessageId> = items
            .iter()
            .filter(|item| item.need_actions)
            .map(|item| item.summary.id)
            .collect();
        if ids.is_empty() {
            return;
        }
        let model_id = model_id.to_string();
        let scanned_at = now_unix();
        let result = self
            .db(move |s| {
                for id in ids {
                    s.record_mail_scan(id, "failed", &model_id, scanned_at)?;
                }
                Ok(())
            })
            .await;
        if let Err(err) = result {
            tracing::warn!(
                error = %err.user_message(),
                "写入邮件 AI 分析失败扫描记录失败"
            );
        }
    }

    /// 未来 30 天日程清单：全部日历 → 范围查询 → 展开重复系列 → 取最近 50 条 → 补地点/备注。
    async fn load_calendar_entries(&self, now: i64) -> Result<Vec<CalendarEntry>, CoreError> {
        self.db(move |s| {
            let calendars: Vec<_> = s.list_calendars()?.into_iter().map(|c| c.id).collect();
            if calendars.is_empty() {
                return Ok(Vec::new());
            }
            let window_end = now.saturating_add(CALENDAR_LOOKAHEAD_SECS);
            let series = s.list_series_in_range(&calendars, now, window_end, 200)?;
            let recurring_ids: Vec<CalendarEventId> = series
                .iter()
                .filter(|item| {
                    item.rrule
                        .as_deref()
                        .is_some_and(|rule| !rule.trim().is_empty())
                })
                .map(|item| item.id)
                .collect();
            let exceptions = if recurring_ids.is_empty() {
                Vec::new()
            } else {
                s.list_exceptions(&recurring_ids)?
            };
            let mut entries: Vec<(i64, CalendarEntry)> = Vec::new();
            for item in series {
                let occurrence_start =
                    match item.rrule.as_deref().filter(|rule| !rule.trim().is_empty()) {
                        None => {
                            if item.end_utc < now || item.start_utc > window_end {
                                continue;
                            }
                            item.start_utc
                        }
                        Some(_) => {
                            let own: Vec<me_core::CalendarException> = exceptions
                                .iter()
                                .filter(|(id, _)| *id == item.id)
                                .map(|(_, exception)| exception.clone())
                                .collect();
                            let expanded = me_core::expand_event(
                                &item,
                                &own,
                                now,
                                window_end,
                                me_core::RecurrenceLimits::default(),
                            );
                            let Some(first) = expanded
                                .occurrences
                                .iter()
                                .map(|occurrence| occurrence.start_utc)
                                .min()
                            else {
                                continue;
                            };
                            first
                        }
                    };
                let Some(event) = s.get_event(item.id)? else {
                    continue;
                };
                if event.deleted_at.is_some() {
                    continue;
                }
                entries.push((
                    occurrence_start,
                    CalendarEntry {
                        event_id: item.id,
                        title: event.summary.clone(),
                        start_utc: event.start_utc,
                        end_utc: event.end_utc,
                        all_day: event.all_day,
                        location: event
                            .location
                            .as_deref()
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                            .map(|text| me_core::truncate_chars(text, MAX_CALENDAR_LOCATION_CHARS)),
                        description: event
                            .description
                            .as_deref()
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                            .map(|text| {
                                me_core::truncate_chars(text, MAX_CALENDAR_DESCRIPTION_CHARS)
                            }),
                        rrule: event.rrule.clone(),
                        occurrence_start_utc: occurrence_start,
                    },
                ));
            }
            entries.sort_by_key(|(occurrence, _)| *occurrence);
            entries.truncate(MAX_CALENDAR_ENTRIES);
            Ok(entries.into_iter().map(|(_, entry)| entry).collect())
        })
        .await
    }

    /// 校验动作指向的目标日程：存在、未删除、所属日历仍在列表里。
    async fn load_target_event(
        &self,
        event_id: CalendarEventId,
    ) -> Result<Option<CalendarEvent>, CoreError> {
        self.db(move |s| {
            let Some(event) = s.get_event(event_id)? else {
                return Ok(None);
            };
            if event.deleted_at.is_some() {
                return Ok(None);
            }
            let calendars = s.list_calendars()?;
            if !calendars
                .iter()
                .any(|calendar| calendar.id == event.calendar_id)
            {
                return Ok(None);
            }
            Ok(Some(event))
        })
        .await
    }

    /// 把模型动作补全成可落库的提议（修改/删除要查目标日程并写快照）。
    async fn resolve_mail_ai_action(
        &self,
        action: MailAiAction,
        now: i64,
    ) -> Result<Option<MailProposalAction>, CoreError> {
        match action {
            MailAiAction::Add { event, .. } => Ok(Some(MailProposalAction::CalendarEvent(event))),
            MailAiAction::Update {
                event_id, patch, ..
            } => {
                let Some(event) = self.load_target_event(event_id).await? else {
                    return Ok(None);
                };
                let all_day = patch.all_day.unwrap_or(event.all_day);
                let start_utc = match patch.start.as_deref() {
                    Some(raw) => match me_core::calendar::parse_datetime_input(raw, all_day) {
                        Some(value) => value,
                        None => return Ok(None),
                    },
                    None => event.start_utc,
                };
                let mut end_utc = match patch.end.as_deref() {
                    Some(raw) => match me_core::calendar::parse_datetime_input(raw, all_day) {
                        Some(value) => value,
                        None => return Ok(None),
                    },
                    None => event.end_utc,
                };
                if end_utc <= start_utc {
                    end_utc = start_utc.saturating_add(if all_day { 86_400 } else { 3_600 });
                }
                // 修改后的日程已经结束 → 丢弃（允许修改进行中的日程）。
                if end_utc <= now {
                    return Ok(None);
                }
                let title = patch.title.unwrap_or_else(|| event.summary.clone());
                if title.trim().is_empty() {
                    return Ok(None);
                }
                let location = match patch.location {
                    None => event.location.clone(),
                    Some(text) if text.trim().is_empty() => None,
                    Some(text) => Some(text),
                };
                let description = match patch.description {
                    None => event.description.clone(),
                    Some(text) if text.trim().is_empty() => None,
                    Some(text) => Some(text),
                };
                Ok(Some(MailProposalAction::CalendarUpdate(
                    CalendarUpdateProposal {
                        event_id,
                        title: title.trim().to_string(),
                        start_utc,
                        end_utc,
                        all_day,
                        location,
                        description,
                        original_title: event.summary.clone(),
                        original_start_utc: event.start_utc,
                        original_end_utc: event.end_utc,
                        original_all_day: event.all_day,
                        original_location: event.location.clone(),
                        original_description: event.description.clone(),
                    },
                )))
            }
            MailAiAction::Delete { event_id, .. } => {
                let Some(event) = self.load_target_event(event_id).await? else {
                    return Ok(None);
                };
                Ok(Some(MailProposalAction::CalendarDelete(
                    CalendarDeleteProposal {
                        event_id,
                        target_title: event.summary.clone(),
                        target_start_utc: event.start_utc,
                        target_end_utc: event.end_utc,
                        target_all_day: event.all_day,
                        target_location: event.location.clone(),
                        target_description: event.description.clone(),
                    },
                )))
            }
        }
    }

    /// 动作分发：归属过滤 → 批内去重 → 校验补全 → 落库 → 写 scan → 发事件。
    async fn dispatch_mail_ai_actions(
        &self,
        items: &[MailItem],
        actions: Vec<MailAiAction>,
        dropped_in_parse: usize,
        raw_output: &str,
        model_id: &str,
        decision_at: i64,
    ) -> Result<(), CoreError> {
        if dropped_in_parse > 0 {
            tracing::warn!(
                count = dropped_in_parse,
                output = %me_core::truncate_chars(raw_output.trim(), 600),
                "邮件 AI 分析：丢弃越界/非法动作"
            );
        }

        // 归属过滤 + 批内去重（同邮件、同 kind、同目标只留第一条）。
        let mut ownership_dropped = 0usize;
        let mut dup_dropped = 0usize;
        let mut seen: Vec<(usize, MailProposalKind, String)> = Vec::new();
        let mut accepted: Vec<(usize, MailAiAction)> = Vec::new();
        for action in actions {
            let index = action.mail().saturating_sub(1);
            let Some(item) = items.get(index) else {
                continue;
            };
            if !item.need_actions {
                ownership_dropped += 1;
                continue;
            }
            let key = (index, action.kind(), action.dedupe_key().1);
            if seen.contains(&key) {
                dup_dropped += 1;
                continue;
            }
            seen.push(key);
            accepted.push((index, action));
        }
        if ownership_dropped > 0 {
            tracing::warn!(count = ownership_dropped, "邮件 AI 分析：丢弃归属不符动作");
        }
        if dup_dropped > 0 {
            tracing::warn!(count = dup_dropped, "邮件 AI 分析：批内重复动作已去重");
        }

        let mut per_mail: Vec<(usize, usize)> = vec![(0, 0); items.len()];
        for (index, _) in &accepted {
            per_mail[*index].0 += 1;
        }
        let mut proposals: Vec<(MessageId, MailProposalAction, String)> = Vec::new();
        for (index, action) in accepted {
            let reason = action_reason(&action);
            let kind = action.kind();
            let message = items[index].summary.id;
            match self.resolve_mail_ai_action(action, decision_at).await? {
                Some(proposal_action) => {
                    per_mail[index].1 += 1;
                    proposals.push((message, proposal_action, reason));
                }
                None => {
                    tracing::warn!(
                        message = message.0,
                        kind = kind.as_str(),
                        "邮件 AI 分析：动作目标无效，已丢弃"
                    );
                }
            }
        }

        // 落库 + 写 scan。
        let mut any_created = false;
        for (message, action, reason) in proposals {
            let kind = action.kind().as_str().to_string();
            let title = action.title().to_string();
            let event = action.target_event_id().map(|id| id.0);
            let new = NewMailProposal {
                message,
                action,
                reason,
                created_at: decision_at,
            };
            let created = self.db(move |s| s.insert_mail_proposal(&new)).await?;
            tracing::info!(
                kind = %kind,
                event = ?event,
                title = %title,
                message = message.0,
                "邮件 AI 分析：生成日程提议"
            );
            if created {
                any_created = true;
            }
        }
        let mut outcomes: Vec<(MessageId, &'static str)> = Vec::new();
        for (index, item) in items.iter().enumerate() {
            if !item.need_actions {
                continue;
            }
            let (attempted, valid) = per_mail[index];
            let outcome = if valid > 0 {
                "proposed"
            } else if attempted > 0 {
                "failed"
            } else {
                "none"
            };
            outcomes.push((item.summary.id, outcome));
        }
        if !outcomes.is_empty() {
            let model_id = model_id.to_string();
            let result = self
                .db(move |s| {
                    for (id, outcome) in outcomes {
                        s.record_mail_scan(id, outcome, &model_id, decision_at)?;
                    }
                    Ok(())
                })
                .await;
            if let Err(err) = result {
                tracing::warn!(
                    error = %err.user_message(),
                    "写入邮件 AI 分析扫描记录失败"
                );
            }
        }
        if any_created {
            self.emit(Event::MailProposalsChanged).await;
        }
        Ok(())
    }
}
