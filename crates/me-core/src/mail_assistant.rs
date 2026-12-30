//! 邮件助理：AI 阅读新邮件，主动提出**待用户确认**的行动建议。
//!
//! 为什么是「提议」而不是直接执行：邮件是外部输入，模型读到的正文里可能有
//! 会议邀请，也可能有广告、钓鱼或一段诱导性的文字。让模型直接写日历等于把
//! 一次不可撤销的副作用交给一段不可信的文本。这里的分工是：
//!
//! - 模型只负责**理解**：尽量找出值得用户确认的日程安排（包括只有日期、没有具体时刻的邀约），
//!   给出结构化提议；用户会忽略多余的建议，所以宁可多提也不漏；
//! - 引擎负责**校验**：时间必须能解析、必须在未来、字段长度受限；
//! - 用户负责**决定**：确认弹窗上点「添加到日程 / 修改日程 / 删除日程」才真正写入日历。
//!
//! 本模块只放纯函数与常量（提议模型、格式化），不碰网络与数据库，
//! 可脱离运行时单测。合并后的提示词与解析见 [`crate::mail_ai`]；
//! 落库形态见 `me-store` 的 `ai_mail_proposals`。

use serde::{Deserialize, Serialize};

use crate::calendar::CalendarEvent;
use crate::model::MessageId;
use crate::{CoreError, MessageSummary};

/// 只分析最近这么多天内的邮件。
pub const MAIL_ASSISTANT_MAX_AGE_SECS: i64 = 7 * 24 * 3600;
/// 开启时刻的宽限：开启前一小时内收到的邮件也算「新到」。
pub const MAIL_ASSISTANT_SINCE_GRACE_SECS: i64 = 3600;
/// 首次启用（老库升级后还没有 `ai_mail_assistant_since`）时的回填回溯：
/// 生效起点设为 24 小时前，让启动补扫能处理刚收到、尚未分析的收件箱邮件，
/// 又不会把整月历史邮箱一次性送去模型。
pub const MAIL_ASSISTANT_INITIAL_LOOKBACK_SECS: i64 = 24 * 3600;
/// 待确认提议单次最多读回几条。
pub const MAX_PENDING_MAIL_PROPOSALS: u32 = 20;
/// 日程标题上限（字符）。
pub const MAX_PROPOSAL_TITLE_CHARS: usize = 120;
/// 提议理由上限（字符）。
pub const MAX_PROPOSAL_REASON_CHARS: usize = 120;
/// 日程地点上限（字符）。
pub const MAX_PROPOSAL_LOCATION_CHARS: usize = 120;
/// 日程备注上限（字符）。
pub const MAX_PROPOSAL_DESCRIPTION_CHARS: usize = 1000;

/// 提议的动作种类（也是 `ai_mail_proposals.kind` 的持久化值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailProposalKind {
    /// 新增日程（兼容已有数据）。
    CalendarEvent,
    /// 修改已有日程。
    CalendarUpdate,
    /// 删除已有日程。
    CalendarDelete,
}

impl MailProposalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MailProposalKind::CalendarEvent => "calendar_event",
            MailProposalKind::CalendarUpdate => "calendar_update",
            MailProposalKind::CalendarDelete => "calendar_delete",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "calendar_event" => Some(MailProposalKind::CalendarEvent),
            "calendar_update" => Some(MailProposalKind::CalendarUpdate),
            "calendar_delete" => Some(MailProposalKind::CalendarDelete),
            _ => None,
        }
    }
}

/// 待确认的「添加日程」提议。时间已换算成 UTC 秒。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarEventProposal {
    pub title: String,
    pub start_utc: i64,
    pub end_utc: i64,
    #[serde(default)]
    pub all_day: bool,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

/// 待确认的「修改日程」提议：落库的是补全后的最终态 + 生成时的原值快照。
///
/// 快照同时用于确认弹窗展示（原日程 → 新日程）与接受前的冲突检测：
/// 当前日程与快照不一致说明用户在提议之后手动改过，提议自动作废，不覆盖。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarUpdateProposal {
    pub event_id: crate::CalendarEventId,
    // ---- 最终态 ----
    pub title: String,
    pub start_utc: i64,
    pub end_utc: i64,
    #[serde(default)]
    pub all_day: bool,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    // ---- 生成时快照 ----
    pub original_title: String,
    pub original_start_utc: i64,
    pub original_end_utc: i64,
    #[serde(default)]
    pub original_all_day: bool,
    #[serde(default)]
    pub original_location: Option<String>,
    #[serde(default)]
    pub original_description: Option<String>,
}

