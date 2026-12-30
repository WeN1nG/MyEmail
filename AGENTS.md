# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## 项目概览

MyEmail 是 Rust + egui/eframe 的原生桌面邮件客户端：多账户 IMAP 收信、SMTP 发信、SQLite 全量摘要 + 文件正文缓存、FTS5 离线全文检索。**v0.1~v0.4 已闭环**；当前为 **v0.6（0.6.0）**：schema **v11**，在 v0.4 的「邮件 + 日历 / 天气 / AI / 音乐 + 搜索语法 / 批量多选 / 统一收件箱 / 会话线程」之上，**新增本地知识库**（本地嵌入 + BM25/向量混合检索、六个 AI 工具、知识库页面）、补齐**系统通知**（v0.5 批 8），并加入**邮件助理**（AI 阅读新邮件 → 提出待确认的「新增 / 修改 / 删除日程」提议 → 弹窗确认后写入日历）与**智能分析提示**（新邮件到达后 AI 合并总结成一条系统通知，不写会话、不落库；**与邮件助理合并为同一次模型分析**，两个开关仍独立）。v0.4 的五项能力详见 [doc/0.4.0发布说明.md](doc/0.4.0发布说明.md)，v0.5 详见 [doc/0.5.0发布说明.md](doc/0.5.0发布说明.md)，v0.6 详见 [doc/0.6.0发布说明.md](doc/0.6.0发布说明.md)。
自动化测试 **1151 passed / 10 ignored**（`cargo test --workspace` 实测）；`cargo fmt --check` / `cargo clippy -D warnings` 通过。**已验收**真实天气 API Key、真实 AI Key（两种协议）、真机音频、QQ IMAP 后台收信与系统通知（切到别的窗口后 1 分钟内同步到新邮件并弹通知，2026-11-17）、**本地知识库的混合检索**（真实嵌入模型 + 20 条评测集，`Hit@8 = 20/20`，2026-11-18）；**尚未验收**真实 Gmail/Outlook 的 OAuth 与 IDLE、Docker GreenMail E2E、多账户真实环境的批量删除联调、**PDF/PPT 的模型切块**（需要支持文档输入的多模态模型）、**邮件助理修改 / 删除日程的真机模型链路**（新增日程已真机验收，修改 / 删除目前 mock 覆盖）——见 [doc/0.6.0发布说明.md](doc/0.6.0发布说明.md) §验证状态。

**仍未交付的项**（写代码前先看，别当成已实现）：`.ics` 导入导出与邮件 `text/calendar` 邀请导入、日历「仅此次」编辑界面、四个模块的 `feature_*` 开关接线（`FEATURE_CALENDAR` / `FEATURE_AI` 只有常量、无读取方）、AI 会话滚动分页（当前固定拉 100 条）、阅读页的线程侧栏、线程头的服务器重拉（没打开过的历史邮件无法成串）、联系人手动编辑 / 导入、批量「移动到文件夹」、**PDF/PPT 的模型切块**（v0.5 已实现，但需要支持文档输入的模型——`AiModel.pdf_input` 能力位，默认只有 Anthropic 档案为真）、知识库的「重建索引」在 UI 上的完整交互（后端命令已通）。

**系统通知（v0.5 批 8 + 2026-12-30 变更）**：`NotificationKind::WIRED` 为**两类**——连续同步失败 / AI 回复完成；另有 `NotificationKind::SmartSummary`（智能分析提示）已接线但不进 `WIRED`（总开关在 AI 区 `meta.ai_smart_summary`，通知区不重复摆开关；不冷却但同样受前台抑制）。**旧的 `NotificationKind::NewMail` 及 `new_mail_toast` / `notify_new_mail` 已移除**（2026-12-30）：新邮件到达改由智能分析提示在正文就绪后合并总结并弹一条系统通知。实现分布在 `me-core/src/notify.rs`（类别与开关）与 `me-app/src/notify.rs`（节流 + 平台调用），触发点在 `me-app/src/app.rs` 的 `handle_event`。**知识库索引完成 / 嵌入模型下载完成两类只定义了枚举与 `meta` 键，触发点要等批 4 / 批 7 接上**——设置页因此只画 `NotificationKind::WIRED`。点击通知不跳转（`notify-rust` 在 Windows 上 action 回调支持有限），这是刻意选择，不是缺口。

文档的事实源关系（与代码冲突时以文档为准，改代码也要同步文档）：

- [doc/数据结构.md](doc/数据结构.md) §4.2/§4.3/§4.4：DDL 与字段语义的**唯一事实源**，[crates/me-store/src/migrations.rs](crates/me-store/src/migrations.rs) 的 `SCHEMA_V2_DDL` / `SCHEMA_V3_DDL` 必须与之一致。
- [doc/项目架构.md](doc/项目架构.md)：分层、依赖方向、线程模型、通信契约。
- [doc/versiondoc/v01架构设计.md](doc/versiondoc/v01架构设计.md)：v0.1 的文件级职责与关键流程。
- [doc/versiondoc/版本跟踪.md](doc/versiondoc/版本跟踪.md)：**按版本记录功能的增加 / 变更 / 删除**，以代码为准；每条能力带 `文件:符号` 定位，「计划未落地」与「已删除」分栏。改功能后要同步这张表。
- [README.md](README.md)：**GitHub 主页展示版**——面向访客讲技术要点与创新点（自研 HTML 排版引擎 / SSE 解码 / 分层架构 / AI 安全边界），不是使用说明。使用说明与已知缺口的完整清单在 `doc/versiondoc/v03收尾.md` §7。
- `doc/versiondoc/` 下多数是**历史版本快照**（v01/v02/v03 架构设计、收尾清单、发布说明），改当前事实不要改它们；新内容写进 `doc/` 根目录。**例外**：`版本跟踪.md` 是持续维护的当前事实表，每个版本收尾都要更新它。

## 常用命令

```bash
# 构建 / 运行（bin 名为 myemail，产物 target/debug/myemail.exe）
cargo build
cargo run -p me-app

# 全量测试（自动跳过 #[ignore] 的 Docker E2E）
cargo test --workspace

# 单个测试文件 / 单个测试
cargo test -p me-store --test store_schema
cargo test -p me-store --test migration_v1_v2   # v1→v2 迁移、备份、回滚
cargo test -p me-store --test draft_sync_store  # Bcc / 同步状态 / 墓碑 / 冲突副本
cargo test -p me-store --test calendar_store    # 日历 CRUD、重复范围查询、提醒去重
cargo test -p me-store --test ai_store          # AI 仓储：分页、JSON 往返、实体上限
cargo test -p me-proto --test mime_fixtures
cargo test -p me-proto --test oauth_mock   # OAuth 令牌/设备码 mock
cargo test -p me-proto --test proto_mock   # mock IMAP 时序 + IDLE
cargo test -p me-sync --test sync_mock
cargo test -p me-sync --test draft_sync_mock
cargo test -p me-sync --test oauth_flow_mock
cargo test -p me-sync --test calendar_flow
cargo test -p me-sync --test weather_flow
cargo test -p me-sync --test ai_flow_mock
cargo test -p me-app views::html            # HTML 渲染器语料回归
cargo test -p me-core attachment_limits  # me-core / me-app 的测试是模块内联测试，按测试名过滤

# 真实 IMAP/SMTP 端到端（需 Docker Desktop 运行；启动 GreenMail: IMAP 3143 / SMTP 3025）
scripts/e2e.sh
# 已手动起容器时：
cargo test -p me-sync --test e2e_real_imap -- --ignored --nocapture

# 质量门禁（doc/v02架构设计.md §7 约定）
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo deny check

# release 构建（lto=thin，codegen-units=1；**带 --remap-path-prefix**，否则 exe 里会留下构建机绝对路径）
bash scripts/build_release.sh

# 打发布包（exe + 同源源码 zip + 发布说明 → dist/<版本>/；会自动拒绝比源码旧的 exe）
python scripts/pack_dist.py --version 0.4.0

# 发布前泄露自检（本机标识 / 凭据形态 / 绝对路径 / 本机数据库真实内容），阻塞任何命中
python scripts/check_leak.py --dist dist/0.4.0

# OAuth 客户端：仅构建期注入，密钥不进仓库
# 未注入时，可在高级设置写 meta oauth_client_google / oauth_client_microsoft 覆盖 client_id/tenant；
# client_secret 无法在运行时覆盖。
MYEMAIL_GOOGLE_CLIENT_ID=... MYEMAIL_GOOGLE_CLIENT_SECRET=... \
MYEMAIL_MICROSOFT_CLIENT_ID=... MYEMAIL_MICROSOFT_CLIENT_SECRET=... \
cargo build --release -p me-app

# 重新生成内嵌 CJK 字体子集（需要 fontTools 与 C:\Windows\Fonts\NotoSansSC-VF.ttf）
python scripts/build-cjk-subset.py

# 音频后端能力验证（不参与产品逻辑，只回答设备/解码/暂停/seek/结束检测五个问题）
cargo run -p me-app --example audio_spike -- checktemp/audio/*
```

注意：Cargo 集成测试必须放在各 crate 的 `tests/` 下；根目录 `tests/` 只放 `e2e/docker-compose.yml`，不要往那里加 Rust 测试。`me-app` **没有** `tests/*.rs` 集成测试（只有 `tests/fixtures/tagged.mp3` 夹具），它的测试全部内联在各模块。

## 分层与依赖硬规则

```text
me-app ──Command/Event──► me-sync ──► me-proto
  │                          │  └────► me-store
  └──只读快照───────────────► me-store
所有 crate ──► me-core（唯一汇点，不依赖 tokio/rusqlite/协议库）
```

实际依赖（`Cargo.toml` 实测）：`me-core` 无内部依赖；`me-proto` → `me-core`；`me-store` → `me-core`；`me-sync` → `me-core` + `me-proto` + `me-store`；`me-app` → `me-core` + `me-store` + `me-sync`（**不依赖 `me-proto`**）。

1. 依赖只能沿箭头方向，不得成环。`me-core` 是唯一汇点。
2. `me-app` **不得 `use`** `async-imap`、`lettre`、`rusqlite` 的任何符号，也不持有写连接。它只拿 `me-store::ReadOnlyStore`（`ReadOnlyRepo`），且仅限键集分页与未读计数，单次 `LIMIT ≤ 200`，禁止全表扫描、FTS 检索与写操作。写操作一律发 `Command`。
3. `me-proto` 与 `me-store` 互不依赖，只通过 `me-core` 的类型通信。
4. 上游错误必须在 `me-proto` / `me-store` 内翻译为 `CoreError`；`async-imap` 的 error 类型、`rusqlite` 类型不得越过本层。

## 运行时与通信契约

