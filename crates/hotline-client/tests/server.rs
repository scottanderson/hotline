//! Requests against a real in-process `hotline-server`.

#![allow(clippy::arithmetic_side_effects)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use hotline_client::{
    AccountChange, Ban, ClientError, ClientEvent, ClientUserInfo, HotlineClient, Password,
    UserAccount,
};
use hotline_proto::consts::Access;
use hotline_proto::htxf::FolderItemHeader;
use hotline_proto::types::{HlPath, UserChangeOptions};
use hotline_proto::{FieldId, IncomingRequest, Opcode, Transaction};
use hotline_server::{InMemoryFileProvider, Providers, Server, ServerConfig};
use tokio::net::TcpListener;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);

/// A listener on a free port, and one on the next port for HTXF.
async fn listeners() -> anyhow::Result<(TcpListener, TcpListener)> {
    loop {
        let base = TcpListener::bind("127.0.0.1:0").await?;
        let port = base.local_addr()?.port();
        if port == u16::MAX {
            continue;
        }
        if let Ok(htxf) = TcpListener::bind(("127.0.0.1", port + 1)).await {
            return Ok((base, htxf));
        }
    }
}

/// Start a server with the in-memory backends and return its address.
async fn start_server() -> anyhow::Result<SocketAddr> {
    start_server_with(Providers::default()).await
}

/// Start a server with `providers` and return its address.
async fn start_server_with(providers: Providers) -> anyhow::Result<SocketAddr> {
    start_server_config(ServerConfig::default(), providers).await
}

/// Start a server with `config` on a free port and `providers`, and return its address.
async fn start_server_config(
    config: ServerConfig,
    providers: Providers,
) -> anyhow::Result<SocketAddr> {
    let (listener, htxf_listener) = listeners().await?;
    let addr = listener.local_addr()?;
    tokio::spawn(Server::new(config, providers).run_on(listener, htxf_listener));
    Ok(addr)
}

/// The next request with `opcode`, skipping every other request.
async fn next_request(
    events: &mut UnboundedReceiver<ClientEvent>,
    opcode: Opcode,
) -> anyhow::Result<Transaction<IncomingRequest>> {
    let request = timeout(WAIT, async {
        loop {
            let event = events.recv().await.context("the connection closed")?;
            if let ClientEvent::Request(tx) = event
                && tx.opcode() == opcode
            {
                return anyhow::Ok(tx);
            }
        }
    })
    .await
    .context("no request arrived")??;
    Ok(request)
}

/// Log in as `login` under `nick` and accept the agreement.
async fn join_as(
    addr: SocketAddr,
    login: &str,
    password: &str,
    nick: &str,
) -> anyhow::Result<(HotlineClient, UnboundedReceiver<ClientEvent>)> {
    let (client, mut events) = HotlineClient::connect(addr).await?;
    client.login(login, password).await?;
    next_request(&mut events, Opcode::ShowAgreement).await?;
    client
        .agree(&ClientUserInfo {
            name: nick.into(),
            ..ClientUserInfo::default()
        })
        .await?;
    Ok((client, events))
}

/// Log in as `guest` under `nick` and accept the agreement.
async fn join(
    addr: SocketAddr,
    nick: &str,
) -> anyhow::Result<(HotlineClient, UnboundedReceiver<ClientEvent>)> {
    join_as(addr, "guest", "", nick).await
}

async fn user_id(client: &HotlineClient, nick: &str) -> anyhow::Result<u16> {
    let users = client.get_user_name_list().await?;
    let user = users
        .iter()
        .find(|u| &*u.name == nick)
        .context("no user has this nick")?;
    Ok(user.user_id)
}