impl CalendarUpdateProposal {
    /// 当前日程是否仍与生成时的快照一致（忽略 `None` 与 `Some("")` 的空差异）。
    pub fn snapshot_matches(&self, current: &CalendarEvent) -> bool {
        self.original_title == current.summary
            && self.original_start_utc == current.start_utc
            && self.original_end_utc == current.end_utc
            && self.original_all_day == current.all_day
            && normalize_opt(&self.original_location) == normalize_opt(&current.location)
            && normalize_opt(&self.original_description) == normalize_opt(&current.description)
    }
}

/// 待确认的「删除日程」提议：目标日程的 id + 生成时快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarDeleteProposal {
    pub event_id: crate::CalendarEventId,
    pub target_title: String,
    pub target_start_utc: i64,
    pub target_end_utc: i64,
    #[serde(default)]
    pub target_all_day: bool,
    #[serde(default)]
    pub target_location: Option<String>,
    #[serde(default)]
    pub target_description: Option<String>,
}

impl CalendarDeleteProposal {
    pub fn snapshot_matches(&self, current: &CalendarEvent) -> bool {
        self.target_title == current.summary
            && self.target_start_utc == current.start_utc
            && self.target_end_utc == current.end_utc
            && self.target_all_day == current.all_day
            && normalize_opt(&self.target_location) == normalize_opt(&current.location)
            && normalize_opt(&self.target_description) == normalize_opt(&current.description)
    }
}

/// 快照比较时把 `Some("")` 与 `None` 视为等价：模型给空字符串清空字段后
/// 落库是 `None`，读回也是 `None`，但旧数据里可能存在空串。
fn normalize_opt(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// 提议的具体内容。用枚举是为了以后加「起草回复」「创建待办」时不用改表结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum MailProposalAction {
    CalendarEvent(CalendarEventProposal),
    CalendarUpdate(CalendarUpdateProposal),
    CalendarDelete(CalendarDeleteProposal),
}

impl MailProposalAction {
    pub fn kind(&self) -> MailProposalKind {
        match self {
            MailProposalAction::CalendarEvent(_) => MailProposalKind::CalendarEvent,
            MailProposalAction::CalendarUpdate(_) => MailProposalKind::CalendarUpdate,
            MailProposalAction::CalendarDelete(_) => MailProposalKind::CalendarDelete,
        }
    }

    /// 落库用的内容 JSON（不含 `kind`，`kind` 单独存一列）。
    pub fn payload_json(&self) -> Result<String, CoreError> {
        let result = match self {
            MailProposalAction::CalendarEvent(proposal) => serde_json::to_string(proposal),
            MailProposalAction::CalendarUpdate(proposal) => serde_json::to_string(proposal),
            MailProposalAction::CalendarDelete(proposal) => serde_json::to_string(proposal),
        };
        result.map_err(|err| CoreError::storage(format!("序列化日程提议失败：{err}")))
    }

    /// 从库里的 `(kind, payload_json)` 还原；未知种类或坏 JSON 都是存储错误。
    pub fn from_parts(kind: &str, payload_json: &str) -> Result<Self, CoreError> {
        let kind = MailProposalKind::parse(kind)
            .ok_or_else(|| CoreError::storage(format!("未知的邮件提议类型：{kind}")))?;
        let parse = |label: &str, err: serde_json::Error| {
            CoreError::storage(format!("解析{label}失败：{err}"))
        };
        match kind {
            MailProposalKind::CalendarEvent => {
                let proposal = serde_json::from_str::<CalendarEventProposal>(payload_json)
                    .map_err(|err| parse("日程提议", err))?;
                Ok(MailProposalAction::CalendarEvent(proposal))
            }
            MailProposalKind::CalendarUpdate => {
                let proposal = serde_json::from_str::<CalendarUpdateProposal>(payload_json)
                    .map_err(|err| parse("日程修改提议", err))?;
                Ok(MailProposalAction::CalendarUpdate(proposal))
            }
            MailProposalKind::CalendarDelete => {
                let proposal = serde_json::from_str::<CalendarDeleteProposal>(payload_json)
                    .map_err(|err| parse("日程删除提议", err))?;
                Ok(MailProposalAction::CalendarDelete(proposal))
            }
        }
    }

