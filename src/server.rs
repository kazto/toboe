//! サーバの組み立てと起動：設定 → TLS → bind → mTLS のサーバ。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use axum::Router;
use axum::routing::get;
use tokio::signal::unix::{SignalKind, signal};

use crate::auth::{AllowList, SharedAllowList};
use crate::bind::bind_with_retry;
use crate::config::Config;
use crate::reload::watch_sighup;
use crate::tls::{AllowListHandle, MtlsServer, TlsError, server_config};

const BIND_RETRY_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("TLS setup failed: {0}")]
    Tls(#[from] TlsError),
    #[error("cannot bind {addr}: {source}")]
    Bind {
        addr: SocketAddr,
        source: std::io::Error,
    },
    #[error("cannot install a signal handler: {0}")]
    Signal(#[from] std::io::Error),
}

/// HTTP のルート。ここに来るのは、mTLS で認証された端末だけ。
pub fn router() -> Router {
    Router::new().route("/healthz", get(healthz))
}

async fn healthz() -> &'static str {
    "ok"
}

/// SIGTERM か SIGINT を待つ。
struct Shutdown {
    term: tokio::signal::unix::Signal,
    int: tokio::signal::unix::Signal,
}

impl Shutdown {
    fn new() -> std::io::Result<Self> {
        Ok(Self {
            term: signal(SignalKind::terminate())?,
            int: signal(SignalKind::interrupt())?,
        })
    }

    async fn wait(&mut self) {
        tokio::select! {
            _ = self.term.recv() => tracing::info!("received SIGTERM"),
            _ = self.int.recv() => tracing::info!("received SIGINT"),
        }
    }
}

/// サーバを起動し、SIGTERM / SIGINT で終了する。`config_path` は、SIGHUP での再読み込みに使う。
pub async fn run(config: Config, config_path: PathBuf) -> Result<(), ServerError> {
    // シグナルは、bind（リトライで時間がかかりうる）より前に登録する
    let mut shutdown = Shutdown::new()?;

    let allow = SharedAllowList::new(AllowList::from_clients(&config.clients));
    let handle = AllowListHandle::new(allow.clone());
    let tls = server_config(
        &config.server.tls_cert,
        &config.server.tls_key,
        &config.server.client_ca,
        allow,
    )?;
    let _reload = watch_sighup(handle.clone(), config_path)?;

    let addr = config.server.listen;
    let timeout = Duration::from_secs(u64::from(config.server.bind_timeout_secs));
    let listener = tokio::select! {
        bound = bind_with_retry(
            addr,
            config.server.allow_unspecified_listen,
            timeout,
            BIND_RETRY_INTERVAL,
        ) => bound.map_err(|source| ServerError::Bind { addr, source })?,
        () = shutdown.wait() => return Ok(()),
    };
    tracing::info!(%addr, clients = config.clients.len(), "listening (mTLS required)");

    MtlsServer::new(listener, tls, handle, router())
        .serve(async move { shutdown.wait().await })
        .await;
    tracing::info!("stopped");
    Ok(())
}