- **主线程（eframe）**：只做事件循环、布局绘制、UI 状态更新和只读短查询；禁止网络/磁盘 IO、`await`、写库。
- **tokio 运行时**（独立线程，`worker_threads(4)`）：网络、同步、SMTP 投递、正文补全。DB 访问经 `SyncService::db()` 包 `spawn_blocking`。
- **DB**：全局唯一写连接（`Mutex<Connection>`）+ 4 条只读连接池（`r2d2` + 自实现的 `SqliteConnectionManager`，见 `me-store/src/db.rs`；不再依赖 `r2d2_sqlite`）；每次取连接执行 `foreign_keys=ON / journal_mode=WAL / busy_timeout=5000 / synchronous=NORMAL`。`Store::open()` 的顺序固定：建目录 → 开连接 → PRAGMA → `PRAGMA quick_check` → **schema 初始化** → WAL > 64 MB 时 `wal_checkpoint(TRUNCATE)` → 建只读池。
- **通道**：`Command` 无界；`Event` 有界 1024。判据是 `Event::is_progress()`——只有 `SyncProgress` / `IndexProgress` / `AiStreamDelta` 三个可丢；其余 60 个关键事件满了等待（背压）。UI 每帧最多抽 256 条事件（[crates/me-app/src/app.rs](crates/me-app/src/app.rs) 的 `MAX_EVENTS_PER_FRAME`）。
- **事件不是真相**：真相在数据库，事件只是「已完成 / 状态已变化」的快照。UI 用脏标记懒加载（`folders_dirty` / `messages_dirty` / `drafts_dirty` / `ai_conversations_dirty` / `ai_messages_dirty` / `ai_entities_dirty`，另有 `calendar.dirty` / `weather.dirty`），不要在事件处理里立即查询。
- **并发治理**（[crates/me-sync/src/tasks.rs](crates/me-sync/src/tasks.rs)）：`TaskRegistry` 按账户发放 `CancellationToken`，重复同步取消旧任务；`Governor` 用「全局许可 → 账户锁」两段获取避免环等待。**两套独立预算**：操作连接全局 2 / 单账户 1，监听连接全局 4 / 单账户 1。代码里**没有优先级队列**——所谓「发信 > 手动同步 > 后台补全」是**抢占式取消**：高优先任务先 `cancel_backfill(account)` 把该账户的后台补全停掉再抢连接。退避 30s → 2min → 5min（`BACKOFF_SECS = [30, 120, 300]`）。
- **实时收信**（[crates/me-sync/src/watcher.rs](crates/me-sync/src/watcher.rs) `watch_idle_session`）：IDLE 连上 INBOX 后，每轮等待上限是 **`min(29min, 有效轮询间隔)`**，**超时即当作一次轮询主动同步**。不要改回固定 29 分钟——服务器（QQ 实测）不一定推送，固定等待等于「后台最多半小时不更新邮件，而且一条日志都没有」。`wait_for_changes` 里的 `DONE` 有 `with_timeout`：半死连接上写得出、等不到 tagged OK，没有上限会把 watcher 永久挂死。同步节奏与 `meta.poll_interval_secs`（默认 60s）绑定，所以**后台收信的最差延迟 ≈ 轮询间隔**。

## crate 关键事实

- **me-core**（[port.rs](crates/me-core/src/port.rs)、[command.rs](crates/me-core/src/command.rs)、[model.rs](crates/me-core/src/model.rs)、[ai.rs](crates/me-core/src/ai.rs)、[ai_plan.rs](crates/me-core/src/ai_plan.rs)、[calendar.rs](crates/me-core/src/calendar.rs)、[weather.rs](crates/me-core/src/weather.rs)、[music.rs](crates/me-core/src/music.rs)、[search_syntax.rs](crates/me-core/src/search_syntax.rs)、[error.rs](crates/me-core/src/error.rs)、[text.rs](crates/me-core/src/text.rs)、[knowledge.rs](crates/me-core/src/knowledge.rs)、[mail_assistant.rs](crates/me-core/src/mail_assistant.rs)、[mail_ai.rs](crates/me-core/src/mail_ai.rs)、[smart_summary.rs](crates/me-core/src/smart_summary.rs)、[notify.rs](crates/me-core/src/notify.rs)）
  - `SCHEMA_VERSION = 11`（[lib.rs](crates/me-core/src/lib.rs)）。v3 表结构冻结，v4/v5/v8 是**纯加列**，v6 是**纯索引调整**（不动列/约束），v7 新增 `contacts` / `saved_searches` 两表并给 `messages` 补 `in_reply_to` / `"references"`，v8 给 `ai_messages` 补 `thinking`（思考块 JSON，**追加在表尾**——`map_message` 按位置索引读列，插中间会全列错位），**v9 是纯建表**（知识库 4 个对象：`kb_documents` / `kb_chunks` / `kb_chunks_fts` / `kb_doc_entities`，见 [数据结构.md](doc/数据结构.md) §4.8），**v10 是纯建表**（邮件助理 `ai_mail_scans` / `ai_mail_proposals`，见 §4.9），**v11 是表重建**（`ai_mail_proposals` 唯一约束改为 `UNIQUE(message_id, kind, payload_json)`，见 §4.10）。
  - [text.rs](crates/me-core/src/text.rs)：**唯一**一份 CJK 判定（`is_cjk`）、标点、FTS5 折叠（`fts_fold`）与查询构造（`fts_match`）。**别再各写一份**——三处口径不一致时表现是「搜索结果对不上」而不是报错。
    `fts_match` 的三层策略：按空白与标点切段 → 段内短段（≤4 token）用**精确短语**、长段用**二元组 OR** → 段间 **OR**。
    三个都是实测逼出来的：整句包成一个短语必然 0 命中；段间 AND 会让「原文没有那个词」的查询整条落空（用户明明搜到了正确的文档）；精确短语与二元组各有精度/召回的取舍。
  - [ai.rs](crates/me-core/src/ai.rs)：AI 领域类型与**纯函数**——`build_chat_request`（拼系统提示/历史/引用/实体，含字符预算与整轮裁剪）、`escape_context`（把 `---` 换成破折号，堵死伪造分隔符）、`select_entities`、`TOOL_SPECS`（**22 个工具** = 19 业务 + `plan_submit` / `plan_update` / `answer_directly`；v0.5 加了 6 个知识库工具 `kb_search` / `kb_read` / `kb_list` / `kb_add` / `kb_update` / `kb_delete`）/ `tool_specs(permissions)`、`capability_catalog`（能力索引按**本次下发**的工具现生成，别再手抄名单）、`time_anchor`（每轮把日期+星期+时区拼进系统提示）、`DAILY_BRIEFING_PROMPT`（每日简报的预置提示词，四段：未读邮件/近三天日程/近三天天气/今天要注意）、`local_date_key` / `local_month_day`（**本地**日期，不是 UTC）、`align_email_citations` / `strip_mail_ids`（**只要本轮调过邮件工具就查**：假锚点与「另有 N 封」数错全篇查、没写 id 的邮件行只在「未读邮件」段补标；摘锚点只用于渲染，落库保留原文）、`lesson_fingerprint` / `summarize_lessons` / `lessons_block`（跨轮失败教训）、`AiToolName::is_replay_safe`、`CancelFlag`（`Arc<AtomicBool>`，不把 tokio 带进领域层）、`AiProvider` / `AiRepo` / `AiMemoryRepo` 端口。`AiCredential` 的 `Debug` 脱敏且**不实现 `Serialize`**。
  - 模型档案（v0.3）：`AiModel` 是**唯一**的调用参数来源（`id` / `name` / `kind` / `base_url` / `model` / `max_input_chars` / `max_output_tokens` / `tools` / `api_key`）。`tools` 是 `AiToolPermissions` 的 **12 个** bool 开关（`email_search` / `mail_read` / `weather` / `calendar_read` / `calendar_create` / `calendar_update` / `calendar_delete` / `music` / `memory` / `kb_read` / `kb_write` / `kb_delete`），`#[serde(default)]` 全开，**加字段不迁移**。`validate_model` 复用 `validate_config` 的端点规则并校验 key 形态（空可接受），名称判重走 `normalize_model_name`（trim + 小写），`next_model_id` 生成 `m1`/`m2`…，`resolve_model` 按「会话绑定 → 当前模型 → 列表第一个」三级回退。`AiConversation` 8 个字段，`model_id` 记录绑定，`provider`/`model` 保留为创建时快照。
  - **`api_key` 是普通字段**：与其他参数一起序列化进 `meta.ai_models`（明文），不走 keyring，没有「保存 Key」这类单独按钮。`AiModel` 因此**手写 `Debug`**，`api_key` 只输出 `<redacted>` / `<empty>`——这条不能因为「反正已经明文存了」而删掉：事件载荷、日志、测试失败输出都会经过 `Debug`。
  - 网络端口 `ImapSession` / `ImapSessionFactory` / `SmtpSender` 返回 **`impl Future<Output=..> + Send`** 而不是 `async fn`（多线程 tokio 要求 future 为 `Send`，而 `async fn` in trait 无法表达该约束；这是 RPITIT，不引入 `async-trait`）。`AiProvider` / `WeatherProvider` 则用 boxed future（`AiFuture` / `WeatherFuture`）以便 `dyn` 兼容。
  - 仓储端口（`*Repo`）是**同步** trait：`me-store` 明确禁止依赖 tokio。`StorePort` 是写端口的组合超 trait；`ReadOnlyRepo` 是 UI 唯一可见的读句柄。
  - v0.2 端口已冻结：`ImapSession::search_all_uids` / `wait_for_changes`（`IdleOutcome`）、`BrowserOpener`、`DraftRepo` 的草稿同步方法、`DraftSyncItem`。
  - 领域常量：附件单文件/单封总量 25 MB、单页 200（`MAX_PAGE_SIZE`）、解析上限 50 MB；附件超限用 `check_attachment_limits`。
  - [ai_plan.rs](crates/me-core/src/ai_plan.rs)：任务清单校验是纯函数 `validate_plan(prev, next)`，**按 id 合并**而非整份覆盖。约束：步数 1–8（`MAX_PLAN_STEPS`）、步骤 id 必须在 1–8 且不重复、标题必填且 ≤40 字符（创建后不可改）、`capability` 只能是 `mail`/`weather`/`calendar`/`music`（创建后不可改）、状态只能前进（`Pending`→`Running`→终态，终态不可改）、首次必须给 `goal`（≤120 字符）、`evidence` ≤120 字符。`PlanStatus` = `Pending`/`Running`/`Done`/`Failed`/`Skipped`。两个入口：`plan_submit` 走 `validate_plan_v2(prev=None, next, allowed_tools)`（要求每步写 `kind` / `tool` / `args` / `expect`，工具必须在本次可用列表里），`plan_update` 走 `validate_plan(prev, next)`（按 id 合并）。`Criterion` 带 `mode: CriterionMode`（`must` 取交集框范围 / `boost` 只定排序，**不写等价于 boost**）；`step.args` 里的 `{{step.N.字段}}` 引用**只允许指向前面的步**（`refs_in_args` 校验），上游失败由 `skip_dependents` 级联跳过。**工具步标 `done` 必须 `attempts > 0` 且 `evidence` 非空**——`attempts` 只由引擎在真实执行后递增，模型改不了，这条堵的是「一个工具都没调却写『已创建』」。
  - [calendar.rs](crates/me-core/src/calendar.rs)：重复规则只支持 `FREQ=DAILY|WEEKLY|MONTHLY|YEARLY` + `INTERVAL`/`COUNT`/`UNTIL`/`BYDAY`(仅 WEEKLY)/`WKST`；`BYMONTHDAY`/`BYSETPOS`/`BYYEARDAY`/`BYWEEKNO`/`BYMONTH`/`BYHOUR`/`BYMINUTE`/`BYSECOND` 与带序号的 `BYDAY` 一律 `Unsupported`。**不支持的规则不丢弃原文**，展开时降级为「只显示首个实例 + warning」。展开纯函数 `expand_event(series, exceptions, from, to, limits)` 不返回 `Result`；配套 `recurrence_until`（算冗余上界）与 `due_reminders`。提醒上限：单事件最多 3 个（`MAX_REMINDERS`）、提前量最多 7 天（`MAX_REMINDER_MINUTES`）。展开保护：`max_scan=10_000` / `max_instances=2_000`，病态规则硬上限 200_000。
  - [weather.rs](crates/me-core/src/weather.rs)：`location_title(name, admin2, admin1)` 按 `name → adm2 → adm1` 取值、trim + 去空 + 去重后用 ` · ` 连接。和风天气的最小行政单位是**区/县/县级市**（搜「成都」会返回成都本级 + 锦江区/都江堰市一串下辖区县，`adm2` 全是「成都」），所以标题必须是 `具体地点 · 上级城市 · 省`，同名层级只显示一次。地点上限 8（`MAX_WEATHER_LOCATIONS`）、候选上限 20、快照 TTL 30 分钟、最小刷新间隔 60 秒、逐小时 48 点、逐日 7 天。`StoredWeatherSnapshot::VERSION = 2`，版本不符按「没有缓存」处理（v1 曾把 `iconDay` 当 `icon`）。
  - [music.rs](crates/me-core/src/music.rs)：播放队列与顺序的**纯计算**，不读文件、不依赖音频库、不碰 egui；随机顺序由调用方注入 RNG。队列有**作用域** `scope: Option<Vec<usize>>`（曲目搜索的落点）：`scope` 管「哪些」、`order` 管「什么顺序」，两者正交，`rebuild_play_order` 是唯一汇合点。`None` = 全库、`Some(vec![])` = 搜索无命中（与全库语义**不可混用**）。两条硬性约束：①顺序模式下游标必须按 `position()` 查（老写法 `cursor = current.min(len-1)` 只在 `play_order == 0..len` 成立，加作用域就会「点 A 播 B」）；②**`play_order` 可比 scope 多一项**——队首那首 pinned，来源是「在播但不匹配」（`set_scope` 的 `playing` 参数）或「点名播放」（`pin()`），缺它 `current_index()` 会变 `None`、专辑页显示「未在播放」而声音还在响。`set_scope(scope, playing, rng)` 的 `playing` **必须**由调用方按「是否真的已加载」传（音频线程用 `loaded`），不能拿 `current_index()` 顶替。`next_index`/`prev_index` **首尾相通**（末尾回首项、首项回末项）＝列表循环，顺序与随机共用；`PlayerCore::finish_playback` 只在序列为空时发生，且要顺手把 `loaded` 落回 false（否则 Toggle 会去 resume 一个已结束的 source，表现为「按播放没反应」）。
  - [search_syntax.rs](crates/me-core/src/search_syntax.rs)：搜索速记语法的**纯函数**解析器 `parse_search_syntax(input, today)` → `ParsedQuery`。支持 `from:` `to:` `subject:` `has:attachment` `has:none` `before:` `after:` `is:unread`；**不支持** `OR` / 括号 / 引号语法（O29 已拍板 v0.4 不做，但**会剥离**值两侧的引号）。**纯函数不读时钟**——`today` 由调用方传入（相对日期 `today`/`yesterday` 靠它推算），这样解析结果确定可单测。**未知片段进 `unknown` 而不报错**（探索性场景：拼错 `fromm:` 应得到「搜索照常执行 + 一条提示」，不是弹错误清掉输入）。`ParsedQuery::is_empty()` 是「空查询」的唯一判据（**不能只看 `text`**——速记语法下 `from:zhang` 的 `text` 为空但显然不是空查询）；`text_len()` 只数**正文部分**（`from:ab` 的正文部分是空的，走 `from` 的 `LIKE` 与全文检索无关）。AI 的 `email_search` 工具可复用同一解析器（D43）。
  - [thread.rs](crates/me-core/src/thread.rs)：会话线程分组的**纯函数**（v0.4 的 C5）。`thread_root` 取 `References` 第一个 → `In-Reply-To` → 自身 `Message-ID`；`thread_key` 是「账户 + 根」（**跨账户不合并**，同账户内同根才同串），三者都没有时退化成 `local:<id>`，保证缺 `Message-ID` 的邮件不挤成假线程。`thread_rows(messages, expanded)` 把一页邮件折叠成渲染行：组顺序取「组内最新一封」的位置（有新回复的线程浮上来），展开时组内按**时间正序**铺开（对话顺序），`group_len == 1` 不出标记。**根不在当前页也能成串**——分页只加载一部分时这是唯一可行的做法。
