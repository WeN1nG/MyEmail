//! 邮件助理仓储：`ai_mail_scans` / `ai_mail_proposals`（schema v10）。
//!
//! 守护四件事：
//! 1. 待确认提议能按 id 倒序读出；重复 `(message, kind)` 不会覆盖；
//! 2. 只有 `pending` 能被改为终态，且幂等；
//! 3. 扫描标记按邮件唯一，同一封邮件只分析一次；
//! 4. 删除邮件时提议与扫描记录随外键级联清掉，不留孤儿弹窗。

use me_core::mail_assistant::{
    CalendarEventProposal, MailProposalAction, MailProposalId, MailProposalStatus, NewMailProposal,
};
use me_core::model::{Address, DateSource, Flags, MessageId, NewMessage};
use me_core::port::{AccountRepo, AiRepo, FolderInfo, FolderRepo, MessageRepo, ReadOnlyRepo};
use me_store::Store;

fn setup() -> (tempfile::TempDir, Store, MessageId, MessageId) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(dir.path()).expect("open");
    let writable = store.writable();
    let account = writable
        .create_account(&me_core::command::AccountDraft {
            email: "alice@example.com".into(),
            display_name: Some("测试用户".into()),
            imap: me_core::model::Endpoint::new(
                "imap.example.com",
                993,
                me_core::model::TlsMode::Implicit,
            ),
            smtp: me_core::model::Endpoint::new(
                "smtp.example.com",
                465,
                me_core::model::TlsMode::Implicit,
            ),
            auth_user: "alice@example.com".into(),
            auth_secret: Some("secret".into()),
            auth_method: me_core::model::AuthMethod::Password,
            oauth_provider: None,
            oauth_subject: None,
            plaintext_tls_ack: false,
        })
        .expect("account");
    let inbox = writable
        .upsert_folder(
            account.id,
            &FolderInfo {
                name: "INBOX".into(),
                delimiter: Some('/'),
                attributes: vec!["\\Inbox".into()],
            },
        )
        .expect("folder");
    let mk = |uid: u32, subject: &str| NewMessage {
        uid: Some(uid),
        message_id: Some(format!("m{uid}@example.com")),
        subject: Some(subject.into()),
        from: Some(Address::new(Some("王经理".into()), "manager@example.com")),
        to: vec![Address::new(Some("我".into()), "alice@example.com")],
        cc: vec![],
        date: Some(1_766_000_000 + i64::from(uid)),
        date_source: DateSource::Header,
        size: Some(1024),
        flags: Flags::NONE,
        has_attachment: false,
        in_reply_to: None,
        references: vec![],
    };
    let inserted = writable
        .insert_messages(
            account.id,
            inbox.id,
            &[mk(1, "评审邀请"), mk(2, "面试通知")],
            2,
        )
        .expect("insert");
    assert_eq!(inserted.len(), 2);
    (dir, store, inserted[0].id, inserted[1].id)
}

fn proposal(message: MessageId, title: &str) -> NewMailProposal {
    NewMailProposal {
        message,
        action: MailProposalAction::CalendarEvent(CalendarEventProposal {
            title: title.into(),
            start_utc: 1_766_100_000,
            end_utc: 1_766_103_600,
            all_day: false,
            location: Some("3 楼会议室".into()),
            description: Some("评审 Q4 方案".into()),
        }),
        reason: "邮件里约了评审会".into(),
        created_at: 1_766_000_500,
    }
}