#[tokio::test]
async fn a_server_in_utf8_counts_a_nick_in_characters() -> anyhow::Result<()> {
    let utf8 =
        hotline_proto::text_encoding::Encoding::from_label("utf-8").map_err(anyhow::Error::msg)?;
    let config = ServerConfig {
        encoding: utf8,
        ..ServerConfig::default()
    };
    let addr = start_server_config(config, Providers::default()).await?;
    let konnichiwa = "\u{3053}\u{3093}\u{306b}\u{3061}\u{306f}";
    let mut clients = Vec::new();
    for nick in [konnichiwa, "bob"] {
        let (client, mut events) = HotlineClient::connect(addr).await?;
        client.encoding().set(utf8);
        client.login("guest", "").await?;
        next_request(&mut events, Opcode::ShowAgreement).await?;
        client
            .agree(&ClientUserInfo {
                name: nick.into(),
                ..ClientUserInfo::default()
            })
            .await?;
        clients.push((client, events));
    }

    clients[0].0.send_chat("hi").await?;

    let msg = next_request(&mut clients[1].1, Opcode::ChatMsg).await?;
    assert_eq!(
        msg.string(FieldId::Data),
        Some(format!("\r        {konnichiwa}:  hi"))
    );
    Ok(())
}

#[tokio::test]
async fn send_instant_msg_reaches_its_target() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let (alice, _alice_events) = join(addr, "alice").await?;
    let (_bob, mut bob_events) = join(addr, "bob").await?;

    let bob_id = user_id(&alice, "bob").await?;
    alice.send_instant_msg(bob_id, "hi bob", None).await?;

    let msg = next_request(&mut bob_events, Opcode::ServerMsg).await?;
    assert_eq!(msg.string(FieldId::Data).as_deref(), Some("hi bob"));
    assert_eq!(msg.string(FieldId::UserName).as_deref(), Some("alice"));
    assert_eq!(msg.string(FieldId::QuotingMsg), None);
    Ok(())
}

#[tokio::test]
async fn send_instant_msg_sends_the_quote_of_a_reply() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let (alice, _alice_events) = join(addr, "alice").await?;
    let (_bob, mut bob_events) = join(addr, "bob").await?;

    let bob_id = user_id(&alice, "bob").await?;
    alice
        .send_instant_msg(bob_id, "yes", Some("lunch?"))
        .await?;

    let msg = next_request(&mut bob_events, Opcode::ServerMsg).await?;
    assert_eq!(msg.string(FieldId::Data).as_deref(), Some("yes"));
    assert_eq!(msg.string(FieldId::QuotingMsg).as_deref(), Some("lunch?"));
    Ok(())
}

#[tokio::test]
async fn disconnect_user_with_a_ban_tells_the_user_why() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let (admin, _admin_events) = join_as(addr, "admin", "admin", "root").await?;
    let (_bob, mut bob_events) = join(addr, "bob").await?;

    let bob_id = user_id(&admin, "bob").await?;
    admin.disconnect_user(bob_id, "bob", Ban::Temporary).await?;

    let msg = next_request(&mut bob_events, Opcode::ServerMsg).await?;
    assert_eq!(
        msg.string(FieldId::Data).as_deref(),
        Some("You are temporarily banned on this server.")
    );
    Ok(())
}

#[tokio::test]
async fn disconnect_user_without_the_privilege_is_a_server_error() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let (alice, _alice_events) = join(addr, "alice").await?;
    let (_bob, _bob_events) = join(addr, "bob").await?;

    let bob_id = user_id(&alice, "bob").await?;
    let result = alice.disconnect_user(bob_id, "bob", Ban::None).await;
    assert!(matches!(result, Err(ClientError::Server(_))), "{result:?}");
    Ok(())
}

#[tokio::test]
async fn close_ends_the_connection() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let (alice, mut alice_events) = join(addr, "alice").await?;

    alice.close().await?;
    let end = timeout(WAIT, async { while alice_events.recv().await.is_some() {} }).await;
    assert!(end.is_ok(), "the server ends the connection");
    assert!(alice.get_user_name_list().await.is_err());
    Ok(())
}

#[tokio::test]
async fn keep_connection_alive_is_traffic() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let (alice, _alice_events) = join(addr, "alice").await?;

    let before = alice.last_traffic();
    alice.keep_connection_alive().await?;
    assert!(alice.last_traffic() > before);
    Ok(())
}

