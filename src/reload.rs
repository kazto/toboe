//! 許可リストの再読み込み（設計 5.2）。
//!
//! 端末をなくしたら、設定ファイルの `[[clients]]` から外して SIGHUP を送る。toboe は再起動せずに
//! 許可リストを読み直し、外れた端末の接続を切断する。

use std::path::{Path, PathBuf};

use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinHandle;

use crate::config::{Config, ConfigError};
use crate::tls::AllowListHandle;

/// 設定ファイルを読み直して、許可リストを差し替える。成功したら端末の数を返す。
///
/// 設定が不正なら、**今の許可リストを変えずに**エラーを返す。他の設定（listen のアドレスなど）の
/// 変更は反映されない（再起動が必要）。
pub fn reload_from_file(handle: &AllowListHandle, path: &Path) -> Result<usize, ConfigError> {
    let config = Config::load(path)?;
    handle.reload(&config.clients);
    Ok(config.clients.len())
}

/// SIGHUP を受けるたびに、許可リストを読み直すタスクを起動する。
///
/// シグナルのハンドラは、この関数が返るまでに登録される。SIGHUP を登録する前に受け取ると、
/// プロセスが終了してしまうため、bind などの時間のかかる処理より前に呼ぶこと。
pub fn watch_sighup(handle: AllowListHandle, path: PathBuf) -> std::io::Result<JoinHandle<()>> {
    let mut hup = signal(SignalKind::hangup())?;
    Ok(tokio::spawn(async move {
        while hup.recv().await.is_some() {
            match reload_from_file(&handle, &path) {
                Ok(n) => tracing::info!(clients = n, "reloaded the allow list"),
                Err(e) => {
                    tracing::error!("cannot reload the config; keeping the current allow list: {e}")
                }
            }
        }
    }))
}