- **me-proto**（[imap.rs](crates/me-proto/src/imap.rs)、[oauth.rs](crates/me-proto/src/oauth.rs)、[mime.rs](crates/me-proto/src/mime.rs)、[smtp.rs](crates/me-proto/src/smtp.rs)、[utf7.rs](crates/me-proto/src/utf7.rs)、[ai.rs](crates/me-proto/src/ai.rs)、[sse.rs](crates/me-proto/src/sse.rs)、[qweather.rs](crates/me-proto/src/qweather.rs)、[bodystructure.rs](crates/me-proto/src/bodystructure.rs)）
  - 唯一允许使用 `async-imap` / `lettre` / OAuth / 天气 HTTP 的 crate；对外只暴露 `me-core::port` 契约与纯编解码函数。
  - [mime.rs](crates/me-proto/src/mime.rs) 启用 `mail-parser` 的 `full_encoding`：按 MIME 声明的字符集解码头与正文（UTF-8、GBK/GB18030、Big5、Shift_JIS 等），禁止再用 `from_utf8_lossy` 处理非 UTF-8 邮件。
  - 回复头（v0.4 C5）：`ParsedHeader` 带 `in_reply_to` / `references`（**裸 Message-ID**，不含尖括号）。解析时用 `header_raw` 取原文再自己扫 `<...>`——`References` 是**空格分隔**的 id 列表，`parse_comma_separared` 只按逗号切，用它会把整条链当成一个字符串。没有尖括号的脏数据才退化成按空白/逗号切；去重保序，上限 `MAX_REFERENCES = 32`（保留**开头**，根不会被截掉）。
  - 读正文/部件必须用 `BODY.PEEK[]`，禁止 `BODY[]`（后者会把邮件标为已读）。
  - 登录后按 CAPABILITY 发 `ID`（QQ/163 需要）；文件夹名用 modified UTF-7 编解码。
  - [oauth.rs](crates/me-proto/src/oauth.rs)：`ProviderConfig`（Google/Microsoft 端点，字段可被 mock 覆盖）、PKCE S256、授权码/刷新/设备码、userinfo。令牌端点禁止重定向、**20s 超时**、响应体 **≤64 KB**；`invalid_grant` 映射 `reauth_required`；所有令牌类型 `Debug` 脱敏。
  - 凭证按 `AuthCredential` 选择 `LOGIN` 或 `AUTHENTICATE XOAUTH2`；能力探测含 `IDLE` / `AUTH=XOAUTH2` / `MOVE` / `UIDPLUS` / `SPECIAL-USE`。
  - `wait_for_changes` 通过 async-imap `idle()` 实现：**超时必须 `DONE` 后放回 Session**；取消或错误留下半状态连接（`session` 置 `None`），由调用方丢弃，不 logout。
  - [ai.rs](crates/me-proto/src/ai.rs) 一个实现同时服务 Anthropic Messages 与 OpenAI 兼容两种协议——请求体是**纯函数**（`anthropic_body` / `openai_body`，相邻同角色消息合并、`tool_result` 并入 user），流式用 [sse.rs](crates/me-proto/src/sse.rs) 的按行增量解析。连接 15s / 单轮 120s / 响应 ≤4 MiB / 单行 ≤256 KiB；错误 `detail` 只含状态码与类别，不含响应体。**白名单外的工具名按协议错误处理**（见 §5.4 偏差说明）。
  - [sse.rs](crates/me-proto/src/sse.rs)：**按字节缓冲、按行切分**——`\n` 是 ASCII，不可能出现在 UTF-8 多字节序列中间，所以凑成完整行再解码，中文字符被 TCP 切在中间也不会切坏。响应体总上限 4 MiB、单行 256 KiB。`finish()` 会把残留缓冲当普通行冲刷出来（服务商没发最后一个空行时也能交出事件）。
  - [qweather.rs](crates/me-proto/src/qweather.rs)：**唯一**允许访问天气外部服务的 crate。端点 `/v7/weather/now`、`/v7/weather/24h`、`/v7/weather/7d`、`/geo/v2/city/lookup`（旧 Host 回退 `/v2/city/lookup`，路径按 Host 记忆探测结果）。**Host 是每次调用的参数，不是 provider 的构造参数**；`normalize_host` 去协议前缀、转小写、拒绝用户名/密码与查询串、协议一律 https、按字面量拒绝本机与内网（**不做 DNS 预解析**）。API Key 只走 `X-QW-Api-Key` 请求头（官方明确要求不要同时用 `key` 查询参数）。单请求 10s 超时、响应 ≤256 KiB、禁止重定向。
  - [bodystructure.rs](crates/me-proto/src/bodystructure.rs) 是**私有模块**（`mod bodystructure;`，不转出公开符号）：BODYSTRUCTURE 的递归解析与附件判定（`disposition == attachment`，或带 `name`/`filename` 且 `content-type` 不是 `text/plain`/`text/html`），畸形输入只返回 `None` 不 panic。
- **me-store**（[db.rs](crates/me-store/src/db.rs)、[migrations.rs](crates/me-store/src/migrations.rs)、[cache.rs](crates/me-store/src/cache.rs)、[search.rs](crates/me-store/src/search.rs)、[accounts.rs](crates/me-store/src/accounts.rs)、[folders.rs](crates/me-store/src/folders.rs)、[messages.rs](crates/me-store/src/messages.rs)、[attachments.rs](crates/me-store/src/attachments.rs)、[drafts.rs](crates/me-store/src/drafts.rs)、[pending.rs](crates/me-store/src/pending.rs)、[calendars.rs](crates/me-store/src/calendars.rs)、[weather.rs](crates/me-store/src/weather.rs)、[ai.rs](crates/me-store/src/ai.rs)、[mail_assistant.rs](crates/me-store/src/mail_assistant.rs)、[knowledge.rs](crates/me-store/src/knowledge.rs)）
  - `Store::open()` 依次做目录 / PRAGMA / `quick_check` / schema 初始化 / WAL checkpoint；之后 `writable()` 交给 `me-sync`，`read_only()` 交给 `me-app`。
  - 只做「存取 + 约束」，不判断业务语义；事务内不做网络 IO。**两处约束刻意放在存储层**（防竞态）：AI 实体上限 200、助手消息 256 KiB 截断；另有天气地点上限 8、默认地点唯一（部分唯一索引 + 事务内先清零再置位）。
  - FTS5 使用 `trigram` 分词：查询词 ≥3 字符才能命中正文，1–2 字符仅 `LIKE` 头部三列（`subject`/`from_addr`/`to_addrs`）。
  - **发件人检索分三层**（`search.rs:base_filters`，v4debug01）：`from_addr` OR `from_name` OR 去掉空格·点·连字符后的归一化形态；多 token 取 AND（规则在 `me-core::model::split_sender_tokens`，**带 `@` 的整串不拆**，否则 `…@example.com` 会拆出 `com` 命中全库）。`SearchRepo::senders()` 给按地址去重、显示名优先的发件人列表，**只用于「0 命中给候选」**，不下发整库名单。
  - `schema_version = 11`，迁移链 **v1→v2→v3→v4→v5→v6→v7→v8→v9→v10→v11**，每步单独事务、末尾 `foreign_key_check`；迁移失败不写版本号并中止启动。v3 引入日历/天气/AI 共 11 张表，v4 给 `ai_conversations` 补 `model_id`，v5 给 `ai_messages` 补 `plan`（任务清单 JSON），v8 补 `thinking`（思考块），v7 新增 `contacts` / `saved_searches` 两表并给 `messages` 补 `in_reply_to` / `references` 两列，v9 新增知识库 4 个对象，v10 新增邮件助理两表，v11 重建 `ai_mail_proposals` 唯一约束（`UNIQUE(message_id, kind, payload_json)`）。v4/v5 都用 `pragma_table_info` 判列**幂等**执行——新建库的 DDL 已带该列，只有真正的老库需要 ALTER。中间步骤的版本号**写死**（v2→v3 写 `3`、v3→v4 写 `4`、v4→v5 写 `5`、v5→v6 写 `6`、v6→v7 写 `7`、v7→v8 写 `8`、v8→v9 写 `9`、v9→v10 写 `10`、v10→v11 写 `11`），不能写 `SCHEMA_VERSION`，否则会给旧库盖上「已是最新」的章而跳过后续迁移。
  - **v5 → v6 是纯索引调整**（[migrations.rs](crates/me-store/src/migrations.rs) 的 `migrate_v5_to_v6`）：`idx_messages_folder_date` 补 `id DESC`、`idx_messages_body_pending` 改成 `(account_id, folder_id, date DESC, id DESC)`、新增 `idx_messages_unread(folder_id, (flags & 1))` 与 `idx_drafts_updated`、两条 AI 索引补 `id DESC`。SQLite 没有 `ALTER INDEX`，改列序只能 **DROP + CREATE**（对同名索引幂等，且列序必然与 DDL 一致）。**索引列序必须与 `ORDER BY` 前缀严格对齐**——只补 `id` 不够，首列不对仍要临时排序（详见 [数据结构.md](doc/数据结构.md) §6.1/§6.3）。
  - 全库 **28 个对象**（26 张普通表 + `messages_fts` / `kb_chunks_fts` 两张 FTS 虚表；`contacts` / `saved_searches` 是 v7 新增，知识库 3 张 + `kb_chunks_fts` 是 v9 新增，`ai_mail_scans` / `ai_mail_proposals` 是 v10 新增，v11 只重建 `ai_mail_proposals` 不改对象数；不含 FTS5 自动派生的 shadow 表）。
  - **线程两列**（v0.4 C5）：`messages.in_reply_to` / `messages."references"`（`references` 是 SQLite 保留字，**DDL 与所有 SQL 里都要加引号**，`pragma_table_info` 比对时用裸名）。`"references"` 存 JSON 数组。**`NULL` 与 `"[]"` 语义不同**：`NULL` = 还没回填过（回填队列的判据就是 `in_reply_to IS NULL AND "references" IS NULL`），`"[]"` = 回填过、确实没有引用链。入库时空链写 `NULL`，回填写 `"[]"`——两者写反的话，没有回复头的邮件会永远留在队列里、每次启动重解析一遍。回填队列用 `id > after` **游标推进**（`thread_backlog`），不取「前 N 条」：读不到 `raw/` 的行会一直留在队列里，取前 N 条会让同一批被反复选中、整轮卡死。
  - Drafts 文件夹不再写入 `messages`；草稿只走 `drafts` 表（`bcc_addrs` 仅本地保存，不写入 RFC822）。草稿同步状态机 6 态：`local_only` / `synced` / `local_dirty` / `conflict` / `deleted_local` / `deleted_server`；墓碑 = `deleted_at` 时间戳 + `deleted_local`；冲突副本用 `conflict_of` 列指向原草稿、标题加 `[冲突副本] ` 前缀、`raw_path` 置空串。
  - 日历范围查询把「一次性事件」与「未结束的重复事件」拆成**两条 SQL**：重复系列用 `start_utc <= ? AND (recurrence_until IS NULL OR recurrence_until >= ?)` 且**降序**取最近一批，避免历史重复事件挤掉当月视图。提醒去重主键是 `calendar_reminder_fires (event_id, occurrence_at, minutes_before)`，写入用 `INSERT OR IGNORE`。
