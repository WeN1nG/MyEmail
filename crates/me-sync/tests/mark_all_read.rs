//! 「全部已读」的端到端行为：本地全部置 SEEN，并通过 IMAP `UID STORE ... FLAGS`
//! 把已读状态同步到服务器（真已读）。
//!
//! 用本机 mock IMAP 记录客户端发出的 `UID STORE` 命令行，断言它带上了
//! `\Seen` 与全部未读邮件的 UID。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use me_core::command::AccountDraft;
use me_core::model::{
    Address, AuthMethod, DateSource, Endpoint, Flags, FolderRole, NewMessage, TlsMode,
};
use me_core::port::{AccountRepo, FolderInfo, FolderRepo, MessageRepo, PendingRepo};
use me_core::{AuthCredential, Command};
use me_store::Store;
use me_sync::SyncService;
use me_sync::events::EventSender;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// 极简 mock IMAP：处理握手 / SELECT / UID STORE / LOGOUT，并记录 `UID STORE` 命令行。
async fn spawn_mock() -> (std::net::SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stores: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let stores_for_task = stores.clone();
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let stores = stores_for_task.clone();
            tokio::spawn(async move {
                let (read_half, mut write_half) = socket.into_split();
                write_half.write_all(b"* OK mock ready\r\n").await.ok();
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let command = line.trim_end().to_string();
                    if command.is_empty() {
                        continue;
                    }
                    let (tag, rest) = command.split_once(' ').unwrap_or((&command, ""));
                    let upper = rest.to_ascii_uppercase();
                    let response: Vec<u8> = if upper.starts_with("CAPABILITY") {
                        format!("* CAPABILITY IMAP4rev1 UIDPLUS\r\n{tag} OK CAPABILITY\r\n")
                            .into_bytes()
                    } else if upper.starts_with("LOGIN") {
                        format!("{tag} OK LOGIN completed\r\n").into_bytes()
                    } else if upper.starts_with("LIST") {
                        format!(
                            "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n{tag} OK LIST completed\r\n"
                        )
                        .into_bytes()
                    } else if upper.starts_with("SELECT") {
                        format!(
                            "* 0 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 1] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n"
                        )
                        .into_bytes()
                    } else if upper.contains("UID STORE") {
                        stores.lock().unwrap().push(command.clone());
                        format!("{tag} OK STORE completed\r\n").into_bytes()
                    } else if upper.starts_with("LOGOUT") {
                        let bytes = format!("* BYE\r\n{tag} OK LOGOUT\r\n").into_bytes();
                        write_half.write_all(&bytes).await.ok();
                        break;
                    } else {
                        format!("{tag} OK\r\n").into_bytes()
                    };
                    if write_half.write_all(&response).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    (addr, stores)
}

fn message(uid: u32, seen: bool) -> NewMessage {
    NewMessage {
        uid: Some(uid),
        message_id: Some(format!("<m{uid}@example.com>")),
        subject: Some(format!("邮件 {uid}")),
        from: Some(Address::new(None, "alice@example.com")),
        to: Vec::new(),
        cc: Vec::new(),
        date: Some(100 + i64::from(uid)),
        date_source: DateSource::Header,
        size: None,
        flags: if seen { Flags::SEEN } else { Flags::NONE },
        has_attachment: false,
        in_reply_to: None,
        references: Vec::new(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mark_all_read_updates_local_and_pushes_seen_to_server() {
    let (addr, stores) = spawn_mock().await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let writable = store.writable();

    let account = writable
        .create_account(&AccountDraft {
            email: "alice@example.com".into(),
            display_name: Some("Alice".into()),
            imap: Endpoint::new("127.0.0.1", addr.port(), TlsMode::None),
            smtp: Endpoint::new("127.0.0.1", 2525, TlsMode::None),
            auth_user: "alice@example.com".into(),
            auth_secret: Some("secret".into()),
            auth_method: AuthMethod::AppPassword,
            oauth_provider: None,
            oauth_subject: None,
            plaintext_tls_ack: true,
        })
        .unwrap();
    let inbox = writable
        .upsert_folder(
            account.id,
            &FolderInfo {
                name: "INBOX".into(),
                delimiter: Some('/'),
                attributes: vec!["\\Inbox".into()],
            },
        )
        .unwrap();
    assert_eq!(inbox.role, FolderRole::Inbox);

    // 3 封邮件：uid 1 本来就已读，uid 2 / 3 未读。
    let inserted = writable
        .insert_messages(
            account.id,
            inbox.id,
            &[message(1, true), message(2, false), message(3, false)],
            3,
        )
        .unwrap();
    assert_eq!(inserted.len(), 3);

    let (command_tx, command_rx) = mpsc::unbounded_channel::<Command>();
    let (event_tx, mut event_rx) = mpsc::channel(1024);
    tokio::spawn(async move { while event_rx.recv().await.is_some() {} });
    let events = EventSender::new(event_tx, Arc::new(|| {}));
    let service = SyncService::new(
        writable.clone(),
        me_proto::ProtoFactory,
        me_proto::ProtoSmtp,
        store.paths(),
        events,
        Arc::new(me_sync::NoopBrowser),
    );
    service.set_session_credential(account.id, AuthCredential::password("secret"));
    let runner = service.clone();
    tokio::spawn(async move { runner.run(command_rx).await });

    // 等启动同步跑完并稳定（避免它抢在命令中间做状态更新）。
    tokio::time::sleep(Duration::from_millis(200)).await;

    command_tx
        .send(Command::MarkAllRead {
            folders: vec![inbox.id],
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let all_seen = writable
            .list_messages(inbox.id, None, 50)
            .unwrap()
            .iter()
            .all(|m| m.flags.is_seen());
        let pending_empty = writable.pending_flags(10).unwrap().is_empty();
        let pushed = stores
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("UID STORE 2,3 ") && line.contains("\\Seen"));
        if all_seen && pending_empty && pushed {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "等待全部已读超时：all_seen={all_seen} pending_empty={pending_empty} pushed={pushed} stores={:?}",
            stores.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 本地：三封邮件全部已读。
    let messages = writable.list_messages(inbox.id, None, 50).unwrap();
    assert_eq!(messages.len(), 3);
    assert!(messages.iter().all(|m| m.flags.is_seen()));

    // 服务器侧：确实收到了带 `\Seen` 与未读 UID（2,3）的 `UID STORE`。
    let recorded = stores.lock().unwrap().clone();
    assert!(
        recorded
            .iter()
            .any(|line| line.contains("UID STORE 2,3 ") && line.contains("\\Seen")),
        "服务器没收到已读推送：{recorded:?}"
    );
    // 已读的 uid 1 不该被重复推送。
    assert!(
        recorded
            .iter()
            .all(|line| !line.contains("UID STORE 1,") && !line.contains("UID STORE 1 ")),
        "已读邮件不该重复推送：{recorded:?}"
    );
}
