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

/// 設定のパスを、実在する正規のパスにする。ないものは `None`（飛ばす）。
/// シンボリックリンクは、解決先にする（`bwrap` は、リンクの上に mount できない）。
fn resolve(p: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(p).ok()
}

/// 隠すディレクトリを、実在する正規のパスにする。ディレクトリでないものは飛ばす。
fn resolve_dir(p: &Path) -> Option<PathBuf> {
    resolve(p).filter(|r| r.is_dir())
}

/// 設定から、`bwrap` に渡す引数を作る。**パスは、ここで解決する**：存在しないものは飛ばし、
/// シンボリックリンクは解決先を使う（`workspace_roots` の扱いと同じ）。
///
/// 存在しない `hide` は飛ばすので、あとからできたディレクトリは、見えてしまう（`docs/deployment.md`）。
pub fn wrap(
    cfg: &Sandbox,
    workspace: &Path,
    roots: &[PathBuf],
    agent: &str,
    args: &[String],
) -> (String, Vec<String>) {
    let resolved = Resolved {
        hide: cfg.hide.iter().filter_map(|h| resolve_dir(h)).collect(),
        home: cfg.home.as_deref().and_then(resolve_dir),
        roots: roots.iter().filter_map(|r| resolve_dir(r)).collect(),
        share: cfg.share.iter().filter_map(|s| resolve(s)).collect(),
        share_ro: cfg.share_ro.iter().filter_map(|s| resolve(s)).collect(),
        // 呼び出し側で解決ずみ。念のため、もう一度（なければ、そのまま）
        workspace: resolve(workspace).unwrap_or_else(|| workspace.to_path_buf()),
    };
    ("bwrap".into(), bwrap_args(&resolved, agent, args))
}

/// 解決ずみのパス。
pub struct Resolved {
    pub hide: Vec<PathBuf>,
    pub home: Option<PathBuf>,
    pub roots: Vec<PathBuf>,
    pub share: Vec<PathBuf>,
    pub share_ro: Vec<PathBuf>,
    pub workspace: PathBuf,
}