- **知识库（v0.5）**—— 事实源：[doc/versiondoc/v5开发指导.md](doc/versiondoc/v5开发指导.md)、[doc/versiondoc/v5检索评测.md](doc/versiondoc/v5检索评测.md)
  - **三个来源**：`file`（本地文件）/ `mail`（邮件自动入库）/ `ai`（工具写入）。`UNIQUE(origin, source_ref)` + `content_hash` 判重。
  - **邮件入库靠容量**（决策 O-16）：默认 200 封，**全局总量不是每账户**；`0` = 关闭。超容量的逐份深删。设容量是为了把「首次跑 75 分钟」和「向量库 300 MB」两个坏消息一起消掉。
  - **删除只走 `delete_doc_deep` 四步**：收 chunk id → 删向量 → 删 FTS → 删文档。`vec0` 与**普通 FTS5 都不吃外键级联**，先删 `kb_documents` 就再也拿不到 chunk_id，留下幽灵结果。**删邮件必须先深删再删 `messages`**。
  - **FTS 索引内容 = 标题 + locator + 正文**。标题与章节标题都不在正文里（`HT-2024-07` 只在标题行），不索引它们搜型号必然搜不到。
  - **worker 队列分两条**：`pending_docs` 只取 `pending`（待提取拆分），`docs_needing_vectors` 取 `chunked` 且还有 `embedded = 0` 的（待补向量）。**混在一起会死循环**——模型没就绪时 `chunked` 状态不变，worker 永远取到同一份文档原地打转，后面的邮件永远排不上队。
  - **向量顺序固定**（决策 O-22）：先写向量 → 再标 `embedded = 1`。WAL 跨 ATTACH 库提交不原子，反过来崩溃会留下「标了完成但没向量」的块，而且**永远不会被重跑**。启动自检修反向（`ensure_vector_store`）。
  - **块长上限 480 字**（决策 O-21）：bge-small-zh 是中文**逐字** tokenizer，600 字 ≈ 600 token 超 512 位置编码，**尾部被静默截断**——不报错，但块尾文字永不参与检索。
  - **BGE 三件事写错不报错、只是召回变差**：CLS pooling（不是 mean）、L2 normalize、query 加指令前缀（document 不加）。`Embedder` 拆成 `embed_documents` / `embed_query` 两个方法就是为了防混用。
  - **模型权重没有 `bert.` 前缀**（ModelScope 的 sentence-transformers 转换版）。写死 `vb.pp("bert")` 会报「找不到张量 bert.embeddings.…」，错误信息完全不提示「前缀不对」。实现里读 safetensors 头部探测。
  - **批量推理要 `contiguous()`**：`transpose` 出来的张量非连续，candle 的 matmul 不接受（`MatMulUnexpectedStriding`）。单条查询恰好连续，**只有批量会炸**。
  - **召回质量有评测集**：`doc/versiondoc/v5检索评测.md`，20 条问答对，`Hit@8 ≥ 0.85`，实测 RRF 20/20。

- **知识库（v0.5，`me-core/src/knowledge.rs` / `me-store/src/knowledge.rs` / `me-sync/src/knowledge/` / `me-app/src/views/knowledge.rs`）**
  - **向量独立 `kb.sqlite`**（ATTACH 到主库，可整文件删重建）；`vec0` 虚拟表 + FTS5 `unicode61`（**不是 trigram**——trigram 对中文 2 字词全部 0 命中）。**注意**：邮件的 `messages_fts` 仍是 trigram，邮件正文的中文短词一直搜不到（历史缺口，本期未动）。
  - **语块上限 480 字**（TARGET 400 / OVERLAP 60）：600 字 ≈ 600 token 超 bge-small-zh 的 512 位置编码，**尾部被静默截断且不报错**。
  - **BGE 三件事不能省**：CLS pooling（不是 mean）、L2 normalize、**query 加指令前缀而 document 不加**。所以 `Embedder` 拆成 `embed_documents` / `embed_query` 两个方法。
  - **双库 WAL 跨库事务不原子**：写入顺序固定「先写向量 → 再标 `embedded=1`」，另有启动自检重置「标了完成但没向量」的块。
  - **删除必须走 `delete_doc_deep` 四步**：收 chunk id → 删向量 → 删 FTS → 删文档。`vec0` 与**普通 FTS5 都不吃外键级联**，先删 `kb_documents` 就再也拿不到 chunk_id（幽灵结果）。**删邮件必须先跑 `delete_doc_deep` 再删 `messages`**。
  - **本地只搬字节，识别全交模型**：PDF 用 `lopdf` 只做无损切页（**它没有 `extract_pages`，只有 `delete_pages`**；切分靠「重新 load + 删掉不要的页 + save」；**不 `prune_objects`**），PPTX 抽 `<a:t>` 文本。每批 ≤100 页 / ≤24 MB 原文件（= 32 MB base64 请求体）。
  - **PDF/PPT 走 `split_document`，不走 `stream_chat`**（后者会污染对话历史、受 trim_history、可能触发工具循环）。
  - **邮件入库靠容量**：设置里选 N（默认 200 封，0=关闭），只索引最新 N 封，超容量惰性清理并同步删向量。**邮件来源不落 jsonl**（正文已在库里）。
  - **识别与写入的费用提示是两级**：首次总确认（费用 + 隐私，`meta.kb_llm_ack`）+ 每次导入预估；**刻意不提供「不再提示」**。
  - **AI 侧的引用对账**：`[kb:N]` / `[kb:N:M]` 只在**本轮真的调过** `kb_search` / `kb_read` 时校验——没调过就别凭空补（模型可能只是在描述知识库里有什么）。
