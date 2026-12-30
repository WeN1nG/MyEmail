//! v10 → v11 迁移测试。
//!
//! v11 只做一件事：重建 `ai_mail_proposals`，把唯一约束从
//! `UNIQUE(message_id, kind)` 换成 `UNIQUE(message_id, kind, payload_json)`，
//! 让同一封邮件可以产生多条同类提议（如同时取消两场会议）。
//! 验证：
//! - v10 形态的库（含 pending / accepted 提议）升级到 v11 后数据原样保留；
//! - 升级后同 message + 同 kind + 不同 payload 能写入，完全相同 payload 被忽略；
//! - 全新库直接是 v11 结构（唯一约束带 payload_json）。

use me_core::mail_assistant::{
    CalendarEventProposal, MailProposalAction, MailProposalStatus, NewMailProposal,
};
use me_core::model::MessageId;
use me_core::port::{AiRepo, MetaRepo, ReadOnlyRepo};
use me_store::Store;
use rusqlite::Connection;

fn exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = ?1)",
        [name],
        |row| row.get::<_, i64>(0),
    )
    .unwrap_or(0)
        != 0
}

/// 建一个「v10 形态」的库：先按当前 DDL 建好（已是 v11），把提议表换回 v10 的
/// 旧唯一约束（`UNIQUE(message_id, kind)`），版本号改回 10。
fn create_v10_db(dir: &std::path::Path) -> Connection {
    drop(Store::open(dir).expect("create v11-shaped db"));
    let conn = Connection::open(dir.join("myemail.db")).expect("open");
    conn.execute_batch(
        "DROP TABLE IF EXISTS ai_mail_proposals;
         CREATE TABLE ai_mail_proposals (
             id           INTEGER PRIMARY KEY,
             message_id   INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
             kind         TEXT NOT NULL,
             payload_json TEXT NOT NULL,
             reason       TEXT NOT NULL DEFAULT '',
             status       TEXT NOT NULL DEFAULT 'pending'
                          CHECK (status IN ('pending','accepted','dismissed')),
             created_at   INTEGER NOT NULL,
             decided_at   INTEGER,
             UNIQUE(message_id, kind)
         );
         CREATE INDEX IF NOT EXISTS ix_ai_mail_proposals_pending
             ON ai_mail_proposals(status, id DESC);
         UPDATE meta SET value = '10' WHERE key = 'schema_version';",
    )
    .expect("rewind to v10");
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .expect("checkpoint");
    conn
}

fn insert_message(conn: &Connection, uid: i64) -> i64 {
    let now = me_core::now_unix();
    conn.execute(
        "INSERT OR IGNORE INTO accounts
           (email, display_name, imap_host, imap_port, imap_tls, smtp_host, smtp_port,
            smtp_tls, auth_user, auth_method, created_at)
         VALUES ('t@example.com', 'T', 'imap.example.com', 993, 'implicit',
                 'smtp.example.com', 465, 'implicit', 't@example.com', 'password', ?1)",
        [now],
    )
    .expect("insert account");
    let account: i64 = conn
        .query_row("SELECT id FROM accounts LIMIT 1", [], |row| row.get(0))
        .expect("account id");
    conn.execute(
        "INSERT OR IGNORE INTO folders (account_id, name, role, uid_validity, last_uid)
         VALUES (?1, 'INBOX', 'inbox', 1, 0)",
        [account],
    )
    .expect("insert folder");
    let folder: i64 = conn
        .query_row("SELECT id FROM folders LIMIT 1", [], |row| row.get(0))
        .expect("folder id");
    conn.execute(
        "INSERT INTO messages(account_id, folder_id, uid, message_id, subject, date, flags)
         VALUES (?1, ?2, ?3, ?4, '评审邀请', ?5, 0)",
        rusqlite::params![
            account,
            folder,
            uid,
            format!("invite{uid}@example.com"),
            now
        ],
    )
    .expect("insert message");
    conn.query_row("SELECT MAX(id) FROM messages", [], |row| row.get(0))
        .expect("message id")
}

