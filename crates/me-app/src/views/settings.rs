//! 设置页：主题、后台补全、缓存占用与清理、重建索引、日志目录、明文缓存告知。

use std::path::Path;

use eframe::egui::{self, Color32, RichText};

use me_core::{Command, ThemeMode};

use crate::state::{ConfirmAction, ConfirmDialog, Dialog, ToastKind, UiState};

/// 设置页滚动区：铺满中央面板。
///
/// 默认 `auto_shrink` 会收窄到内容宽度，滚动条停在内容右侧而不是页面最右侧。
fn page_scroll_area() -> egui::ScrollArea {
    egui::ScrollArea::vertical()
        .id_salt("settings_page")
        .auto_shrink([false, false])
}

/// 简报提示词弹窗的初值：已自定义就用用户原文，否则用内置默认。
///
/// 默认值也填进输入框（而不是留空 + 占位提示）：用户点「修改」时要能看见
/// 实际会发出去的那份提示词，才判断得出该「加一句」还是「整段重写」。
pub(crate) fn daily_briefing_text(state: &UiState) -> String {
    let custom = state.daily_briefing_prompt.trim();
    if custom.is_empty() {
        me_core::ai::DAILY_BRIEFING_PROMPT.to_string()
    } else {
        custom.to_string()
    }
}

