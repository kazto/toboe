//! サーバの組み立てと起動：設定 → TLS → bind → mTLS のサーバ。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use std::sync::Arc;

use tokio::signal::unix::{SignalKind, signal};

use crate::api::{AppState, router};
use crate::audit::{AuditError, AuditLog};
use crate::auth::{AllowList, SharedAllowList};
use crate::bind::bind_with_retry;
use crate::config::Config;
use crate::reload::watch_sighup;
use crate::runtime::RuntimeError;
use crate::runtime::herdr::HerdrRuntime;
use crate::sessions::Sessions;
use crate::store::{Store, StoreError};
use crate::tls::{AllowListHandle, MtlsServer, TlsError, server_config};

const BIND_RETRY_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("herdr is not usable: {0}")]
    Runtime(RuntimeError),
    #[error("cannot open the session database: {0}")]
    Store(StoreError),
    #[error("{0}")]
    Audit(AuditError),
    #[error("TLS setup failed: {0}")]
    Tls(#[from] TlsError),
    #[error("cannot bind {addr}: {source}")]
    Bind {
        addr: SocketAddr,
        source: std::io::Error,
    },
    #[error("refusing to start: file permissions are too loose:\n  {}", .0.join("\n  "))]
    Perms(Vec<String>),
    #[error("refusing to start: the sandbox does not work here: {0}")]
    Sandbox(String),
    #[error("refusing to start: {0}")]
    NetPath(String),
    #[error("cannot install a signal handler: {0}")]
    Signal(#[from] std::io::Error),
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

/// 起動の前の検査（bind の前に行う）。テストからも使う。
///
/// - 中継を動かす toboe の実行ファイルは、ここで一度だけ解決する。隠す範囲の下にあれば、起動しない
/// - セッションごとのプロキシのソケットのパスが、Unix ソケットの上限に収まらなければ、起動しない
pub fn preflight(config: &Config) -> Result<(), ServerError> {
    if let Some(sb) = &config.sandbox {
        crate::runtime::sandbox::check_toboe_exe(sb, &crate::runtime::sandbox::auto_hidden(config))
            .map_err(ServerError::Sandbox)?;
    }
    crate::runtime::net_session::check_socket_path_len(&crate::api::net_base(config))
        .map_err(|e| ServerError::NetPath(format!("{e}; set [sessions].db_path to a shorter path")))
}

/// セッションの登録簿を開き、前の実行のプロキシを片付け、生きているセッションのプロキシを、
/// 同じディレクトリに作り直す。テストからも使う。tokio のランタイムの中で呼ぶ。
pub fn open_sessions(
    config: &Config,
    runtime: Arc<dyn crate::runtime::Runtime>,
) -> Result<Arc<Sessions>, ServerError> {
    let store = Arc::new(Store::open(&config.sessions.db_path).map_err(ServerError::Store)?);
    let sessions = Arc::new(
        Sessions::with_store(runtime, config.limits.max_sessions as usize, store)
            .map_err(ServerError::Store)?
            .with_event_buffer(config.limits.event_buffer as usize),
    );
    let (resumed, removed) = sessions.restore_nets(&crate::api::net_base(config), |profile| {
        config
            .profiles
            .get(profile)
            .map(|p| p.forward_ports.clone())
            .unwrap_or_default()
    });
    tracing::info!(
        resumed,
        removed,
        "restored the network proxies of the sessions"
    );
    Ok(sessions)
}

/// サーバを起動し、SIGTERM / SIGINT で終了する。`config_path` は、SIGHUP での再読み込みに使う。
pub async fn run(config: Config, config_path: PathBuf) -> Result<(), ServerError> {
    // 権限が緩ければ、ソケットや鍵を開く前に、起動を拒否する（設計 5.5）。`TOBOE_PERMS_STRICT=0` なら、警告だけ
    let problems = crate::perms::check(&config, &config_path);
    if !problems.is_empty() {
        if crate::perms::strict() {
            return Err(ServerError::Perms(problems));
        }
        for p in &problems {
            tracing::warn!("{p} (TOBOE_PERMS_STRICT=0: continuing)");
        }
    }

    // エージェントを包めない環境では、起動しない（逃げ道はない。設計 5.5）
    let test = tokio::task::spawn_blocking(crate::runtime::sandbox::self_test)
        .await
        .map_err(|e| ServerError::Sandbox(e.to_string()))?;
    test.map_err(ServerError::Sandbox)?;
    preflight(&config)?;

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

    let herdr = herdr_runtime(&config).await?;
    // ACP のホストが設定されていれば、プロファイルの `backend` で振り分ける
    let runtime: Arc<dyn crate::runtime::Runtime> = match &config.runtime.acp {
        Some(acp) => crate::runtime::router::RouterRuntime::new(
            herdr,
            Some(crate::acp::client::AcpRuntime::new(&acp.socket)),
        ),
        None => herdr,
    };
    let sessions = open_sessions(&config, runtime)?;
    let _monitor = sessions.spawn_monitor(Duration::from_secs(3));
    let _retention = sessions.spawn_retention(Duration::from_secs(
        u64::from(config.sessions.retention_days) * 86_400,
    ));
    let audit = Arc::new(
        AuditLog::open(
            &config.audit.dir,
            config.audit.log_payloads,
            config.audit.retention_days,
        )
        .map_err(ServerError::Audit)?,
    );
    let state = AppState::new(Arc::new(config), sessions).with_audit(audit);
    MtlsServer::new(listener, tls, handle, router(state))
        .serve(async move { shutdown.wait().await })
        .await;
    tracing::info!("stopped");
    Ok(())
}

/// herdr に接続する。herdr がまだ起動していなくても、toboe は起動する（最初の呼び出しで確認する）。
/// 対応しないバージョンの herdr なら、起動を拒否する。
async fn herdr_runtime(config: &Config) -> Result<Arc<dyn crate::runtime::Runtime>, ServerError> {
    let socket = &config.runtime.herdr.socket;
    match HerdrRuntime::connect(socket).await {
        Ok(rt) => {
            tracing::info!(herdr = %rt.version(), "connected to herdr");
            Ok(rt)
        }
        Err(RuntimeError::Unavailable(why)) => {
            tracing::warn!(%why, "herdr is not reachable yet; will retry on each request");
            Ok(HerdrRuntime::lazy(socket))
        }
        Err(e) => Err(ServerError::Runtime(e)),
    }
}