#[tokio::test]
async fn user_broadcast_reaches_every_user() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let (admin, _admin_events) = join_as(addr, "admin", "admin", "root").await?;
    let (_bob, mut bob_events) = join(addr, "bob").await?;

    admin.user_broadcast("server going down").await?;

    let msg = next_request(&mut bob_events, Opcode::UserBroadcast).await?;
    assert_eq!(
        msg.string(FieldId::Data).as_deref(),
        Some("server going down")
    );
    Ok(())
}

#[tokio::test]
async fn set_client_user_info_renames_and_sets_the_automatic_response() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let (alice, mut alice_events) = join(addr, "alice").await?;
    let (bob, _bob_events) = join(addr, "bob").await?;
    next_request(&mut alice_events, Opcode::NotifyChangeUser).await?;

    let info = ClientUserInfo {
        name: "robert".into(),
        icon: 7,
        options: UserChangeOptions::AUTOMATIC_RESPONSE,
        automatic_response: "away".into(),
    };
    bob.set_client_user_info(&info).await?;
    let change = next_request(&mut alice_events, Opcode::NotifyChangeUser).await?;
    let user = change.user_entry().context("no user in the change")?;
    assert_eq!((&*user.name, user.icon), ("robert", 7));

    alice.send_instant_msg(user.user_id, "hi", None).await?;
    let reply = next_request(&mut alice_events, Opcode::ServerMsg).await?;
    assert_eq!(reply.string(FieldId::Data).as_deref(), Some("away"));
    Ok(())
}

#[tokio::test]
async fn get_client_info_text_names_the_user() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let (admin, _admin_events) = join_as(addr, "admin", "admin", "root").await?;
    let (_bob, _bob_events) = join(addr, "bob").await?;

    let bob_id = user_id(&admin, "bob").await?;
    let info = admin.get_client_info_text(bob_id).await?;
    assert_eq!(&*info.name, "bob");
    assert!(
        info.text.starts_with("Nickname:   bob\r"),
        "{:?}",
        info.text
    );
    Ok(())
}

#[tokio::test]
async fn old_post_news_reaches_readers_and_get_msgs() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let (alice, _alice_events) = join(addr, "alice").await?;
    let (_bob, mut bob_events) = join(addr, "bob").await?;

    alice.old_post_news("hello news").await?;

    let post = next_request(&mut bob_events, Opcode::NewMsg).await?;
    let entry = post.string(FieldId::Data).context("no Data field")?;
    assert!(entry.contains("hello news"), "{entry:?}");
    assert!(alice.get_msgs().await?.contains("hello news"));
    Ok(())
}

#[tokio::test]
async fn get_file_name_list_lists_the_root_and_a_folder() -> anyhow::Result<()> {
    let files = InMemoryFileProvider::default();
    files.seed(&HlPath::default(), "readme.txt", *b"hi")?;
    files.seed(&HlPath::new(["Games"]), "doom.wad", *b"wad")?;
    let providers = Providers {
        files: Arc::new(files),
        ..Providers::default()
    };
    let addr = start_server_with(providers).await?;
    let (alice, _alice_events) = join(addr, "alice").await?;

    let root = alice.get_file_name_list(&HlPath::default()).await?;
    let mut names: Vec<_> = root.iter().map(|f| (&*f.name, f.is_folder())).collect();
    names.sort_unstable();
    assert_eq!(names, [("Games", true), ("readme.txt", false)]);

    let games = alice.get_file_name_list(&HlPath::new(["Games"])).await?;
    assert_eq!(games.len(), 1);
    assert_eq!(&*games[0].name, "doom.wad");
    assert_eq!(games[0].size, 3);
    Ok(())
}

/// The names in the folder at `path`, sorted.
async fn names(client: &HotlineClient, path: &HlPath) -> anyhow::Result<Vec<String>> {
    let list = client.get_file_name_list(path).await?;
    let mut names: Vec<_> = list.iter().map(|f| f.name.to_string()).collect();
    names.sort_unstable();
    Ok(names)
}

