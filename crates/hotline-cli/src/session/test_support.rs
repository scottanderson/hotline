//! A real in-process server for session tests.

use std::net::SocketAddr;
use std::time::Duration;

use hotline_client::{ClientUserInfo, HotlineClient};
use hotline_proto::opcode::TransactionType;
use hotline_proto::transaction::Request;
use hotline_proto::{Field, Opcode, Received, Transaction, text_encoding};
use hotline_server::{Providers, Server, ServerConfig};
use tokio::net::TcpListener;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;

pub const WAIT: Duration = Duration::from_secs(5);

/// A listener on a free port, and one on the next port for HTXF.
async fn listeners() -> (TcpListener, TcpListener) {
    loop {
        let base = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = base.local_addr().unwrap().port();
        if port == u16::MAX {
            continue;
        }
        if let Ok(htxf) = TcpListener::bind(("127.0.0.1", port + 1)).await {
            return (base, htxf);
        }
    }
}

/// Start a server with `providers` and return its address.
pub async fn start_server(providers: Providers) -> SocketAddr {
    start_server_config(ServerConfig::default(), providers).await
}

/// Start a server with `config` on a free port and `providers`, and return its address.
pub async fn start_server_config(config: ServerConfig, providers: Providers) -> SocketAddr {
    let (listener, htxf_listener) = listeners().await;
    let addr = listener.local_addr().unwrap();
    tokio::spawn(Server::new(config, providers).run_on(listener, htxf_listener));
    addr
}

/// A push as the client reads it in the default encoding.
pub fn push(opcode: Opcode, fields: Vec<Field>) -> Transaction<Received, Request> {
    Transaction::request(opcode, fields).received(text_encoding::DEFAULT)
}

/// The next push with `opcode`, skipping every other push.
pub async fn next_push(
    events: &mut UnboundedReceiver<Transaction<Received, Request>>,
    opcode: Opcode,
) -> Transaction<Received, Request> {
    timeout(WAIT, async {
        loop {
            let tx = events.recv().await.expect("connection open");
            if tx.r#type() == TransactionType::Request(opcode) {
                return tx;
            }
        }
    })
    .await
    .expect("push arrives")
}

/// Log in as `admin` under `name` and accept the agreement.
pub async fn join_admin(
    addr: SocketAddr,
    name: &str,
) -> (
    HotlineClient,
    UnboundedReceiver<Transaction<Received, Request>>,
) {
    let (client, mut events) = HotlineClient::connect(addr).await.unwrap();
    client.login("admin", "admin").await.unwrap();
    next_push(&mut events, Opcode::ShowAgreement).await;
    client
        .agree(&ClientUserInfo {
            name: name.into(),
            ..ClientUserInfo::default()
        })
        .await
        .unwrap();
    (client, events)
}
