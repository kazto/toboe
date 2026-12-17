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

/// 解決できなかった。**どのパスかは、含めない**（ログに出るので。`docs/development.md`）。
#[derive(Debug, thiserror::Error)]
#[error("the sandbox path for {what} could not be resolved ({kind})")]
pub struct SandboxError {
    pub what: &'static str,
    pub kind: std::io::ErrorKind,
}

/// 設定のパスを、実在する正規のパスにする。ないものは `Ok(None)`（飛ばす）。
/// シンボリックリンクは、解決先にする（`bwrap` は、リンクの上に mount できない）。
/// 「ない」以外のエラー（権限、リンクの輪など）は、`Err`。
fn resolve(p: &Path) -> Result<Option<PathBuf>, std::io::ErrorKind> {
    match std::fs::canonicalize(p) {
        Ok(r) => Ok(Some(r)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.kind()),
    }
}

/// 隠すディレクトリ。ディレクトリでないものは飛ばす。**解決できなければ、`Err`（fail-closed）**：
/// 隠せていないまま、エージェントを起動してはいけない。
fn resolve_hide(p: &Path, what: &'static str) -> Result<Option<PathBuf>, SandboxError> {
    let r = resolve(p).map_err(|kind| SandboxError { what, kind })?;
    Ok(r.filter(|r| r.is_dir()))
}

/// 戻すもの・ルート。解決できなければ、警告を出して飛ばす（見えなくなる側の失敗なので、安全）。
fn resolve_lenient(p: &Path, what: &'static str, dirs_only: bool) -> Option<PathBuf> {
    match resolve(p) {
        Ok(r) => r.filter(|r| !dirs_only || r.is_dir()),
        Err(kind) => {
            tracing::warn!(
                what,
                ?kind,
                "a sandbox path could not be resolved; skipping it"
            );
            None
        }
    }
}

/// ユーザーのランタイムディレクトリ（`$XDG_RUNTIME_DIR`、なければ `/run/user/<実効 uid>`）。
/// セッションバス（systemd のユーザーマネージャを操作できる）や gpg-agent などのソケットがあるので、
/// 設定によらず、常に隠す。`--ro-bind / /` は、ソケットへの接続を防がない。
pub fn runtime_dir(env: Option<&str>, euid: u32) -> PathBuf {
    match env {
        Some(d) if Path::new(d).is_absolute() => PathBuf::from(d),
        _ => PathBuf::from(format!("/run/user/{euid}")),
    }
}

fn current_runtime_dir() -> PathBuf {
    let euid = rustix::process::geteuid().as_raw();
    runtime_dir(std::env::var("XDG_RUNTIME_DIR").ok().as_deref(), euid)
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
) -> Result<(String, Vec<String>), SandboxError> {
    wrap_with(cfg, workspace, roots, agent, args, &current_runtime_dir())
}