#[tokio::test]
async fn file_operations_create_describe_move_alias_and_delete() -> anyhow::Result<()> {
    let files = InMemoryFileProvider::default();
    files.seed(&HlPath::default(), "readme.txt", *b"hi")?;
    let providers = Providers {
        files: Arc::new(files),
        ..Providers::default()
    };
    let addr = start_server_with(providers).await?;
    let (admin, _admin_events) = join_as(addr, "admin", "admin", "root").await?;
    let (root, games) = (HlPath::default(), HlPath::new(["Games"]));

    admin.new_folder(&root, "Games").await?;
    admin
        .set_file_info(&root, "readme.txt", "read.me", Some("a note"))
        .await?;
    let info = admin.get_file_info(&root, "read.me").await?;
    assert_eq!(
        (&*info.name, info.size, &*info.comment),
        ("read.me", 2, "a note")
    );
    admin
        .set_file_info(&root, "read.me", "read.me", Some(""))
        .await?;
    let info = admin.get_file_info(&root, "read.me").await?;
    assert_eq!(&*info.comment, "");

    admin.move_file(&root, "read.me", &games).await?;
    assert_eq!(names(&admin, &games).await?, ["read.me"]);
    admin.make_file_alias(&games, "read.me", &root).await?;
    assert_eq!(names(&admin, &root).await?, ["Games", "read.me"]);

    admin.delete_file(&root, "Games").await?;
    assert_eq!(names(&admin, &root).await?, ["read.me"]);
    Ok(())
}

#[tokio::test]
async fn kill_download_takes_a_download_out_of_the_queue() -> anyhow::Result<()> {
    let files = InMemoryFileProvider::default();
    files.seed(&HlPath::default(), "a.txt", *b"a")?;
    let providers = Providers {
        files: Arc::new(files),
        ..Providers::default()
    };
    let config = ServerConfig {
        max_downloads_per_client: 1,
        ..ServerConfig::default()
    };
    let addr = start_server_config(config, providers).await?;
    let (alice, _alice_events) = join(addr, "alice").await?;
    let root = HlPath::default();

    let first = alice.download_file(&root, "a.txt", 0).await?;
    assert_eq!(first.waiting_count, 0);
    let second = alice.download_file(&root, "a.txt", 0).await?;
    assert_eq!(second.waiting_count, 1);
    alice.kill_download(second.reference()).await?;
    let third = alice.download_file(&root, "a.txt", 0).await?;
    assert_eq!(third.waiting_count, 1);
    Ok(())
}

#[tokio::test]
async fn download_file_receives_the_data_fork() -> anyhow::Result<()> {
    let files = InMemoryFileProvider::default();
    files.seed(&HlPath::new(["Games"]), "doom.wad", *b"IWAD data")?;
    let providers = Providers {
        files: Arc::new(files),
        ..Providers::default()
    };
    let addr = start_server_with(providers).await?;
    let (alice, _alice_events) = join(addr, "alice").await?;

    let download = alice
        .download_file(&HlPath::new(["Games"]), "doom.wad", 0)
        .await?;
    assert_eq!(download.file_size, 9);
    let mut data = Vec::new();
    let written = timeout(WAIT, download.receive(&mut data))
        .await
        .context("the download did not finish")??;

    assert_eq!(written, 9);
    assert_eq!(data, b"IWAD data");
    Ok(())
}

#[tokio::test]
async fn receive_forks_returns_the_data_fork_and_info() -> anyhow::Result<()> {
    let files = InMemoryFileProvider::default();
    files.seed(&HlPath::new(["Games"]), "doom.wad", *b"IWAD data")?;
    let providers = Providers {
        files: Arc::new(files),
        ..Providers::default()
    };
    let addr = start_server_with(providers).await?;
    let (alice, _alice_events) = join(addr, "alice").await?;

    let download = alice
        .download_file(&HlPath::new(["Games"]), "doom.wad", 0)
        .await?;
    let (mut data, mut rsrc) = (Vec::new(), Vec::new());
    let received = timeout(WAIT, download.receive_forks(&mut data, &mut rsrc))
        .await
        .context("the download did not finish")??;

    assert_eq!(data, b"IWAD data");
    assert!(rsrc.is_empty());
    assert_eq!((received.data_len, received.rsrc_len), (9, 0));
    assert_eq!(received.info.context("no info fork")?.name, "doom.wad");
    Ok(())
}

