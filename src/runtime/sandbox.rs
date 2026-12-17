//! エージェントを bubblewrap（`bwrap`）で包む（設計 5.5、#12）。
//!
//! エージェントは herdr と同じユーザーで動くので、そのままでは herdr のソケットに接続でき、
//! プロファイルの制限を回避して任意のコマンドを起動できる。そこで、pane に入力する
//! `exec <agent> ...` を `exec bwrap ... -- <agent> ...` に置き換え、次のものを見えなくする。
//!
//! - `hide` のディレクトリ（herdr・ACP ホストのソケット、toboe の設定とデータ）
//! - ホーム（`home`）。必要な認証情報だけを `share` で戻す
//! - ワークスペースのルート。**起動するワークスペースだけ**を、bind mount で戻す
//!
//! ここは、引数を作るだけの純粋な関数。

use std::path::{Path, PathBuf};

use crate::config::Sandbox;

/// `bwrap` に渡す引数を作る。返すのは、`bwrap` の引数の全部（`--` のあとに、エージェントと引数が続く）。
///
/// 並びが意味を持つ：あとの mount が、前の mount の上に重なる。
/// 全体を読み取り専用にする → 隠す → ホストのルートの上書き → 共有 → ワークスペース。
pub fn bwrap_args(
    cfg: &Sandbox,
    workspace: &Path,
    roots: &[PathBuf],
    agent: &str,
    args: &[String],
) -> Vec<String> {
    let p = |p: &Path| p.to_string_lossy().into_owned();
    let mut a: Vec<String> = Vec::new();
    let mut push = |parts: &[&str]| a.extend(parts.iter().map(|s| s.to_string()));

    push(&["--ro-bind", "/", "/"]);
    push(&["--dev", "/dev"]);
    push(&["--proc", "/proc"]);
    push(&["--tmpfs", "/tmp"]);
    // ほかのプロセス（herdr、toboe）が見えない・触れない
    push(&["--unshare-pid", "--unshare-ipc"]);

    for h in &cfg.hide {
        push(&["--tmpfs", &p(h)]);
    }
    if let Some(home) = &cfg.home {
        push(&["--tmpfs", &p(home)]);
    }
    for r in roots {
        push(&["--tmpfs", &p(r)]);
    }
    for s in &cfg.share {
        push(&["--bind-try", &p(s), &p(s)]);
    }
    for s in &cfg.share_ro {
        push(&["--ro-bind-try", &p(s), &p(s)]);
    }
    // 起動するワークスペースだけを、書き込める形で戻す。bind mount なので、判定のあとに
    // パスを差し替えられても、エージェントには、ここで bind したものが見える（設計 5.3）
    push(&["--bind", &p(workspace), &p(workspace)]);
    push(&["--chdir", &p(workspace)]);
    push(&["--", agent]);
    a.extend(args.iter().cloned());
    a
}

/// 包んだあとの `(コマンド, 引数)`。コマンドは、PATH から探す `bwrap`。
pub fn wrap(
    cfg: &Sandbox,
    workspace: &Path,
    roots: &[PathBuf],
    agent: &str,
    args: &[String],
) -> (String, Vec<String>) {
    (
        "bwrap".into(),
        bwrap_args(cfg, workspace, roots, agent, args),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Sandbox {
        Sandbox {
            hide: vec!["/run/toboe-herdr".into()],
            home: Some("/var/lib/toboe-agent".into()),
            share: vec!["/var/lib/toboe-agent/.claude".into()],
            share_ro: vec!["/etc/ssl/x".into()],
        }
    }

    fn pos(a: &[String], seq: &[&str]) -> usize {
        a.windows(seq.len())
            .position(|w| w.iter().zip(seq).all(|(x, y)| x == y))
            .unwrap_or_else(|| panic!("{seq:?} not in {a:?}"))
    }

    #[test]
    fn hides_then_restores_in_order_and_ends_with_the_agent() {
        let ws = Path::new("/var/lib/toboe-agent/src/proj");
        let roots = vec![PathBuf::from("/var/lib/toboe-agent/src")];
        let (cmd, a) = wrap(&cfg(), ws, &roots, "claude", &["--x".into(), "a b".into()]);
        assert_eq!(cmd, "bwrap");
        assert_eq!(&a[..3], ["--ro-bind", "/", "/"]);
        let hide = pos(&a, &["--tmpfs", "/run/toboe-herdr"]);
        let home = pos(&a, &["--tmpfs", "/var/lib/toboe-agent"]);
        let root = pos(&a, &["--tmpfs", "/var/lib/toboe-agent/src"]);
        let share = pos(
            &a,
            &[
                "--bind-try",
                "/var/lib/toboe-agent/.claude",
                "/var/lib/toboe-agent/.claude",
            ],
        );
        let ro = pos(&a, &["--ro-bind-try", "/etc/ssl/x", "/etc/ssl/x"]);
        let bind = pos(
            &a,
            &["--bind", &ws.to_string_lossy(), &ws.to_string_lossy()],
        );
        // あとの mount が、前の mount の上に重なる
        assert!(hide < home && home < root && root < share && share < bind && ro > root);
        assert!(pos(&a, &["--chdir", "/var/lib/toboe-agent/src/proj"]) > bind);
        assert!(a.iter().any(|x| x == "--unshare-pid"));
        assert_eq!(&a[a.len() - 4..], ["--", "claude", "--x", "a b"]);
    }

    #[test]
    fn without_home_or_roots_nothing_extra_is_hidden() {
        let c = Sandbox {
            hide: vec![],
            home: None,
            share: vec![],
            share_ro: vec![],
        };
        let a = bwrap_args(&c, Path::new("/w/p"), &[], "codex", &[]);
        let tmpfs: Vec<_> = a
            .iter()
            .enumerate()
            .filter(|(_, x)| *x == "--tmpfs")
            .map(|(i, _)| &a[i + 1])
            .collect();
        assert_eq!(tmpfs, ["/tmp"]);
    }
}
