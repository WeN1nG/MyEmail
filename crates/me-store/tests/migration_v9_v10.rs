//! v9 → v10 迁移测试。
//!
//! v10 是邮件助理的**纯建表**：新增 `ai_mail_scans` / `ai_mail_proposals` 两张表，
//! 不 ALTER 任何既有表、不动既有数据。验证：
//! - v9 形态的库升级到 v10，两张表都在、既有邮件行数不变；
//! - 升级后能直接写扫描记录与待确认提议；
//! - 全新库一次建到 v10。

use me_core::mail_assistant::{
    CalendarEventProposal, MailProposalAction, MailProposalStatus, NewMailProposal,
};
use me_core::model::MessageId;
use me_core::port::{AiRepo, MetaRepo, ReadOnlyRepo};
use me_store::Store;
use rusqlite::Connection;

const V10_OBJECTS: &[&str] = &["ai_mail_scans", "ai_mail_proposals"];

fn exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = ?1)",
        [name],
        |row| row.get::<_, i64>(0),
    )
    .unwrap_or(0)
        != 0
}

/// 建一个「v9 形态」的库：先按当前 DDL 建好（已是 v10），删掉 v10 的表并改回版本 9。
fn create_v9_db(dir: &std::path::Path) -> Connection {
    drop(Store::open(dir).expect("create v10-shaped db"));
    let conn = Connection::open(dir.join("myemail.db")).expect("open");
    conn.execute_batch(
        "DROP TABLE IF EXISTS ai_mail_proposals;
         DROP TABLE IF EXISTS ai_mail_scans;
         UPDATE meta SET value = '9' WHERE key = 'schema_version';",
    )
    .expect("rewind to v9");
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .expect("checkpoint");
    conn
}

fn insert_message(conn: &Connection) -> i64 {
    let now = me_core::now_unix();
    conn.execute(
        "INSERT INTO accounts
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
        "INSERT INTO folders (account_id, name, role, uid_validity, last_uid)
         VALUES (?1, 'INBOX', 'inbox', 1, 0)",
        [account],
    )
    .expect("insert folder");
    let folder: i64 = conn
        .query_row("SELECT id FROM folders LIMIT 1", [], |row| row.get(0))
        .expect("folder id");
    conn.execute(
        "INSERT INTO messages(account_id, folder_id, uid, message_id, subject, date, flags)
         VALUES (?1, ?2, 1, 'invite@example.com', '评审邀请', ?3, 0)",
        rusqlite::params![account, folder, now],
    )
    .expect("insert message");
    conn.query_row("SELECT MAX(id) FROM messages", [], |row| row.get(0))
        .expect("message id")
}

#[test]
fn v9_db_upgrades_to_v10_with_two_tables() {
    let dir = tempfile::tempdir().expect("tempdir");
    let message_id;
    {
        let conn = create_v9_db(dir.path());
        for name in V10_OBJECTS {
            assert!(!exists(&conn, name), "前置条件：{name} 不该存在");
        }
        message_id = insert_message(&conn);
    }

    let store = Store::open(dir.path()).expect("upgrade to v10");
    assert_eq!(
        store.writable().schema_version().unwrap(),
        me_core::SCHEMA_VERSION
    );
    let conn = Connection::open(dir.path().join("myemail.db")).expect("open");
    for name in V10_OBJECTS {
        assert!(exists(&conn, name), "迁移后应当存在 {name}");
    }
    let messages: i64 = conn
        .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
        .unwrap();
    assert_eq!(messages, 1, "纯建表不该动既有数据");

    // 升完就能直接用：写扫描记录 + 提议，只读接口能读到。
    let writable = store.writable();
    let message = MessageId(message_id);
    assert!(!writable.is_mail_scanned(message).unwrap());
    writable
        .record_mail_scan(message, "proposed", "m1", 1_766_000_000)
        .unwrap();
    assert!(writable.is_mail_scanned(message).unwrap());
    assert!(
        writable
            .insert_mail_proposal(&NewMailProposal {
                message,
                action: MailProposalAction::CalendarEvent(CalendarEventProposal {
                    title: "评审会议".into(),
                    start_utc: 1_766_100_000,
                    end_utc: 1_766_103_600,
                    all_day: false,
                    location: None,
                    description: None,
                }),
                reason: "邮件里约了评审会".into(),
                created_at: 1_766_000_000,
            })
            .unwrap()
    );
    let pending = store
        .read_only()
        .list_pending_mail_proposals_readonly(10)
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].status, MailProposalStatus::Pending);
    assert_eq!(pending[0].message, message);
}

#[test]
fn fresh_db_is_created_at_v10() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(dir.path()).expect("open fresh");
    assert_eq!(
        store.writable().schema_version().unwrap(),
        me_core::SCHEMA_VERSION
    );
    let conn = Connection::open(dir.path().join("myemail.db")).expect("open");
    for name in V10_OBJECTS {
        assert!(exists(&conn, name), "新库里应当有 {name}");
    }
}