- **me-sync**（[lib.rs](crates/me-sync/src/lib.rs)、[auth.rs](crates/me-sync/src/auth.rs)、[watcher.rs](crates/me-sync/src/watcher.rs)、[engine.rs](crates/me-sync/src/engine.rs)、[indexer.rs](crates/me-sync/src/indexer.rs)、[events.rs](crates/me-sync/src/events.rs)、[tasks.rs](crates/me-sync/src/tasks.rs)、[drafts.rs](crates/me-sync/src/drafts.rs)、[oauth_flow.rs](crates/me-sync/src/oauth_flow.rs)、[calendar.rs](crates/me-sync/src/calendar.rs)、[weather.rs](crates/me-sync/src/weather.rs)、[ai.rs](crates/me-sync/src/ai.rs)、[ai_tools.rs](crates/me-sync/src/ai_tools.rs)、[ai_music.rs](crates/me-sync/src/ai_music.rs)、[knowledge/](crates/me-sync/src/knowledge/)）
  - `SyncService<S, F, M>` 泛型化以便测试注入 mock；生产组合是 `NativeService = SyncService<WritableStore, ProtoFactory, ProtoSmtp>`，由 `start_native()` 构造——**AI 传输层在这里注入**（`HttpAiProvider::new()`），所以 `me-app` 不需要直接依赖 `me-proto`。
  - `Command` 共 **78 个变体**，`dispatch` 全覆盖（其中 6 个日历命令用 or-pattern 合并成一个 arm）。`Event` 共 **70 个变体**（定义在 `me-core/src/command.rs`，`me-sync/src/events.rs` 只放发送器）。
  - `auth.rs::TokenManager` 统一解析凭证：内存缓存（OAuth 提前 60 秒视为过期）→ keyring（密码）；OAuth2 用 keyring 中的刷新令牌 JSON 单飞刷新（per-account `AsyncMutex`），访问令牌只在内存；缺少客户端配置是配置错误，`invalid_grant` 才标记 `needs_reauth`。刷新令牌来源优先级：**会话内存 → keyring**。
  - `watcher.rs`：每账户 IDLE（仅 INBOX，**29 分钟**一轮）+ 轮询兜底；IDLE 去抖 **2s**；连续失败 **3 次**降级轮询；轮询间隔 clamp 到 [60, 3600] 秒、默认 300 秒、**±10%** 抖动；监听连接走独立 `Governor`；手动同步进行中不启动实时同步。
  - `drafts.rs`：Drafts 全量 UID 扫描、本地/服务器双基线哈希、推送/导入/冲突副本/墓碑删除；`draft_gate` 串行化草稿同步；草稿失败不影响整账户邮件同步退避。
  - `oauth_flow.rs`：回环回调（只绑 `127.0.0.1:0`，state 是 32 字节随机数、**常量时间比较**、5 分钟超时、socket 读取单次 2s）与设备码轮询（`SlowDown` 时间隔 +5s）；成功后创建账户或更新同一账户的令牌；浏览器通过注入的 `BrowserOpener` 打开。
  - `run()` 消费 Command 循环；每个命令 `dispatch` 到独立 handler，DB 访问统一走 `self.db(...)`。
  - **每日晨间简报**（`ai.rs:handle_daily_ai_briefing`）：每天第一次启动时 AI 自己开一个会话（`insert_user = false`，所以会话里没有用户消息），走正常一轮请求。当日标记写 `meta.ai_daily_briefing`（**本地**日期，`me-core/src/ai.rs:local_date_key`），标记写在**发起时**而非成功时；没有模型/未确认隐私/没凭证时**静默跳过且不写标记**。**提示词可由用户改**：读 `meta.ai_daily_briefing_prompt`，非空就用它，空/缺失回退 `DAILY_BRIEFING_PROMPT`（`me_core::ai::daily_briefing_prompt`，只 trim + 截断到 `DAILY_BRIEFING_PROMPT_MAX_CHARS`，不改写内容）。用户改过的版本**不跟随**默认提示词的后续更新——那是两份额外的语义，别偷偷合并。
  - `threads.rs`（v0.4 C5）是线程头的**离线回填**：`thread_backlog` → 解压 `raw/*.eml.gz` → `parse_headers` → 写回两列。**不联网**，因此不占 `Governor` 的连接预算；文件 IO 与解析都在 `spawn_blocking` 里。启动时 `startup()` 自动跑一次，另有 `Command::BackfillThreads` 手动入口；`threads_running: AtomicBool` 做全局单飞。写完发 `Event::ThreadsBackfilled { updated }`（`updated == 0` 不发），UI 收到后置 `messages_dirty`。
  - 事件经 `EventSender` 发出：进度事件可丢，关键事件背压；`ProgressThrottle` 每 ≥200 ms **或**每 50 封发一次；AI delta 另有 `DeltaThrottle`（≥50 ms 或 ≥2 KB）。
  - 后台补全队列为 `body_path IS NULL AND uid IS NOT NULL`，按 `(folder_id, date DESC, id DESC)` 排序（取批 200），排除 Drafts 文件夹；**`folder_id` 必须留在最前**——indexer 是**游程式**消费（`jobs[index].folder` 之后只吃「连续同 folder」的一段，每段一次 `SELECT` 再批量 `FETCH`），文件夹一旦交错，同一文件夹会被反复 SELECT、IMAP 往返成倍增加；文件夹**内部**按时间倒序，保证最近的邮件先被索引。`date` 为 NULL（缺 Date 头）在 DESC 下排末位。进度天然持久（`body_path` 非空即完成）。
  - `calendar.rs` 是日历写操作的**唯一实现**（`dispatch` 与 `ai_tools` 都只是薄壳）——算 `recurrence_until`、校验、来源归属、事务内落库、发事件只在这里做一次。AI 侧不复用 `Command`：Command 是无界通道 fire-and-forget，拿不到返回值，而工具调用必须同步返回事件 id。
  - `weather.rs` 是天气地点与快照的**唯一写入方**。刷新**以地点为单位**：每个地点各自单飞、60s 最小间隔（**手动刷新也遵守**）、30s→2min→5min 退避（`force` 可跳过退避但不能跳过最小间隔）、连续失败 3 次后停止自动重试；快照未过期直接复用不发请求；**失败时保留旧快照**（只发 `WeatherFailed { has_cache }`）。Key 与 Host 一起明文存 `meta`（不走 keyring）。
  - `ai.rs` 是 AI 用例层：全局并发 2 条流、**同一会话同一时刻只允许一条**、最多 **24 轮模型 / 24 次工具调用**（`MAX_TOOL_ROUNDS` / `MAX_TOOL_CALLS`）、整轮预算 **300 秒**（`STREAM_BUDGET`）。三条不变量：①流式期间只写内存与事件，**终止时一次性落库**；②终止事件不携带全文，UI 收到后从数据库重载（`AiStreamDelta` 可丢）；③工具调用与最终回复**不是同一事务**。
    - **限流**：两次模型请求之间留 **400ms** 最小间隔；HTTP 429 在 `me-proto` 传输层退避重试 3 次（2s→5s→12s）。429 是「你太快了」不是「你错了」，直接判死会把已拿到的工具结果全作废（2026-11-07 真实事故：模型已查到 20 封邮件仍整轮失败）。见 [doc/AI设计/AI限流事故复盘.md](doc/AI设计/AI限流事故复盘.md)。
    - **PLAN 阶段只下发 `plan_submit` / `answer_directly`**，但 `plan_submit` 的 `args` 说明里**必须附各业务工具的参数表**（由 `TOOL_SPECS` 现算）——否则模型看不到业务工具的 schema，只能猜参数名，猜错就整份计划被拒。
    - **PLAN 阶段还要附工具的「用途表」**（2026-11-18 新增）：参数表说「参数叫什么」，用途表（`ai::tool_purpose_reference`，同样由 `TOOL_SPECS` 现算）说「这个工具是干什么的」，挂在 `plan_submit` 的 **`tool` 字段**上（不是 `args`）——模型写 `tool` 那一步正是它做选择的地方。**两张表缺一张模型就会选错工具**：2026-11-18 的事故里模型把「查天气」写成 `weather_locations`（列地点）而不是 `weather_get`（取天气），因为只看得到参数名白名单，`weather_locations` 没有参数看着「简单安全」。工具描述的**第一句必须自成一体**（用途表只取第一句、限 60 字）：「要天气数据请用 weather_get」这类区分必须落在第一句里。通读入口：`cargo test -p me-core dump_plan_phase_schema -- --ignored --nocapture`。参数「差一点就对了」由 `ai_plan::repair_plan_step` 自动修正（改参数名、按工具名反推 capability、判据名兜底、推理步只带 args 时摘掉参数等），猜不出的才报错。
    - **计划期参数校验以 `TOOL_SPECS` 为唯一事实源**：参数名（`ai::tool_argument_names`）、必填（`ai::tool_required_names`，直接读 schema 的 `required`）、`email_search` 至少给一个条件（`ai_plan::EMAIL_SEARCH_CONDITIONS`，执行期的参数名也由它派生）。**不许再手抄第三份清单**——2026-11-09：`has_attachment` 只活在执行期，顶层 schema 和条件表都漏了它（`additionalProperties: false` 之下模型根本看不到这个参数，「找带附件的邮件」只能靠猜）；同时空 `args` 能通过计划，到执行期才报「至少需要一个检索条件」。
    - **参数类型在入口归一化一次，别指望模型守 schema**（`me_core::ai::coerce_tool_arguments`，调用点在 `me-sync/src/ai.rs` 拿到 `turn` 之后、进入任何分支之前）：按 `TOOL_SPECS` 的 `input_schema` 把 `"7"`→`7`、`"True"`/`"1"`→`true`、`3`→`"3"`；`plan_submit` 还穿透到 `steps[].id` 与 `steps[].args`（按该步声明的 `tool` 取 schema）。位置必须在这里：计划校验、执行、失败指纹、trace、`assistant(tool_calls)` 回灌看到的都得是同一份参数，否则 `"7"` 与 `7` 会被当成两份不同的调用，熔断与「相同参数已失败过」都会漏判。归一化**只改类型不猜语义**——`"下周三"` 这类照样留给各工具的校验去拒。
    - **计划期必须拦住「执行期注定失败」的步骤**：参数错误不可重试、还会进失败指纹，模型会被堵在一条走不通的路上（2026-11-09 天气事故的形状）。所以工具步没写 `args`、或缺 schema 里的必填参数，都在 `plan_submit` 就被点名拒掉。
    - **阶段化系统提示 + 阶段化工具校验**（`me-sync/src/ai.rs`）：每轮按阶段往系统提示里追加一句「这一轮该做什么」（收尾阶段明说「不要调用任何工具」）；`phase_allows` 规定这一阶段能执行哪些工具——**没下发的工具一律不执行**（`plan_submit` 在执行期属于此列：它一旦被执行就绕过了「重列不超过 2 次」的上限）。
    - **收尾阶段模型仍想调工具时不执行**，改问一次「直接给答复」（只问一次：每次追问都是一次模型往返，请求密度顶上去会撞限流线）。见 [doc/AI设计/AI限流事故复盘.md](doc/AI设计/AI限流事故复盘.md) §5。**收尾期补答预算只有一个**（`MAX_FINAL_RETRIES`）：工具调用被丢弃、空正文两种情形共用，别再拆成两个计数器——它们会互斥，调高其中一个对另一种成因完全无效。**唯一的例外是 `plan_update`**：只在日志/轨迹**观测到**被丢弃的正是它时，下一轮只下发这一个、且只放行一次（`final_bookkeeping_used`）。
    - **收尾阶段还有第二个例外：只读业务工具**（2026-11-18 新增）。观测到被丢弃的调用里有**只读**工具时，下一轮下发只读工具集（`final_readonly_tools`）并放行一次（`final_allows_readonly` / `final_readonly_used`）。**写工具永远不放**——在收尾阶段执行 `calendar_create` / `kb_delete` 等于绕过执行期的清单与确认流程。动机：模型常在收尾阶段才发现自己漏查了数据，2026-11-18 的事故里它想补查天气却什么都调不到，只好在 thinking 里自我说服「用户说不要调工具了」，然后在回复里写下「天气详情未能获取（查询受限）」——而天气接口一直是好的。**工具被收回时必须回喂明确原因**（`final_readonly_retry_hint`）：说清「可以再调一次」，并堵住「把『没调用』写成『查询失败』」这个坑；只说「不行」的话模型会自己编一个理由，用户就会以为工具坏了。配套地，收尾阶段的系统提示要跟着换（`final_readonly_suffix` 说「可以调只读工具」），不能和 `phase_system_suffix` 的 Final 分支（说「不许调工具」）同时出现——两句话打架，模型干脆就不调。放行的收益是消费掉「想记账」这个念头，不是让它改写清单（`validate_plan` 会挡住任何改写），所以开更多次只是空转。被丢弃的调用一律写 `AiToolStatus::Skipped` 的 trace，**不要记 `Error`**——那会让 `[结果]` 变成「部分完成」，反而制造新矛盾。
    - **请求预算有两层，改一层必须想到另一层**：`build_chat_request` 的 `trim_history` 管**进对话**那一刻的历史；工具循环里追加的 `tool_result` 由 `ai::compact_tool_results` 每轮现压（超预算时把最早的压成 240 字符摘要，最近 4 条原样）。**`tool_result` 只能压缩、不能删除**——协议要求每个 `tool_call` 都有对应的 tool 消息，删一条整份请求就不合法。另外 `max_input_chars` 是整次请求的上限，`messages` 之外还有 system 与工具 schema，所以压缩前要扣 `SCHEMA_RESERVE_CHARS`。
    - **回归语料**（`crates/me-sync/tests/ai_flow_mock.rs` 末尾，前缀 `corpus_`）：每条断言**总轮数 / 工具序列 / 正文关键字段 / 清单终态与 `[结果]` 一致**。语料里的模型回答**故意不写 `[结果]`**，让引擎合成——测的是引擎口径，不是测试自己写的文案。加一条新语料的成本是「准备 store + 写 `Vec<Turn>` + 调 `run_case`」，**新增一条主路径就补一条语料**；不要用「跑得过测试」代替「说得清跑了几轮、走了哪条路」。
    - **无进展闸**（`MAX_NO_PROGRESS_ROUNDS = 3`）：连续 3 轮没拿到**业务**工具结果就收尾。它压的是「催促各占一轮、在几个阶段之间来回蹭」这种并列失效——阈值必须 ≥ `MAX_FINAL_RETRIES + 1`，否则会把「再给模型一次机会」提前掐掉。**触发时不能直接 `break`**：收尾请求只在 `Phase::Final` 下发，而这时通常还停在 `Execute`，一断线模型就再没有「把结果写出来」的机会（2026-11-12 的每日简报：10 轮一次都没进过 Final，正文留白、用户只看到工具原文）。正确做法是切 `Phase::Final` 并把一轮预算让给答复，`MAX_FINAL_RETRIES` 用完才真断线；同理轮次预算只剩最后一轮时（`_round + 1 >= MAX_TOOL_ROUNDS`）也强制收尾。兜底写 `error_text` 时**不得覆盖**已有原因，只能拼接——否则事后查库只知道「模型没写正文」，查不到为什么。
    - **`[结果]` 段落由引擎兜底**：模型调过工具却没按规范写 `[结果]` 时，引擎按清单与回执合成四行段落（只陈述事实，不替模型下结论）。
  - `ai_tools.rs` 是工具的**薄壳**：只做参数转换、限额、超时、结果映射，不许出现 `*Repo` 写方法、`*Provider` 调用，也不许自写 SQL/FTS。限额：`mail_read` 3 次/回复、`weather_get` 3 次/回复（**至少 2 次**，否则「对比两个城市」直接不可用）、`calendar_*` 5 次、`memory_upsert` 5 条；超时：邮件检索 2s / 读信 3s / 日历 5s / 记忆 5s / 天气 20s。`plan_update` 与 `plan_submit` 是纯内存、不套超时、**不占工具调用预算**。
    - **参数读取必须容忍模型的类型漂移**：`arg_str` / `arg_u32` / `arg_bool` 都认字符串标量（`"7"`、`"True"`、`"false"`），`plan_step_id` 认 `"1"`，`call_step_id` 同理。**入口的 `coerce_tool_arguments` 已挡一层，这里仍要留**：schema 未声明的自由参数（如 `plan_submit` 里 `steps[].args` 之外的自定义键）、以及直接构造 `AiToolCall` 的测试路径都不经过归一化。旧实现只认 JSON 原生类型，字符串一律**静默**返回 `None` → 退回默认值：`unread_only:"True"` 被丢掉就等于检索全部邮件，不报错也不生效，比报错更难查（2026-11-12 实测）。
    - **时间解析要认「省略秒」的 ISO-8601**（`parse_when`）：`2026-11-12T00:00+08:00` 合法，只是 `parse_from_rfc3339` 要求秒。另外接受无时区（按 `chrono::Local` 解释）与纯日期。解析失败的错误**必须带收到的原值并给例子**（`when_error`）——只说「需要带时区」而模型明明带了，它只会在时区上反复猜，三次机会全废。
    - **次数用尽的失败步仍可被真实成功回收**（`bind_step` 第 5 级）：`MAX_STEP_ATTEMPTS` 用尽会把该步置终态 `failed`，而模型常在最后一次之后才凑对参数。只绑定非终态步会让「确实查到了、清单永远失败」，`plan_update` 又因终态不可改被拒 → 模型被锁死在解不开的状态里。绑定 `failed` 步不是复活：成功回执走 `record_attempts(Done)`，状态与 `failure` 一起刷新。
  - `ai_music.rs` 是音乐工具的桥：发 `Event::AiMusicCommand` → `me-app` 用 `AudioPlayer` 执行 → `Command::AiMusicResult` 回执，**超时 3 秒**；超时按「工具错误结果」回报给模型，不让整轮失败。**超时必须是可重试的 `CoreError::Timeout`**（2026-11-09 前包成 `Validation`，等于「参数错误」：不重试、还进失败指纹，播放器扫曲库卡 3 秒就把这条调用永久堵死）。超时后必须清掉等待项，否则用户点「停止」后迟到的回执会唤醒下一次调用。
