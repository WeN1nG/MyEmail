//! 邮件助理仓储：`ai_mail_scans`（已分析记录）与 `ai_mail_proposals`（待确认提议）。
//!
//! 只做存取与结构约束，不调用模型、不创建日程。
//! 外键由调用连接保证开启（`apply_pragmas`）：删邮件时这两张表随 `ON DELETE CASCADE` 清掉，
//! 不会留下指向已删邮件的弹窗。

use me_core::CoreError;
use me_core::mail_assistant::{
    MAX_PENDING_MAIL_PROPOSALS, MailProposal, MailProposalAction, MailProposalId,
    MailProposalStatus, NewMailProposal,
};
use me_core::model::MessageId;
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::StoreResult;

const PROPOSAL_COLUMNS: &str = "id, message_id, kind, payload_json, reason, status, created_at, \
     decided_at";

struct RawProposal {
    id: i64,
    message_id: i64,
    kind: String,
    payload_json: String,
    reason: String,
    status: String,
    created_at: i64,
    decided_at: Option<i64>,
}

fn map_raw(row: &Row<'_>) -> rusqlite::Result<RawProposal> {
    Ok(RawProposal {
        id: row.get(0)?,
        message_id: row.get(1)?,
        kind: row.get(2)?,
        payload_json: row.get(3)?,
        reason: row.get(4)?,
        status: row.get(5)?,
        created_at: row.get(6)?,
        decided_at: row.get(7)?,
    })
}

fn into_proposal(raw: RawProposal) -> Result<MailProposal, CoreError> {
    let action = MailProposalAction::from_parts(&raw.kind, &raw.payload_json)?;
    let status = MailProposalStatus::parse(&raw.status)
        .ok_or_else(|| CoreError::storage(format!("未知的邮件提议状态：{}", raw.status)))?;
    Ok(MailProposal {
        id: MailProposalId(raw.id),
        message: MessageId(raw.message_id),
        action,
        reason: raw.reason,
        status,
        created_at: raw.created_at,
        decided_at: raw.decided_at,
    })
}

pub(crate) fn is_mail_scanned_conn(
    conn: &Connection,
    message: MessageId,
) -> Result<bool, CoreError> {
    let scanned: i64 = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM ai_mail_scans WHERE message_id = ?1)",
            params![message.0],
            |row| row.get(0),
        )
        .store()?;
    Ok(scanned != 0)
}

pub(crate) fn record_mail_scan_conn(
    conn: &Connection,
    message: MessageId,
    outcome: &str,
    model_id: &str,
    scanned_at: i64,
) -> Result<(), CoreError> {
    conn.execute(
        "INSERT INTO ai_mail_scans(message_id, outcome, model_id, scanned_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(message_id) DO UPDATE SET
             outcome = excluded.outcome,
             model_id = excluded.model_id,
             scanned_at = excluded.scanned_at",
        params![message.0, outcome, model_id, scanned_at],
    )
    .store()?;
    Ok(())
}

/// 写入一条提议；`(message_id, kind)` 已存在时不覆盖，返回 `false`。
pub(crate) fn insert_mail_proposal_conn(
    conn: &Connection,
    proposal: &NewMailProposal,
) -> Result<bool, CoreError> {
    let kind = proposal.action.kind().as_str();
    let payload_json = proposal.action.payload_json()?;
    let changed = conn
        .execute(
            "INSERT OR IGNORE INTO ai_mail_proposals(
                 message_id, kind, payload_json, reason, status, created_at
             ) VALUES (?1, ?2, ?3, ?4, 'pending', ?5)",
            params![
                proposal.message.0,
                kind,
                payload_json,
                proposal.reason,
                proposal.created_at
            ],
        )
        .store()?;
    Ok(changed > 0)
}

pub(crate) fn get_mail_proposal_conn(
    conn: &Connection,
    id: MailProposalId,
) -> Result<Option<MailProposal>, CoreError> {
    let sql = format!("SELECT {PROPOSAL_COLUMNS} FROM ai_mail_proposals WHERE id = ?1");
    let raw = conn
        .query_row(&sql, params![id.0], map_raw)
        .optional()
        .store()?;
    raw.map(into_proposal).transpose()
}

pub(crate) fn list_pending_mail_proposals_conn(
    conn: &Connection,
    limit: u32,
) -> Result<Vec<MailProposal>, CoreError> {
    let limit = limit.clamp(1, MAX_PENDING_MAIL_PROPOSALS.max(50));
    let sql = format!(
        "SELECT {PROPOSAL_COLUMNS} FROM ai_mail_proposals
          WHERE status = 'pending'
          ORDER BY id DESC
          LIMIT ?1"
    );
    let mut stmt = conn.prepare(&sql).store()?;
    let rows = stmt
        .query_map(params![i64::from(limit)], map_raw)
        .store()?
        .collect::<Result<Vec<_>, _>>()
        .store()?;
    rows.into_iter().map(into_proposal).collect()
}

pub(crate) fn resolve_mail_proposal_conn(
    conn: &Connection,
    id: MailProposalId,
    status: MailProposalStatus,
    decided_at: i64,
) -> Result<bool, CoreError> {
    let changed = conn
        .execute(
            "UPDATE ai_mail_proposals
                SET status = ?2, decided_at = ?3
              WHERE id = ?1 AND status = 'pending'",
            params![id.0, status.as_str(), decided_at],
        )
        .store()?;
    Ok(changed > 0)
}

/// 收件箱里正文已缓存、日期落在窗口内、还没扫描过的邮件 id（按时间倒序）。
pub(crate) fn list_mail_assistant_candidates_conn(
    conn: &Connection,
    min_date: i64,
    max_date: i64,
    limit: u32,
) -> Result<Vec<MessageId>, CoreError> {
    let limit = i64::from(limit.clamp(1, 50));
    let mut stmt = conn
        .prepare(
            "SELECT m.id
               FROM messages m
               JOIN folders f ON f.id = m.folder_id
               LEFT JOIN ai_mail_scans s ON s.message_id = m.id
              WHERE f.role = 'inbox'
                AND m.body_path IS NOT NULL AND m.body_path <> ''
                AND m.date IS NOT NULL
                AND m.date >= ?1 AND m.date <= ?2
                AND s.message_id IS NULL
              ORDER BY m.date DESC, m.id DESC
              LIMIT ?3",
        )
        .store()?;
    let rows = stmt
        .query_map(params![min_date, max_date, limit], |row| {
            row.get::<_, i64>(0)
        })
        .store()?
        .collect::<Result<Vec<_>, _>>()
        .store()?;
    Ok(rows.into_iter().map(MessageId).collect())
}