#[test]
fn proposals_are_created_listed_and_deduplicated() {
    let (_dir, store, first, second) = setup();
    let writable = store.writable();
    assert!(
        writable
            .insert_mail_proposal(&proposal(first, "评审会议"))
            .unwrap()
    );
    assert!(
        !writable
            .insert_mail_proposal(&proposal(first, "评审会议"))
            .unwrap(),
        "同一封邮件同 kind 同 payload 只保留第一条（幂等兜底）"
    );
    assert!(
        writable
            .insert_mail_proposal(&proposal(first, "改个标题"))
            .unwrap(),
        "v11：同一封邮件同 kind 但 payload 不同应允许（可同时有多个动作）"
    );
    assert!(
        writable
            .insert_mail_proposal(&proposal(second, "面试"))
            .unwrap()
    );

    // 界面读的是只读句柄，且按最新在前。
    let pending = store
        .read_only()
        .list_pending_mail_proposals_readonly(20)
        .expect("list");
    assert_eq!(pending.len(), 3);
    assert_eq!(pending[0].action.title(), "面试");
    assert_eq!(pending[1].action.title(), "改个标题");
    assert_eq!(
        pending[2].action.title(),
        "评审会议",
        "重复插入没有覆盖原标题"
    );
    assert_eq!(pending[2].message, first);
    assert_eq!(pending[2].status, MailProposalStatus::Pending);
    assert_eq!(pending[2].reason, "邮件里约了评审会");
    let MailProposalAction::CalendarEvent(event) = &pending[2].action else {
        panic!("应当是新增日程提议");
    };
    assert_eq!(event.location.as_deref(), Some("3 楼会议室"));
    assert_eq!(event.start_utc, 1_766_100_000);

    let by_id = writable
        .get_mail_proposal(pending[2].id)
        .unwrap()
        .expect("exists");
    assert_eq!(by_id, pending[2]);
}

#[test]
fn resolve_is_one_way_and_idempotent() {
    let (_dir, store, first, _) = setup();
    let writable = store.writable();
    writable
        .insert_mail_proposal(&proposal(first, "评审会议"))
        .unwrap();
    let pending = store
        .read_only()
        .list_pending_mail_proposals_readonly(5)
        .unwrap();
    let id = pending[0].id;

    assert!(
        writable
            .resolve_mail_proposal(id, MailProposalStatus::Accepted, 1_766_001_000)
            .unwrap()
    );
    assert!(
        !writable
            .resolve_mail_proposal(id, MailProposalStatus::Dismissed, 1_766_001_100)
            .unwrap(),
        "已决提议不能再改"
    );
    let resolved = writable.get_mail_proposal(id).unwrap().unwrap();
    assert_eq!(resolved.status, MailProposalStatus::Accepted);
    assert_eq!(resolved.decided_at, Some(1_766_001_000));
    assert!(
        store
            .read_only()
            .list_pending_mail_proposals_readonly(5)
            .unwrap()
            .is_empty()
    );

    // 不存在的 id 返回 false，不报错。
    assert!(
        !writable
            .resolve_mail_proposal(MailProposalId(9999), MailProposalStatus::Dismissed, 1)
            .unwrap()
    );
}

#[test]
fn scans_are_recorded_once_per_message() {
    let (_dir, store, first, _) = setup();
    let writable = store.writable();
    assert!(!writable.is_mail_scanned(first).unwrap());
    writable
        .record_mail_scan(first, "none", "m1", 1_766_000_000)
        .unwrap();
    assert!(writable.is_mail_scanned(first).unwrap());
    // 重复记录是同一条 upsert，不报唯一约束错。
    writable
        .record_mail_scan(first, "failed", "m2", 1_766_000_100)
        .unwrap();
    assert!(writable.is_mail_scanned(first).unwrap());
}

#[test]
fn deleting_message_cascades_proposals_and_scans() {
    let (_dir, store, first, second) = setup();
    let writable = store.writable();
    writable
        .insert_mail_proposal(&proposal(first, "评审会议"))
        .unwrap();
    writable
        .insert_mail_proposal(&proposal(second, "面试"))
        .unwrap();
    writable
        .record_mail_scan(first, "proposed", "m1", 1)
        .unwrap();

    writable.delete_permanent(&[first]).expect("delete");
    assert!(!writable.is_mail_scanned(first).unwrap());
    assert!(!writable.is_mail_scanned(second).unwrap());
    let pending = store
        .read_only()
        .list_pending_mail_proposals_readonly(20)
        .unwrap();
    assert_eq!(pending.len(), 1, "被删邮件的提议应级联清掉");
    assert_eq!(pending[0].message, second);
}
