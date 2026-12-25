//! セッションごとの CONNECT プロキシ（#43）。
//!
//! セッションの開始のとき、`NetSession::start` が、Unix ソケット（`0600`）を持つプロキシを動かす。
//! ソケットは、セッションごとのディレクトリ（`0700`）の中に作り、そのディレクトリだけを、サンドボックスへ
//! bind する（`sandbox::NetAttach`）。ほかのセッションのソケットは見えない。
//! `NetSession` を捨てると（セッションの終了、起動の失敗）、プロキシを止めて、ディレクトリごと消す。
//!
//! toboe の再起動では、ディレクトリを消さない：サンドボックスは、ディレクトリの inode を bind しているので、
//! 消して作り直すと、中から見えなくなる。`persist` を呼んだ `NetSession` は、捨てても、プロキシを止めるだけで、
//! ディレクトリを残す。起動時に、`resume` が、同じディレクトリでソケットを作り直す（対応するセッションは、DB に残す）。
//!
//! 許可したポートへの転送（#69。`ProxyConfig::forward_ports`）も、同じディレクトリに、ポートごとのソケットを置く。
//!
//! 置き場所（`base`）は、toboe では `sessions.db_path` の親の `net/`、`toboe acp-host` ではソケットの親の `net/`。
//! どちらも、エージェントからは、常に隠れている（自動で隠すパス）。

use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::SessionId;
use super::net_proxy::{
    FORWARD_IDLE_TIMEOUT, ProxyConfig, bind_unix, forward_limit, serve_forward, serve_proxy,
};

/// ソケットのファイル名（ディレクトリの中）。
pub const SOCKET_NAME: &str = "proxy.sock";

/// 許可したポート（#69）のソケットのファイル名。`SOCKET_NAME` より長くならないので、パスの長さの検査は共通でよい。
pub fn forward_socket_name(port: u16) -> String {
    format!("{port}.sock")
}

/// `base` の下に作るソケットのパス（`base/<セッション ID と同じ作りの名前>/proxy.sock`）の、最大の長さ（バイト）。
pub fn socket_path_len(base: &Path) -> usize {
    let name_len = SessionId::generate().as_str().len();
    // base + "/" + 名前 + "/" + proxy.sock
    base.as_os_str().len() + 1 + name_len + 1 + SOCKET_NAME.len()
}

/// ソケットのパスが、Unix ソケットのアドレス（`sun_path`。終端の NUL を含む）に収まるか、確かめる。
/// 収まらないと、セッションの起動のたびに bind が失敗する。起動のときに、分かりやすく止めるために使う。
pub fn check_socket_path_len(base: &Path) -> Result<(), String> {
    // Linux では 108。終端の NUL の分を引く
    let max = {
        let addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_path.len() - 1
    };
    let len = socket_path_len(base);
    if len > max {
        return Err(format!(
            "the network proxy sockets under {} would be {len} bytes long, over the limit of {max} bytes for a Unix socket path",
            base.display()
        ));
    }
    Ok(())
}

pub struct NetSession {
    dir: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
    /// 許可したポートへの転送（ポートごと）。
    forwards: Vec<JoinHandle<()>>,
    forward_ports: Vec<u16>,
    /// 捨てるとき、ディレクトリを残す（toboe の終了。次の起動で、`resume` する）。
    keep_dir: bool,
}

impl NetSession {
    /// プロキシを動かす。tokio のランタイムの中で呼ぶ。`base` は、なければ `0700` で作る。
    pub fn start(base: &Path, cfg: ProxyConfig) -> io::Result<Self> {
        mkdir_private(base)?;
        // 推測されにくい名前（セッション ID と同じ作り）。ほかのセッションの口を、名前から探せないように
        let dir = base.join(SessionId::generate().as_str());
        mkdir_private(&dir)?;
        Self::serve(dir.clone(), cfg).inspect_err(|_| {
            let _ = std::fs::remove_dir_all(&dir);
        })
    }

    /// 前の toboe が作ったディレクトリ（`base/<name>`）で、ソケットを作り直して、プロキシを動かす。
    /// ディレクトリは、作り直さない（サンドボックスが、同じ inode を bind している）。ディレクトリがなければ、失敗する。
    pub fn resume(base: &Path, name: &str, cfg: ProxyConfig) -> io::Result<Self> {
        // DB の値でも、ほかの場所を指させない（名前の 1 要素だけ）
        let one = Path::new(name).components().count() == 1
            && Path::new(name)
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)));
        if !one {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a directory name",
            ));
        }
        let dir = base.join(name);
        let meta = std::fs::symlink_metadata(&dir)?;
        if !meta.is_dir() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "not a directory"));
        }
        Self::serve(dir, cfg)
    }

    fn serve(dir: PathBuf, cfg: ProxyConfig) -> io::Result<Self> {
        // 前の toboe が、異常終了で残したソケットも消す（転送をやめたポートのものが、残らないように）
        remove_sockets(&dir);
        let listener = bind_unix(&dir.join(SOCKET_NAME))?;
        let forwards = cfg
            .forward_ports
            .iter()
            .map(|&port| Ok((port, bind_unix(&dir.join(forward_socket_name(port)))?)))
            .collect::<io::Result<Vec<_>>>()?;
        let limit = forward_limit();
        let forwards = forwards
            .into_iter()
            .map(|(port, l)| {
                tokio::spawn(serve_forward(l, port, limit.clone(), FORWARD_IDLE_TIMEOUT))
            })
            .collect();
        let forward_ports = cfg.forward_ports.clone();
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(serve_proxy(listener, cfg, async move {
            let _ = stopped.await;
        }));
        Ok(Self {
            dir,
            stop: Some(stop),
            task,
            forwards,
            forward_ports,
            keep_dir: false,
        })
    }

    /// ディレクトリの名前（`base` の下。DB に記録する）。
    pub fn name(&self) -> String {
        self.dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// 捨てるとき、ディレクトリを残す（toboe の終了のとき。セッションは、続く）。
    pub fn persist(&mut self) {
        self.keep_dir = true;
    }

    /// ソケットを置いたディレクトリ（`sandbox::NetAttach::dir`）。
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 転送しているポート（`sandbox::NetAttach::forward_ports`）。
    pub fn forward_ports(&self) -> &[u16] {
        &self.forward_ports
    }

    /// ソケットのパス（テスト用）。
    pub fn socket(&self) -> PathBuf {
        self.dir.join(SOCKET_NAME)
    }
}

impl Drop for NetSession {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        // 待ち受けを止める（受け付けずみの接続は、エージェントが終われば、閉じる）
        self.task.abort();
        for f in &self.forwards {
            f.abort();
        }
        if self.keep_dir {
            // ソケットだけ消す（次の起動で、同じディレクトリに作り直す）
            remove_sockets(&self.dir);
        } else {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// 起動のとき、前の toboe が残したディレクトリのうち、`keep`（生きているセッションのもの）以外を消す。
/// 消した数を返す。
pub fn remove_stale(base: &Path, keep: &std::collections::HashSet<String>) -> usize {
    let Ok(entries) = std::fs::read_dir(base) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| !keep.contains(&e.file_name().to_string_lossy().into_owned()))
        .filter(|e| std::fs::remove_dir_all(e.path()).is_ok())
        .count()
}

/// ディレクトリの中のソケットだけを消す（ほかのファイルには、触れない）。
fn remove_sockets(dir: &Path) {
    use std::os::unix::fs::FileTypeExt;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        if e.file_type().is_ok_and(|t| t.is_socket()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn mkdir_private(p: &Path) -> io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
}