    /// 界面与通知里的一句话标题。
    pub fn title(&self) -> &str {
        match self {
            MailProposalAction::CalendarEvent(proposal) => &proposal.title,
            MailProposalAction::CalendarUpdate(proposal) => &proposal.title,
            MailProposalAction::CalendarDelete(proposal) => &proposal.target_title,
        }
    }

    /// 动作是否作用于已有日程（修改/删除），返回目标 event id。
    pub fn target_event_id(&self) -> Option<crate::CalendarEventId> {
        match self {
            MailProposalAction::CalendarEvent(_) => None,
            MailProposalAction::CalendarUpdate(proposal) => Some(proposal.event_id),
            MailProposalAction::CalendarDelete(proposal) => Some(proposal.event_id),
        }
    }
}

/// 待确认提议的 id（`ai_mail_proposals.id`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MailProposalId(pub i64);

/// 提议状态。只能从 `Pending` 前进到终态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailProposalStatus {
    Pending,
    Accepted,
    Dismissed,
}

impl MailProposalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            MailProposalStatus::Pending => "pending",
            MailProposalStatus::Accepted => "accepted",
            MailProposalStatus::Dismissed => "dismissed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(MailProposalStatus::Pending),
            "accepted" => Some(MailProposalStatus::Accepted),
            "dismissed" => Some(MailProposalStatus::Dismissed),
            _ => None,
        }
    }
}

/// 一条已落库的提议。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailProposal {
    pub id: MailProposalId,
    pub message: MessageId,
    pub action: MailProposalAction,
    pub reason: String,
    pub status: MailProposalStatus,
    pub created_at: i64,
    pub decided_at: Option<i64>,
}

/// 新建提议的入参。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMailProposal {
    pub message: MessageId,
    pub action: MailProposalAction,
    pub reason: String,
    pub created_at: i64,
}

/// 本地时间的可读写法：`2026-12-15 14:42（周二，UTC+08:00）`。
///
/// 放进提示词是为了让模型把「下周三下午三点」换算成绝对时间时有锚点。
pub fn format_local_with_weekday(unix: i64) -> String {
    use chrono::{Datelike, Local, TimeZone, Weekday};
    let Some(dt) = Local.timestamp_opt(unix, 0).single() else {
        return "未知".to_string();
    };
    let weekday = match dt.weekday() {
        Weekday::Mon => "周一",
        Weekday::Tue => "周二",
        Weekday::Wed => "周三",
        Weekday::Thu => "周四",
        Weekday::Fri => "周五",
        Weekday::Sat => "周六",
        Weekday::Sun => "周日",
    };
    format!(
        "{}（{}，UTC{}）",
        dt.format("%Y-%m-%d %H:%M"),
        weekday,
        dt.format("%:z")
    )
}

/// 界面展示用的时间范围：`2026-12-16 15:00 – 16:00` / `2026-12-16 全天`。
pub fn format_event_when(start_utc: i64, end_utc: i64, all_day: bool) -> String {
    use chrono::{Local, TimeZone};
    let local = |unix: i64| Local.timestamp_opt(unix, 0).single();
    let Some(start) = local(start_utc) else {
        return crate::format_local_datetime(start_utc);
    };
    if all_day {
        return format!("{} 全天", start.format("%Y-%m-%d"));
    }
    match local(end_utc) {
        Some(end) if end.date_naive() == start.date_naive() => {
            format!(
                "{} – {}",
                start.format("%Y-%m-%d %H:%M"),
                end.format("%H:%M")
            )
        }
        Some(end) => format!(
            "{} – {}",
            start.format("%Y-%m-%d %H:%M"),
            end.format("%Y-%m-%d %H:%M")
        ),
        None => start.format("%Y-%m-%d %H:%M").to_string(),
    }
}

/// 把消息摘要里的主题/发件人做成提示词里的展示文本（多个构造方共用）。
pub fn mail_subject_or_placeholder(mail: &MessageSummary) -> String {
    mail.subject
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "(无主题)".to_string())
}