- **me-app**（[main.rs](crates/me-app/src/main.rs)、[app.rs](crates/me-app/src/app.rs)、[state.rs](crates/me-app/src/state.rs)、[notify.rs](crates/me-app/src/notify.rs)、[views/](crates/me-app/src/views/)、[views/html/](crates/me-app/src/views/html/)、[audio/](crates/me-app/src/audio/)、[browser.rs](crates/me-app/src/browser.rs)、[images.rs](crates/me-app/src/images.rs)、[fonts.rs](crates/me-app/src/fonts.rs)）
  - 这是 bin crate（`myemail`），`src/lib.rs` 为空，测试内联在各模块。
  - `main.rs` 是启动装配：数据目录 → 单实例文件锁 → 日志 → `Store::open` → 通道 → 回环 IPC 激活监听 → tokio 运行时 → `service.run` → eframe；**窗口先渲染空态，不等待网络**。第二个实例通过 `.instance.port` 里的端口 + token 请求已有实例聚焦窗口。
  - `build.rs` 检测 `assets/fonts/cjk-subset.ttf` 并设置 `cfg(has_cjk_asset)`；缺字体时运行时回退系统 CJK 字体。
  - [browser.rs](crates/me-app/src/browser.rs) 实现 `SystemBrowser`（只接受 http/https）；OAuth 授权页与设备码页交给系统浏览器。
  - 远程图片加载（[images.rs](crates/me-app/src/images.rs)）：仅 http/https、端口 80/443/8080/8443、拒绝本机/私网/CGNAT、逐跳 DNS 与重定向校验（最多 3 跳）、不发 Cookie/Referer、单张 ≤8 MB、20s 总超时（连接 8s）、并发 4、会话内缓存 ≤64 MB；设置页可整体关闭。
  - [views/html/](crates/me-app/src/views/html/) 是 v2 渲染器：`scraper` 解析 HTML5 DOM，`css.rs` 处理 CSS 子集与选择器优先级，`parse.rs` 清洗并生成扁平 `RenderedHtml`（保留 `inline-block` 列容器、`Section` 盒样式与表格单元格 padding），`layout.rs` 是排版引擎（按内容宽度测量块/行/单元格矩形，`LayoutJob` 整段断行、`line-height`/字距/逐行对齐、真实 `rowspan`/`colspan` 网格、图片占位），`mod.rs` 负责后台并发解析（`spawn_blocking`，并发 2）与结果模型。解析任务按 generation 丢弃旧结果；**节点 ≤50k、深度 ≤128、文本 ≤2MB**，超限/异常回退到 v0.1 的 `richtext` 子集。
  - AI 传输（v0.3）：[ai.rs](crates/me-proto/src/ai.rs) 一个实现同时服务 Anthropic Messages 与 OpenAI 兼容两种协议——请求体是**纯函数**（`anthropic_body` / `openai_body`，相邻同角色消息合并、`tool_result` 并入 user），流式用 [sse.rs](crates/me-proto/src/sse.rs) 的按行增量解析（一条事件被 TCP 切成两半、甚至切在 UTF-8 中间都要能拼回来）。禁重定向、连接 15s / 单轮 120s、响应 ≤4 MiB、单行 ≤256 KiB；错误 `detail` 只含状态码与类别，不含响应体。**白名单外的工具名按协议错误处理**（见 §5.4 偏差说明）。
  - AI 传输的**文本形态工具调用**（`me-proto/src/ai.rs` 的 `TextToolScanner`）：模型有时不填 `delta.tool_calls`，而是把调用写进 `delta.content`（`<tool_call><function=NAME><parameter=KEY>…`）。扫描器把标签从正文里剥掉并还原成一次真正的 `AiToolCall`——**绝不能让这段 XML 原样落进用户可见的答复**。标签可分片到达、可夹零宽字符；没收完的标签在收尾时丢掉。
  - AI 页的四块「非对话」内容：**任务清单**（`plan_update` 维护，底部清单条；**v0.5 起全部结束也默认展开**，与 v0.3 的「收起成一行」相悖，是按产品要求做的退让，别当 bug 改回去）、**删除确认卡**（`pending_delete`，确认/取消，取消只丢卡片）、**工具调用**（v0.5 起默认折叠，标题带「· 执行中」）、**检索到的邮件**（v0.5 从工具区移出，独立成块、默认展开、按 `message` 跨 trace 去重，最多 5 张 + 「还有 N 封」；点「打开邮件」在当前页原地弹阅读窗——`UiState::reader_open` 控制，切页时清除，**不能**用 `selected_message.is_some()` 代替：那样阅读窗会跟着用户跳到每个页面）。
  - AI 页（[views/ai.rs](crates/me-app/src/views/ai.rs)）：**主区永远只有对话**，设置是 `egui::Modal` 弹窗（`settings_modal`，点遮罩/Esc/「关闭」收掉，离开 AI 页自动关闭），由 `app.rs` 在顶层用 `ctx` 渲染。表单分两形态：新建只列「模型名称 / 协议 / URL 端点 / 模型实际名称 / APIKey」五项（工具与预算走默认值），编辑已有档案才展开全部参数与「测试连接 / 设为当前 / 删除」。**切换会话必须走 `UiState::select_ai_conversation`**：它把「清缓冲」和「置 `ai_messages_dirty`」绑在一起，只调 `AiPageState::select` 会让主区一直空白（切页回来时 `switch_page` 顺手置脏，才显得「回来就正常」）。
  - **顶部导航栏 AI 在第一位**（`views/mod.rs:top_bar`）：顺序是 `AI / 邮件 / 日历 / 天气 / 音乐 / 知识库 / 账户 / 设置`——AI 是主入口，其余页面是它可调用的数据源。**知识库在「音乐」之后、「账户」之前**（决策 O-04）。顺序由 `views/mod.rs` 的测试钉住。
  - **每日晨间简报**（AI 主动发起）：`app.rs` 在收到 `AiConfigChanged`（模型档案已就绪）时发一次 `Command::GenerateDailyAiBriefing`；后端判定「今天发过没有」（`meta.ai_daily_briefing` 存**本地**日期），没模型/没确认隐私/没凭证就**静默跳过**。后端建好会话后发 `Event::AiDailyBriefingStarted`，UI 据此切到 AI 页并打开该会话——否则简报只是会话列表里多出来的一行，用户根本不会注意到。简报会话里**没有用户消息**（`insert_user = false`），提示词只进本轮请求。**设置页有「每日简报」一栏**（`views/settings.rs`）：显示「内置默认 / 已自定义（N 字）」+「修改」按钮，按下打开 `Dialog::DailyBriefingPrompt` 弹窗（`views/dialogs.rs`，草稿放 `UiState::daily_briefing_draft` 而不是枚举里）。弹窗三个出口语义不同：**保存**（与默认逐字相同就存空串，避免「点开看一眼」被记成自定义）、**恢复默认**（直接清已保存值并关闭）、**取消**（丢弃草稿）。保存走 `Command::SetDailyBriefingPrompt`，只写 meta、不重跑——简报是下次启动才用的东西，当场触发会让用户莫名其妙多出一次模型调用。
  - **助手气泡的区块顺序只在 `views/ai.rs:render_turn` 一处定义**：思考 → 清单 → 工具 → 检索到的邮件 → 回答。加区块改这里，别在别处插队；`views/ai.rs` 有 `render_turn_orders_five_blocks` 钉住顺序。
  - **流式正文先 trim 再画**（`views/ai.rs:show_answer`）：模型调工具前会先吐换行（实测每轮 `text_chars=2~3`），流式期间按纯文本绘制时这些换行就是真的空行——气泡靠空行长高、正文上方留一片空白，收尾改走 Markdown 又被解析器丢掉，空白「自己消失」。流式与收尾必须对首尾空白**同一口径**。
  - **用户气泡要显式换行 + 折叠**（`views/ai.rs:show_user_message`）：`Layout::right_to_left` 下的 `ui.label` **不会换行**——它拿不到右侧边界，换行宽度算成无限大，1280 的窗口能画出 2340 宽的单行文本，RTL 从右边界往左铺，溢出部分直接跑到屏幕左侧：用户只看得见自己气泡的右半截，模型输出被推出可视区（2026-11-12 实测）。修法是 RTL 里**再套一层 `ui.vertical`** 再 `set_max_width`，`available_width` 才等于给定宽度。正文超过 `USER_MESSAGE_PREVIEW_CHARS`（480）默认折叠，`AiPageState::expanded_user_messages` 按消息 id 记展开态（纯 UI 状态、不落库）。气泡宽度一律 `.max(160).min((available - 8).max(160))`，别用 `.max(200)`——窄窗口下 200 会比面板还宽。
  - **长 URL 用 `LayoutJob` + `break_anywhere` 排版**（`views/ai.rs:bubble_job`）：egui 0.32 遇到无断点的超长 ASCII 串**会**强行折断、不会真溢出（实测 215 字符 URL 排 4 行、宽 1029 < 气泡），但断点保守、行尾留白多；命中 ≥32 字符连续 ASCII 串时开 `break_anywhere` 能压到 2 行。**只在命中时开**，否则普通英文词会被行尾拆开。
  - 音频与日历（v0.3）：[audio/](crates/me-app/src/audio/) 是音乐播放器——`walkdir` 扫描（深度 ≤8、≤2000 文件、不跟随符号链接；只认 mp3/flac/wav/ogg）、rodio 解码、独立音频线程（状态 **250ms** 回传）、`symphonia` 读标签与内嵌封面（随 rodio 一起编译，不新增 crate）、`SpectrumSink` 在音频回调里采样并整块交接给 UI 做 FFT（**48 柱**，回调线程永不阻塞）。频谱**不经 Command/Event**，播放状态也不落库。
  - 曲目信息补齐（曲目搜索）：`probe_batch` 每次 tick 取 8 首，一次产出 `AudioEvent::TrackInfo`（时长 + 标签标题 + 歌手），取代了原来的 `Durations`——分开两条事件会让每首文件开两次。`tags::read_track_info` 是**扫描专用**轻路径：与 `read_now_playing` 分开，**不读封面**（`limit_visual_bytes = 0` 在 symphonia 里不生效，实测仍会把内嵌图读出来，所以还显式跳过 visual 标签）。扫描阶段先按文件名 `艺术家 - 歌名` 推断 artist（`playlist::infer_artist`，排除 `01 - Intro`），标签到位后覆盖。2000 首约 60 秒补齐，`ensure_player` 每会话只扫一次（不是每次进页面）。
  - [views/calendar.rs](crates/me-app/src/views/calendar.rs) 与 [views/music.rs](crates/me-app/src/views/music.rs) 渲染日历与音乐页；两者都用「先 `allocate_space` 占整块、再用绝对 `Rect` 定位」而不是嵌套 panel（CentralPanel 内嵌的 `TopBottomPanel` 拿不到高度，`allocate_ui_with_layout` 会收缩父游标）。
  - **统一收件箱（v0.4 的 C1）是视图层的虚拟项**，不是数据库里的文件夹行：`folders.role` 有 CHECK 约束且 `account_id NOT NULL`，插不进一行「属于所有账户的收件箱」。状态是 `UiState.unified_inbox: bool`，与 `selected_folder` **互斥**——互斥只在 `select_unified_inbox()` / `select_folder()` / `clear_folder_selection()` 三个方法里维护，**禁止别处直接写这两个字段**（否则会出现两者同时成立的矛盾态，列表取数二义）。聚合必须在 store 层一次查完（`ReadOnlyRepo::list_unified_inbox_readonly` / `unified_unread_count_readonly`）：`folder_id IN (SELECT id FROM folders WHERE role='inbox')`（**「收件箱」是文件夹角色不是账户**，一个账户可以有多个 inbox）且**排除 `uid IS NULL`**（本地已移动、服务器身份待确认的行不该出现在聚合视图）；UI 端逐账户拉再本地合并会破坏键集分页。聚合模式多一列「账户」，且**不要求先选定单个账户**；`selected_folder.is_none()` 的空态判断必须带 `!unified_inbox`（否则统一收件箱被误判成「请选择文件夹」）。聚合视图里搜索**不按账户过滤**（`SearchQuery.accounts` 为空 = 不限），删除时按**邮件所属账户**找废件箱。
  - 天气页（[views/weather.rs](crates/me-app/src/views/weather.rs)）：**刷新以地点为单位**——`Command::RefreshWeather { id, force }` 带地点 id，`me-sync` 按地点分别计算单飞 / 60s 最小间隔 / 退避，每个地点各有一份快照。界面侧「当前地点」= 选中优先、否则默认地点；「刷新中」与失败提示也按地点分别记。侧栏地点行一行放齐：左「删除」· 中「名称」· 右「设置默认」，**按钮任何侧栏宽度下都要可见**。
  - **侧栏横向行的宽度必须交给布局算**：`available_width()` 在 horizontal 布局里返回的是**父容器**的剩余宽度，不含本行已放元素的占位。手工按它减固定宽分配会漏掉元素间的 `item_spacing`（8px）→ 每帧溢出 → 面板 `min_rect` 变宽 → egui 持久化 → 下一帧再宽 8px → **正反馈**，面板一路涨到窗口边缘（`SidePanel` 宽度上限是 `f32::INFINITY`，拦不住）。行内剩余要用 `max_rect.right() - cursor.min.x`。这类缺陷只在**多帧**下暴露，必须补「真实容器 + 连跑多帧 + 断言尺寸不漂移」的回归测试。
  - **列表按会话线程折叠**（v0.4 C5）：`UiState::thread_fold`（默认开）+ `expanded_threads: HashSet<String>`（键是 `me_core::thread_key`，允许留过期键）。渲染行统一走 `UiState::thread_rows()`——**关闭折叠时它返回恒等映射**，折叠版与关闭版共用同一条渲染路径（分成两套分支迟早画出不一样的东西）。折叠只改「画哪几行」，`messages` 永远是完整一页：多选、批量操作、分页仍按 `messages` 下标工作；`Shift` 连选的区间则按**可见顺序**算（折叠时看不见的行不该被选进来）。折叠标记画在主题列（`▸ N` / `▾ N`、后续行 `↳`），不新增列；点标记用 `thread_clicked` 拦住行点击，否则会顺带打开邮件。
  - 天气候选的行政层级（[me-core/src/weather.rs](crates/me-core/src/weather.rs) 的 `location_title`）：搜「成都」会返回成都本级 + 锦江区/龙泉驿/都江堰市一串下辖区县（`adm2` 全是「成都」），所以标题必须是 `具体地点 · 上级城市 · 省`，同名层级只显示一次；请求带 `number=20` 以免截断。
