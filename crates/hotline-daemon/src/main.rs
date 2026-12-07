//! `hls`, a Hotline server daemon built on `hotline-server`.

#![cfg_attr(test, allow(clippy::arithmetic_side_effects))]

mod accounts;
mod activity;
mod apple_double;
mod args;
mod banner;
mod bans;
mod bplist;
mod file;
mod fork_store;
mod news;
mod policy;
mod tracker;

use std::io::{BufRead, IsTerminal};
use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;

use anyhow::Context;
use clap::Parser;
use hotline_server::{
    Account, AccountProvider, DefaultChatCommands, InMemoryChatRoomProvider, InMemoryFloodPolicy,
    InMemoryUserListProvider, NoBanner, Providers, Server, ServerConfig, SharedState,
    UrlBannerProvider,
};
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::{fmt, prelude::*};

use accounts::{ADMIN_LOGIN, AccountDeletion, FileAccountProvider, GUEST_LOGIN, random_password};
use activity::{FileActivityLog, LogPaths};
use args::Args;
use banner::FileBannerProvider;
use bans::FileBanProvider;
use file::DiskFileProvider;
use news::{FileFlatNewsProvider, FileThreadedNewsProvider, import_openline_news};
use policy::HlsPolicy;
use tracker::{TrackerTarget, run_beacon};

/// Parses `rust_log`, the value of `RUST_LOG`, as the log filter, or logs
/// at `level` for every target.
fn log_targets(rust_log: Option<String>, level: LevelFilter) -> Targets {
    rust_log
        .filter(|var| !var.is_empty())
        .and_then(|var| {
            var.parse()
                .inspect_err(|e| eprintln!("ignoring RUST_LOG={var:?}: {e}"))
                .ok()
        })
        .unwrap_or_else(|| Targets::new().with_default(level))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    tracing_subscriber::registry()
        .with(fmt::layer())
        .with(log_targets(
            std::env::var("RUST_LOG").ok(),
            args.log_level(),
        ))
        .init();

    if let Some(dir) = &args.directory {
        std::env::set_current_dir(dir)
            .with_context(|| format!("failed to change to directory {} (-C)", dir.display()))?;
    }

    if let Some(dir) = &args.import_news {
        return import_news(dir, &args).await;
    }

    let config = ServerConfig {
        bind_addr: format!("{}:{}", args.bind, args.port).into(),
        agreement: args.agreement(),
        server_name: args.name.as_str().into(),
        console_prefix: args.console_prefix,
        max_connections: NonZeroUsize::new(args.max_connections),
        max_connections_per_address: NonZeroUsize::new(args.max_connections_per_address),
        max_downloads: args.max_downloads,
        max_downloads_per_client: args.max_downloads_per_client,
        encoding: args.encoding,
        ..ServerConfig::default()
    };

    let accounts = FileAccountProvider::open(&args.accounts_dir)
        .await
        .with_context(|| {
            format!(
                "failed to open accounts directory {} (--accounts-dir)",
                args.accounts_dir
            )
        })?
        .with_fork_store(args.fork_store)
        .with_deletion(if args.no_trash {
            AccountDeletion::Remove
        } else {
            AccountDeletion::Trash(args.trash_dir.into())
        });
    if accounts.is_empty().await {
        let password = random_password()?;
        accounts
            .put(ADMIN_LOGIN.into(), Account::admin(password.as_str()))
            .await
            .map_err(anyhow::Error::msg)?;
        println!(
            "created account \"{ADMIN_LOGIN}\" with password \"{password}\" in {}",
            args.accounts_dir
        );
        accounts
            .put(GUEST_LOGIN.into(), Account::guest())
            .await
            .map_err(anyhow::Error::msg)?;
    }
    let accounts = Arc::new(accounts);
    let files = Arc::new(
        DiskFileProvider::open(&args.files_dir)
            .await
            .with_context(|| {
                format!(
                    "failed to open the file store (--files-dir {})",
                    args.files_dir
                )
            })?
            .with_fork_store(args.fork_store.store()),
    );
    let flat_news = Arc::new(
        FileFlatNewsProvider::open(&args.news_file)
            .await
            .with_context(|| {
                format!(
                    "failed to open the flat news file {} (--news-file)",
                    args.news_file
                )
            })?,
    );
    let threaded_news = Arc::new(
        FileThreadedNewsProvider::open(&args.news_tree_file)
            .await
            .with_context(|| {
                format!(
                    "failed to open the news tree file {} (--news-tree-file)",
                    args.news_tree_file
                )
            })?,
    );
    let bans = Arc::new(
        FileBanProvider::open(&args.ban_file)
            .await
            .with_context(|| format!("failed to open ban file {} (--ban-file)", args.ban_file))?,
    );
    let flood = Arc::new(InMemoryFloodPolicy::default());
    let banner: Arc<dyn hotline_server::BannerProvider> = match args.banner {
        Some(value) if value.starts_with("http://") || value.starts_with("https://") => {
            Arc::new(UrlBannerProvider::new(value))
        }
        Some(path) => Arc::new(
            FileBannerProvider::open(&path)
                .await
                .with_context(|| format!("failed to open banner file {path} (--banner)"))?,
        ),
        None => Arc::new(NoBanner),
    };
    let commands = Arc::new(DefaultChatCommands);
    let log_paths = LogPaths {
        downloads: args.download_log,
        uploads: args.upload_log,
        connects: args.connect_log,
        accounts: args.account_log,
    };
    log_paths.check().await?;
    let activity = Arc::new(FileActivityLog::new(log_paths));
    let server = Server::new(
        config,
        Providers {
            accounts: accounts.clone(),
            files,
            flat_news,
            threaded_news,
            account_stores: accounts,
            bans,
            flood,
            banner,
            commands,
            activity: activity.clone(),
            policy: Arc::new(HlsPolicy),
            user_list: Arc::new(InMemoryUserListProvider::default()),
            chat_rooms: Arc::new(InMemoryChatRoomProvider::default()),
        },
    );

    if !args.trackers.is_empty() {
        let targets: Vec<TrackerTarget> = args
            .trackers
            .iter()
            .map(String::as_str)
            .map(TrackerTarget::parse)
            .collect();
        tracker::check(&targets, &args.name, &args.tracker_description)?;
        let pass_id = match args.tracker_id {
            Some(pass_id) => pass_id,
            None => tracker::load_pass_id(Path::new(&args.tracker_id_file)).await?,
        };
        tracing::info!(count = targets.len(), "registering with trackers");
        let state = server.state().clone();
        tokio::spawn(async move {
            if let Err(error) = run_beacon(
                state,
                targets,
                args.port,
                args.name,
                args.tracker_description,
                pass_id,
            )
            .await
            {
                tracing::error!(%error, "tracker registration stopped");
            }
        });
    }

    let state = server.state().clone();
    // The listeners run until the exit and close each new connection during a polite quit.
    let run = tokio::spawn(server.run());
    let result = tokio::select! {
        result = async { anyhow::Ok(run.await??) } => result,
        result = shutdown_signal() => result.map(|()| tracing::info!("shutting down")),
    };
    if result.is_ok() {
        quit_politely(&state).await?;
    }
    activity.flush().await;
    result
}