/// `bwrap` の引数の全部（`--` のあとに、エージェントと引数が続く）。
///
/// 並びが意味を持つ：あとの mount が、前の mount の上に重なる。
/// 全体を読み取り専用 → home → ルート → 共有 → ワークスペース → **隠す**。
/// 隠すものを最後にするのは、ワークスペースの中にある（リンクの解決で、そうなりうる）ものも、
/// ワークスペースの bind に上書きされず、隠れたままにするため。
pub fn bwrap_args(r: &Resolved, agent: &str, args: &[String]) -> Vec<String> {
    let p = |p: &Path| p.to_string_lossy().into_owned();
    let mut a: Vec<String> = Vec::new();
    let mut push = |parts: &[&str]| a.extend(parts.iter().map(|s| s.to_string()));

    push(&["--ro-bind", "/", "/"]);
    push(&["--dev", "/dev"]);
    push(&["--proc", "/proc"]);
    push(&["--tmpfs", "/tmp"]);
    // ほかのプロセス（herdr、toboe）が見えない・触れない
    push(&["--unshare-pid", "--unshare-ipc"]);

    if let Some(home) = &r.home {
        push(&["--tmpfs", &p(home)]);
    }
    for root in &r.roots {
        push(&["--tmpfs", &p(root)]);
    }
    for s in &r.share {
        push(&["--bind", &p(s), &p(s)]);
    }
    for s in &r.share_ro {
        push(&["--ro-bind", &p(s), &p(s)]);
    }
    // 起動するワークスペースだけを、書き込める形で戻す。bind mount なので、判定のあとに
    // パスを差し替えられても、エージェントには、ここで bind したものが見える（設計 5.3）
    push(&["--bind", &p(&r.workspace), &p(&r.workspace)]);
    for h in &r.hide {
        push(&["--tmpfs", &p(h)]);
    }
    push(&["--chdir", &p(&r.workspace)]);
    push(&["--", agent]);
    a.extend(args.iter().cloned());
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pos(a: &[String], seq: &[&str]) -> usize {
        a.windows(seq.len())
            .position(|w| w.iter().zip(seq).all(|(x, y)| x == y))
            .unwrap_or_else(|| panic!("{seq:?} not in {a:?}"))
    }

    fn has(a: &[String], seq: &[&str]) -> bool {
        a.windows(seq.len())
            .any(|w| w.iter().zip(seq).all(|(x, y)| x == y))
    }

    #[test]
    fn mounts_are_ordered_and_the_command_comes_last() {
        let r = Resolved {
            hide: vec!["/run/toboe-herdr".into()],
            home: Some("/var/lib/toboe-agent".into()),
            roots: vec!["/var/lib/toboe-agent/src".into()],
            share: vec!["/var/lib/toboe-agent/.claude".into()],
            share_ro: vec!["/etc/ssl/x".into()],
            workspace: "/var/lib/toboe-agent/src/proj".into(),
        };
        let a = bwrap_args(&r, "claude", &["--x".into(), "a b".into()]);
        assert_eq!(&a[..3], ["--ro-bind", "/", "/"]);
        let home = pos(&a, &["--tmpfs", "/var/lib/toboe-agent"]);
        let root = pos(&a, &["--tmpfs", "/var/lib/toboe-agent/src"]);
        let share = pos(
            &a,
            &[
                "--bind",
                "/var/lib/toboe-agent/.claude",
                "/var/lib/toboe-agent/.claude",
            ],
        );
        let ro = pos(&a, &["--ro-bind", "/etc/ssl/x", "/etc/ssl/x"]);
        let ws = pos(
            &a,
            &[
                "--bind",
                "/var/lib/toboe-agent/src/proj",
                "/var/lib/toboe-agent/src/proj",
            ],
        );
        let hide = pos(&a, &["--tmpfs", "/run/toboe-herdr"]);
        // あとの mount が、前の mount の上に重なる。隠すものは、最後
        assert!(home < root && root < share && share < ws && ro > root && ws < hide);
        assert!(pos(&a, &["--chdir", "/var/lib/toboe-agent/src/proj"]) > hide);
        assert!(has(&a, &["--unshare-pid"]));
        assert_eq!(&a[a.len() - 4..], ["--", "claude", "--x", "a b"]);
    }

    #[test]
    fn missing_paths_are_skipped_and_links_are_resolved() {
        let d = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        let real = base.join("real");
        let (hidden, root, ws) = (
            base.join("hidden"),
            base.join("rootdir"),
            base.join("rootdir/proj"),
        );
        for x in [&real, &hidden, &ws] {
            std::fs::create_dir_all(x).unwrap();
        }
        std::fs::write(base.join("cred"), "c").unwrap();
        // リンク：hide と root と home が、リンクで指定される
        let (hide_link, root_link, home_link) = (
            base.join("hide-link"),
            base.join("root-link"),
            base.join("home-link"),
        );
        std::os::unix::fs::symlink(&hidden, &hide_link).unwrap();
        std::os::unix::fs::symlink(&root, &root_link).unwrap();
        std::os::unix::fs::symlink(&real, &home_link).unwrap();
        let cfg = Sandbox {
            hide: vec![hide_link, base.join("no-such-hide"), base.join("cred")],
            home: Some(home_link),
            share: vec![base.join("cred"), base.join("no-such-share")],
            share_ro: vec![base.join("no-such-ro")],
        };
        let roots = vec![root_link, base.join("no-such-root")];
        let (cmd, a) = wrap(&cfg, &ws, &roots, "claude", &[]);
        assert_eq!(cmd, "bwrap");
        let s = |x: &Path| x.to_string_lossy().into_owned();
        // リンクは、解決先
        assert!(has(&a, &["--tmpfs", &s(&hidden)]), "{a:?}");
        assert!(has(&a, &["--tmpfs", &s(&real)]), "{a:?}");
        assert!(has(&a, &["--tmpfs", &s(&root)]), "{a:?}");
        assert!(!a.iter().any(|x| x.contains("link")), "{a:?}");
        // ないものと、ディレクトリでない hide は、飛ばす
        assert!(!a.iter().any(|x| x.contains("no-such")), "{a:?}");
        assert!(
            !has(&a, &["--tmpfs", &s(&base.join("cred"))]),
            "a file is not hidden: {a:?}"
        );
        // 実在する共有は、そのまま
        assert!(has(
            &a,
            &["--bind", &s(&base.join("cred")), &s(&base.join("cred"))]
        ));
        // `--tmpfs` は、/tmp と、実在する 3 つだけ
        assert_eq!(a.iter().filter(|x| *x == "--tmpfs").count(), 4, "{a:?}");
    }

    /// 実際の `bwrap` で、ないパスとリンクを含む設定が、起動に失敗しない。
    #[test]
    fn real_bwrap_starts_with_missing_paths_and_symlinks() {
        let usable = std::process::Command::new("bwrap")
            .args(["--ro-bind", "/", "/", "true"])
            .status()
            .is_ok_and(|s| s.success());
        if !usable {
            eprintln!("skipped: bwrap cannot run here");
            return;
        }
        let d = tempfile::Builder::new()
            .prefix("sb")
            .tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/target"))
            .unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        std::fs::create_dir_all(base.join("real/proj")).unwrap();
        std::fs::create_dir_all(base.join("hidden")).unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("root-link")).unwrap();
        std::os::unix::fs::symlink(base.join("hidden"), base.join("hide-link")).unwrap();
        let cfg = Sandbox {
            hide: vec![base.join("hide-link"), base.join("no-such-hide")],
            home: Some(base.join("no-such-home")),
            share: vec![base.join("no-such-share")],
            share_ro: vec![],
        };
        let roots = vec![base.join("root-link"), base.join("no-such-root")];
        let ws = base.join("real/proj");
        let (cmd, args) = wrap(&cfg, &ws, &roots, "true", &[]);
        let out = std::process::Command::new(cmd).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn nothing_configured_hides_only_tmp() {
        let c = Sandbox {
            hide: vec![],
            home: None,
            share: vec![],
            share_ro: vec![],
        };
        let d = tempfile::tempdir().unwrap();
        let (_, a) = wrap(&c, d.path(), &[], "codex", &[]);
        let tmpfs: Vec<_> = a
            .iter()
            .enumerate()
            .filter(|(_, x)| *x == "--tmpfs")
            .map(|(i, _)| &a[i + 1])
            .collect();
        assert_eq!(tmpfs, ["/tmp"]);
    }
}
