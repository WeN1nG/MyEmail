//! eframe 主循环：抽取事件（每帧 ≤ 256）→ 懒加载脏视图 → 渲染 → 分发 Command。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::audio::{AudioCommand, AudioEvent, AudioPlayer};
use eframe::egui;
use me_core::MusicOrder;
use me_core::calendar::{CalendarEventId, RecurrenceLimits};
use me_core::{Command, CoreError, ErrorScope, Event, ReadOnlyRepo, ThemeMode};
use tokio::sync::mpsc;

use crate::state::{Dialog, Page, ToastKind, UiError, UiState};
use crate::views;
use crate::views::calendar::OccurrenceView;

/// 每帧事件处理上限，防止十万级事件涌入时单帧卡死。
const MAX_EVENTS_PER_FRAME: usize = 256;
const PAGE_SIZE: u32 = 200;

/// UI ↔ 后端的通道句柄。
pub struct BackendHandle {
    command_tx: mpsc::UnboundedSender<Command>,
    event_rx: mpsc::Receiver<Event>,
}

impl BackendHandle {
    pub fn new(
        command_tx: mpsc::UnboundedSender<Command>,
        event_rx: mpsc::Receiver<Event>,
    ) -> Self {
        Self {
            command_tx,
            event_rx,
        }
    }

    pub fn send(&self, command: Command) -> bool {
        self.command_tx.send(command).is_ok()
    }

    pub fn try_recv(&mut self) -> Option<Event> {
        self.event_rx.try_recv().ok()
    }
}

pub struct MyEmailApp<R: ReadOnlyRepo + Clone + 'static> {
    pub state: UiState,
    pub backend: BackendHandle,
    pub repo: R,
    pub cache_dir: Option<PathBuf>,
    pub images: crate::images::RemoteImageLoader,
    pub html: crate::views::html::HtmlRenderer,
    /// 第二个实例请求激活已有窗口时由 IPC 线程置位。
    pub activation: Arc<AtomicBool>,
    /// 上次渲染时应用的视觉效果，避免每帧重复设置。
    applied_theme: Option<ThemeMode>,
    /// 音频线程门面：首次进入音乐页惰性启动，切换页面不停止播放。
    pub player: Option<AudioPlayer>,
    /// 本次运行是否已经问过「今天要不要发晨间简报」。
    ///
    /// **只管一个进程内只问一次**：真正的「今天发过没有」由后端看
    /// `meta.ai_daily_briefing` 判断——同一天开两次应用只会有一份简报。
    daily_briefing_requested: bool,
    /// 窗口是否在前台。系统通知只在**后台**发（前台有应用内 toast）。
    ///
    /// 每帧开头从 `ctx.input` 取一次：`handle_event` 拿不到 `egui::Context`，
    /// 而通知的判定发生在事件处理里。
    focused: bool,
    /// 每个账户**连续**同步失败的次数。达到 3 次才发通知
    /// （`ConnectionState::Backoff` 只带 `retry_at`、不带次数，只能自己数）。
    sync_failures: std::collections::BTreeMap<me_core::AccountId, u32>,
}

/// AI 主动开口（每日晨间简报）时界面要做的两件事：**切到 AI 页**并**打开这份会话**。
///
/// 不切页的话，简报只是会话列表里多出来的一行——用户没点进去就当它没发生。
///
/// 抽成自由函数是为了能离屏测：`handle_event` 需要整个 eframe 上下文，测不了。
fn apply_daily_briefing_event(state: &mut UiState, conversation: me_core::ai::AiConversationId) {
    views::switch_page(state, Page::AiChat);
    state.select_ai_conversation(Some(conversation));
    state.ai_conversations_dirty = true;
}

/// 新邮件通知的**纯判定**：该不该发、发什么。`None` = 不发。
///
/// 三条缺一不可，任何一条不满足都**静默跳过**（这条链路没有错误路径）：
///
/// 1. 目录**已知**且 `role = Inbox`。未知说明目录还没加载（首次同步时
///    `state.folders` 是空的），那时本来也不该弹「5000 封新邮件」；
///    收件箱之外（废件箱 / 已发送 / 草稿）也不弹。
/// 2. 至少一封**未读**。全是已读说明这是补拉历史，不是新到。
/// 3. 未读邮件里第一封的发件人与主题做正文，多封只说数量。
///
/// 抽成自由函数是为了能离屏测：`MyEmailApp` 需要整个 eframe 上下文与后端通道。
fn new_mail_toast(
    folders: &std::collections::BTreeMap<me_core::AccountId, Vec<me_core::Folder>>,
    folder: me_core::FolderId,
    messages: &[me_core::MessageSummary],
) -> Option<(String, String)> {
    let is_inbox = folders
        .values()
        .flatten()
        .any(|known| known.id == folder && known.role == me_core::FolderRole::Inbox);
    if !is_inbox {
        return None;
    }
    let unread: Vec<&me_core::MessageSummary> = messages
        .iter()
        .filter(|message| !message.flags.is_seen())
        .collect();
    let first = unread.first()?;
    let body = if unread.len() == 1 {
        let from = first
            .from
            .as_ref()
            .map(|address| address.name.as_deref().unwrap_or(&address.addr))
            .unwrap_or("未知发件人");
        let subject = first.subject.as_deref().unwrap_or("(无主题)");
        format!("{from} · {}", me_core::truncate_chars(subject, 40))
    } else {
        format!("{} 封新邮件", unread.len())
    };
    Some(("新邮件".to_string(), body))
}