/// Ask the operator for a quit message, send it to each user, and wait for
/// each connection to close.
///
/// `hls` asks only when a connection is open and stdin is a terminal. An
/// empty message, a second signal, or the close of each connection quits
/// at once.
async fn quit_politely(state: &SharedState) -> anyhow::Result<()> {
    if state.connection_count().await == 0 || !std::io::stdin().is_terminal() {
        return Ok(());
    }
    let flow = tokio::select! {
        message = read_quit_message() => ControlFlow::Continue(message),
        result = shutdown_signal() => ControlFlow::Break(result),
        () = state.connections_closed() => ControlFlow::Break(Ok(())),
    };
    let message = match flow {
        ControlFlow::Continue(message) => message,
        ControlFlow::Break(result) => {
            // A signal or the last close ends the prompt line, so that later output starts a new one.
            eprintln!();
            return result;
        }
    };
    let Some(message) = message.filter(|message| !message.is_empty()) else {
        return Ok(());
    };
    state.start_quit();
    state.announce_quit(message).await;
    tracing::info!(
        connections = state.connection_count().await,
        "waiting for the users to leave"
    );
    tokio::select! {
        () = state.connections_closed() => Ok(()),
        result = shutdown_signal() => result,
    }
}

/// Read one line from stdin, without its line end. `None` at the end of
/// the input.
async fn read_quit_message() -> Option<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    // A thread of its own, so that an unfinished read does not hold up the exit.
    std::thread::spawn(move || {
        eprint!("Quit message (empty to quit now): ");
        let mut line = String::new();
        let read = std::io::stdin().lock().read_line(&mut line);
        let _ = tx.send(read.ok().filter(|&len| len > 0).map(|_| line));
    });
    let line = rx.await.ok().flatten()?;
    Some(line.trim_end_matches(['\r', '\n']).to_owned())
}

/// Wait for Ctrl-C, or for SIGTERM on Unix.
async fn shutdown_signal() -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

/// Writes the news tree in the openline folder `dir` to `--news-tree-file`.
async fn import_news(dir: &Path, args: &Args) -> anyhow::Result<()> {
    let out = Path::new(&args.news_tree_file);
    anyhow::ensure!(
        !out.exists(),
        "{} already exists (--news-tree-file); move it away to import",
        out.display()
    );
    let tree = import_openline_news(dir, args.encoding)
        .with_context(|| format!("failed to import news from {}", dir.display()))?;
    tokio::fs::write(out, serde_json::to_vec_pretty(&tree)?)
        .await
        .with_context(|| format!("failed to write {}", out.display()))?;
    tracing::info!(from = %dir.display(), to = %out.display(), "imported openline news");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_level(rust_log: Option<&str>) -> Option<LevelFilter> {
        log_targets(rust_log.map(String::from), LevelFilter::WARN).default_level()
    }

    #[test]
    fn log_targets_logs_at_the_level_without_rust_log() {
        assert_eq!(default_level(None), Some(LevelFilter::WARN));
        assert_eq!(default_level(Some("")), Some(LevelFilter::WARN));
    }

    #[test]
    fn log_targets_logs_at_the_level_for_an_invalid_rust_log() {
        assert_eq!(default_level(Some("x=bogus")), Some(LevelFilter::WARN));
    }

    #[test]
    fn log_targets_parses_rust_log() {
        let targets = log_targets(Some("hotline_server=debug,warn".into()), LevelFilter::INFO);
        assert_eq!(targets.default_level(), Some(LevelFilter::WARN));
        assert!(targets.would_enable("hotline_server::session", &tracing::Level::DEBUG));
        assert!(!targets.would_enable("tokio", &tracing::Level::INFO));
    }
}