pub fn show(
    state: &mut UiState,
    commands: &mut Vec<Command>,
    cache_dir: Option<&Path>,
    ui: &mut egui::Ui,
) {
    ui.heading("设置");
    ui.add_space(6.0);

    // 容量下拉的本地草稿：只有用户真选了别的值才发命令，
    // 否则每次重绘都会推一次设置（ComboBox 打开时也会触发）。
    let mut capacity = state.knowledge.settings.mail_capacity;

    page_scroll_area().show(ui, |ui| {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(RichText::new("AI 服务").strong());
            crate::views::ai::settings_section(state, commands, ui);
        });

        ui.add_space(8.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(RichText::new("每日简报").strong());
            ui.horizontal(|ui| {
                let custom = state.daily_briefing_prompt.trim();
                let (badge, color) = if custom.is_empty() {
                    ("当前：内置默认提示词".to_string(), Color32::GRAY)
                } else {
                    (
                        format!("当前：已自定义（{} 字）", custom.chars().count()),
                        Color32::from_rgb(120, 170, 240),
                    )
                };
                ui.label(RichText::new(badge).small().color(color));
                if ui.button("修改").clicked() {
                    state.daily_briefing_draft = daily_briefing_text(state);
                    state.dialog = Dialog::DailyBriefingPrompt;
                }
            });
            ui.label(
                RichText::new(
                    "每天第一次启动时，AI 会自己发一份简报。提示词里写清要哪几段、\
                     每段怎么呈现即可；留空或用「恢复默认」就回到内置版本。",
                )
                .small()
                .color(Color32::GRAY),
            );
        });

        ui.add_space(8.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(RichText::new("邮件助理").strong());
            let mut on = state.ai_mail_assistant;
            if ui
                .checkbox(
                    &mut on,
                    "开启邮件助理（AI 阅读新邮件并提议日程新增 / 修改 / 删除）",
                )
                .changed()
            {
                state.ai_mail_assistant = on;
                commands.push(Command::SetAiMailAssistant { enabled: on });
            }
            ui.label(
                RichText::new(
                    "默认开启。开启后，新到收件箱的邮件会发给你配置的模型，判断有没有值得办的日程\
                     （例如会议邀请 → 添加日程、改期邮件 → 修改日程、取消邮件 → 删除日程）。\
                     AI 只提出建议，必须你在弹窗里点确认后才会写入日历。\
                     与「智能分析提示」同时开启时共用同一次模型分析，不会重复调用；\
                     每批新邮件会产生一次模型调用费用；关闭后不再分析新邮件。",
                )
                .small()
                .color(Color32::GRAY),
            );
            if on {
                match ai_model_blocker(state) {
                    Some(AiModelBlocker::NoModel) => {
                        ui.label(
                            RichText::new("还没有配置模型：请先在上方「AI 服务」里添加模型并确认隐私说明。")
                                .small()
                                .color(Color32::from_rgb(220, 130, 130)),
                        );
                    }
                    Some(AiModelBlocker::NoPrivacyAck) => {
                        ui.label(
                            RichText::new(
                                "当前模型所属协议还没有确认隐私说明：请先在上方「AI 服务」里确认，\
                                 否则新邮件不会被分析。",
                            )
                            .small()
                            .color(Color32::from_rgb(220, 130, 130)),
                        );
                    }
                    None => {}
                }
            }
        });

        ui.add_space(8.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(RichText::new("智能分析提示").strong());
            let mut on = state.ai_smart_summary;
            if ui
                .checkbox(&mut on, "开启智能分析提示（新邮件到达时由 AI 总结并弹出系统通知）")
                .changed()
            {
                state.ai_smart_summary = on;
                commands.push(Command::SetAiSmartSummary { enabled: on });
            }
            ui.label(
                RichText::new(
                    "默认开启。新到收件箱的邮件会在正文缓存后合并成一次模型调用并弹系统通知\
                     （只弹通知、不写入 AI 会话、不保存总结内容）。与「邮件助理」同时开启时\
                     共用同一次模型分析，不会重复调用。每批新邮件会产生一次模型调用费用；\
                     窗口在前台时不弹系统通知；需保持「后台补全正文」开启（否则仅在你打开邮件缓存\
                     正文后才会总结）；关闭后不再总结。",
                )
                .small()
                .color(Color32::GRAY),
            );
            if on {
                match ai_model_blocker(state) {
                    Some(AiModelBlocker::NoModel) => {
                        ui.label(
                            RichText::new("还没有配置模型：请先在上方「AI 服务」里添加模型并确认隐私说明。")
                                .small()
                                .color(Color32::from_rgb(220, 130, 130)),
                        );
                    }
                    Some(AiModelBlocker::NoPrivacyAck) => {
                        ui.label(
                            RichText::new(
                                "当前模型所属协议还没有确认隐私说明：请先在上方「AI 服务」里确认，\
                                 否则新邮件不会被总结。",
                            )
                            .small()
                            .color(Color32::from_rgb(220, 130, 130)),
                        );
                    }
                    None => {}
                }
            }
        });

        ui.add_space(8.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(RichText::new("外观").strong());
            ui.horizontal(|ui| {
                let mut theme = state.theme;
                ui.radio_value(&mut theme, ThemeMode::System, "跟随系统");
                ui.radio_value(&mut theme, ThemeMode::Light, "浅色");
                ui.radio_value(&mut theme, ThemeMode::Dark, "深色");
                if theme != state.theme {
                    state.theme = theme;
                    commands.push(Command::SetTheme(theme));
                }
            });
        });

        ui.add_space(8.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(RichText::new("通知").strong());
            // 只画 `WIRED`：知识库那两类要等批 4 / 批 7 接上，
            // 先摆一个勾了也不生效的开关比不摆更糟。
            for kind in me_core::NotificationKind::WIRED {
                let mut on = state.notification_prefs.is_on(kind);
                if ui.checkbox(&mut on, kind.label()).changed() {
                    state.notification_prefs.set(kind, on);
                    commands.push(Command::SetNotificationPref { kind, on });
                }
            }
            ui.label(
                RichText::new(
                    "系统通知只在应用不在前台时发（前台有应用内提示）。同类通知有冷却：\
                     同步失败 30 分钟，避免同步多个账户时连弹。\
                     点击通知不会跳转。",
                )
                .small()
                .color(Color32::GRAY),
            );
        });

        ui.add_space(8.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(RichText::new("同步与索引").strong());
            let mut backfill = state.body_backfill;
            if ui
                .checkbox(&mut backfill, "后台补全正文并写入全文索引")
                .changed()
            {
                state.body_backfill = backfill;
                commands.push(Command::SetBodyBackfill { enabled: backfill });
            }
            ui.label(
                RichText::new(
                    "关闭后，只有打开过的邮件正文可被搜索。同步触发为启动、手动刷新与实时同步。",
                )
                .small()
                .color(Color32::GRAY),
            );
            ui.add_space(4.0);
            let mut realtime = state.realtime_sync;
            if ui
                .checkbox(&mut realtime, "实时同步（IDLE，不可用时自动降级轮询）")
                .changed()
            {
                state.realtime_sync = realtime;
                commands.push(Command::SetRealtimeSync { enabled: realtime });
            }
            ui.horizontal(|ui| {
                ui.label("默认轮询间隔");
                ui.add(
                    egui::DragValue::new(&mut state.poll_interval_secs)
                        .range(me_core::MIN_POLL_SECS..=me_core::MAX_POLL_SECS)
                        .suffix(" 秒"),
                );
                if ui.button("应用").clicked() {
                    commands.push(Command::SetPollInterval {
                        secs: state.poll_interval_secs,
                    });
                }
            });
            ui.label(
                RichText::new(
                    "只监听收件箱（INBOX）；IDLE 连续失败 3 次后自动改用轮询。\
                     服务器不推送时，IDLE 空闲到「默认轮询间隔」也会强制同步一次——\
                     所以背景收信的最差延迟就是这个间隔（默认 60 秒）。轮询会与手动同步共用连接。",
                )
                .small()
                .color(Color32::GRAY),
            );
            if !state.accounts.is_empty() {
                ui.add_space(6.0);
                ui.label(RichText::new("账户级实时覆盖").small().strong());
                for account in state.accounts.clone() {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(&account.email)
                                .small()
                                .color(Color32::GRAY),
                        );
                        let mut idle = account.idle_enabled;
                        ui.checkbox(&mut idle, "IDLE");
                        let mut custom = account.poll_interval_secs.is_some();
                        ui.checkbox(&mut custom, "自定义轮询");
                        let mut interval =
                            account.poll_interval_secs.unwrap_or(state.poll_interval_secs);
                        if custom {
                            ui.add(
                                egui::DragValue::new(&mut interval)
                                    .range(me_core::MIN_POLL_SECS..=me_core::MAX_POLL_SECS)
                                    .suffix(" 秒"),
                            );
                        }
                        if ui.small_button("应用").clicked() {
                            commands.push(Command::SetAccountRealtime {
                                account: account.id,
                                enabled: idle,
                                poll_interval_secs: custom.then_some(interval),
                            });
                        }
                    });
                }
            }
            ui.add_space(4.0);
            if ui.button("重建全文索引").clicked() {
                state.toast(ToastKind::Info, "正在重建索引…");
                commands.push(Command::RebuildIndex);
            }
            ui.label(
                RichText::new("用于兜底修复：清空 FTS 后按已缓存正文重新导入。")
                    .small()
                    .color(Color32::GRAY),
            );
        });

        ui.add_space(8.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(RichText::new("知识库").strong());

            // ---- 邮件自动入库容量 ----
            ui.horizontal(|ui| {
                ui.label("邮件自动入库");
                let current = state.knowledge.settings.mail_capacity;
                egui::ComboBox::from_id_salt("kb_mail_capacity")
                    .selected_text(capacity_label(current))
                    .width(160.0)
                    .show_ui(ui, |ui| {
                        for option in [0u32, 50, 100, 200, 500, 1000] {
                            ui.selectable_value(
                                &mut capacity,
                                option,
                                capacity_label(option),
                            );
                        }
                    });
                if capacity != current {
                    commands.push(Command::SetKnowledgeMailCapacity { capacity });
                }
            });
            ui.label(
                RichText::new(
                    "只索引最新 N 封邮件（全局总量，不是每个账户各 N 封）。\
                     超出容量的旧条目会连同向量一起清掉；调小容量会立刻触发清理。\
                     设为「关闭」后不再自动入库，已有条目仍可搜索。",
                )
                .small()
                .color(Color32::GRAY),
            );

            // ---- 语义检索状态 ----
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("语义检索");
                match state.knowledge.settings.embed_model.as_deref() {
                    Some(model) => {
                        ui.label(
                            RichText::new(format!("已就绪（{model}）"))
                                .color(Color32::from_rgb(0x2E, 0x9E, 0x5B)),
                        );
                    }
                    None => {
                        ui.label(
                            RichText::new("未启用（仅关键词检索）")
                                .color(Color32::from_rgb(0xE0, 0x8A, 0x1E)),
                        );
                    }
                }
                if state.knowledge.settings.embed_declined
                    && ui.button("重新启用").clicked() {
                        commands.push(Command::SetKbEmbedDeclined { declined: false });
                        state.knowledge.settings.embed_declined = false;
                        state.knowledge.settings.embed_model = None;
                    }
            });
            ui.label(
                RichText::new(
                    "嵌入模型是外置文件（约 96 MB，来自 ModelScope），只在本机推理，\
                     邮件与文档内容不会因此上传。模型就绪后，之前只分块的条目会自动补向量。",
                )
                .small()
                .color(Color32::GRAY),
            );

            // ---- 导入确认与转换器 ----
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if !state.knowledge.settings.llm_ack {
                    ui.label(
                        RichText::new("尚未确认 PDF/PPT 的模型费用与隐私提示")
                            .small()
                            .color(Color32::from_rgb(0xE0, 0x8A, 0x1E)),
                    );
                    if ui.small_button("重新显示提示").clicked() {
                        commands.push(Command::SetKbLlmAck { accepted: false });
                        state.knowledge.settings.llm_ack = false;
                    }
                }
                ui.label(
                    RichText::new(format!(
                        "老格式转换器：{}",
                        converter_label(state.knowledge.settings.converter.as_deref())
                    ))
                    .small()
                    .color(Color32::GRAY),
                );
                if ui.small_button("重新检测").clicked() {
                    commands.push(Command::RecheckKbConverter);
                }
            });
            ui.label(
                RichText::new(
                    "转换器用于 .doc / .ppt 等老格式：优先用 LibreOffice（soffice），\
                     没有就用本机 Word / PowerPoint。两者都没有时，这些格式无法导入——\
                     先转成 .docx / .pptx 即可。",
                )
                .small()
                .color(Color32::GRAY),
            );
        });

        ui.add_space(8.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(RichText::new("草稿").strong());
            let mut auto_sync = state.draft_server_sync;
            if ui
                .checkbox(&mut auto_sync, "自动把本地草稿同步到服务器草稿箱")
                .changed()
            {
                state.draft_server_sync = auto_sync;
                commands.push(Command::SetDraftServerSync { enabled: auto_sync });
            }
            ui.label(
                RichText::new(
                    "关闭后仍会拉取服务器草稿；本地修改只在你手动点击“保存到服务器”时上传。冲突始终保留两份。",
                )
                .small()
                .color(Color32::GRAY),
            );
            if state.draft_bulk_upload_pending {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("检测到从未上传过的旧草稿（v0.1 迁移）")
                        .color(Color32::from_rgb(190, 140, 40)),
                );
                ui.horizontal(|ui| {
                    if ui.button("上传这些旧草稿").clicked() {
                        state.draft_bulk_upload_pending = false;
                        commands.push(Command::ConfirmDraftBulkUpload { accept: true });
                    }
                    if ui.button("保持仅本地").clicked() {
                        state.draft_bulk_upload_pending = false;
                        commands.push(Command::ConfirmDraftBulkUpload { accept: false });
                    }
                });
            }
        });

        ui.add_space(8.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(RichText::new("阅读").strong());
            let mut mode = state.html_renderer;
            ui.radio_value(
                &mut mode,
                me_core::HtmlRendererMode::Enhanced,
                "增强 HTML 渲染（表格跨度 / 内联样式 / 背景色）",
            );
            ui.radio_value(
                &mut mode,
                me_core::HtmlRendererMode::Legacy,
                "简化渲染（回退到 v0.1 子集）",
            );
            if mode != state.html_renderer {
                state.html_renderer = mode;
                state.html_rendered = None;
                state.html_job = None;
                commands.push(Command::SetHtmlRenderer { mode });
            }
            ui.label(
                RichText::new(
                    "增强模式在后台解析 HTML，不执行脚本、不加载外部 CSS/字体；超限或异常时自动回退到简化视图。远程图片策略不变。",
                )
                .small()
                .color(Color32::GRAY),
            );
        });

        ui.add_space(8.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(RichText::new("高级：OAuth 客户端").strong());
            ui.label(
                RichText::new(
                    "留空表示使用构建期默认 client_id；client_secret 只能构建期注入，不在此处保存。",
                )
                .small()
                .color(Color32::GRAY),
            );
            ui.horizontal(|ui| {
                ui.label("Google client_id");
                ui.add(
                    egui::TextEdit::singleline(&mut state.oauth_google_client_id)
                        .desired_width(280.0)
                        .hint_text("构建期默认 / 自定义 public client"),
                );
                if ui.button("应用").clicked() {
                    commands.push(Command::SetOAuthClient {
                        provider: me_core::OAuthProvider::Google,
                        config: me_core::OAuthClientConfig {
                            client_id: state.oauth_google_client_id.trim().to_string(),
                            tenant: None,
                        },
                    });
                }
            });
            ui.horizontal(|ui| {
                ui.label("Microsoft client_id");
                ui.add(
                    egui::TextEdit::singleline(&mut state.oauth_microsoft_client_id)
                        .desired_width(220.0)
                        .hint_text("构建期默认 / 自定义 public client"),
                );
                ui.label("tenant");
                ui.add(
                    egui::TextEdit::singleline(&mut state.oauth_microsoft_tenant)
                        .desired_width(120.0)
                        .hint_text("common"),
                );
                if ui.button("应用").clicked() {
                    commands.push(Command::SetOAuthClient {
                        provider: me_core::OAuthProvider::Microsoft,
                        config: me_core::OAuthClientConfig {
                            client_id: state.oauth_microsoft_client_id.trim().to_string(),
                            tenant: Some(state.oauth_microsoft_tenant.trim().to_string())
                                .filter(|tenant| !tenant.is_empty()),
                        },
                    });
                }
            });
        });

        ui.add_space(8.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(RichText::new("隐私").strong());
            let mut remote = state.remote_images;
            if ui
                .checkbox(&mut remote, "自动加载邮件正文中的远程图片")
                .changed()
            {
                state.remote_images = remote;
                commands.push(Command::SetRemoteImages { enabled: remote });
            }
            ui.label(
                RichText::new(
                    "开启后，图片服务器会知道你在何时阅读了邮件，并可能看到你的 IP。\
                     关闭后只渲染内嵌（cid / data）图片，远程图片显示为可点击的浏览器链接。",
                )
                .small()
                .color(Color32::GRAY),
            );
        });

        ui.add_space(8.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(RichText::new("本地缓存").strong());
            ui.horizontal(|ui| {
                if ui.button("刷新占用").clicked()
                    && let Some(dir) = cache_dir {
                        let mut total = dir_size(dir);
                        // 附件目录可能被重定位到缓存根目录之外，需单独计入。
                        if let Some(attach) = state.attachment_dir.as_deref()
                            && !attach.starts_with(dir)
                        {
                            total = total.saturating_add(dir_size(attach));
                        }
                        state.cache_size_bytes = total;
                    }
                ui.label(format!("当前占用：{}", crate::app::human_bytes(state.cache_size_bytes)));
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("附件下载目录");
                let effective = state
                    .attachment_dir
                    .clone()
                    .or_else(|| cache_dir.map(|dir| dir.join("attach")));
                let display = effective
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "（加载中）".into());
                ui.label(RichText::new(display).small().color(Color32::GRAY));
                if ui.button("更改…").clicked() {
                    let mut dialog = rfd::FileDialog::new();
                    if let Some(dir) = effective.as_ref() {
                        dialog = dialog.set_directory(dir);
                    }
                    if let Some(picked) = dialog.pick_folder() {
                        state.toast(ToastKind::Info, "正在迁移附件目录…");
                        commands.push(Command::SetAttachmentDir {
                            path: Some(picked),
                        });
                    }
                }
                if ui.button("恢复默认").clicked() {
                    state.toast(ToastKind::Info, "正在恢复默认附件目录…");
                    commands.push(Command::SetAttachmentDir { path: None });
                }
            });
            ui.label(
                RichText::new(
                    "更改后会把已下载的附件迁移到新目录，并同步更新本地路径；新目录需为空或此前由 MyEmail 使用。",
                )
                .small()
                .color(Color32::GRAY),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button("清理全部账户缓存").clicked() {
                    state.dialog = Dialog::Confirm(ConfirmDialog {
                        title: "清理缓存".into(),
                        body: "将删除正文、原始邮件与附件文件，保留摘要、标志与文件夹。清理后正文需重新下载。".into(),
                        action: ConfirmAction::ClearCacheAll,
                        danger: false,
                    });
                }
                if let Some(account) = state.selected_account
                    && ui.button("清理当前账户缓存").clicked() {
                        state.dialog = Dialog::Confirm(ConfirmDialog {
                            title: "清理当前账户缓存".into(),
                            body: "将删除当前账户的正文、原始邮件与附件文件，保留摘要与标志。".into(),
                            action: ConfirmAction::ClearCacheAccount(account),
                            danger: false,
                        });
                    }
            });
            ui.label(
                RichText::new("清理不删除邮件摘要、标志与草稿；FTS 头部列保留，正文列清空。")
                    .small()
                    .color(Color32::GRAY),
            );
        });

        ui.add_space(8.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(RichText::new("日志与隐私").strong());
            ui.horizontal(|ui| {
                if ui.button("打开日志目录").clicked()
                    && let Some(dir) = cache_dir {
                        let logs = dir.join("logs");
                        let _ = std::fs::create_dir_all(&logs);
                        open_path(&logs);
                    }
                ui.label(
                    RichText::new("日志按天滚动，保留 7 天；不记录正文与凭证，邮箱地址脱敏。")
                        .small()
                        .color(Color32::GRAY),
                );
            });
            ui.add_space(6.0);
            ui.label(
                RichText::new("本地缓存为明文保存")
                    .strong()
                    .color(Color32::from_rgb(190, 140, 40)),
            );
            ui.label(
                RichText::new(
                    "SQLite 数据库、正文、原始邮件与附件均为未加密文件。任何能访问本机账户目录的程序或用户都可以读取它们。MyEmail 不承诺合规存储。",
                )
                .small()
                .color(Color32::GRAY),
            );
        });
    });
}