- **AI 工具**（`TOOL_SPECS`，14 个）：邮件 2（`email_search` / `mail_read`）/ 天气 2（`weather_get` / `weather_locations`）/ 日历 4（`calendar_list` / `calendar_create` / `calendar_update` / `calendar_delete`）/ 记忆 1（`memory_upsert`）/ 音乐 4（`music_search` / `music_play` / `music_state` / `music_control`）/ 清单 1（`plan_update`）。请求期按档案 9 个开关过滤（扁平 bool，`#[serde(default)]` 全开，**加字段不迁移**），**执行期再校验一次**（模型返回本轮未下发的工具 → 直接拒绝）。
  - **可重放白名单是正向列举**（`AiToolName::is_replay_safe`）：只读的 `email_search` / `mail_read` / `weather_get` / `weather_locations` / `calendar_list` / `memory_upsert` / `music_search` / `music_state` / `plan_update` 为 `true`（9 个），其余 5 个 `calendar_create` / `calendar_update` / `calendar_delete` / `music_play` / `music_control` 一律 `false`。「重新生成」那一轮只下发 `true` 的——写成「排除已知写工具」的话，以后新增有副作用的工具会默认可重放。
  - **两个工具的执行不在 `me-sync`**：
    - `calendar_delete` 只发 `Event::AiToolCalendarDeletePending`，真正的删除由用户在 AI 页卡片上点「确认删除」→ `Command::DeleteCalendarEvent`；确认后 10 秒内可 `Command::RestoreCalendarEvent` 撤销（只清 `deleted_at`，不动内容）。返回给模型的文本必须写明「在用户点确认之前这条日程仍然存在，不要声称已经删除」。
    - 四个音乐工具发 `Event::AiMusicCommand`，由 `me-app` 用 `AudioPlayer` 执行，再以 `Command::AiMusicResult` 回执（3s 超时）。播放器用 `App::ensure_player` 惰性启动，**不依赖用户先进过音乐页**。
  - 工具结果只回摘要，`tool_trace` 不存参数与结果原文。每个工具必须带 `motive`（缺失降级执行，不重试）。

- **邮件助理 & 智能分析提示（统一「邮件 AI 分析」管线，schema v11）**—— 事实源：[版本跟踪.md](doc/versiondoc/版本跟踪.md) §25；设计见 [邮件助理与智能分析提示整合规划.md](doc/邮件助理与智能分析提示整合规划.md)
  - **两个功能、一次调用**：设置页 AI 区两个独立开关（`meta.ai_mail_assistant` / `meta.ai_smart_summary`，都默认开启）。同一封 / 同一批邮件只调用**一次**无工具 `stream_chat`（`tools: []`，不写会话 / `ai_messages`）：需要摘要的邮件出 `summary` → `Event::AiSummaryReady` → 系统通知（`NotificationKind::SmartSummary`，正文不落库、不进日志）；需要日程动作的邮件出 `actions` → `ai_mail_proposals`（pending）→ 弹窗确认。只开一个开关时按功能裁剪提示词（`build_mail_ai_system_prompt(need_summary, need_actions)`）。
  - **队列与成批**（`me-sync/src/mail_ai.rs`）：入口 `note_mail_ai_new`（`engine.rs`，同步插入收件箱未读新邮件）与 `note_mail_ai_body_ready`（`indexer.rs`，正文补全 / 打开邮件缓存正文后）；主批「全就绪 / 满 10 封 / 首个就绪后 15 秒」先到先触发，晚到批 5 秒防抖，300 秒兜底过期；全局串行 1 路（`mail_ai_slots`）；测试用 `with_mail_ai_timing` 注入短窗口。
  - **资格**（flush 时统一查库）：收件箱、日期 ≥ now−7 天；`need_actions` = 助理开 ∧ 日期 ≥ `ai_mail_assistant_since`−1h ∧ 未扫描（`ai_mail_scans`）；`need_summary` = 摘要开 ∧ 日期 ≥ `ai_smart_summary_since`−1h ∧ 未读 ∧ 未在 `meta.ai_smart_summary_done`（JSON 数组，FIFO 上限 500，只存 message id）。`since` 首次写入 = 当前时刻，从关到开重置为 now 并补扫宽限窗口；无模型 / 未确认隐私 / 无凭证时静默跳过且不写 done / scan。
  - **单次调用与重试**（`me-core/src/mail_ai.rs`）：输入每封 ≤1200 字、整批 ≤12000 字；输出预算 `clamp(1024, 4096)`；每封 ≤2 动作、整批 ≤10 动作。截断（`is_truncated`：`max_tokens`/`length` 或 JSON 括号不闭合）走精简提示重试一次（每封 ≤1、整批 ≤5、摘要 ≤100 字），仍截断不写 done / scan；网络 / 超时（60s）/ 非截断解析失败原样重试一次，仍失败摘要不写 done、助理邮件记 `ai_mail_scans.outcome='failed'`。分发前重读两个原子开关（在途关闭的功能输出丢弃）、`need_actions=false` 邮件的动作丢弃、批内去重（同邮件 + 同 kind + 同目标）。
  - **提示词口径与解析容错（2026-12-30 真机调优）**：模型判断刻意**激进**（用户弹窗兜底）——拿不准也先提议、宁可多提不漏；邮件只给日期无具体时刻（「明天来我家」）按全天 `all_day=true`（`start` 写 `YYYY-MM-DD`）；口语化取消 / 改期也提议。用户提示词带**日期换算参照表**（`build_date_reference_table`：今天 / 明天 / 后天 / 大后天 + 4~7 天后，带日期与星期，要求照抄不心算）。确定性兜底 `correct_relative_action_dates`：正文只有一个相对日期词且无其它日期锚点时，把新增动作的 `start_utc` / `end_utc` 平移到正确日期（保留时刻与时长），`run_mail_ai_batch` 分发前调用并 warn 日志。解析宽松：`event_id` / `mail` 接受数字字符串（`json_u64_lenient`）、`all_day` 接受 `"true"`/`"false"`（`json_bool_lenient`）。丢弃动作的 warn 日志附带模型原始输出片段（≤600 字）。
  - **三种动作**（`me-core/src/mail_assistant.rs:MailProposalAction`）：`CalendarEvent`（新增）/ `CalendarUpdate`（修改，带原值快照）/ `CalendarDelete`（删除，带目标快照）。生成前校验目标日程存在且所属日历可见；修改以目标当前值为底叠加变更字段并保留 `calendar_id / timezone / rrule / exdates / reminders`，新 `end_utc <= now` 丢弃；日程清单取全部日历未来 30 天（`list_series_in_range` → `expand_event` 展开重复系列 → 最近 50 条），重复日程在提示词与弹窗都标注「作用于整条系列」（不支持仅此次）。
  - **确认执行**（`me-sync/src/mail_assistant.rs:handle_accept_mail_proposal`）：按动作分支；修改 / 删除先做快照冲突检测（当前日程与快照不一致 → 自动 `dismissed` + 提示「目标日程在提议后已变化，请重新分析该邮件」，不覆盖）；新增保持查重（`find_duplicate_event`）与 `create_event(Actor::Assistant)`；忽略只改 `dismissed`。
  - **schema v11**（`me-store/src/migrations.rs:migrate_v10_to_v11` / `rebuild_mail_proposals_v11`）：重建 `ai_mail_proposals`，唯一约束 `UNIQUE(message_id, kind)` → `UNIQUE(message_id, kind, payload_json)`（同邮件同 kind 不同 payload 允许，支持每封多个动作）；旧数据 `kind='calendar_event'` 原样搬入；`ai_mail_scans` 不变。
  - **UI 弹窗**（`views/assistant.rs:show`）：按动作渲染三种文案与按钮（添加到日程 / 修改日程 / 删除日程）；修改展示原日程 → 新日程，删除展示目标日程；`MailProposalView.recurring` 由 `refresh_mail_proposals` 用 `get_calendar_event_readonly` 查 `rrule` 得出，重复日程显示「将修改 / 删除整条系列」；过期过滤：新增按开始时间、修改按 `end_utc <= now`、删除不过滤。设置页两处说明同步（三种动作 + 共用一次模型分析）。
  - **测试**：`me-core` `mail_ai` / `mail_assistant` 内联；`me-store/tests/{mail_assistant_store,migration_v10_v11}.rs`；`me-sync/src/mail_assistant.rs` 内联（确认执行三分支 + 冲突）、`me-sync/tests/mail_ai_merge.rs`（26 项全链路）；`me-app` `views::assistant` / `views::settings` 内联。