#[tokio::test]
async fn download_file_from_an_offset_receives_the_rest() -> anyhow::Result<()> {
    let files = InMemoryFileProvider::default();
    files.seed(&HlPath::default(), "doom.wad", *b"IWAD data")?;
    let providers = Providers {
        files: Arc::new(files),
        ..Providers::default()
    };
    let addr = start_server_with(providers).await?;
    let (alice, _alice_events) = join(addr, "alice").await?;

    let download = alice
        .download_file(&HlPath::default(), "doom.wad", 5)
        .await?;
    let mut data = Vec::new();
    timeout(WAIT, download.receive(&mut data))
        .await
        .context("the download did not finish")??;

    assert_eq!(data, b"data");
    Ok(())
}

#[tokio::test]
async fn upload_file_resumes_a_partial_upload() -> anyhow::Result<()> {
    let files = Arc::new(InMemoryFileProvider::default());
    files.seed(&HlPath::new(["Uploads"]), "new.txt.hpf", *b"hel")?;
    let providers = Providers {
        files,
        ..Providers::default()
    };
    let addr = start_server_with(providers).await?;
    let (alice, _alice_events) = join(addr, "alice").await?;
    let uploads = HlPath::new(["Uploads"]);

    let upload = alice.upload_file(&uploads, "new.txt", 5, true).await?;
    assert_eq!(upload.offset(), 3);
    timeout(WAIT, upload.send(&mut &b"lo"[..]))
        .await
        .context("the upload did not finish")??;

    let download = alice.download_file(&uploads, "new.txt", 0).await?;
    let mut data = Vec::new();
    download.receive(&mut data).await?;
    assert_eq!(data, b"hello");
    Ok(())
}

#[tokio::test]
async fn upload_file_stores_the_data_in_the_upload_folder() -> anyhow::Result<()> {
    let files = Arc::new(InMemoryFileProvider::default());
    files.seed(&HlPath::new(["Uploads"]), "keep.txt", *b"")?;
    let providers = Providers {
        files,
        ..Providers::default()
    };
    let addr = start_server_with(providers).await?;
    let (alice, _alice_events) = join(addr, "alice").await?;
    let uploads = HlPath::new(["Uploads"]);

    let upload = alice.upload_file(&uploads, "new.txt", 5, false).await?;
    let sent = timeout(WAIT, upload.send(&mut &b"hello"[..]))
        .await
        .context("the upload did not finish")??;
    assert_eq!(sent, 5);

    let download = alice.download_file(&uploads, "new.txt", 0).await?;
    let mut data = Vec::new();
    download.receive(&mut data).await?;
    assert_eq!(data, b"hello");
    Ok(())
}