pub fn dir_size(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            total = total.saturating_add(dir_size(&entry.path()));
        } else {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// 用系统默认程序打开目录/文件。
pub fn open_path(path: &Path) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(path)
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(path).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
    {
        let _ = path;
    }
}

/// 容量下拉的显示文本。`0` 是「关闭」，其余是「最近 N 封」。
fn capacity_label(capacity: u32) -> String {
    if capacity == 0 {
        "关闭".to_string()
    } else {
        format!("最近 {capacity} 封")
    }
}

/// 后台 AI 功能（邮件助理 / 智能分析提示）的模型前置条件。
enum AiModelBlocker {
    /// 一个模型档案都没有。
    NoModel,
    /// 当前激活模型所属协议还没确认隐私说明。
    NoPrivacyAck,
}

/// 当前激活模型是否可用于后台 AI 功能：`None` = 可用。
///
/// 邮件助理与智能分析提示共用同一套判定与红字提示，避免两处口径漂移。
fn ai_model_blocker(state: &UiState) -> Option<AiModelBlocker> {
    let active = state
        .ai
        .active_model
        .as_deref()
        .and_then(|id| state.ai.model_by_id(id))
        .or_else(|| state.ai.models.first());
    let acked = match active.map(|model| model.kind) {
        Some(me_core::ai::AiProviderKind::Anthropic) => state.ai.privacy_ack_anthropic,
        Some(me_core::ai::AiProviderKind::OpenAiCompatible) => state.ai.privacy_ack_openai,
        None => false,
    };
    if state.ai.models.is_empty() {
        Some(AiModelBlocker::NoModel)
    } else if !acked {
        Some(AiModelBlocker::NoPrivacyAck)
    } else {
        None
    }
}