fn proposal(message: MessageId, title: &str) -> NewMailProposal {
    NewMailProposal {
        message,
        action: MailProposalAction::CalendarEvent(CalendarEventProposal {
            title: title.into(),
            start_utc: 1_766_100_000,
            end_utc: 1_766_103_600,
            all_day: false,
            location: None,
            description: None,
        }),
        reason: "邮件里约了会".into(),
        created_at: 1_766_000_000,
    }
}

#[test]
fn v10_db_upgrades_to_v11_and_keeps_proposals() {
    let dir = tempfile::tempdir().expect("tempdir");
    let message_id;
    {
        let conn = create_v10_db(dir.path());
        message_id = insert_message(&conn, 1);
        let message2 = insert_message(&conn, 2);
        // v10 形态下先写一条 pending、一条 accepted 提议（v10 约束下同 message 同 kind 只能一条）。
        conn.execute_batch(&format!(
            "INSERT INTO ai_mail_proposals(message_id, kind, payload_json, reason, status, created_at)
             VALUES ({message_id}, 'calendar_event', '{{\"title\":\"旧提议\",\"start_utc\":1766100000,\"end_utc\":1766103600,\"all_day\":false,\"location\":null,\"description\":null}}', '旧原因', 'pending', 100);
             INSERT INTO ai_mail_proposals(message_id, kind, payload_json, reason, status, created_at, decided_at)
             VALUES ({message2}, 'calendar_event', '{{\"title\":\"已接受\",\"start_utc\":1766200000,\"end_utc\":1766203600,\"all_day\":false,\"location\":null,\"description\":null}}', '旧原因2', 'accepted', 101, 102);"
        ))
        .expect("seed v10 proposals");
    }

    let store = Store::open(dir.path()).expect("upgrade to v11");
    assert_eq!(
        store.writable().schema_version().unwrap(),
        me_core::SCHEMA_VERSION
    );
    assert_eq!(me_core::SCHEMA_VERSION, 11);

    // 旧数据保留：一条 pending、一条 accepted。
    let pending = store
        .read_only()
        .list_pending_mail_proposals_readonly(10)
        .expect("list");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].status, MailProposalStatus::Pending);
    assert_eq!(pending[0].reason, "旧原因");
    let conn = Connection::open(dir.path().join("myemail.db")).expect("open");
    let accepted: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM ai_mail_proposals WHERE status = 'accepted' AND decided_at = 102",
            [],
            |row| row.get(0),
        )
        .expect("count accepted");
    assert_eq!(accepted, 1, "已决提议也要原样搬过来");

    // 新约束：同 message + 同 kind + 不同 payload 能写入；完全相同 payload 被忽略。
    let writable = store.writable();
    let message = MessageId(message_id);
    assert!(
        writable
            .insert_mail_proposal(&proposal(message, "新增一"))
            .unwrap()
    );
    assert!(
        writable
            .insert_mail_proposal(&proposal(message, "新增二"))
            .unwrap(),
        "v11 应当允许同一封邮件产生多条同 kind 不同 payload 的提议"
    );
    assert!(
        !writable
            .insert_mail_proposal(&proposal(message, "新增一"))
            .unwrap(),
        "完全相同的 payload 仍应被唯一约束挡掉"
    );
}

#[test]
fn fresh_db_is_created_with_v11_unique_constraint() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(dir.path()).expect("open fresh");
    assert_eq!(
        store.writable().schema_version().unwrap(),
        me_core::SCHEMA_VERSION
    );
    let conn = Connection::open(dir.path().join("myemail.db")).expect("open");
    assert!(exists(&conn, "ai_mail_proposals"));
    let sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'ai_mail_proposals'",
            [],
            |row| row.get(0),
        )
        .expect("table sql");
    assert!(
        sql.contains("UNIQUE(message_id, kind, payload_json)"),
        "新库的唯一约束应包含 payload_json：{sql}"
    );
    assert!(
        exists(&conn, "ix_ai_mail_proposals_pending"),
        "索引应在重建后保留"
    );
}