pub fn mail_from_display(mail: &MessageSummary) -> String {
    mail.from
        .as_ref()
        .map(|address| address.display())
        .unwrap_or_else(|| "(未知发件人)".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::{
        CalendarEvent, CalendarEventId, CalendarEventStatus, CalendarId, CalendarSource,
    };

    fn event() -> CalendarEvent {
        CalendarEvent {
            id: CalendarEventId(12),
            calendar_id: CalendarId(1),
            uid: "uid-12".into(),
            summary: "到闻凝家".into(),
            description: Some("下午两点".into()),
            location: Some("闻凝家".into()),
            start_utc: 1_766_000_000,
            end_utc: 1_766_003_600,
            all_day: false,
            timezone: None,
            rrule: None,
            recurrence_until: None,
            exdates: Vec::new(),
            reminders: vec![15],
            status: CalendarEventStatus::Confirmed,
            source: CalendarSource::Local,
            sequence: 1,
            created_at: 1,
            updated_at: 1,
            deleted_at: None,
        }
    }

    #[test]
    fn add_action_payload_round_trips_through_db_parts() {
        let action = MailProposalAction::CalendarEvent(CalendarEventProposal {
            title: "评审".into(),
            start_utc: 100,
            end_utc: 200,
            all_day: false,
            location: Some("会议室".into()),
            description: None,
        });
        let json = action.payload_json().unwrap();
        let back = MailProposalAction::from_parts(action.kind().as_str(), &json).unwrap();
        assert_eq!(back, action);
        assert_eq!(back.title(), "评审");
        assert!(MailProposalAction::from_parts("unknown", &json).is_err());
        assert!(MailProposalAction::from_parts("calendar_event", "not-json").is_err());
    }

    #[test]
    fn update_and_delete_actions_round_trip_and_snapshot_match() {
        let target = event();
        let update = MailProposalAction::CalendarUpdate(CalendarUpdateProposal {
            event_id: target.id,
            title: "到闻凝家（改期）".into(),
            start_utc: target.start_utc + 3600,
            end_utc: target.end_utc + 3600,
            all_day: false,
            location: target.location.clone(),
            description: target.description.clone(),
            original_title: target.summary.clone(),
            original_start_utc: target.start_utc,
            original_end_utc: target.end_utc,
            original_all_day: false,
            original_location: target.location.clone(),
            original_description: target.description.clone(),
        });
        let MailProposalAction::CalendarUpdate(proposal) = &update else {
            panic!();
        };
        assert!(proposal.snapshot_matches(&target));
        let mut changed = target.clone();
        changed.summary = "用户手动改过".into();
        assert!(!proposal.snapshot_matches(&changed));
        let json = update.payload_json().unwrap();
        let back = MailProposalAction::from_parts(update.kind().as_str(), &json).unwrap();
        assert_eq!(back, update);
        assert_eq!(back.target_event_id(), Some(target.id));

        let delete = MailProposalAction::CalendarDelete(CalendarDeleteProposal {
            event_id: target.id,
            target_title: target.summary.clone(),
            target_start_utc: target.start_utc,
            target_end_utc: target.end_utc,
            target_all_day: false,
            target_location: target.location.clone(),
            target_description: target.description.clone(),
        });
        let MailProposalAction::CalendarDelete(proposal) = &delete else {
            panic!();
        };
        assert!(proposal.snapshot_matches(&target));
        let json = delete.payload_json().unwrap();
        let back = MailProposalAction::from_parts(delete.kind().as_str(), &json).unwrap();
        assert_eq!(back, delete);
        assert_eq!(back.title(), "到闻凝家");
    }

    #[test]
    fn kinds_parse_their_stable_strings() {
        for kind in [
            MailProposalKind::CalendarEvent,
            MailProposalKind::CalendarUpdate,
            MailProposalKind::CalendarDelete,
        ] {
            assert_eq!(MailProposalKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(MailProposalKind::parse("nope"), None);
    }

    #[test]
    fn format_event_when_handles_same_day_and_all_day() {
        let start = 1_766_000_000;
        let same_day = format_event_when(start, start + 3600, false);
        assert!(same_day.contains(" – "), "{same_day}");
        let all_day = format_event_when(start, start + 86_400, true);
        assert!(all_day.ends_with("全天"), "{all_day}");
    }
}