impl<R: ReadOnlyRepo + Clone + 'static> MyEmailApp<R> {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        backend: BackendHandle,
        repo: R,
        cache_dir: Option<PathBuf>,
        images: crate::images::RemoteImageLoader,
        html: crate::views::html::HtmlRenderer,
        activation: Arc<AtomicBool>,
    ) -> Self {
        crate::fonts::install(&cc.egui_ctx);

        let state = UiState::default();

        let mut app = Self {
            state,
            backend,
            repo,
            cache_dir,
            images,
            html,
            activation,
            applied_theme: None,
            player: None,
            daily_briefing_requested: false,
            focused: false,
            sync_failures: std::collections::BTreeMap::new(),
        };
        app.refresh_accounts();
        app.refresh_settings();
        // 启动留一条：日志里能直接对上「这个 exe 到底有没有通知代码」，
        // 排「改了没生效」比读二进制快。
        tracing::info!(
            wired = ?me_core::NotificationKind::WIRED,
            "系统通知已接线（仅后台弹、同类有冷却）"
        );
        app
    }

    // -----------------------------------------------------------------------
    // 系统通知（v0.5）
    // -----------------------------------------------------------------------

    /// 统一的发送口：把「开关 + 前台 + 冷却」交给 `crate::notify`。
    ///
    /// 界面这一层只决定**说什么**，不重复判断该不该说。
    fn notify(&self, kind: me_core::NotificationKind, title: &str, body: &str) {
        crate::notify::dispatch(
            &self.state.notification_prefs,
            kind,
            self.focused,
            title,
            body,
        );
    }

    /// 新邮件：**只对收件箱**、**只在有未读**时发。
    ///
    /// 判定本身抽成 [`new_mail_toast`]（纯函数、可单测），这里只负责记日志与发送。
    /// 日志是刻意留的：这条链路的失败是**静默**的（目录不认识 / 全是已读 /
    /// 窗口在前台都会被跳过），没有日志就只能靠猜。
    fn notify_new_mail(&self, folder: me_core::FolderId, messages: &[me_core::MessageSummary]) {
        let unread = messages.iter().filter(|m| !m.flags.is_seen()).count();
        let Some((title, body)) = new_mail_toast(&self.state.folders, folder, messages) else {
            tracing::info!(
                folder = folder.0,
                appended = messages.len(),
                unread,
                "新邮件通知：不满足条件（非收件箱 / 无未读 / 目录未知）"
            );
            return;
        };
        tracing::info!(
            folder = folder.0,
            appended = messages.len(),
            unread,
            focused = self.focused,
            %body,
            "新邮件通知：进入发送判定"
        );
        self.notify(me_core::NotificationKind::NewMail, &title, &body);
    }

    /// 记一次连接状态，连续失败到第 3 次才发通知。
    ///
    /// `ConnectionState::Backoff` 只带 `retry_at`、不带重试次数，所以只能自己数。
    /// 「连续」的语义是：中间只要出现过一次 `Online` 就清零。
    fn note_sync_status(&mut self, account: me_core::AccountId, status: &me_core::ConnectionState) {
        use me_core::ConnectionState;
        match status {
            ConnectionState::Error { .. } | ConnectionState::Backoff { .. } => {
                let count = {
                    let entry = self.sync_failures.entry(account).or_insert(0);
                    *entry += 1;
                    *entry
                };
                if count >= 3 {
                    // 文案不写具体错误：用户要的是「去账户页看看」，不是堆栈。
                    self.notify(
                        me_core::NotificationKind::SyncFailed,
                        "同步失败",
                        &format!("连续 {count} 次无法连接服务器，稍后会自动重试"),
                    );
                }
            }
            ConnectionState::Online => {
                self.sync_failures.remove(&account);
            }
            _ => {}
        }
    }

    // -----------------------------------------------------------------------
    // 查询（只读、键集分页、LIMIT ≤ 200）
    // -----------------------------------------------------------------------

    fn refresh_settings(&mut self) {
        // 设置读取经只读接口不可用；由 `AccountsLoaded` 之前的默认值兜底，
        // 后续版本再加只读 meta 接口。
    }

    fn refresh_accounts(&mut self) {
        match self.repo.list_accounts_readonly() {
            Ok(accounts) => {
                if self.state.selected_account.is_none() {
                    self.state.selected_account = accounts.first().map(|a| a.id);
                }
                self.state.accounts = accounts;
                self.state.folders_dirty = true;
                self.refresh_all_folder_roles();
            }
            Err(err) => self.report_error(ErrorScope::Global, err),
        }
    }

    /// 把**所有账户**的目录表读进 `state.folders`。
    ///
    /// 侧栏只画当前账户（`folders_of(selected)`），但「新邮件要不要弹通知」得能
    /// 认出**任意**账户的收件箱——只加载选中账户时，另一个账户收信永远不通知。
    /// 目录数量是几十条，两个账户各一次短查询，启动时付得起。
    fn refresh_all_folder_roles(&mut self) {
        for account in self.state.accounts.clone() {
            if let Ok(folders) = self.repo.list_folders_readonly(account.id) {
                self.state.folders.insert(account.id, folders);
            }
        }
    }

    fn refresh_folders(&mut self) {
        let Some(account) = self.state.selected_account else {
            self.state.folders_dirty = false;
            return;
        };
        match self.repo.list_folders_readonly(account) {
            Ok(folders) => {
                for folder in &folders {
                    if let Ok(count) = self.repo.unread_count_readonly(folder.id) {
                        self.state.unread.insert(folder.id, count);
                    }
                }
                // 统一收件箱的未读数：**跨账户合计**，
                // 范围是所有账户 `role='inbox'` 的文件夹——与单个 folder 的
                // 未读数不是一回事，只能单独查。
                if let Ok(count) = self.repo.unified_unread_count_readonly() {
                    self.state.unified_unread_count = count;
                }
                let selected_missing = self
                    .state
                    .selected_folder
                    .map(|selected| !folders.iter().any(|f| f.id == selected))
                    .unwrap_or(true);
                // **统一收件箱模式下不自动选文件夹**——那会把视图切走。
                // 统一收件箱的未读数是跨账户的，单独查。
                if !self.state.unified_inbox
                    && (self.state.selected_folder.is_none() || selected_missing)
                {
                    // **走集中方法**——它会同时把 `unified_inbox` 置 false，
                    // 保持两者互斥。
                    if let Some(folder) = folders
                        .iter()
                        .find(|f| f.role == me_core::FolderRole::Inbox)
                        .or_else(|| folders.first())
                    {
                        self.state.select_folder(folder.id);
                    }
                    self.state.messages.clear();
                    self.state.selected_message = None;
                    // 列表换了 → 多选集合里的 id 不再属于当前列表，必须清空。
                    self.state.clear_multi_selection();
                    self.state.open_body = None;
                }
                self.state.folders.insert(account, folders);
                self.state.folders_dirty = false;
                self.state.messages_dirty = true;
            }
            Err(err) => {
                self.state.folders_dirty = false;
                self.report_error(ErrorScope::Account(account), err);
            }
        }
    }

    fn refresh_messages(&mut self) {
        if self.state.search.active {
            self.state.messages_dirty = false;
            return;
        }
        // **统一收件箱**：跨账户聚合，在 store 层一次查完
        // （UI 端拉完各账户再合并会破坏键集分页，也违反 LIMIT ≤ 200）。
        if self.state.unified_inbox {
            match self.repo.list_unified_inbox_readonly(None, PAGE_SIZE) {
                Ok(messages) => {
                    self.state.messages_has_more = messages.len() as u32 == PAGE_SIZE;
                    self.state.messages_cursor = messages.last().map(cursor_of);
                    self.state.messages = messages;
                    self.state.selected_message = None;
                    self.state.clear_multi_selection();
                    self.state.open_body = None;
                    self.state.messages_dirty = false;
                }
                Err(err) => {
                    self.state.messages_dirty = false;
                    self.report_error(ErrorScope::Global, err);
                }
            }
            return;
        }
        let Some(folder) = self.state.selected_folder else {
            self.state.messages.clear();
            self.state.messages_dirty = false;
            return;
        };
        match self.repo.list_messages_readonly(folder, None, PAGE_SIZE) {
            Ok(messages) => {
                self.state.messages_has_more = messages.len() as u32 == PAGE_SIZE;
                self.state.messages_cursor = messages.last().map(cursor_of);
                self.state.messages = messages;
                self.state.selected_message = None;
                // 列表换了 → 多选集合里的 id 不再属于当前列表，必须清空。
                self.state.clear_multi_selection();
                self.state.open_body = None;
                self.state.messages_dirty = false;
            }
            Err(err) => {
                self.state.messages_dirty = false;
                self.report_error(ErrorScope::Folder(folder), err);
            }
        }
    }

    fn load_more_messages(&mut self) {
        if self.state.search.active || !self.state.messages_has_more {
            return;
        }
        let cursor = self.state.messages_cursor;
        if self.state.unified_inbox {
            match self.repo.list_unified_inbox_readonly(cursor, PAGE_SIZE) {
                Ok(more) => {
                    self.state.messages_has_more = more.len() as u32 == PAGE_SIZE;
                    if let Some(last) = more.last() {
                        self.state.messages_cursor = Some(cursor_of(last));
                    }
                    self.state.messages.extend(more);
                }
                Err(err) => self.report_error(ErrorScope::Global, err),
            }
            return;
        }
        let Some(folder) = self.state.selected_folder else {
            return;
        };
        match self.repo.list_messages_readonly(folder, cursor, PAGE_SIZE) {
            Ok(more) => {
                self.state.messages_has_more = more.len() as u32 == PAGE_SIZE;
                if let Some(last) = more.last() {
                    self.state.messages_cursor = Some(cursor_of(last));
                }
                for message in more {
                    if !self.state.messages.iter().any(|m| m.id == message.id) {
                        self.state.messages.push(message);
                    }
                }
                me_core::sort_newest_first(&mut self.state.messages);
            }
            Err(err) => self.report_error(ErrorScope::Folder(folder), err),
        }
    }

    fn refresh_drafts(&mut self) {
        match self.repo.list_drafts_readonly(None) {
            Ok(drafts) => {
                self.state.drafts = drafts;
                self.state.drafts_dirty = false;
            }
            Err(err) => {
                self.state.drafts_dirty = false;
                self.report_error(ErrorScope::Global, err);
            }
        }
    }

    /// 重查撰写页的联系人补全候选。
    ///
    /// **前缀没变就不查**——每次按键都查库没必要（联系人表虽小，
    /// 但这是主线程路径）。
    fn refresh_contact_suggestions(&mut self) {
        let Some(compose) = self.state.compose_mut() else {
            return;
        };
        let field = compose.contact_focus;
        let prefix = compose.suggestion_prefix(field);
        if prefix == compose.contact_suggestion_prefix {
            return;
        }
        // 前缀太短时**不查**——「a」能匹配所有人，候选列表没意义。
        let contacts = if prefix.len() < 2 {
            Vec::new()
        } else {
            // 查失败**不报错**——补全是辅助功能，不该弹错误打扰用户。
            self.repo
                .list_contacts_readonly(&prefix, 8)
                .unwrap_or_default()
        };
        if let Some(compose) = self.state.compose_mut() {
            compose.contact_suggestion_prefix = prefix;
            compose.contact_suggestion_field = field;
            compose.contact_suggestions = contacts;
        }
    }

    /// 重查天气页数据：地点列表 + 当前地点的快照。
    fn refresh_ai_conversations(&mut self) {
        self.state.ai_conversations_dirty = false;
        let list = match self.repo.list_ai_conversations_readonly(None, 100) {
            Ok(list) => list,
            Err(err) => {
                self.report_error(ErrorScope::Global, err);
                return;
            }
        };
        let selected_missing = self
            .state
            .ai
            .selected
            .is_none_or(|id| !list.iter().any(|item| item.id == id));
        if selected_missing {
            // 没有选中或选中的会话已被删除：落到第一条。
            match list.first() {
                Some(first) => {
                    let id = first.id;
                    self.state.select_ai_conversation(Some(id));
                }
                None => self.state.select_ai_conversation(None),
            }
        }
        self.state.ai.conversations = list;
    }

    fn refresh_ai_messages(&mut self) {
        self.state.ai_messages_dirty = false;
        let Some(conversation) = self.state.ai.selected else {
            self.state.ai.messages.clear();
            return;
        };
        match self.repo.list_ai_messages_readonly(conversation, None, 200) {
            Ok(messages) => {
                // 清单跟着最后一条带清单的助手消息走：它是这一轮需求的最新进度，
                // 上一条消息的清单已经过期，继续显示会让人以为任务还在跑。
                // 流式中的那一轮还没落库，这时沿用缓存（`sync_plan_from_messages`）。
                self.state
                    .ai
                    .sync_plan_from_messages(conversation, &messages);

                // 历史消息里的 cards 只存了 `id + 命中理由`，摘要要按 id 补回缓存。
                // 不补的话点历史卡片的「打开邮件」时 reader 在 state.messages 里
                // 找不到这封（常常不在当前文件夹），回退分支也是空的 → 窗口立刻关。
                // 用追加去重而不是清空重建：流式期间的实时卡片不能被这里冲掉。
                for message in &messages {
                    for trace in &message.tool_trace {
                        for card in &trace.cards {
                            if self
                                .state
                                .ai
                                .cards
                                .iter()
                                .any(|c| c.message == card.message)
                            {
                                continue;
                            }
                            if let Ok(Some(summary)) = self.repo.get_message_readonly(card.message)
                            {
                                self.state.ai.cards.push(views::ai::AiCard {
                                    message: card.message,
                                    subject: summary
                                        .subject
                                        .clone()
                                        .unwrap_or_else(|| "(无主题)".to_string()),
                                    snippet: summary.snippet.clone().unwrap_or_default(),
                                });
                                self.state.ai.card_messages.push(summary);
                            }
                        }
                    }
                }

                self.state.ai.messages = messages;
                self.state.ai.loading = false;
            }
            Err(err) => self.report_error(ErrorScope::Global, err),
        }
    }

    /// 重拉知识库列表与详情。
    ///
    /// 只读侧**不做 FTS / KNN**：这里的 filter 只按标题 `LIKE` 与来源/状态筛，
    /// 真正的检索走 `Command::SearchKnowledge`。
    fn refresh_knowledge(&mut self) {
        self.state.knowledge.dirty = false;
        let filter = self.state.knowledge.filter();
        match self.repo.list_knowledge_readonly(&filter, 200, 0) {
            Ok(docs) => self.state.knowledge.docs = docs,
            Err(err) => {
                self.report_error(ErrorScope::Global, err);
                return;
            }
        }
        let Some(id) = self.state.knowledge.selected else {
            return;
        };
        match self.repo.knowledge_doc_readonly(id) {
            Ok(Some(doc)) => {
                let page = self.state.knowledge.chunk_page;
                let from = page * 20;
                self.state.knowledge.chunks = self
                    .repo
                    .knowledge_chunks_readonly(id, from, 20)
                    .unwrap_or_default();
                self.state.knowledge.entities = self
                    .repo
                    .knowledge_entity_names_readonly(id)
                    .unwrap_or_default();
                self.state.knowledge.doc = Some(doc);
            }
            Ok(None) => {
                // 文档被删了（可能来自另一个入口）：退回列表。
                self.state.knowledge.reset_detail();
            }
            Err(err) => self.report_error(ErrorScope::Global, err),
        }
    }

    fn refresh_ai_entities(&mut self) {
        self.state.ai_entities_dirty = false;
        match self.repo.list_ai_entities_readonly(64) {
            Ok(list) => self.state.ai.entities = list,
            Err(err) => self.report_error(ErrorScope::Global, err),
        }
    }

    /// 重读待确认的邮件助理提议，并拼上来源邮件摘要。
    ///
    /// 过期的提议（日程时间已过）不弹：用户看到也来不及再添加；
    /// 后端在「确认」时同样会拦截并自动忽略，两处口径一致。
    fn refresh_mail_proposals(&mut self) {
        self.state.mail_proposals_dirty = false;
        let list = match self.repo.list_pending_mail_proposals_readonly(
            me_core::mail_assistant::MAX_PENDING_MAIL_PROPOSALS,
        ) {
            Ok(list) => list,
            Err(err) => {
                self.report_error(ErrorScope::Global, err);
                return;
            }
        };
        let now = me_core::now_unix();
        let mut views = Vec::new();
        for proposal in list {
            let me_core::mail_assistant::MailProposalAction::CalendarEvent(event) =
                &proposal.action;
            let expired = if event.all_day {
                event.start_utc.saturating_add(86_400) <= now
            } else {
                event.start_utc.saturating_add(300) < now
            };
            if expired {
                continue;
            }
            let (subject, from) = match self.repo.get_message_readonly(proposal.message) {
                Ok(Some(message)) => (
                    message
                        .subject
                        .filter(|value| !value.trim().is_empty())
                        .unwrap_or_else(|| "(无主题)".to_string()),
                    message
                        .from
                        .map(|address| address.display())
                        .unwrap_or_else(|| "未知发件人".to_string()),
                ),
                _ => ("(来源邮件不可用)".to_string(), "—".to_string()),
            };
            views.push(views::assistant::MailProposalView {
                proposal,
                subject,
                from,
            });
        }
        self.state.mail_proposals = views;
        self.state.mail_proposal_busy = false;
    }

    fn refresh_weather(&mut self) {
        self.state.weather.dirty = false;
        let locations = match self.repo.list_weather_locations_readonly() {
            Ok(locations) => locations,
            Err(err) => {
                self.report_error(ErrorScope::Global, err);
                return;
            }
        };
        self.state.weather.locations = locations;
        // 认领刚添加的地点：它入库后才有 id，按服务商地点 id 匹配。
        if let Some(pending) = self.state.weather.pending_select.clone()
            && let Some(location) = self
                .state
                .weather
                .locations
                .iter()
                .find(|item| item.provider_location_id == pending)
        {
            self.state.weather.selected = Some(location.id);
            self.state.weather.pending_select = None;
        }
        let active = self.state.weather.active_location_id();
        match active {
            Some(id) => match self.repo.get_weather_snapshot_readonly(id) {
                Ok(snapshot) => {
                    self.state.weather.snapshot = snapshot;
                    // 记下这份快照属于哪个地点：切换地点后，
                    // 拿旧地点的快照去判断「是否过期」会得出错误结论。
                    self.state.weather.snapshot_location = Some(id);
                }
                Err(err) => self.report_error(ErrorScope::Global, err),
            },
            None => {
                self.state.weather.snapshot = None;
                self.state.weather.snapshot_location = None;
            }
        }
    }

    /// 页面停在天气页时，当前地点的缓存缺失或过期就自动刷新一次（每地点 60 秒节流）。
    fn maybe_auto_refresh_weather(&mut self, commands: &mut Vec<Command>) {
        if !self.state.weather.key_present {
            return;
        }
        let Some(location_id) = self.state.weather.active_location_id() else {
            return;
        };
        let now = me_core::now_unix();
        // 每个地点各自节流：刚刷新过 A 城，不该挡住切换到 B 城后的首次请求。
        if let Some(last) = self.state.weather.auto_refresh_at.get(&location_id)
            && now - last < 60
        {
            return;
        }
        // 只有属于当前地点的快照才能用来判断是否过期。
        let expired = match (
            &self.state.weather.snapshot,
            self.state.weather.snapshot_location,
        ) {
            (Some(snapshot), Some(owner)) if owner == location_id => {
                me_core::weather::is_expired(now, snapshot.expires_at)
            }
            _ => true,
        };
        if !expired {
            return;
        }
        self.state.weather.auto_refresh_at.insert(location_id, now);
        self.state.weather.refreshing.insert(location_id);
        // 刷的是**当前显示的地点**：切到第二个城市后，自动刷新动的也应该是它。
        commands.push(Command::RefreshWeather {
            id: location_id,
            force: false,
        });
    }

    /// 重查当前视图的日程。
    ///
    /// 读的是「主行 + 例外」，展开交给 `me_core::expand_event`：
    /// 界面与提醒循环共用同一份规则实现，不会各算一套。
    fn refresh_calendar(&mut self) {
        self.state.calendar.dirty = false;

        match self.repo.list_calendars_readonly() {
            Ok(calendars) => self.state.calendar.calendars = calendars,
            Err(err) => {
                self.report_error(ErrorScope::Global, err);
                return;
            }
        }

        let visible = self.state.calendar.visible_calendars();
        if visible.is_empty() {
            self.state.calendar.occurrences.clear();
            self.state.calendar.loaded_range = None;
            return;
        }

        let (start, end) = self.state.calendar.range_days();
        let from = views::calendar::day_start_utc(start);
        let to = views::calendar::day_start_utc(end + chrono::Duration::days(1));

        let series = match self
            .repo
            .list_calendar_series_readonly(&visible, from, to, PAGE_SIZE)
        {
            Ok(series) => series,
            Err(err) => {
                self.report_error(ErrorScope::Global, err);
                return;
            }
        };

        let ids = series.iter().map(|item| item.id).collect::<Vec<_>>();
        let exceptions = self
            .repo
            .list_calendar_exceptions_readonly(&ids)
            .unwrap_or_default();

        let mut occurrences = Vec::new();
        let mut truncated = false;
        for item in &series {
            let own = exceptions
                .iter()
                .filter(|(id, _)| *id == item.id)
                .map(|(_, exception)| exception.clone())
                .collect::<Vec<_>>();
            let expanded = me_core::expand_event(item, &own, from, to, RecurrenceLimits::default());
            truncated |= expanded.truncated;
            for occ in expanded.occurrences {
                occurrences.push(OccurrenceView {
                    event: item.id,
                    calendar: item.calendar_id,
                    summary: occ.summary.clone().unwrap_or_else(|| item.summary.clone()),
                    start_utc: occ.start_utc,
                    end_utc: occ.end_utc,
                    all_day: occ.all_day,
                    recurring: item.rrule.is_some(),
                    source: item.source,
                });
            }
        }
        occurrences.sort_by_key(|occ| (occ.all_day, occ.start_utc));
        self.state.calendar.occurrences = occurrences;
        self.state.calendar.loaded_range = Some((from, to));

        if truncated {
            self.state
                .toast(ToastKind::Warn, "重复日程过多，已截断显示");
        }
    }

    /// 打开已有事件的编辑器：需要完整行（描述、地点、来源）。
    fn open_calendar_event(&mut self, id: CalendarEventId) {
        match self.repo.get_calendar_event_readonly(id) {
            Ok(Some(event)) => {
                self.state.calendar.editor =
                    Some(views::calendar::CalendarEditor::from_event(&event));
            }
            Ok(None) => self.state.toast(ToastKind::Warn, "该日程已被删除"),
            Err(err) => self.report_error(ErrorScope::Global, err),
        }
    }

    // -----------------------------------------------------------------------
    // 音乐
    // -----------------------------------------------------------------------

    /// 惰性启动音频线程并回收播放状态。
    ///
    /// 音频线程只在首次进入音乐页时创建，切换页面不销毁——否则「切页不停止播放」
    /// 就成了空话。
    fn poll_music(&mut self, ctx: &egui::Context) {
        if self.state.page == Page::Music {
            self.ensure_player();
        }

        // 先取出事件，避免同时借用 player 与 state。
        let mut events = Vec::new();
        if let Some(player) = &self.player {
            while let Some(event) = player.try_recv() {
                events.push(event);
            }
        }

        for event in events {
            apply_audio_event(&mut self.state, event);
        }

        // 频谱只在音乐页取：样本是"最新一块覆盖旧块"，不离页也取没有意义。
        let frame = if self.state.page == Page::Music {
            self.player.as_ref().and_then(|player| player.spectrum())
        } else {
            None
        };
        let dt = ctx.input(|input| input.stable_dt);
        self.state.music.analyzer.update(frame.as_ref(), dt);

        // 音乐页在播放、或柱子还在衰减时用 66ms（≈15fps）跑频谱；
        // 30fps 太快，柱子每帧都在变，看着晃眼。其余情况退回 250ms 慢轮询，
        // 不在别的页面上空转重绘。
        let animating = (self.state.music.playing && self.state.page == Page::Music)
            || self.state.music.analyzer.is_active();
        if animating {
            ctx.request_repaint_after(Duration::from_millis(66));
        } else if self.state.music.playing || self.state.music.scanning {
            ctx.request_repaint_after(Duration::from_millis(250));
        }

        // AI 音乐工具的等待：每帧比一次目标状态，达成或超时就回执。
        self.poll_ai_music(ctx);
    }

    /// 惰性启动音频线程。
    ///
    /// 音乐页与 AI 音乐执行器**共用**这一处启动逻辑：AI 侧要能在从没进过音乐页的
    /// 情况下直接放歌；两份启动代码只会越改越不一致。
    fn ensure_player(&mut self) {
        if self.player.is_some() {
            return;
        }
        let player = AudioPlayer::start();
        // 有已保存目录就自动扫描；扫描不等于播放。
        if let Some(dir) = self.state.music.dir.clone() {
            self.state.music.scanning = true;
            player.send(AudioCommand::LoadDirectory(dir));
        }
        if self.state.music.order == MusicOrder::Shuffle {
            player.send(AudioCommand::SetOrder(MusicOrder::Shuffle));
        }
        self.player = Some(player);
    }

    fn reply_ai_music(&self, call_id: &str, outcome: me_core::MusicOutcome) {
        self.backend.send(Command::AiMusicResult {
            call_id: call_id.to_string(),
            outcome,
        });
    }

    /// 当前播放状态的一句话（给模型、也给活动条）。
    fn music_state_summary(&self) -> String {
        let music = &self.state.music;
        let order = match music.order {
            MusicOrder::Shuffle => "随机",
            MusicOrder::Sequential => "顺序",
        };
        if let Some(index) = music.current {
            let title = music
                .tracks
                .get(index)
                .map(|track| track.title.clone())
                .unwrap_or_else(|| "未知曲目".to_string());
            if music.playing {
                format!(
                    "正在播放「{title}」（第 {} / {} 首，顺序：{order}）",
                    index + 1,
                    music.tracks.len()
                )
            } else {
                format!(
                    "已暂停：当前是「{title}」（第 {} / {} 首）",
                    index + 1,
                    music.tracks.len()
                )
            }
        } else if music.scanning {
            "还没有开始播放，媒体库正在扫描".to_string()
        } else if music.tracks.is_empty() {
            "曲库为空：还没有扫描到可播放的音频文件".to_string()
        } else {
            format!("当前没有在播放（曲库共 {} 首）", music.tracks.len())
        }
    }

    /// 执行一次 AI 音乐操作。
    ///
    /// 只有「需要等状态变化」的动作才挂 `ai_pending`；搜索/查询/失败路径当场回执，
    /// 免得模型白等 2 秒。
    fn begin_ai_music(&mut self, call_id: String, op: me_core::MusicOp) {
        use crate::state::{MusicExpect, PendingAiMusic};
        use me_core::music::{MusicAction, MusicOp};

        // 只读查询先答，不看播放器。
        if matches!(op, MusicOp::State) {
            let text = self.music_state_summary();
            self.reply_ai_music(&call_id, me_core::MusicOutcome::ok(text));
            return;
        }

        if let Some(error) = self.state.music.device_error.clone() {
            self.reply_ai_music(
                &call_id,
                me_core::MusicOutcome::fail(format!("音频设备不可用：{error}")),
            );
            return;
        }
        if self.state.music.dir.is_none() {
            self.reply_ai_music(
                &call_id,
                me_core::MusicOutcome::fail("还没有选择音乐目录：请先到音乐页选一个文件夹"),
            );
            return;
        }

        self.ensure_player();

        if self.state.music.tracks.is_empty() {
            let text = if self.state.music.scanning {
                "正在扫描媒体库，稍等几秒再试（大目录可能要十几秒）"
            } else {
                "音乐目录里没有找到可播放的音频文件"
            };
            self.reply_ai_music(&call_id, me_core::MusicOutcome::fail(text));
            return;
        }

        let tracks = self.state.music.tracks.clone();
        let mut expect: Option<MusicExpect> = None;
        let mut label = String::new();
        let mut outcome: Option<me_core::MusicOutcome> = None;

        match op {
            MusicOp::Search { query } => {
                let hits = crate::views::music::find_tracks(&tracks, &query);
                if hits.is_empty() {
                    outcome = Some(me_core::MusicOutcome::ok(format!(
                        "曲库里没有匹配「{query}」的曲目（共 {} 首）",
                        tracks.len()
                    )));
                } else {
                    // 只报曲名，不报数字序号：界面列表编号是**视图序号**，
                    // 搜索态下与曲库序号必然不同，模型说「第 3 首」用户会点到别的歌。
                    let list = hits
                        .iter()
                        .take(8)
                        .map(|&index| tracks[index].label().to_string())
                        .collect::<Vec<_>>()
                        .join("、");
                    outcome = Some(me_core::MusicOutcome::ok(format!(
                        "匹配到 {} 首：{list}",
                        hits.len()
                    )));
                }
            }
            MusicOp::Play { query, index } => {
                // `query` 优先：AI 侧已经不给 `index` 了（曲库序号它拿不到），
                // 真同时传了也以「点名的那首」为准。
                let target = match (query.as_deref(), index) {
                    (Some(word), _) => {
                        let hits = crate::views::music::find_tracks(&tracks, word);
                        match hits.len() {
                            0 => {
                                outcome = Some(me_core::MusicOutcome::ok(format!(
                                    "曲库里没有匹配「{word}」的曲目"
                                )));
                                None
                            }
                            1 => Some(hits[0]),
                            _ => {
                                let list = hits
                                    .iter()
                                    .take(8)
                                    .map(|&index| tracks[index].label().to_string())
                                    .collect::<Vec<_>>()
                                    .join("、");
                                outcome = Some(me_core::MusicOutcome::ok(format!(
                                    "「{word}」匹配到 {} 首，没有自动播放。候选：{list}。\
请让用户说一个更具体的歌名，再用 query 播放",
                                    hits.len()
                                )));
                                None
                            }
                        }
                    }
                    (None, Some(raw)) if raw >= 1 && raw <= tracks.len() => Some(raw - 1),
                    (None, Some(raw)) => {
                        outcome = Some(me_core::MusicOutcome::fail(format!(
                            "序号 {raw} 超出范围（曲库共 {} 首，序号从 1 开始）",
                            tracks.len()
                        )));
                        None
                    }
                    (None, None) => Some(0),
                };

                if let Some(target) = target
                    && let (Some(player), Some(track)) = (&self.player, tracks.get(target))
                {
                    player.send(AudioCommand::Play {
                        index: target,
                        path: track.path.clone(),
                    });
                    label = format!("播放「{}」", track.title);
                    expect = Some(MusicExpect::Playing(target));
                }
            }
            MusicOp::Control { action } => match action {
                MusicAction::Play => {
                    if self.state.music.playing {
                        outcome = Some(me_core::MusicOutcome::ok("已经在播放"));
                    } else if let Some(current) = self.state.music.current {
                        if let Some(player) = &self.player {
                            player.send(AudioCommand::Toggle);
                        }
                        label = "继续播放".to_string();
                        expect = Some(MusicExpect::Playing(current));
                    } else if let (Some(player), Some(track)) = (&self.player, tracks.first()) {
                        player.send(AudioCommand::Play {
                            index: 0,
                            path: track.path.clone(),
                        });
                        label = format!("播放「{}」", track.title);
                        expect = Some(MusicExpect::Playing(0));
                    }
                }
                MusicAction::Pause => {
                    if !self.state.music.playing {
                        outcome = Some(me_core::MusicOutcome::ok("当前没有在播放"));
                    } else {
                        if let Some(player) = &self.player {
                            player.send(AudioCommand::Toggle);
                        }
                        label = "暂停".to_string();
                        expect = Some(MusicExpect::Paused);
                    }
                }
                MusicAction::Next | MusicAction::Prev => {
                    let before = self.state.music.current;
                    if let Some(player) = &self.player {
                        player.send(if action == MusicAction::Next {
                            AudioCommand::Next
                        } else {
                            AudioCommand::Prev
                        });
                    }
                    label = action.label().to_string();
                    expect = Some(MusicExpect::Switched(before));
                }
                MusicAction::Stop => {
                    if let Some(player) = &self.player {
                        player.send(AudioCommand::Stop);
                    }
                    label = "停止播放".to_string();
                    expect = Some(MusicExpect::Stopped);
                }
            },
            MusicOp::State => {}
        }

        if let Some(outcome) = outcome {
            self.reply_ai_music(&call_id, outcome);
            return;
        }
        let Some(expect) = expect else {
            self.reply_ai_music(
                &call_id,
                me_core::MusicOutcome::fail("这条音乐指令没有可执行的动作"),
            );
            return;
        };
        // 新的等待覆盖旧的：上一轮多半已经超时，留着只会把回执张冠李戴。
        self.state.music.ai_pending = Some(PendingAiMusic {
            call_id,
            expect,
            deadline: Instant::now() + Duration::from_millis(2500),
            action_label: label,
        });
    }

    /// 每帧检查 AI 音乐操作是否达成；达成或超时都回执一次。
    fn poll_ai_music(&mut self, ctx: &egui::Context) {
        use crate::state::MusicExpect;
        let Some(pending) = self.state.music.ai_pending.clone() else {
            return;
        };
        let music = &self.state.music;
        let satisfied = match pending.expect {
            MusicExpect::Playing(index) => music.playing && music.current == Some(index),
            MusicExpect::Paused => !music.playing,
            MusicExpect::Stopped => !music.playing,
            MusicExpect::Switched(before) => music.current != before,
        };
        let outcome = if satisfied {
            Some(me_core::MusicOutcome::ok(format!(
                "{}：{}",
                pending.action_label,
                self.music_state_summary()
            )))
        } else if Instant::now() >= pending.deadline {
            let error = self
                .state
                .music
                .error
                .clone()
                .unwrap_or_else(|| "播放器没有响应".to_string());
            Some(me_core::MusicOutcome::fail(format!(
                "{}没有在 2 秒内完成：{error}",
                pending.action_label
            )))
        } else {
            // 等待期间保持重绘，否则状态变了也轮询不到。
            ctx.request_repaint_after(Duration::from_millis(100));
            None
        };
        if let Some(outcome) = outcome {
            self.state.music.ai_pending = None;
            self.reply_ai_music(&pending.call_id, outcome);
        }
    }

    /// 把本帧界面产生的播放命令转交给音频线程。
    fn flush_music_commands(&mut self) {
        if self.state.music.pending.is_empty() {
            return;
        }
        match &self.player {
            Some(player) => {
                for command in self.state.music.pending.drain(..) {
                    player.send(command);
                }
            }
            // 还没创建音频线程：丢弃而不是堆积，下次进音乐页会重新扫描。
            None => self.state.music.pending.clear(),
        }
    }

    // -----------------------------------------------------------------------
    // 事件
    // -----------------------------------------------------------------------

    /// AI 主动开口（每日晨间简报）时界面要做的两件事：**切到 AI 页**并**打开这份会话**。
    ///
    /// 不切页的话，简报只是会话列表里多出来的一行——用户没点进去就当它没发生。
    ///
    /// 单独抽成函数是为了能离屏测：`handle_event` 要整个 eframe 上下文，测不了。
    fn handle_event(&mut self, event: Event) {
        match event {
            Event::SettingsLoaded {
                theme,
                body_backfill,
                remote_images,
                realtime_sync,
                poll_interval_secs,
                draft_server_sync,
                draft_bulk_upload_pending,
                plaintext_notice_ack,
                html_renderer,
                oauth_google_client_id,
                oauth_microsoft_client_id,
                oauth_microsoft_tenant,
                attachment_dir,
                music_dir,
                music_order,
                daily_briefing_prompt,
                ai_mail_assistant,
                notification_prefs,
                knowledge,
            } => {
                self.state.theme = theme;
                self.state.music.dir = music_dir;
                self.state.music.order = music_order;
                self.state.body_backfill = body_backfill;
                self.state.remote_images = remote_images;
                self.state.realtime_sync = realtime_sync;
                self.state.poll_interval_secs = poll_interval_secs;
                self.state.draft_server_sync = draft_server_sync;
                self.state.draft_bulk_upload_pending = draft_bulk_upload_pending;
                // 明文缓存告知只提示一次；本次会话内已确认就不再因事件重发而出现。
                if !plaintext_notice_ack && !self.state.plaintext_notice_ack {
                    self.state.show_plaintext_notice = true;
                }
                self.state.html_renderer = html_renderer;
                self.state.oauth_google_client_id = oauth_google_client_id;
                self.state.oauth_microsoft_client_id = oauth_microsoft_client_id;
                self.state.oauth_microsoft_tenant = oauth_microsoft_tenant;
                self.state.attachment_dir = Some(attachment_dir);
                // 只回填已保存值，草稿留给弹窗打开时再拷——否则用户正在编辑的
                // 内容会被一次设置重载悄悄覆盖。
                self.state.daily_briefing_prompt = daily_briefing_prompt;
                self.state.ai_mail_assistant = ai_mail_assistant;
                self.state.notification_prefs = notification_prefs;
                // 知识库：容量、确认标记、模型是否就绪、转换器探测结果。
                // 模型状态变了要重拉列表（列表里的「向量」一栏依赖它）。
                let embed_changed =
                    self.state.knowledge.settings.embed_model != knowledge.embed_model;
                self.state.knowledge.settings = knowledge;
                self.state.knowledge.dirty |= embed_changed;
                self.applied_theme = None;
            }
            Event::AttachmentDirChanged { dir } => {
                // 已打开邮件里记录的绝对路径同步换到新目录，避免“打开”指向旧位置。
                if let Some(old) = self.state.attachment_dir.clone()
                    && let Some(body) = &mut self.state.open_body
                {
                    for attachment in &mut body.attachments {
                        if let Some(path) = attachment.local_path.clone()
                            && let Ok(rest) = path.strip_prefix(&old)
                        {
                            attachment.local_path = Some(dir.join(rest));
                        }
                    }
                }
                self.state.attachment_dir = Some(dir.clone());
                self.state.toast(
                    ToastKind::Info,
                    format!("附件下载目录已切换为 {}", dir.display()),
                );
            }
            Event::AccountsLoaded { accounts } => {
                if self.state.selected_account.is_none() {
                    self.state.selected_account = accounts.first().map(|a| a.id);
                }
                self.state.accounts = accounts;
                self.state.folders_dirty = true;
                self.state.drafts_dirty = true;
            }
            Event::AccountAdded { account } => {
                let id = account.id;
                self.state.accounts.retain(|a| a.id != id);
                self.state.accounts.push(account);
                self.state.selected_account = Some(id);
                self.state.clear_folder_selection();
                self.state.folders_dirty = true;
                self.state.drafts_dirty = true;
                if let Dialog::AccountEditor(editor) = &mut self.state.dialog {
                    editor.busy = false;
                }
                self.state.dialog.close();
                self.state.toast(ToastKind::Success, "账户已添加");
            }
            Event::AccountUpdated { account } => {
                if let Some(slot) = self.state.accounts.iter_mut().find(|a| a.id == account.id) {
                    *slot = account;
                } else {
                    self.state.accounts.push(account);
                }
                self.state.folders_dirty = true;
                if let Dialog::AccountEditor(editor) = &mut self.state.dialog {
                    editor.busy = false;
                }
                self.state.dialog.close();
                self.state.toast(ToastKind::Success, "账户已更新");
            }
            Event::AccountRemoved { id } => {
                self.state.accounts.retain(|a| a.id != id);
                self.state.folders.remove(&id);
                if self.state.selected_account == Some(id) {
                    self.state.selected_account = self.state.accounts.first().map(|a| a.id);
                    self.state.clear_folder_selection();
                    self.state.messages.clear();
                    self.state.selected_message = None;
                    // 列表换了 → 多选集合里的 id 不再属于当前列表，必须清空。
                    self.state.clear_multi_selection();
                    self.state.open_body = None;
                }
                self.state.folders_dirty = true;
                self.state.drafts_dirty = true;
                self.state.dialog.close();
                self.state.toast(ToastKind::Success, "账户已删除");
            }
            Event::OAuthFlowStarted {
                flow_id,
                provider,
                verification_uri,
                user_code,
                expires_at,
            } => {
                if let Dialog::OAuthLogin(login) = &mut self.state.dialog
                    && login.provider == provider
                    && login.flow_id.is_none_or(|id| id == flow_id)
                {
                    login.flow_id = Some(flow_id);
                    login.verification_uri = verification_uri;
                    login.user_code = user_code;
                    login.expires_at = expires_at;
                    login.message = if login.user_code.is_some() {
                        "请在浏览器中完成设备码授权。".to_string()
                    } else {
                        "已在浏览器打开授权页面，完成后会自动返回。".to_string()
                    };
                    login.busy = true;
                }
            }
            Event::OAuthCompleted {
                flow_id,
                account,
                created,
            } => {
                if let Dialog::OAuthLogin(login) = &self.state.dialog
                    && login.flow_id.is_none_or(|id| id == flow_id)
                {
                    self.state.dialog.close();
                }
                let id = account.id;
                if let Some(existing) = self
                    .state
                    .accounts
                    .iter_mut()
                    .find(|existing| existing.id == id)
                {
                    *existing = account;
                } else {
                    self.state.accounts.push(account);
                    self.state.selected_account = Some(id);
                    self.state.clear_folder_selection();
                }
                self.state.folders_dirty = true;
                self.state.drafts_dirty = true;
                self.state.toast(
                    ToastKind::Success,
                    if created {
                        "OAuth 账户已添加，正在同步"
                    } else {
                        "OAuth 授权已更新"
                    },
                );
            }
            Event::OAuthFailed {
                flow_id,
                message,
                reauth_required,
            } => {
                if let Dialog::OAuthLogin(login) = &mut self.state.dialog
                    && login.flow_id.is_none_or(|id| id == flow_id)
                {
                    login.flow_id = Some(flow_id);
                    login.busy = false;
                    login.message = message.clone();
                } else if message != "授权已取消" {
                    self.state.toast(
                        ToastKind::Warn,
                        format!(
                            "OAuth 授权失败：{message}{}",
                            if reauth_required {
                                "（需要重新登录）"
                            } else {
                                ""
                            }
                        ),
                    );
                }
            }
            Event::OAuthReauthRequired { account } => {
                if let Some(existing) = self
                    .state
                    .accounts
                    .iter_mut()
                    .find(|existing| existing.id == account)
                {
                    existing.needs_reauth = true;
                }
                self.state
                    .toast(ToastKind::Warn, "授权已失效，请在账户页点击“重新授权”。");
            }
            Event::CredentialNotPersisted { account, created } => {
                if created {
                    // 新增账户时让用户明确选择：仅本次会话，或取消添加。
                    self.state.dialog = Dialog::CredentialFallback { account };
                } else {
                    self.state.toast(
                        ToastKind::Warn,
                        "系统密钥库不可用：新凭证仅保存在本次会话，退出后需重新输入。",
                    );
                }
            }
            Event::DiskSpaceLow { available_bytes } => {
                self.state.disk_low = true;
                let text = match available_bytes {
                    Some(bytes) => format!("剩余磁盘仅 {}，已暂停后台正文补全", human_bytes(bytes)),
                    None => "剩余磁盘空间不足，已暂停后台正文补全".to_string(),
                };
                self.state.toast(ToastKind::Warn, text);
            }
            Event::AccountStatus { id, status } => {
                let finished = matches!(
                    status,
                    me_core::ConnectionState::Online
                        | me_core::ConnectionState::Disconnected
                        | me_core::ConnectionState::Error { .. }
                        | me_core::ConnectionState::Backoff { .. }
                );
                if finished {
                    self.state.sync_progress = None;
                }
                self.note_sync_status(id, &status);
                self.state.connection.insert(id, status);
            }
            Event::RealtimeStatus {
                account,
                mode,
                connected,
                last_event_at,
            } => {
                self.state.realtime.insert(
                    account,
                    crate::state::RealtimeView {
                        mode,
                        connected,
                        last_event_at,
                    },
                );
            }
            Event::ConnectionTested {
                account,
                imap_ok,
                smtp_ok,
                detail,
            } => {
                if let Dialog::AccountEditor(editor) = &mut self.state.dialog {
                    editor.busy = false;
                    editor.test_result = Some(format!(
                        "IMAP：{}；SMTP：{}{}",
                        if imap_ok { "成功" } else { "失败" },
                        if smtp_ok { "成功" } else { "失败" },
                        detail
                            .as_deref()
                            .map(|d| format!("（{d}）"))
                            .unwrap_or_default()
                    ));
                }
                self.state.toast(
                    if imap_ok && smtp_ok {
                        ToastKind::Success
                    } else {
                        ToastKind::Warn
                    },
                    format!("账户 {} 连接测试完成", account.0),
                );
            }
            Event::FoldersUpdated { account, folders } => {
                self.state.folders.insert(account, folders);
                self.state.folders_dirty = true;
                if self.state.selected_folder.is_none() {
                    self.state.messages_dirty = true;
                }
            }
            Event::MessagesAppended { folder, messages } => {
                // 通知**先于**搜索态判断：正在搜索时列表不该动，但「来了新邮件」
                // 这件事照样值得告诉用户。
                self.notify_new_mail(folder, &messages);
                if self.state.search.active {
                    return;
                }
                if self.state.selected_folder == Some(folder) {
                    // 增量插入并保持 (date DESC, id DESC) 排序。
                    for message in messages {
                        if !self.state.messages.iter().any(|m| m.id == message.id) {
                            self.state.messages.push(message);
                        }
                    }
                    me_core::sort_newest_first(&mut self.state.messages);
                }
                self.state.folders_dirty = true;
            }
            Event::MessagesUpdated { messages } => {
                for updated in messages {
                    if let Some(existing) = self
                        .state
                        .messages
                        .iter_mut()
                        .find(|message| message.id == updated.id)
                    {
                        *existing = updated;
                    }
                }
                self.state.folders_dirty = true;
            }
            Event::MessagesRemoved { folder, ids } => {
                if self.state.selected_folder == Some(folder) {
                    let removed: std::collections::HashSet<_> = ids.iter().copied().collect();
                    self.state.messages.retain(|m| !removed.contains(&m.id));
                    if self
                        .state
                        .selected_message
                        .map(|id| removed.contains(&id))
                        .unwrap_or(false)
                    {
                        self.state.selected_message = None;
                        self.state.clear_multi_selection();
                        self.state.open_body = None;
                    }
                }
                self.state.folders_dirty = true;
            }
            Event::FlagsChanged { items } => {
                for (id, flags) in items {
                    if let Some(message) = self.state.messages.iter_mut().find(|m| m.id == id) {
                        message.flags = flags;
                    }
                }
                self.state.folders_dirty = true;
            }
            Event::ThreadsBackfilled { updated } => {
                // 线程头写回来了：列表要重画才能把新成串的邮件按线程折叠。
                if updated > 0 {
                    self.state.messages_dirty = true;
                }
            }
            Event::MessageBodyLoaded { id, body } => {
                if self.state.selected_message == Some(id) {
                    let missing = !body.raw_cached;
                    self.state.open_body = Some(body);
                    self.state.reader_blocks = None;
                    self.state.html_rendered = None;
                    self.state.html_job = None;
                    self.state.reader_textures.clear();
                    self.state.reader_texture_message = None;
                    self.state.body_loading = false;
                    if missing {
                        // 仅在正文文件缺失时提示，正常路径保持安静。
                        self.state.body_loading = false;
                    }
                    if let Some(message) = self.state.messages.iter().find(|m| m.id == id)
                        && !message.flags.is_seen()
                    {
                        let mut updated = message.clone();
                        updated.flags = updated.flags.set_seen(true);
                        if let Some(slot) = self.state.messages.iter_mut().find(|m| m.id == id) {
                            slot.flags = updated.flags;
                        }
                    }
                }
            }
            Event::AttachmentDownloaded {
                message,
                part_index,
                local_path,
            } => {
                if let Some(body) = &mut self.state.open_body
                    && body.message == message
                    && let Some(attachment) = body
                        .attachments
                        .iter_mut()
                        .find(|a| a.part_index == part_index)
                {
                    attachment.local_path = Some(local_path.clone());
                }
                self.state.toast(
                    ToastKind::Success,
                    format!("附件已下载：{}", local_path.display()),
                );
            }
            Event::SavedSearchesChanged { searches } => {
                // **全量快照**，不是增量——条数很少，直接替换。
                self.state.search.saved_searches = searches;
            }
            Event::SearchResults {
                query_id,
                messages,
                total,
                body_indexed,
                body_total,
            } => {
                if query_id < self.state.search.query_id {
                    return;
                }
                self.state.search.query_id = query_id;
                self.state.search.active = true;
                self.state.search.body_indexed = body_indexed;
                self.state.search.body_total = body_total;
                self.state.messages = messages;
                self.state.messages_cursor = None;
                self.state.messages_has_more = false;
                self.state.selected_message = None;
                // 搜索结果换了 → 多选集合里的 id 不再属于当前列表，必须清空。
                self.state.clear_multi_selection();
                self.state.open_body = None;
                self.state.messages_dirty = false;
                if total == 0 {
                    self.state.toast(ToastKind::Info, "没有匹配的邮件");
                }
            }
            Event::SyncProgress {
                folder,
                done,
                total,
            } => {
                self.state.sync_progress = Some(crate::state::SyncProgressView {
                    folder,
                    done,
                    total,
                });
            }
            Event::IndexProgress {
                account,
                indexed,
                total,
            } => {
                self.state.index_progress = Some(crate::state::IndexProgressView {
                    account,
                    indexed,
                    total,
                });
            }
            Event::IndexRebuilt { indexed } => {
                self.state
                    .toast(ToastKind::Success, format!("索引已重建，共 {indexed} 封"));
                self.state.messages_dirty = true;
            }
            Event::DraftSaved {
                id,
                synced_to_server,
            } => {
                let mut exit_after_save = false;
                let mut toast_text: Option<&str> = None;
                if let Dialog::Compose(compose) = &mut self.state.dialog {
                    if synced_to_server {
                        toast_text = Some("已保存到服务器草稿箱");
                    } else {
                        if compose.draft_id.is_none() {
                            compose.draft_id = Some(id);
                        }
                        compose.mark_saved();
                        toast_text = Some("草稿已保存");
                    }
                    if compose.exit_after_save && !synced_to_server {
                        exit_after_save = true;
                    }
                }
                if let Some(text) = toast_text {
                    self.state.toast(ToastKind::Success, text);
                }
                if exit_after_save {
                    self.state.dialog.close();
                    self.state.exit_requested = true;
                }
                self.state.drafts_dirty = true;
            }
            Event::DraftLoaded { draft } => {
                let compose = crate::state::ComposeState::from_draft(draft.account, &draft);
                self.state.dialog = Dialog::Compose(compose);
            }
            Event::SendCompleted {
                draft,
                archived,
                archive_error,
            } => {
                let matches = matches!(&self.state.dialog, Dialog::Compose(c) if c.draft_id == Some(draft) || c.draft_id.is_none());
                if matches {
                    self.state.dialog.close();
                }
                self.state.drafts_dirty = true;
                self.state.messages_dirty = true;
                if archived {
                    self.state.toast(ToastKind::Success, "邮件已发送");
                } else {
                    self.state.toast(
                        ToastKind::Warn,
                        format!(
                            "已发送，但未保存到已发送文件夹{}",
                            archive_error.map(|e| format!("：{e}")).unwrap_or_default()
                        ),
                    );
                }
            }
            Event::SendFailed { draft, reason } => {
                if let Dialog::Compose(compose) = &mut self.state.dialog {
                    if compose.draft_id.is_none() || compose.draft_id == Some(draft) {
                        compose.draft_id = Some(draft);
                    }
                    compose.status = crate::state::ComposeStatus::Editing;
                    compose.may_have_been_sent = true;
                    compose.last_failure = Some(reason.user_message());
                    compose.error = Some(reason.user_message());
                }
                self.state.toast(ToastKind::Error, reason.user_message());
                self.state.drafts_dirty = true;
            }
            Event::CacheCleared {
                account,
                freed_bytes,
            } => {
                self.state.toast(
                    ToastKind::Success,
                    format!("缓存已清理，释放 {}", human_bytes(freed_bytes)),
                );
                if let Some(account) = account {
                    if self.state.selected_account == Some(account) {
                        self.state.messages_dirty = true;
                    }
                } else {
                    self.state.messages_dirty = true;
                }
            }
            Event::DraftChanged { .. } | Event::DraftDeleted { .. } => {
                self.state.drafts_dirty = true;
            }
            Event::DraftSyncStateChanged {
                draft,
                state,
                error,
            } => {
                self.state.drafts_dirty = true;
                if let Some(error) = error {
                    self.state.toast(
                        ToastKind::Warn,
                        format!("草稿 {} 同步失败（{}）：{error}", draft.0, state.label()),
                    );
                }
            }
            Event::DraftConflictDetected {
                draft,
                conflict_copy,
            } => {
                self.state.drafts_dirty = true;
                self.state.toast(
                    ToastKind::Warn,
                    format!(
                        "草稿 {} 存在冲突，已保留两份（副本 {}）",
                        draft.0, conflict_copy.0
                    ),
                );
            }
            Event::FolderRemoved { folder } => {
                if self.state.selected_folder == Some(folder) {
                    self.state.clear_folder_selection();
                    self.state.messages.clear();
                }
                self.state.folders_dirty = true;
            }
            Event::CalendarsChanged { calendars } => {
                self.state.calendar.calendars = calendars;
                self.state.calendar.dirty = true;
            }
            Event::CalendarEventsChanged { .. } => {
                self.state.calendar.dirty = true;
            }
            Event::WeatherConfigChanged {
                key_present,
                api_host,
            } => {
                self.state.weather.key_present = key_present;
                self.state.weather.api_host = api_host.clone();
                self.state.weather.dirty = true;
                // 只有用户主动保存过才提示：启动时读回配置也会发这个事件。
                if self.state.weather.save_requested {
                    self.state.weather.save_requested = false;
                    self.state
                        .toast(ToastKind::Info, format!("天气配置已保存（{api_host}）"));
                }
            }
            Event::WeatherConnectionTested { ok, message } => {
                self.state.weather.testing = false;
                self.state.weather.test_result = Some((ok, message.clone()));
                let kind = if ok { ToastKind::Info } else { ToastKind::Warn };
                self.state.toast(kind, message);
            }
            Event::WeatherKeyStored { persisted } => {
                self.state.weather.key_present = true;
                self.state.weather.dirty = true;
                let message = if persisted {
                    "和风天气 API Key 已保存到本机配置"
                } else {
                    "API Key 仅在本次会话有效"
                };
                self.state.toast(ToastKind::Info, message);
            }
            Event::WeatherLocationCandidates {
                request_id,
                candidates,
            } => {
                // 只接受当前请求号的结果，旧的直接丢弃。
                if request_id == self.state.weather.search_request_id {
                    self.state.weather.candidates = candidates;
                }
            }
            Event::WeatherLocationsChanged => {
                self.state.weather.dirty = true;
            }
            Event::WeatherUpdated { location_id, .. } => {
                // 只结束**这个地点**的刷新状态：别的城市还在刷不算完成。
                self.state.weather.refreshing.remove(&location_id);
                // 错误提示也是按地点记的：清掉属于该地点的那条。
                if self.state.weather.error_location == Some(location_id) {
                    self.state.weather.error = None;
                    self.state.weather.error_location = None;
                }
                self.state.weather.dirty = true;
            }
            Event::WeatherFailed {
                location_id,
                message,
                has_cache,
            } => {
                if let Some(id) = location_id {
                    self.state.weather.refreshing.remove(&id);
                }
                self.state.weather.dirty = true;
                // 保存失败：不再等待「已保存」提示。
                self.state.weather.save_requested = false;
                self.state.weather.error = Some(if has_cache {
                    format!("{message}（显示的是缓存数据）")
                } else {
                    message.clone()
                });
                self.state.weather.error_location = location_id;
                self.state.toast(ToastKind::Warn, message);
            }
            // ---- AI ----
            Event::AiConversationsChanged => {
                self.state.ai_conversations_dirty = true;
            }
            Event::AiConversationCreated { conversation } => {
                // 新建完必须**切到新会话**，否则用户点「＋ 新对话」看到的还是
                // 上一轮的对话；`select_ai_conversation` 会同时置 `ai_messages_dirty`，
                // 新会话查出来是空列表（一帧空白是正常的：列表重拉是异步的）。
                self.state.ai_conversations_dirty = true;
                self.state.select_ai_conversation(Some(conversation));
            }
            Event::AiDailyBriefingStarted { conversation } => {
                // AI 主动开口：把主区切到 AI 页并打开这份简报，否则它只是
                // 会话列表里多出来的一行，用户根本不会注意到。
                apply_daily_briefing_event(&mut self.state, conversation);
            }
            Event::AiStreamStarted {
                conversation,
                message,
                trimmed_turns,
            } => {
                if self.state.ai.selected == Some(conversation) {
                    self.state.ai.on_stream_started(conversation, message);
                    if trimmed_turns > 0 {
                        self.state.toast(
                            ToastKind::Info,
                            format!("已省略较早的 {trimmed_turns} 轮对话"),
                        );
                    }
                }
                self.state.ai_messages_dirty = true;
            }
            Event::AiStreamDelta {
                conversation,
                seq,
                kind,
                segment,
                delta,
                ..
            } => {
                if self.state.ai.selected == Some(conversation) {
                    self.state
                        .ai
                        .on_delta(conversation, seq, kind, segment, &delta);
                }
            }
            Event::AiMessageCompleted {
                conversation,
                status,
                ..
            } => {
                if self.state.ai.selected == Some(conversation) {
                    self.state.ai.on_finished();
                    if status == me_core::ai::AiMessageStatus::Cancelled {
                        self.state.toast(ToastKind::Info, "已停止生成");
                    }
                }
                self.state.ai_messages_dirty = true;
                self.state.ai_conversations_dirty = true;
                // 只报「正常完成」：失败与用户主动停止在界面上已经有提示，
                // 再弹系统通知只是噪音。
                if status == me_core::ai::AiMessageStatus::Complete {
                    let title = self
                        .state
                        .ai
                        .conversations
                        .iter()
                        .find(|item| item.id == conversation)
                        .map(|item| item.title.clone())
                        .unwrap_or_else(|| "新对话".to_string());
                    self.notify(
                        me_core::NotificationKind::AiReply,
                        "AI 已回复",
                        &me_core::truncate_chars(&title, 40),
                    );
                }
            }
            Event::AiStreamFailed {
                conversation,
                error_text,
                retryable,
                ..
            } => {
                if self.state.ai.selected == Some(conversation) {
                    self.state.ai.on_finished();
                }
                self.state.ai_messages_dirty = true;
                let suffix = if retryable { "（可重试）" } else { "" };
                self.state
                    .toast(ToastKind::Warn, format!("{error_text}{suffix}"));
            }
            Event::AiPlanUpdated {
                conversation, plan, ..
            } => {
                self.state.ai.apply_plan(conversation, plan);
            }
            Event::AiPlanStepAttempt { .. } => {
                // 尝试角标由清单条自己算（attempts 就在 plan 里），不需要单独处理。
            }
            Event::AiPlanSelfCheck { .. } => {
                // 自检结论落在正文里（引擎裁剪后写进最终答复），这里不重复展示。
            }
            Event::AiPlanReplanned { .. } => {
                // 重列后的清单由随后的 AiPlanUpdated 带过来。
            }
            Event::AiPlanFinished { .. } => {
                // 收尾状态由落库的那条消息承载。
            }
            Event::AiToolStarted {
                call_id,
                tool,
                motive,
                motive_source,
                ..
            } => {
                // 事件本来就带动机，直接搬进 live_tool：工具跑着的时候
                // 用户就能看到「为什么调它」，不用等完成事件。
                self.state.ai.on_tool_started(views::ai::LiveTool {
                    call_id,
                    tool,
                    motive,
                    motive_source,
                });
            }
            Event::AiToolWeatherResult { .. } => {
                // 天气卡片由天气页负责；AI 页只保留文字摘要。
            }
            Event::AiToolCompleted {
                call_id,
                tool,
                status,
                summary,
                duration_ms,
                motive,
                motive_source,
                step_id,
                attempt,
                ..
            } => {
                self.state.ai.on_tool_finished(&call_id);
                let trace_cards = self
                    .state
                    .ai
                    .cards_by_call
                    .remove(&call_id)
                    .unwrap_or_default();
                self.state.ai.activity.push(me_core::ai::AiToolTrace {
                    call_id,
                    tool,
                    status,
                    summary,
                    duration_ms,
                    args: None,
                    motive,
                    motive_source,
                    step_id,
                    attempt,
                    cards: trace_cards,
                    // 实时活动条只用于显示「正在做什么」，不参与引用校验：
                    // 校验用的是**落库时**me-sync 写进消息的那份 trace。
                    kb_refs: Vec::new(),
                });
            }
            Event::AiToolEmailResults {
                conversation,
                call_id,
                cards,
                ..
            } => {
                if self.state.ai.selected == Some(conversation) {
                    // 命中理由随 trace 走；先按 call_id 暂存，等 Completed 到达再挂上。
                    self.state.ai.cards_by_call.insert(call_id, cards.clone());
                    let mut built = Vec::new();
                    let mut summaries = Vec::new();
                    for card in cards {
                        if let Ok(Some(message)) = self.repo.get_message_readonly(card.message) {
                            // reader 打开邮件时会先找 state.messages，找不到再回退到
                            // card_messages。AI 检索到的邮件常常不在当前列表里，
                            // 这份摘要不存下来，「打开邮件」点了就会立刻关窗。
                            summaries.push(message.clone());
                            built.push(views::ai::AiCard {
                                message: card.message,
                                subject: message.subject.unwrap_or_else(|| "(无主题)".to_string()),
                                snippet: message.snippet.unwrap_or_default(),
                            });
                        }
                    }
                    self.state.ai.cards = built;
                    self.state.ai.card_messages = summaries;
                }
            }
            Event::AiMusicCommand {
                call_id,
                op: music_op,
                ..
            } => {
                self.begin_ai_music(call_id, music_op);
            }
            Event::AiToolCalendarCreated { event, .. } => {
                self.state.ai.last_calendar_event = Some(event);
            }
            Event::AiToolCalendarDeletePending {
                conversation,
                event,
                title,
                start_utc,
                ..
            } => {
                if self.state.ai.selected == Some(conversation) {
                    self.state.ai.pending_delete = Some(crate::views::ai::PendingDelete {
                        event,
                        title,
                        start_utc,
                    });
                }
            }
            Event::AiEntitiesChanged => {
                self.state.ai_entities_dirty = true;
            }
            Event::MailProposalsChanged => {
                self.state.mail_proposals_dirty = true;
                self.state.mail_proposal_busy = false;
            }
            Event::MailProposalResolved {
                accepted,
                title,
                already_exists,
                ..
            } => {
                self.state.mail_proposals_dirty = true;
                self.state.mail_proposal_busy = false;
                if accepted {
                    let text = if already_exists {
                        format!(
                            "日历里已有相同日程：{}",
                            me_core::truncate_chars(&title, 30)
                        )
                    } else {
                        format!("已添加到日程：{}", me_core::truncate_chars(&title, 30))
                    };
                    self.state.toast(ToastKind::Success, text);
                } else {
                    self.state.toast(
                        ToastKind::Info,
                        format!("已忽略建议：{}", me_core::truncate_chars(&title, 30)),
                    );
                }
            }
            Event::AiConfigChanged {
                models,
                active,
                privacy_ack_anthropic,
                privacy_ack_openai,
                entity_count,
            } => {
                self.state.ai.apply_config(
                    models,
                    active,
                    (privacy_ack_anthropic, privacy_ack_openai),
                    entity_count,
                );
                // 快照到了说明「有哪些模型、确认没确认隐私」已经确定，这是问
                // 「今天要不要发晨间简报」的唯一合适时机：早于它，后端还没有
                // 模型档案，只能静默跳过。
                //
                // 没有模型时不问（也不置位）：用户在这次运行里补上模型后，
                // 下一份快照会再把这次问出来。
                if !self.daily_briefing_requested && !self.state.ai.models.is_empty() {
                    self.daily_briefing_requested = true;
                    self.backend.send(Command::GenerateDailyAiBriefing);
                }
            }
            Event::AiConnectionTested { ok, detail, .. } => {
                let text = detail.unwrap_or_default();
                self.state.ai.test_result = Some((ok, text.clone()));
                let kind = if ok { ToastKind::Info } else { ToastKind::Warn };
                if !text.is_empty() {
                    self.state.toast(kind, text);
                }
            }
            Event::KnowledgeChanged { stats } => {
                let capacity_changed =
                    self.state.knowledge.stats.mail_capacity != stats.mail_capacity;
                self.state.knowledge.stats = stats;
                self.state.knowledge.dirty = true;
                if capacity_changed {
                    // 容量变了，导入中的条目也要重新算配额提示。
                    self.state.knowledge.dirty = true;
                }
            }
            Event::KnowledgeProgress {
                doc,
                stage,
                done,
                total,
            } => {
                // 只给「正在看的那一份」画进度；否则几千条进度会把界面刷成噪音。
                if self.state.knowledge.selected == Some(doc) {
                    self.state.knowledge.progress = Some((stage, done, total));
                }
            }
            Event::KnowledgeDocFailed {
                doc,
                message,
                stage,
            } => {
                self.state.knowledge.progress = None;
                self.state.toast(
                    ToastKind::Error,
                    format!("知识库索引失败（{}）：{message}", stage.label()),
                );
                if self.state.knowledge.selected == Some(doc) {
                    self.state.knowledge.dirty = true;
                }
            }
            Event::KnowledgeDocSkipped { doc, reason } => {
                self.state.knowledge.progress = None;
                // 「跳过」是正常结果，用 Info 而不是 Warn：空模板、纯通知邮件都走这里。
                self.state
                    .toast(ToastKind::Info, format!("未索引：{}", reason.label()));
                if self.state.knowledge.selected == Some(doc) {
                    self.state.knowledge.dirty = true;
                }
            }
            Event::KnowledgeDeleteRequested { doc, title, chunks } => {
                self.state.knowledge.pending_delete = Some((doc, title, chunks));
            }
            Event::KnowledgeFileProbed {
                path,
                kind,
                bytes,
                pages,
                batches,
                tokens_low,
                tokens_high,
                cost_usd,
                blocked,
            } => {
                views::knowledge::on_probed(
                    &mut self.state,
                    views::knowledge::ProbeView {
                        path,
                        kind,
                        bytes,
                        pages,
                        batches,
                        tokens_low,
                        tokens_high,
                        cost_usd,
                        blocked,
                    },
                );
            }
            Event::KnowledgeSearchResults {
                hits, mode, error, ..
            } => {
                self.state.knowledge.searching = false;
                self.state.knowledge.hits = hits;
                self.state.knowledge.search_mode = mode;
                self.state.knowledge.search_error = error;
            }
            Event::EmbedModelDownloadProgress { done, total } => {
                self.state.knowledge.download = Some((done, total));
            }
            Event::EmbedModelReady { model, dim } => {
                self.state.knowledge.download = None;
                self.state.knowledge.settings.embed_model = Some(model.clone());
                self.state.knowledge.settings.embed_declined = false;
                self.state.toast(
                    ToastKind::Success,
                    format!("嵌入模型已就绪：{model}（{dim} 维）"),
                );
                self.state.knowledge.dirty = true;
            }
            Event::EmbedModelFailed { message } => {
                self.state.knowledge.download = None;
                self.state
                    .toast(ToastKind::Error, format!("模型下载失败：{message}"));
            }
            Event::CalendarReminder {
                summary,
                start_utc,
                minutes_before,
                ..
            } => {
                let when = views::calendar::local_from_utc(start_utc);
                let lead = if minutes_before == 0 {
                    "现在开始".to_string()
                } else {
                    format!("{minutes_before} 分钟后开始")
                };
                self.state.toast(
                    ToastKind::Info,
                    format!("{summary}：{} {lead}", when.format("%H:%M")),
                );
            }
            Event::Error { scope, message } => {
                self.state.last_error = Some(UiError {
                    scope,
                    message: message.clone(),
                    detail: None,
                });
                self.state.toast(ToastKind::Error, message);
                if let Dialog::AccountEditor(editor) = &mut self.state.dialog {
                    editor.busy = false;
                    editor.error = Some(
                        self.state
                            .last_error
                            .as_ref()
                            .map(|e| e.message.clone())
                            .unwrap_or_default(),
                    );
                } else if let Dialog::Compose(compose) = &mut self.state.dialog {
                    compose.status = crate::state::ComposeStatus::Editing;
                }
            }
        }
    }

    fn report_error(&mut self, scope: ErrorScope, err: CoreError) {
        let message = err.user_message();
        self.state.last_error = Some(UiError {
            scope,
            message: message.clone(),
            detail: Some(err.to_string()),
        });
        self.state.toast(ToastKind::Error, message);
    }

    // -----------------------------------------------------------------------
    // 命令
    // -----------------------------------------------------------------------

    pub fn submit(&mut self, command: Command) {
        if !self.backend.send(command) {
            self.state
                .toast(ToastKind::Error, "后端已停止，无法执行操作");
        }
    }

    fn dispatch(&mut self, commands: Vec<Command>) {
        for command in commands {
            self.submit(command);
        }
    }

    fn apply_theme(&mut self, ctx: &egui::Context) {
        if self.applied_theme == Some(self.state.theme) {
            return;
        }
        self.applied_theme = Some(self.state.theme);
        match self.state.theme {
            ThemeMode::Light => ctx.set_visuals(egui::Visuals::light()),
            ThemeMode::Dark => ctx.set_visuals(egui::Visuals::dark()),
            ThemeMode::System => {
                // eframe 默认跟随系统；System 下不覆盖。
            }
        }
    }
}

