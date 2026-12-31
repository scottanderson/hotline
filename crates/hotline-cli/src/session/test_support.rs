//! A real in-process server for session tests.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Context;
use hotline_client::{ClientEvent, ClientUserInfo, HotlineClient};
use hotline_proto::{Field, IncomingRequest, Opcode, Transaction, text_encoding};
use hotline_server::{Providers, Server, ServerConfig};
use tokio::net::TcpListener;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;

pub(crate) const WAIT: Duration = Duration::from_secs(5);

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

/// Start a server with `providers` and return its address.
pub(crate) async fn start_server(providers: Providers) -> anyhow::Result<SocketAddr> {
    start_server_config(ServerConfig::default(), providers).await
}

/// Start a server with `config` on a free port and `providers`, and return its address.
pub(crate) async fn start_server_config(
    config: ServerConfig,
    providers: Providers,
) -> anyhow::Result<SocketAddr> {
    let (listener, htxf_listener) = listeners().await?;
    let addr = listener.local_addr()?;
    tokio::spawn(Server::new(config, providers).run_on(listener, htxf_listener));
    Ok(addr)
}

/// A request as the client reads it in the default encoding.
pub(crate) fn request(
    opcode: Opcode,
    fields: Vec<Field>,
) -> hotline_proto::Result<Transaction<IncomingRequest>> {
    Transaction::request(opcode, fields).received(text_encoding::DEFAULT)
}

/// The next request with `opcode`, skipping every other request.
pub(crate) async fn next_request(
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

/// Log in as `admin` under `name` and accept the agreement.
pub(crate) async fn join_admin(
    addr: SocketAddr,
    name: &str,
) -> anyhow::Result<(HotlineClient, UnboundedReceiver<ClientEvent>)> {
    let (client, mut events) = HotlineClient::connect(addr).await?;
    client.login("admin", "admin").await?;
    next_request(&mut events, Opcode::ShowAgreement).await?;
    client
        .agree(&ClientUserInfo {
            name: name.into(),
            ..ClientUserInfo::default()
        })
        .await?;
    Ok((client, events))
}