## 必须保持的行为不变量

- **标志位本地优先**：本地变更先写 `messages.flags` + `pending_flags`（目标态，UPSERT 合并），再异步回写服务器；服务器标志回拉时，有 `pending_flags` 的行以本地目标态为准。
- **全部已读**：`Command::MarkAllRead { folders }`（`me-sync/src/lib.rs:handle_mark_all_read`）遍历文件夹全部分页中的未读邮件，`apply_local_flags` 置 `SEEN` 后触发 `flush_flags`；`flush_flags_with_session` 按（文件夹、目标标志）分组批量 `UID STORE`，用 `pending_flags_for_account` 只取当前账户，循环推送直到清空（失败项本轮跳过）。邮件页「刷新」右侧按钮；统一收件箱作用于所有账户 `role=inbox` 的文件夹。
- **删除路径**：移入废件箱用 MOVE，否则 COPY + `\Deleted`；永久删除/清空废件箱要求 `UIDPLUS`，否则禁用并提示。待同步操作写 `pending_ops`，`message_id` 用 `ON DELETE SET NULL`，不能级联丢掉队列。
- **草稿**：本地草稿是唯一事实源；发送前固定 `Message-ID`；SMTP 成功但归档失败要发 `SendCompleted { archived: false }` 并支持 `RetryArchive`。**Bcc 存在 `drafts.bcc_addrs`（本地明文库），绝不写入 RFC 5322 原文**；重新打开草稿时从该列恢复。
- **凭证**：`AuthCredential` 的 `Debug` 必须保持脱敏（密码与 access token 输出 `<redacted>`）。密码/授权码只进系统密钥库（`keyring`），keyring 不可用时仅进程内存；OAuth 刷新令牌只进 keyring、访问令牌只在内存（`me-sync/src/auth.rs` 的 `TokenManager`）。日志不得记录正文、凭证、snippet 或完整邮箱（用 `mask_email`）。
  - **例外**：AI 的 `AiModel.api_key` 明文存 `meta.ai_models`（用户明确要求「key 与其他参数一样的保存方式」，见 v03 文档偏差 5）；天气 API Key 也与 Host 一起明文存 `meta.weather_api_key`（用户要求「跟 Host 一起保留」，见偏差 7——keyring 在部分 Windows 环境写入静默失败，导致退出应用后失效）。两者仍需过 `Debug` 脱敏、仍不得进 `tracing`；天气配置弹窗只用暗文（密码框）显示，不回显明文。
- **TLS**：统一 rustls；`deny.toml` 禁止 OpenSSL / native-tls；默认隐式 TLS / STARTTLS，明文 TLS 需 `plaintext_tls_ack` 显式确认。
- **缓存布局**：`%APPDATA%\MyEmail\`（其他平台 `dirs::data_dir()`）下 `myemail.db`、`bodies/`、`raw/*.eml.gz`、`attach/`、`drafts/`、`logs/`（按天滚动保留 7 天）。磁盘剩余 <500 MB（`MIN_FREE_BYTES`）暂停后台补全并提示；这个检查在 `me-sync/src/indexer.rs` 与 `me-sync/src/ai.rs`（`me-store::disk_space_ok()` 目前只有测试调用）。`attach/` 可通过设置重定位：`meta.attachment_dir` 保存绝对路径（空=默认），迁移会复制文件、重写 `attachments.local_path` 并删除旧目录；新目录须为空或带 `cache::ATTACHMENT_MARKER`。
- **事件载荷**是快照；不要让 UI 依赖「事件一定送达」来维护关键状态。

## 测试布局

| 位置 | 内容 |
| --- | --- |
| `crates/me-core/src/*.rs` 内联 | 标志位、snippet、日期回退、附件上限、事件分类、AI 请求构建、任务清单校验、重复规则展开 |
| `crates/me-store/tests/store_schema.rs` | schema、外键、FTS 增删改、去重、分页、标志合并、缓存不变量 |
| `crates/me-store/tests/migration_v1_v2.rs` | 冻结 v1 DDL → 迁移：备份、纯加列、Drafts 清理、级联/`foreign_key_check`、失败回滚 |
| `crates/me-store/tests/draft_sync_store.rs` | Bcc、同步状态、候选/墓碑、服务器身份唯一、冲突副本 |
| `crates/me-store/tests/calendar_store.rs` | 日历/事件 CRUD、重复范围查询（一次性与未结束重复两条路）、提醒候选、例外读取 |
| `crates/me-store/tests/ai_store.rs` | AI 仓储：会话/消息分页与正序、JSON 往返、孤儿 `streaming` 修复、超长截断、实体去重/别名/关联/200 上限 |
| `crates/me-store/tests/mail_assistant_store.rs` | 邮件助理仓储：提议创建/列表/去重、单向幂等 resolve、扫描标记、删邮件级联 |
| `crates/me-store/tests/migration_v9_v10.rs` | v9 → v10：邮件助理两张表建表、既有数据不变、升级后可用、新库 v10 |
| `crates/me-store/tests/migration_v10_v11.rs` | v10 → v11：`ai_mail_proposals` 唯一约束重建（旧数据保留、同邮件同 kind 不同 payload 可写、相同 payload 幂等）、新库 v11 |
| `crates/me-store/src/weather.rs` 内联 | 地点上限 8、默认地点唯一、快照往返与版本失效 |
| `crates/me-store/tests/knowledge_store.rs` | 知识库仓储：文档入库、语块切分、FTS 命中、向量写入、**`delete_doc_deep` 四步**、邮件窗口与删除级联 |
| `crates/me-store/tests/migration_v8_v9.rs` | v8 → v9：`kb_documents` / `kb_chunks` / `kb_chunks_fts` / `kb_doc_entities` 建表、累积式 DDL、幂等 |
| `crates/me-proto/tests/proto_mock.rs` | mock IMAP 时序 + IDLE |
| `crates/me-proto/tests/oauth_mock.rs` | OAuth 授权码/刷新/设备码/错误分类/响应上限 |
| `crates/me-proto/tests/mime_fixtures.rs` | `.eml` 夹具（纯文本/multipart/仅 HTML/中文主题/缺 Date/畸形） |
| `crates/me-sync/tests/sync_mock.rs` | 真实 store + mock IMAP 的同步链路、去重、IDLE 触发同步 |
| `crates/me-sync/tests/draft_sync_mock.rs` | 草稿推送/导入/冲突/墓碑删除 |
| `crates/me-sync/tests/oauth_flow_mock.rs` | 回环授权回调、设备码 pending→token、重新授权 |
| `crates/me-sync/tests/weather_flow.rs` | 天气用例：城市搜索、多地点各自取数、按地点刷新与退避、失败保留缓存、配置保存/测试连接/密钥跨重启 |
| `crates/me-sync/tests/calendar_flow.rs` | 日历用例：事件增删改、提醒去重、重复展开后的范围查询 |
| `crates/me-sync/tests/retrieval_eval.rs` | 检索评测：20 条问答对 × 三路召回（RRF / KNN / FTS），断言 `Hit@8` |
| `crates/me-sync/src/mail_assistant.rs` 内联 | 邮件助理确认执行：新增 / 修改（保留 rrule 与 reminders）/ 删除（软删）三分支、快照冲突自动 dismissed 不覆盖、目标不存在、进行中的日程可修改 |
| `crates/me-sync/tests/mail_ai_merge.rs` | 统一「邮件 AI 分析」27 项：双开单次调用同时出摘要+动作、只开其一裁剪提示词、取消→删除/改期→修改/邀请→新增、一封多动作、多封同批、网络失败与截断重试、连续截断不写标记、归属过滤与批内去重、在途关闭开关、日程清单（30 天 / 50 条 / 重复展开 / 跳过已取消）、两开关全关→重开补扫、无模型/未确认隐私跳过、相对日期兜底纠正等 |
| `crates/me-sync/tests/ai_flow_mock.rs` | AI 编排：脚本化 `MockAiProvider` 的流式、工具循环与结果回灌、取消、401 分类、隐私确认拦截、工具开关收紧请求、重新生成只下发可重放工具（5 个有副作用的工具逐个断言）、已关闭工具在执行期被拒、清单建立/推进/落库/催促、取消时步骤标 `Skipped`、`calendar_delete` 只发确认不删库 |
| `crates/me-app/src/views/html/tests.rs` | HTML 清洗、CSS 子集、inline-block 结构、行高/对齐、表格跨度、宽度约束、URL 白名单、超限 |
| `crates/me-app/src/views/ai.rs` 内联 | 会话切换清态、流式增量覆盖、配置快照不覆盖正在编辑的草稿、模型 id 不冲突、会话回退到当前模型；离屏跑帧断言「设置是弹窗（主区仍有对话）」与「新建表单只有五项、编辑态仍有全参数」 |
| `crates/me-app/src/views/calendar.rs` 内联 | 日历视图与重复展开 |
| `crates/me-app/src/views/weather.rs` 内联 | 侧栏布局、逐地点刷新状态 |
| `crates/me-app/src/views/music.rs` 内联 | 曲目匹配（`match_tracks` / AI 共用 `find_tracks`）、搜索过滤后的行数与 footer「n / N 首」、搜索框 hint 随字段变、空结果专属文案、pinned 行只在「在播不匹配」时出现、点筛选行发出的是**曲库索引**、空结果时 next/prev 禁用而播放仍可用、侧栏多帧宽度不漂移 |
| `crates/me-core/src/music.rs` 内联 | 作用域：next/prev 只在集合内、末尾停、集合外 `select` 拒绝、`set_scope(None)` 恢复、`replace_tracks` 清 scope、**顺序模式游标按 position 而非索引**、在播不匹配钉队首、空集合不打断播放、`pin` 替换不累积、pinned 项跨 `set_order`/`set_scope` 保留 |
| `crates/me-app/src/audio/*` 内联 | 播放状态机、频谱、标签与封面、目录扫描 |
| `crates/me-app/src/*` 内联 | 地址解析/校验、HTML 表格、远程图片 URL 校验 |
| `crates/me-core/src/ai_plan.rs` 内联 | 清单校验：步数 1–8、非法 capability、标题/能力不可变、状态不可回退、首次必须给 goal、按 id 合并 |

## 其他

- 工具链由 [rust-toolchain.toml](rust-toolchain.toml) 固定为 `stable`（不写死版本，避免镜像缺包）；edition 2024，MSRV 1.89（`rusqlite 0.41` / `libsqlite3-sys 0.39` 的要求，见 `cargo deny` 的 SQLite 说明）。**CI 的 clippy 版本单独写死在 [ci.yml](.github/workflows/ci.yml)（当前 `1.99.1`）**——本机 stable 受镜像限制常落后于官方 stable，`@stable` 会让新 lint 只在 CI 冒出来（2026-11-17：`needless_range_loop` 在 1.100.0 新增，本机 1.99.1 复现不出）。升 CI 版本时同步升本机再跑一遍门禁。
- 新增依赖先核对 [deny.toml](deny.toml) 的许可证白名单，并跑 `cargo deny check`。CI 工作流见 [.github/workflows/ci.yml](.github/workflows/ci.yml)（**只在 windows-latest 上跑** fmt / clippy / test / deny）。
- HTML v2 依赖 `scraper`（html5ever/selectors）、`cssparser`、`url`；不引入 WebView 或 JS 引擎。邮件正文字体族（`myemail-email` / `-bold` / `-mono`）在运行时从系统字体装配，找不到时回退内置字体。OAuth/HTML 的令牌与正文都不得进入日志。
- `target/`、`dist/`、`checktemp/`、`.review/` 是本机构建产物、发布包与审查报告，不是源码。
- 本机运行脚本用 `python`（`python3` 是 Windows 商店占位符）。
- HTML 性能基准（release）：`cargo test -p me-app large_html_parse --release -- --ignored --nocapture`（930 KB ≈ 35 ms）与 `large_table_parse`（1000×5 表格 ≈ 13 ms）。