#[tokio::test]
async fn download_folder_steps_through_every_item() -> anyhow::Result<()> {
    let files = InMemoryFileProvider::default();
    files.seed(&HlPath::new(["Games"]), "doom.wad", *b"IWAD")?;
    files.seed(&HlPath::new(["Games", "Maps"]), "e1m1.map", *b"map")?;
    let providers = Providers {
        files: Arc::new(files),
        ..Providers::default()
    };
    let addr = start_server_with(providers).await?;
    let (admin, _admin_events) = join_as(addr, "admin", "admin", "root").await?;

    let download = admin.download_folder(&HlPath::default(), "Games").await?;
    assert_eq!(download.item_count, 3);
    let mut receiver = timeout(WAIT, download.open()).await??;
    let mut items = Vec::new();
    while let Some(item) = timeout(WAIT, receiver.next_item()).await?? {
        let path = item.path.components.join("/");
        let mut data = Vec::new();
        if path == "doom.wad" {
            receiver.receive_file(&mut data).await?;
        }
        items.push((path, item.is_folder, data));
    }

    items.sort_unstable();
    assert_eq!(
        items,
        [
            ("Maps".to_string(), true, vec![]),
            ("Maps/e1m1.map".to_string(), false, vec![]),
            ("doom.wad".to_string(), false, b"IWAD".to_vec()),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn download_folder_resumes_a_file_from_an_offset() -> anyhow::Result<()> {
    let files = InMemoryFileProvider::default();
    files.seed(&HlPath::new(["Games"]), "doom.wad", *b"IWAD")?;
    let providers = Providers {
        files: Arc::new(files),
        ..Providers::default()
    };
    let addr = start_server_with(providers).await?;
    let (admin, _admin_events) = join_as(addr, "admin", "admin", "root").await?;

    let download = admin.download_folder(&HlPath::default(), "Games").await?;
    let mut receiver = timeout(WAIT, download.open()).await??;
    let item = receiver.next_item().await?.context("the stream ended")?;
    assert_eq!(item.path.components, ["doom.wad"]);
    let mut data = Vec::new();
    timeout(WAIT, receiver.resume_file(&mut data, 2)).await??;

    assert_eq!(data, b"AD");
    assert!(receiver.next_item().await?.is_none());
    Ok(())
}

#[tokio::test]
async fn upload_folder_stores_every_item() -> anyhow::Result<()> {
    let files = InMemoryFileProvider::default();
    files.seed(&HlPath::new(["Uploads"]), "keep.txt", *b"")?;
    let providers = Providers {
        files: Arc::new(files),
        ..Providers::default()
    };
    let addr = start_server_with(providers).await?;
    let (admin, _admin_events) = join_as(addr, "admin", "admin", "root").await?;
    let uploads = HlPath::new(["Uploads"]);
    let items: [(&[&str], Option<&[u8]>); 3] = [
        (&["a.txt"], Some(b"alpha")),
        (&["Sub"], None),
        (&["Sub", "b.txt"], Some(b"beta")),
    ];

    let upload = admin.upload_folder(&uploads, "Pack", 3, 9, false).await?;
    let mut sender = upload.open().await?.context("the folder is empty")?;
    for (path, data) in items {
        let header = FolderItemHeader {
            is_folder: data.is_none(),
            path: HlPath::new(path.iter().copied()),
        };
        let wanted = timeout(WAIT, sender.send_item(&header)).await??;
        if let (Some(offset), Some(data)) = (wanted, data) {
            assert_eq!(offset, 0);
            sender.send_file(&mut &data[..], data.len() as u64).await?;
        }
    }
    timeout(WAIT, sender.finish()).await??;

    let download = admin.download_folder(&uploads, "Pack").await?;
    let mut receiver = download.open().await?;
    let mut received = Vec::new();
    while let Some(item) = receiver.next_item().await? {
        let mut data = Vec::new();
        if !item.is_folder {
            receiver.receive_file(&mut data).await?;
        }
        received.push((item.path.components.join("/"), data));
    }
    received.sort_unstable();
    assert_eq!(
        received,
        [
            ("Sub".to_string(), vec![]),
            ("Sub/b.txt".to_string(), b"beta".to_vec()),
            ("a.txt".to_string(), b"alpha".to_vec()),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn download_file_of_a_missing_file_is_a_server_error() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let (alice, _alice_events) = join(addr, "alice").await?;

    let result = alice.download_file(&HlPath::default(), "nothing", 0).await;
    assert!(matches!(result, Err(ClientError::Server(_))), "{result:?}");
    Ok(())
}

#[tokio::test]
async fn accounts_are_created_read_changed_and_deleted_with_each_opcode_set() -> anyhow::Result<()>
{
    let addr = start_server().await?;
    let (admin, _admin_events) = join_as(addr, "admin", "admin", "root").await?;
    let carol = UserAccount {
        name: "Carol".into(),
        login: "carol".into(),
        password: Password::New("pw".into()),
        access: Access::READ_CHAT,
    };

    admin.new_user(&carol).await?;
    let read = admin.get_user("carol").await?;
    assert_eq!(
        read,
        UserAccount {
            password: Password::Unchanged,
            ..carol.clone()
        }
    );
    let changed = UserAccount {
        access: Access::READ_CHAT | Access::SEND_CHAT,
        ..read
    };
    admin.set_user(&changed).await?;
    assert_eq!(admin.get_user("carol").await?, changed);

    let renamed = UserAccount {
        login: "visitor".into(),
        password: Password::Empty,
        ..changed
    };
    admin
        .set_user_list(&[AccountChange::Save {
            old_login: Some("carol".into()),
            account: renamed.clone(),
        }])
        .await?;
    let accounts = admin.get_user_list().await?;
    assert!(accounts.contains(&renamed));
    assert!(!accounts.iter().any(|a| &*a.login == "carol"));

    admin
        .set_user_list(&[AccountChange::Delete("visitor".into())])
        .await?;
    admin.new_user(&carol).await?;
    admin.delete_user("carol").await?;
    let logins: Vec<_> = admin
        .get_user_list()
        .await?
        .into_iter()
        .map(|a| a.login)
        .collect();
    assert_eq!(logins, ["admin".into(), "guest".into()]);
    Ok(())
}

#[tokio::test]
async fn threaded_news_lists_posts_reads_and_deletes() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let (admin, _admin_events) = join_as(addr, "admin", "admin", "root").await?;
    let root = HlPath::default();
    let general = HlPath::new(["General"]);

    admin.new_news_fldr(&root, "Archive").await?;
    admin.new_news_cat(&root, "General").await?;
    let mut names: Vec<_> = admin
        .get_news_cat_name_list(&root)
        .await?
        .iter()
        .map(|entry| entry.name().to_string())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["Archive", "General"]);

    admin
        .post_news_art(&general, 0, "Hello", "first post")
        .await?;
    admin
        .post_news_art(&general, 1, "Re: Hello", "a reply")
        .await?;
    let articles = admin.get_news_art_name_list(&general).await?;
    let thread: Vec<_> = articles
        .iter()
        .map(|a| (a.id, a.parent_id, &*a.title))
        .collect();
    assert_eq!(thread, [(1, 0, "Hello"), (2, 1, "Re: Hello")]);

    let article = admin
        .get_news_art_data(&general, 1, hotline_client::TEXT_PLAIN)
        .await?;
    assert_eq!(&*article.title, "Hello");
    assert_eq!(&*article.poster, "root");
    assert_eq!(article.first_child_id, 2);
    assert_eq!(article.data, b"first post");

    admin.del_news_art(&general, 1, true).await?;
    assert!(admin.get_news_art_name_list(&general).await?.is_empty());
    admin.del_news_item(&general).await?;
    assert_eq!(admin.get_news_cat_name_list(&root).await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_private_chat_room_carries_chat_subject_and_leave() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let (alice, mut alice_events) = join_as(addr, "admin", "admin", "alice").await?;
    let (bob, mut bob_events) = join_as(addr, "admin", "admin", "bob").await?;

    let bob_id = user_id(&alice, "bob").await?;
    let room = alice.invite_new_chat(bob_id).await?;
    assert_eq!(room.users.len(), 1);
    let invite = next_request(&mut bob_events, Opcode::InviteToChat).await?;
    let chat_id = invite
        .field(FieldId::ChatID)
        .context("no ChatID field")?
        .as_u32();
    assert_eq!(chat_id, room.id);

    let joined = bob.join_chat(chat_id).await?;
    let mut names: Vec<_> = joined.users.iter().map(|u| &*u.name).collect();
    names.sort_unstable();
    assert_eq!(names, ["alice", "bob"]);
    next_request(&mut alice_events, Opcode::NotifyChatChangeUser).await?;

    alice.send_room_chat(chat_id, "hi room").await?;
    let msg = next_request(&mut bob_events, Opcode::ChatMsg).await?;
    assert_eq!(
        msg.field(FieldId::ChatID)
            .context("no ChatID field")?
            .as_u32(),
        chat_id
    );
    let text = msg.string(FieldId::Data).context("no Data field")?;
    assert!(text.contains("hi room"), "{text:?}");

    alice.set_chat_subject(chat_id, "plans").await?;
    let subject = next_request(&mut bob_events, Opcode::NotifyChatSubject).await?;
    assert_eq!(
        subject.string(FieldId::ChatSubject).as_deref(),
        Some("plans")
    );

    bob.leave_chat(chat_id).await?;
    let left = next_request(&mut alice_events, Opcode::NotifyChatDeleteUser).await?;
    assert_eq!(
        left.field(FieldId::UserID)
            .context("no UserID field")?
            .as_u16(),
        bob_id
    );
    Ok(())
}
