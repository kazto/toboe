//! セッションごとの CONNECT プロキシ（#43）。
//!
//! セッションの開始のとき、`NetSession::start` が、Unix ソケット（`0600`）を持つプロキシを動かす。
//! ソケットは、セッションごとのディレクトリ（`0700`）の中に作り、そのディレクトリだけを、サンドボックスへ
//! bind する（`sandbox::NetAttach`）。ほかのセッションのソケットは見えない。
//! `NetSession` を捨てると（セッションの終了、起動の失敗、toboe の終了）、プロキシを止めて、ディレクトリごと消す。
//!
//! 置き場所（`base`）は、`$XDG_RUNTIME_DIR` の下。エージェントからは、常に隠れている（`sandbox::runtime_dir`）。

use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::SessionId;
use super::net_proxy::{ProxyConfig, bind_unix, serve_proxy};

/// ソケットのファイル名（ディレクトリの中）。
pub const SOCKET_NAME: &str = "proxy.sock";

pub struct NetSession {
    dir: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl NetSession {
    /// プロキシを動かす。tokio のランタイムの中で呼ぶ。`base` は、なければ `0700` で作る。
    pub fn start(base: &Path, cfg: ProxyConfig) -> io::Result<Self> {
        mkdir_private(base)?;
        // 推測されにくい名前（セッション ID と同じ作り）。ほかのセッションの口を、名前から探せないように
        let dir = base.join(SessionId::generate().as_str());
        mkdir_private(&dir)?;
        let listener = match bind_unix(&dir.join(SOCKET_NAME)) {
            Ok(l) => l,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(e);
            }
        };
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(serve_proxy(listener, cfg, async move {
            let _ = stopped.await;
        }));
        Ok(Self {
            dir,
            stop: Some(stop),
            task,
        })
    }

    /// ソケットを置いたディレクトリ（`sandbox::NetAttach::dir`）。
    pub fn dir(&self) -> &Path {
        &self.dir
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
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 起動のとき、前の toboe が残したディレクトリを消す（プロキシは、toboe と一緒に終わっているので、使えない）。
/// 消した数を返す。
pub fn remove_stale(base: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(base) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| std::fs::remove_dir_all(e.path()).is_ok())
        .count()
}

fn mkdir_private(p: &Path) -> io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
}