fn cursor_of(message: &me_core::MessageSummary) -> (i64, i64) {
    (message.date.unwrap_or(0), message.id.0)
}

pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

impl<R: ReadOnlyRepo + Clone + 'static> eframe::App for MyEmailApp<R> {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 0. 记下窗口是否在前台：系统通知只在后台发，而通知的判定发生在
        // 下面的事件循环里（`handle_event` 拿不到 `ctx`）。
        //
        // **最小化必须算「不在前台」**：Windows 上最小化不一定把 `focused`
        // 变成 false，只看 `focused` 会让「挂到后台收邮件」永远不弹通知。
        let now_focused = ctx.input(|input| {
            let viewport = input.viewport();
            let focused = viewport.focused.unwrap_or(input.focused);
            let minimized = viewport.minimized.unwrap_or(false);
            focused && !minimized
        });
        if now_focused != self.focused {
            // 只在**变化时**记一条：这条日志是排查「明明是后台却没弹通知」的
            // 唯一依据——它证明窗口状态到底有没有被识别出来。
            tracing::info!(focused = now_focused, "窗口前台状态变化");
            self.focused = now_focused;
        }

        // 0. 第二个实例请求激活：把已有窗口带到前台。
        if self.activation.swap(false, Ordering::Relaxed) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }

        // 1. 抽取事件，每帧上限 256 条。
        let mut processed = 0;
        while processed < MAX_EVENTS_PER_FRAME {
            match self.backend.try_recv() {
                Some(event) => {
                    self.handle_event(event);
                    processed += 1;
                }
                None => break,
            }
        }
        let has_pending_events = processed == MAX_EVENTS_PER_FRAME;

        // 1b. 回收后台 HTML 渲染结果；旧 generation 直接丢弃。
        while let Some(result) = self.html.try_recv() {
            let current = self.state.html_job.is_some_and(|job| {
                job.message == result.message && job.generation == result.generation
            });
            if !current {
                continue;
            }
            self.state.html_job = None;
            if let Err(err) = &result.result {
                self.state.toast(
                    ToastKind::Warn,
                    format!("富文本渲染失败，已回退到简化视图：{err}"),
                );
            }
            self.state.html_rendered = Some(result);
        }

        // 2. 懒加载脏视图。
        if self.state.folders_dirty {
            self.refresh_folders();
        }
        if self.state.messages_dirty {
            self.refresh_messages();
        }
        if self.state.drafts_dirty {
            self.refresh_drafts();
        }
        // 日历按需刷新：只有停在日历页时才查库，避免非日历用户白付查询成本。
        if self.state.page == Page::Calendar && self.state.calendar.dirty {
            self.refresh_calendar();
        }
        // 天气同理：停在天气页才查库；缓存过期时自动刷新一次。
        if self.state.page == Page::Weather && self.state.weather.dirty {
            self.refresh_weather();
        }
        // AI 同理：停在 AI 页才查库。
        if self.state.page == Page::AiChat {
            if self.state.ai_conversations_dirty {
                self.refresh_ai_conversations();
            }
            if self.state.ai_messages_dirty {
                self.refresh_ai_messages();
            }
            if self.state.ai_entities_dirty {
                self.refresh_ai_entities();
            }
        }
        if self.state.mail_proposals_dirty {
            self.refresh_mail_proposals();
        }
        if let Some(doc) = self.state.pending_kb_doc.take() {
            // AI 回答里的 `[kb:N]` chip 点出来：切到知识库并打开详情。
            views::switch_page(&mut self.state, Page::Knowledge);
            self.state.knowledge.selected = Some(doc);
            self.state.knowledge.chunk_page = 0;
            self.state.knowledge.dirty = true;
        }
        if self.state.page == Page::Knowledge && self.state.knowledge.dirty {
            self.refresh_knowledge();
        }
        if let Some(event) = self.state.calendar.pending_open.take() {
            self.open_calendar_event(event);
        }
        // 联系人补全：**只在撰写窗口开着时**查。
        // 联系人表很小（几十到几百行），前缀查询走 `ux_contacts_normalized`，
        // 但没必要在没开撰写窗口时付这个成本。
        self.refresh_contact_suggestions();
        self.state.prune_toasts();
        self.apply_theme(ctx);

        // 2a. 音乐：惰性启动音频线程、回收状态、必要时请求重绘。
        self.poll_music(ctx);

        // 2b. 页面快捷键：Ctrl+1..5。输入控件聚焦时不抢键。
        if !ctx.wants_keyboard_input() {
            // 顶栏顺序 = 编号顺序；插入 AI 后音乐/账户/设置各后移一位。
            let shortcuts = [
                (egui::Key::Num1, Page::Mail),
                (egui::Key::Num2, Page::Calendar),
                (egui::Key::Num3, Page::Weather),
                (egui::Key::Num4, Page::AiChat),
                (egui::Key::Num5, Page::Music),
                (egui::Key::Num6, Page::Accounts),
                (egui::Key::Num7, Page::Settings),
            ];
            for (key, page) in shortcuts {
                if ctx.input(|i| i.modifiers.command && i.key_pressed(key)) {
                    views::switch_page(&mut self.state, page);
                }
            }
        }

        // 3. 渲染。
        let mut commands: Vec<Command> = Vec::new();
        views::top_bar(&mut self.state, &mut commands, ctx);

        if matches!(
            self.state.page,
            Page::Mail | Page::Calendar | Page::Weather | Page::AiChat | Page::Music
        ) {
            views::folder_sidebar(&mut self.state, &mut commands, ctx);
        }
        if self.state.page == Page::Mail
            && self.state.messages_has_more
            && !self.state.search.active
        {
            // 列表滚动到底时加载下一页。
            if ctx.input(|i| i.key_pressed(egui::Key::End)) {
                self.load_more_messages();
            }
        }

        egui::CentralPanel::default().show(ctx, |ui| match self.state.page {
            Page::Mail => views::mailbox::show(&mut self.state, &mut commands, ui),
            Page::Calendar => views::calendar::show(&mut self.state, &mut commands, ui),
            Page::Weather => views::weather::show(&mut self.state, &mut commands, ui),
            Page::AiChat => views::ai::show(&mut self.state, &mut commands, ui),
            Page::Music => views::music::show(&mut self.state, &mut commands, ui),
            Page::Knowledge => views::knowledge::show(&mut self.state, &mut commands, ui),
            Page::Accounts => views::accounts::show(&mut self.state, &mut commands, ui),
            Page::Settings => views::settings::show(
                &mut self.state,
                &mut commands,
                self.cache_dir.as_deref(),
                ui,
            ),
        });

        if self.state.reader_open && self.state.selected_message.is_some() {
            views::reader::show_window(
                &mut self.state,
                &mut commands,
                &self.images,
                &self.html,
                ctx,
            );
        }
        views::accounts::show_editor(&mut self.state, &mut commands, ctx);
        views::compose::show_window(&mut self.state, &mut commands, ctx);
        views::mailbox::show_save_search_dialog(&mut self.state, &mut commands, ctx);
        if self.state.page == Page::Calendar {
            views::calendar::show_editor(&mut self.state, &mut commands, ctx);
        }
        views::calendar::new_calendar_dialog(&mut self.state, &mut commands, ctx);
        views::dialogs::show(&mut self.state, &mut commands, ctx);
        // 邮件助理的确认弹窗与页面无关：不管停在哪一页都浮在最上面。
        views::assistant::show(&mut self.state, &mut commands, ctx);
        // AI 设置是弹窗：只在 AI 页渲染，切走后自动收掉。
        if self.state.page == Page::AiChat {
            views::ai::settings_modal(&mut self.state, &mut commands, ctx);
        }
        // 导入确认（总确认 + 预估）与删除确认：与页面无关，收事件就该弹。
        views::knowledge::modals(&mut self.state, &mut commands, ctx);
        views::toasts(&mut self.state, ctx);

        // 4. 分发命令。
        if self.state.load_more_requested {
            self.state.load_more_requested = false;
            self.load_more_messages();
        }
        // 天气：缓存缺失或过期时自动刷新一次（内部有 60 秒节流）。
        self.maybe_auto_refresh_weather(&mut commands);

        self.dispatch(commands);
        self.flush_music_commands();

        // 5. 有剩余事件时请求下一帧。
        if has_pending_events {
            ctx.request_repaint();
        }
        if self.state.sync_progress.is_some() || self.state.index_progress.is_some() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        if self.state.exit_requested {
            self.state.exit_requested = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

/// 把音频线程的事件并入 UI 状态。
///
/// 抽成自由函数是为了能直接测：这些分支里最容易错的是「拖动进度条时不能被
/// 250ms 的状态回传覆盖」。
fn apply_audio_event(state: &mut UiState, event: AudioEvent) {
    match event {
        AudioEvent::Playlist {
            tracks,
            skipped,
            truncated,
        } => {
            state.music.tracks = tracks;
            state.music.skipped = skipped;
            state.music.truncated = truncated;
            state.music.scanning = false;
            state.music.current = None;
            state.music.position_ms = 0;
            state.music.duration_ms = None;
            // 换目录等于换队列：上一首的标签/封面必须一起清掉。
            state.music.now_playing = None;
            state.music.cover_texture = None;
            state.music.analyzer.reset();
            // 旧命中集合里的索引在新曲库里指别的歌。先置 `None` 再重算，
            // 是为了绕过 `apply_search` 的去抖——即使新旧集合「看起来一样」，
            // 也必须把新作用域强制送回音频线程。
            state.music.matches = None;
            state.music.apply_search();
        }
        AudioEvent::TrackInfo(list) => {
            for info in list {
                let Some(track) = state.music.tracks.get_mut(info.index) else {
                    continue;
                };
                if info.duration_ms.is_some() {
                    track.duration_ms = info.duration_ms;
                }
                // 标签优先于文件名推断：有标签就覆盖，没有就保留推断值。
                if info.tag_title.is_some() {
                    track.tag_title = info.tag_title;
                }
                if info.artist.is_some() {
                    track.artist = info.artist;
                }
            }
            // 歌手/标题补齐后，搜索歌手才可能命中——重算一次（命中集合没变就不会下发）。
            state.music.apply_search();
        }
        AudioEvent::State(snapshot) => {
            state.music.playing = snapshot.playing;
            state.music.current = snapshot.current;
            state.music.duration_ms = snapshot.duration_ms;
            state.music.scanning = snapshot.scanning;
            state.music.error = snapshot.error;
            if state.music.scrubbing.is_none() {
                state.music.position_ms = snapshot.position_ms;
            }
            state.music.order = snapshot.order;
        }
        AudioEvent::Error(message) => {
            state.toast(ToastKind::Warn, message);
        }
        AudioEvent::DeviceError(message) => {
            state.music.device_error = Some(message.clone());
            state.toast(ToastKind::Warn, message);
        }
        AudioEvent::NowPlaying(info) => {
            // 纹理在视图里按需创建（那里才有 `egui::Context`），这里只落数据。
            let stale = state
                .music
                .cover_texture
                .as_ref()
                .is_some_and(|(key, _)| *key != info.path);
            if stale {
                state.music.cover_texture = None;
            }
            state.music.now_playing = Some(info);
            state.music.analyzer.reset();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::playlist::Track;
    use std::path::PathBuf;

    fn track(title: &str) -> Track {
        Track {
            path: PathBuf::from(format!("C:/m/{title}.mp3")),
            title: title.to_string(),
            tag_title: None,
            artist: None,
            duration_ms: None,
        }
    }

    fn snapshot(position_ms: u64) -> crate::audio::AudioState {
        crate::audio::AudioState {
            current: Some(0),
            playing: true,
            position_ms,
            duration_ms: Some(120_000),
            order: MusicOrder::Sequential,
            error: None,
            scanning: false,
        }
    }

    #[test]
    fn state_event_updates_position_while_not_scrubbing() {
        let mut state = UiState::default();
        apply_audio_event(&mut state, AudioEvent::State(snapshot(5_000)));
        assert_eq!(state.music.position_ms, 5_000);
        assert!(state.music.playing);
    }

    #[test]
    fn state_event_does_not_override_scrubbing_position() {
        let mut state = UiState::default();
        state.music.position_ms = 1_000;
        state.music.scrubbing = Some(42_000);
        apply_audio_event(&mut state, AudioEvent::State(snapshot(9_000)));
        assert_eq!(
            state.music.position_ms, 1_000,
            "拖动期间不能用回传覆盖本地位置"
        );
        assert_eq!(state.music.display_position_ms(), 42_000);
    }

    #[test]
    fn playlist_event_resets_selection_and_scanning() {
        let mut state = UiState::default();
        state.music.scanning = true;
        state.music.current = Some(3);
        state.music.tracks = vec![track("old")];
        apply_audio_event(
            &mut state,
            AudioEvent::Playlist {
                tracks: vec![track("a"), track("b")],
                skipped: 2,
                truncated: true,
            },
        );
        assert_eq!(state.music.tracks.len(), 2);
        assert_eq!(state.music.current, None, "换目录后旧索引必须作废");
        assert_eq!(state.music.position_ms, 0);
        assert!(!state.music.scanning);
        assert_eq!(state.music.skipped, 2);
        assert!(state.music.truncated);
    }

    #[test]
    fn duration_event_fills_matching_track_only() {
        let mut state = UiState::default();
        state.music.tracks = vec![track("a"), track("b")];
        apply_audio_event(
            &mut state,
            AudioEvent::TrackInfo(vec![
                crate::audio::playlist::TrackInfo {
                    index: 1,
                    duration_ms: Some(90_000),
                    tag_title: None,
                    artist: None,
                },
                crate::audio::playlist::TrackInfo {
                    index: 9,
                    duration_ms: Some(1),
                    tag_title: None,
                    artist: None,
                },
            ]),
        );
        assert_eq!(state.music.tracks[0].duration_ms, None);
        assert_eq!(state.music.tracks[1].duration_ms, Some(90_000));
    }

    fn scope_commands(state: &UiState) -> Vec<Option<Vec<usize>>> {
        state
            .music
            .pending
            .iter()
            .filter_map(|command| match command {
                crate::audio::AudioCommand::SetScope(scope) => Some(scope.clone()),
                _ => None,
            })
            .collect()
    }

    /// 换曲库（重扫 / 换目录）后，旧的命中集合在新曲库里指别的歌，必须重算并重发。
    #[test]
    fn playlist_event_recomputes_and_resends_the_search_scope() {
        let mut state = UiState::default();
        state.music.tracks = vec![track("a"), track("b"), track("bee")];
        state.music.search_query = "e".into();
        state.music.apply_search();
        assert_eq!(state.music.matches.as_deref(), Some(&[2][..]));
        state.music.pending.clear();

        // 新曲库只剩两首，命中集合「恰好」还是 [0] —— 也**必须**重发，
        // 因为索引的含义已经换了。
        state.music.matches = Some(vec![0]);
        apply_audio_event(
            &mut state,
            AudioEvent::Playlist {
                tracks: vec![track("a"), track("bee")],
                skipped: 0,
                truncated: false,
            },
        );
        assert_eq!(state.music.matches.as_deref(), Some(&[1][..]));
        assert_eq!(
            scope_commands(&state),
            vec![Some(vec![1])],
            "新作用域必须送回音频线程"
        );
    }

    /// 标签补齐后，按歌手搜才可能命中——补齐事件要触发一次重算。
    #[test]
    fn track_info_fills_artist_and_refreshes_artist_search() {
        let mut state = UiState::default();
        state.music.tracks = vec![track("a"), track("b")];
        state.music.search_field = crate::audio::playlist::MatchField::Artist;
        state.music.search_query = "周杰伦".into();
        state.music.apply_search();
        assert_eq!(
            state.music.matches.as_deref(),
            Some(&[][..]),
            "补齐前谁都没有歌手"
        );
        state.music.pending.clear();

        apply_audio_event(
            &mut state,
            AudioEvent::TrackInfo(vec![crate::audio::playlist::TrackInfo {
                index: 1,
                duration_ms: Some(1_000),
                tag_title: Some("标签标题".into()),
                artist: Some("周杰伦".into()),
            }]),
        );

        assert_eq!(state.music.tracks[1].duration_ms, Some(1_000));
        assert_eq!(state.music.tracks[1].artist.as_deref(), Some("周杰伦"));
        assert_eq!(
            state.music.tracks[1].label(),
            "标签标题",
            "标签优先于文件名"
        );
        assert_eq!(state.music.matches.as_deref(), Some(&[1][..]));
        assert_eq!(scope_commands(&state), vec![Some(vec![1])]);
    }

    #[test]
    fn device_error_is_recorded_without_losing_list() {
        let mut state = UiState::default();
        state.music.tracks = vec![track("a")];
        apply_audio_event(
            &mut state,
            AudioEvent::DeviceError("没有可用的音频设备".into()),
        );
        assert_eq!(
            state.music.device_error.as_deref(),
            Some("没有可用的音频设备")
        );
        assert_eq!(state.music.tracks.len(), 1, "设备错误不清空已加载的列表");
    }

    /// AI 主动开口（每日晨间简报）时，界面必须**切到 AI 页并打开那份会话**。
    ///
    /// 只建会话不切页的话，简报就只是会话列表里多出来的一行——用户没点进去
    /// 就当它没发生，等于白做。
    #[test]
    fn daily_briefing_event_opens_the_briefing_conversation() {
        let mut state = UiState {
            page: Page::Mail,
            ..Default::default()
        };
        apply_daily_briefing_event(&mut state, me_core::ai::AiConversationId(7));
        assert_eq!(state.page, Page::AiChat, "主区要切到 AI 页");
        assert_eq!(
            state.ai.selected,
            Some(me_core::ai::AiConversationId(7)),
            "要打开这份简报会话"
        );
        assert!(state.ai_conversations_dirty, "会话列表要重拉");
        assert!(state.ai_messages_dirty, "消息要重拉");
    }

    // -----------------------------------------------------------------------
    // 新邮件通知的判定
    // -----------------------------------------------------------------------

    fn folder(id: i64, account: i64, role: me_core::FolderRole) -> me_core::Folder {
        me_core::Folder {
            id: me_core::FolderId(id),
            account: me_core::AccountId(account),
            name: format!("folder-{id}"),
            delimiter: Some('/'),
            role,
            uid_validity: 1,
            last_uid: 1,
            deleted_on_server: false,
        }
    }

    fn mail(id: i64, folder_id: i64, subject: &str, seen: bool) -> me_core::MessageSummary {
        me_core::MessageSummary {
            id: me_core::MessageId(id),
            account: me_core::AccountId(1),
            folder: me_core::FolderId(folder_id),
            uid: Some(id as u32),
            message_id: None,
            subject: Some(subject.to_string()),
            from: Some(me_core::Address::new(
                Some("AAA建材王哥".to_string()),
                "sender@example.com",
            )),
            to: Vec::new(),
            cc: Vec::new(),
            date: Some(id),
            date_source: me_core::DateSource::Header,
            size: None,
            flags: if seen {
                me_core::Flags::SEEN
            } else {
                me_core::Flags::NONE
            },
            snippet: None,
            has_attachment: false,
            body_cached: false,
            in_reply_to: None,
            references: Vec::new(),
        }
    }

    fn folders_with_inbox() -> std::collections::BTreeMap<me_core::AccountId, Vec<me_core::Folder>>
    {
        let mut folders = std::collections::BTreeMap::new();
        folders.insert(
            me_core::AccountId(1),
            vec![
                folder(2, 1, me_core::FolderRole::Inbox),
                folder(3, 1, me_core::FolderRole::Sent),
            ],
        );
        folders
    }

    #[test]
    fn new_mail_toast_names_the_sender_and_subject() {
        let folders = folders_with_inbox();
        let toast = new_mail_toast(
            &folders,
            me_core::FolderId(2),
            &[mail(1, 2, "季度复盘", false)],
        );
        let (title, body) = toast.expect("收件箱里的未读邮件必须通知");
        assert_eq!(title, "新邮件");
        assert_eq!(body, "AAA建材王哥 · 季度复盘");
    }

    #[test]
    fn new_mail_toast_counts_batches() {
        let folders = folders_with_inbox();
        let toast = new_mail_toast(
            &folders,
            me_core::FolderId(2),
            &[mail(1, 2, "a", false), mail(2, 2, "b", false)],
        );
        assert_eq!(toast.unwrap().1, "2 封新邮件");
    }

    /// 非收件箱（已发送 / 废件箱）不通知。
    #[test]
    fn new_mail_toast_ignores_non_inbox() {
        let folders = folders_with_inbox();
        assert!(
            new_mail_toast(&folders, me_core::FolderId(3), &[mail(1, 3, "回复", false)]).is_none()
        );
    }

    /// 目录还没加载（首次同步）时 `folders` 是空的——不能把它当成收件箱。
    #[test]
    fn new_mail_toast_requires_known_folder() {
        let empty = std::collections::BTreeMap::new();
        assert!(new_mail_toast(&empty, me_core::FolderId(2), &[mail(1, 2, "x", false)]).is_none());
    }

    /// 全是已读说明是补拉历史，不是新到。
    #[test]
    fn new_mail_toast_skips_seen_only_batches() {
        let folders = folders_with_inbox();
        assert!(
            new_mail_toast(&folders, me_core::FolderId(2), &[mail(1, 2, "旧信", true)]).is_none()
        );
        // 混着来时按未读算，已读那封不进数量。
        let toast = new_mail_toast(
            &folders,
            me_core::FolderId(2),
            &[mail(1, 2, "旧信", true), mail(2, 2, "新信", false)],
        );
        assert_eq!(toast.unwrap().1, "AAA建材王哥 · 新信");
    }
}