/// `wrap`。ランタイムディレクトリを、引数で渡す（テスト用）。
pub fn wrap_with(
    cfg: &Sandbox,
    workspace: &Path,
    roots: &[PathBuf],
    agent: &str,
    args: &[String],
    runtime_dir: &Path,
) -> Result<(String, Vec<String>), SandboxError> {
    let mut hide = Vec::new();
    // 設定の `hide` と、常に隠すランタイムディレクトリ。どちらも、解決できなければ失敗
    for h in cfg
        .hide
        .iter()
        .map(|h| (h, "hide"))
        .chain([(&runtime_dir.to_path_buf(), "runtime_dir")])
    {
        if let Some(r) = resolve_hide(h.0, h.1)? {
            hide.push(r);
        }
    }
    let home = match cfg.home.as_deref() {
        Some(h) => resolve_hide(h, "home")?,
        None => None,
    };
    let resolved = Resolved {
        hide,
        home,
        roots: roots
            .iter()
            .filter_map(|r| resolve_lenient(r, "workspace_roots", true))
            .collect(),
        share: cfg
            .share
            .iter()
            .filter_map(|s| resolve_lenient(s, "share", false))
            .collect(),
        share_ro: cfg
            .share_ro
            .iter()
            .filter_map(|s| resolve_lenient(s, "share_ro", false))
            .collect(),
        // 呼び出し側で解決ずみ。念のため、もう一度（なければ、そのまま）
        workspace: resolve_lenient(workspace, "workspace", false)
            .unwrap_or_else(|| workspace.to_path_buf()),
    };
    Ok(("bwrap".into(), bwrap_args(&resolved, agent, args)))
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

    fn bwrap_usable() -> bool {
        std::process::Command::new("bwrap")
            .args(["--ro-bind", "/", "/", "true"])
            .status()
            .is_ok_and(|s| s.success())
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
        let (cmd, a) = wrap_with(
            &cfg,
            &ws,
            &roots,
            "claude",
            &[],
            &base.join("no-such-runtime"),
        )
        .unwrap();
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
        let (cmd, args) = wrap_with(
            &cfg,
            &ws,
            &roots,
            "true",
            &[],
            &base.join("no-such-runtime"),
        )
        .unwrap();
        let out = std::process::Command::new(cmd).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn the_runtime_dir_comes_from_the_environment_or_the_uid() {
        assert_eq!(
            runtime_dir(Some("/run/user/42"), 7),
            PathBuf::from("/run/user/42")
        );
        assert_eq!(runtime_dir(None, 1000), PathBuf::from("/run/user/1000"));
        // 相対パスや空は、信用しない
        assert_eq!(runtime_dir(Some("rel"), 5), PathBuf::from("/run/user/5"));
        assert_eq!(runtime_dir(Some(""), 5), PathBuf::from("/run/user/5"));
    }

    #[test]
    fn the_runtime_dir_is_always_hidden_last_even_without_config() {
        let d = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        let (run, ws) = (base.join("run"), base.join("ws"));
        std::fs::create_dir_all(&run).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        let c = Sandbox {
            hide: vec![],
            home: None,
            share: vec![],
            share_ro: vec![],
        };
        let (_, a) = wrap_with(&c, &ws, &[], "claude", &[], &run).unwrap();
        let s = |x: &Path| x.to_string_lossy().into_owned();
        let hide = pos(&a, &["--tmpfs", &s(&run)]);
        let bind = pos(&a, &["--bind", &s(&ws), &s(&ws)]);
        assert!(hide > bind, "mounted last: {a:?}");
    }

    /// 実際の `bwrap` の中で、ランタイムディレクトリのソケットに、接続できない。
    #[test]
    fn real_bwrap_cannot_reach_a_socket_in_the_runtime_dir() {
        if !bwrap_usable() {
            eprintln!("skipped: bwrap cannot run here");
            return;
        }
        let d = tempfile::Builder::new()
            .prefix("sb")
            .tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/target"))
            .unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        let (run, ws) = (base.join("run"), base.join("ws"));
        std::fs::create_dir_all(&run).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        let sock = run.join("bus");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let c = Sandbox {
            hide: vec![],
            home: None,
            share: vec![],
            share_ro: vec![],
        };
        // 外からは、接続できる（テストの前提）
        assert!(std::os::unix::net::UnixStream::connect(&sock).is_ok());
        let probe = format!(
            "test ! -e {0} && ! python3 -c \"import socket;s=socket.socket(socket.AF_UNIX);s.connect('{0}')\" 2>/dev/null",
            sock.display()
        );
        let (cmd, args) = wrap_with(&c, &ws, &[], "bash", &["-c".into(), probe], &run).unwrap();
        let out = std::process::Command::new(cmd).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "the socket was reachable: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // 隠さなければ、見える（このテストが、意味を持つことの確認）
        let (cmd, args) = wrap_with(
            &c,
            &ws,
            &[],
            "test",
            &["-e".into(), sock.display().to_string()],
            &base.join("elsewhere"),
        )
        .unwrap();
        let out = std::process::Command::new(cmd).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "without hiding, the socket is visible"
        );
    }

    /// 本物のセッションバスにも、接続できない（`busctl` があるときだけ）。
    #[test]
    fn real_bwrap_cannot_reach_the_users_session_bus() {
        let bus = runtime_dir(
            std::env::var("XDG_RUNTIME_DIR").ok().as_deref(),
            rustix::process::geteuid().as_raw(),
        )
        .join("bus");
        if !bwrap_usable()
            || !bus.exists()
            || std::process::Command::new("busctl")
                .arg("--version")
                .output()
                .is_err()
        {
            eprintln!("skipped: no bwrap, session bus, or busctl");
            return;
        }
        let d = tempfile::Builder::new()
            .prefix("sb")
            .tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/target"))
            .unwrap();
        let ws = std::fs::canonicalize(d.path()).unwrap();
        let c = Sandbox {
            hide: vec![],
            home: None,
            share: vec![],
            share_ro: vec![],
        };
        let probe = [
            "--user",
            "--no-pager",
            "get-property",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "Version",
        ];
        let (cmd, args) = wrap(&c, &ws, &[], "busctl", &probe.map(String::from)).unwrap();
        let out = std::process::Command::new(cmd).args(args).output().unwrap();
        assert!(
            !out.status.success(),
            "the session bus must not be reachable: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    #[test]
    fn unresolvable_hide_and_home_fail_closed_but_share_and_roots_are_skipped() {
        let d = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        // リンクの輪：canonicalize が、NotFound 以外（ELOOP）で失敗する
        let (a, b) = (base.join("loop-a"), base.join("loop-b"));
        std::os::unix::fs::symlink(&b, &a).unwrap();
        std::os::unix::fs::symlink(&a, &b).unwrap();
        let none = base.join("none");
        let run = |hide: Vec<PathBuf>,
                   home: Option<PathBuf>,
                   share: Vec<PathBuf>,
                   roots: Vec<PathBuf>| {
            let c = Sandbox {
                hide,
                home,
                share,
                share_ro: vec![],
            };
            wrap_with(&c, &ws, &roots, "claude", &[], &none)
        };
        let e = run(vec![a.clone()], None, vec![], vec![]).unwrap_err();
        assert_eq!(e.what, "hide");
        assert_ne!(e.kind, std::io::ErrorKind::NotFound);
        assert!(
            !e.to_string().contains("loop-a"),
            "no path in the message: {e}"
        );
        assert_eq!(
            run(vec![], Some(a.clone()), vec![], vec![])
                .unwrap_err()
                .what,
            "home"
        );
        // 共有と、ルートは、飛ばす（見えなくなる側の失敗）
        let (_, args) = run(vec![], None, vec![a.clone()], vec![b.clone()]).unwrap();
        assert!(!args.iter().any(|x| x.contains("loop-")), "{args:?}");
        // 「ない」は、これまでどおり、飛ばす
        assert!(run(vec![none.clone()], Some(none.clone()), vec![], vec![]).is_ok());
    }

    #[test]
    fn a_permission_error_is_not_treated_as_missing() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        let locked = base.join("locked");
        std::fs::create_dir_all(locked.join("inner")).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let denied = std::fs::metadata(locked.join("inner")).is_err();
        let c = Sandbox {
            hide: vec![locked.join("inner")],
            home: None,
            share: vec![],
            share_ro: vec![],
        };
        let r = wrap_with(&c, &base, &[], "claude", &[], &base.join("none"));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        if !denied {
            eprintln!("skipped: running as root");
            return;
        }
        let e = r.unwrap_err();
        assert_eq!(e.kind, std::io::ErrorKind::PermissionDenied);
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
        let (_, a) = wrap_with(
            &c,
            d.path(),
            &[],
            "codex",
            &[],
            &d.path().join("no-runtime"),
        )
        .unwrap();
        let tmpfs: Vec<_> = a
            .iter()
            .enumerate()
            .filter(|(_, x)| *x == "--tmpfs")
            .map(|(i, _)| &a[i + 1])
            .collect();
        assert_eq!(tmpfs, ["/tmp"]);
    }
}