/// 转换器探测结果的中文名。
fn converter_label(converter: Option<&str>) -> &'static str {
    match converter {
        Some("soffice") => "LibreOffice",
        Some("office") => "本机 Office",
        Some("none") => "不可用",
        _ => "未探测",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 跑一帧设置页，收集绘制出来的文本。
    fn settings_texts(state: &mut UiState) -> Vec<String> {
        let ctx = egui::Context::default();
        let mut texts = Vec::new();
        for _ in 0..4 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 800.0),
                )),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show(state, &mut Vec::new(), None, ui);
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

    /// 设置页必须有「每日简报」这一栏，并且状态如实反映「默认还是自定义」。
    ///
    /// 只看有没有「修改」按钮不够：用户最需要知道的是「我现在用的是哪一份」。
    #[test]
    fn daily_briefing_row_reports_default_and_custom_state() {
        let mut state = UiState::default();
        let texts = settings_texts(&mut state);
        assert!(
            texts.iter().any(|text| text.contains("每日简报")),
            "设置页要有「每日简报」一栏：{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == "修改"),
            "要有「修改」按钮：{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text.contains("内置默认")),
            "未自定义时要说明用的是默认：{texts:?}"
        );

        let mut custom = UiState {
            daily_briefing_prompt: "只列三封最重要的邮件".to_string(),
            ..Default::default()
        };
        let texts = settings_texts(&mut custom);
        assert!(
            texts.iter().any(|text| text.contains("已自定义")),
            "自定义后要显示「已自定义」：{texts:?}"
        );
        assert!(
            !texts.iter().any(|text| text.contains("内置默认")),
            "自定义后不该再说「内置默认」：{texts:?}"
        );
    }

    /// 弹窗初值：已自定义读用户的，否则读内置默认。
    #[test]
    fn daily_briefing_text_follows_the_saved_value() {
        let mut state = UiState::default();
        assert_eq!(
            daily_briefing_text(&state),
            me_core::ai::DAILY_BRIEFING_PROMPT,
            "没自定义时弹窗里要显示实际会发出去的那份默认提示词"
        );
        state.daily_briefing_prompt = "  看邮件  ".to_string();
        assert_eq!(daily_briefing_text(&state), "看邮件", "首尾空白要去掉");
    }

    #[test]
    fn settings_page_shows_smart_summary_switch_and_model_warning() {
        let mut state = UiState::default();
        let texts = settings_texts(&mut state);
        let joined = texts.join("\n");
        assert!(
            joined.contains("智能分析提示"),
            "设置页要有「智能分析提示」分组：{joined}"
        );
        assert!(
            joined.contains("开启智能分析提示"),
            "要有开关文案：{joined}"
        );
        assert!(
            joined.contains("只弹通知、不写入 AI 会话"),
            "要说明只弹通知不写会话：{joined}"
        );
        assert!(
            joined.contains("还没有配置模型"),
            "缺模型时要显示红字提示：{joined}"
        );

        // 有模型但所属协议未确认隐私：显示「不会被总结」的提示。
        let mut unacked = UiState::default();
        unacked.ai.models = vec![me_core::ai::AiModel::preset(
            me_core::ai::AiProviderKind::Anthropic,
            "m1".into(),
            "测试模型".into(),
        )];
        unacked.ai.privacy_ack_anthropic = false;
        let texts = settings_texts(&mut unacked);
        let joined = texts.join("\n");
        assert!(
            joined.contains("新邮件不会被总结"),
            "未确认隐私时要显示红字提示：{joined}"
        );
        assert!(
            !joined.contains("还没有配置模型"),
            "有模型时不该再说缺模型：{joined}"
        );
    }

    #[test]
    fn settings_page_describes_assistant_actions_and_shared_call() {
        let mut state = UiState::default();
        let texts = settings_texts(&mut state);
        let joined = texts.join("\n");
        assert!(
            joined.contains("日程新增 / 修改 / 删除"),
            "邮件助理开关要说明三种日程动作：{joined}"
        );
        assert!(
            joined.contains("共用同一次模型分析"),
            "要说明与智能分析提示共用一次调用：{joined}"
        );
        assert!(
            joined.contains("必须你在弹窗里点确认后才会写入日历"),
            "要强调 AI 只提议、需确认：{joined}"
        );
    }

    #[test]
    fn page_scroll_area_reaches_right_edge() {
        // 回归：滚动条必须贴在页面最右侧，不能随内容宽度内缩。
        let ctx = egui::Context::default();
        let mut edges = (0.0_f32, 0.0_f32);
        for _ in 0..6 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 800.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let available_right = ui.available_rect_before_wrap().right();
                    let scope = ui.scope(|ui| {
                        page_scroll_area().show(ui, |ui| {
                            for i in 0..20 {
                                egui::Frame::group(ui.style()).show(ui, |ui| {
                                    ui.label("外观");
                                    ui.label(format!("设置项 {i}"));
                                });
                            }
                        });
                    });
                    edges = (available_right, scope.response.rect.right());
                });
            });
        }
        assert!(
            (edges.0 - edges.1).abs() < 1.0,
            "滚动区右边缘 {:.1} 应贴齐可用区域 {:.1}",
            edges.1,
            edges.0
        );
    }
}
