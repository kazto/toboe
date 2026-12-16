//! 起動時の権限の確認（設計 5.5）。
//!
//! toboe が持つ秘密（設定、TLS の秘密鍵、SQLite、監査ログ）が、ほかのユーザー（エージェント
//! を動かす `toboe-agent` を含む）から読み書きできる状態なら、起動を拒否する。herdr のソケットに、
//! 無関係なユーザーが接続できる状態も、同じく拒否する。
//!
//! 見るのは、ファイルの**所有者が toboe 自身**であることと、**モードのビット**だけ。グループ名の
//! 照合は、名前の解決が要るので、しない（`toboe-agent` と `toboe` のグループの関係は、
//! `deploy/bin/toboe-check-perms herdr` と `tmpfiles.d` が受け持つ）。
//!
//! `TOBOE_PERMS_STRICT=0` なら、拒否せずに警告だけ出す（移行時のみ）。存在しないものは、飛ばす
//! （SQLite と監査ログは、起動の途中で、正しい権限で作られる。herdr のソケットは、herdr が
//! 起動してから現れる）。

use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::config::Config;

/// 問題の一覧。空なら、問題なし。
pub fn check(config: &Config, config_path: &Path) -> Vec<String> {
    let me = current_uid();
    let mut problems = Vec::new();

    // toboe だけが読み書きできるもの
    for (what, path) in [
        ("config file", config_path),
        ("server.tls_key", &config.server.tls_key),
    ] {
        check_private(what, path, me, &mut problems);
    }
    let db = &config.sessions.db_path;
    check_private("sessions.db_path", db, me, &mut problems);
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut side = db.as_os_str().to_owned();
        side.push(suffix);
        check_private("sessions.db_path", Path::new(&side), me, &mut problems);
    }
    check_private("audit.dir", &config.audit.dir, me, &mut problems);

    // herdr のソケットは、無関係なユーザーが開けてはいけない
    let socket = &config.runtime.herdr.socket;
    check_no_other("runtime.herdr.socket", socket, &mut problems);
    if let Some(dir) = socket.parent() {
        check_no_other("runtime.herdr.socket (directory)", dir, &mut problems);
    }
    problems
}

/// 厳格に扱うか。`TOBOE_PERMS_STRICT=0` で、警告だけにする。
pub fn strict() -> bool {
    std::env::var("TOBOE_PERMS_STRICT").as_deref() != Ok("0")
}

/// 自分（実効ユーザー）の ID。`/proc/self` は、自分の所有になる。
fn current_uid() -> u32 {
    std::fs::metadata("/proc/self").map_or(u32::MAX, |m| m.uid())
}

/// 自分の所有で、group / other に権限がないこと。ディレクトリは、配下も見る。
fn check_private(what: &str, path: &Path, me: u32, out: &mut Vec<String>) {
    // シンボリックリンクは、辿らずに、リンクそのものを見る（リンク先の差し替えを避ける）
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return; // 存在しない
    };
    if meta.file_type().is_symlink() {
        out.push(format!(
            "{what}: {} is a symbolic link; use the real path",
            path.display()
        ));
        return;
    }
    if meta.uid() != me {
        out.push(format!(
            "{what}: {} is not owned by the user running toboe",
            path.display()
        ));
    }
    let mode = meta.mode() & 0o777;
    if mode & 0o077 != 0 {
        out.push(format!(
            "{what}: {} has mode {mode:o}; group and other must have no permissions",
            path.display()
        ));
    }
    if meta.is_dir()
        && let Ok(entries) = std::fs::read_dir(path)
    {
        for e in entries.flatten() {
            check_private(what, &e.path(), me, out);
        }
    }
}

/// other に、どの権限もないこと。
fn check_no_other(what: &str, path: &Path, out: &mut Vec<String>) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    let mode = meta.mode() & 0o777;
    if mode & 0o007 != 0 {
        out.push(format!(
            "{what}: {} has mode {mode:o}; other must have no permissions",
            path.display()
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn chmod(p: &Path, mode: u32) {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    struct Setup {
        _dir: tempfile::TempDir,
        root: PathBuf,
        config: Config,
        config_path: PathBuf,
    }

    /// 正しい権限の構成を作る。
    fn setup() -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let r = |n: &str| root.join(n);
        std::fs::write(r("config.toml"), "").unwrap();
        std::fs::write(r("server.key"), "").unwrap();
        std::fs::write(r("toboe.db"), "").unwrap();
        std::fs::create_dir(r("audit")).unwrap();
        std::fs::write(r("audit/audit-2026-01-01.jsonl"), "").unwrap();
        std::fs::create_dir(r("run")).unwrap();
        std::fs::write(r("run/herdr.sock"), "").unwrap();
        for f in [
            "config.toml",
            "server.key",
            "toboe.db",
            "audit/audit-2026-01-01.jsonl",
        ] {
            chmod(&r(f), 0o600);
        }
        chmod(&r("audit"), 0o700);
        chmod(&r("run"), 0o750);
        chmod(&r("run/herdr.sock"), 0o660);
        let config = Config::parse(&format!(
            r#"
[server]
listen = "100.64.0.10:8443"
tls_cert = "{root}/server.crt"
tls_key = "{root}/server.key"
client_ca = "{root}/ca.crt"
[[clients]]
name = "phone"
spki_sha256 = "00000000000000000000000000000000000000000000000000000000000000aa"
[runtime.herdr]
socket = "{root}/run/herdr.sock"
[sessions]
db_path = "{root}/toboe.db"
[audit]
dir = "{root}/audit"
[profiles.claude]
agent = "claude"
workspace_roots = ["{root}"]
"#,
            root = root.display()
        ))
        .unwrap();
        Setup {
            config_path: r("config.toml"),
            _dir: dir,
            root,
            config,
        }
    }

    fn problems(s: &Setup) -> Vec<String> {
        check(&s.config, &s.config_path)
    }

    #[test]
    fn a_correct_layout_has_no_problems() {
        assert_eq!(problems(&setup()), Vec::<String>::new());
    }

    #[test]
    fn loose_secrets_are_reported_one_by_one() {
        for (rel, mode, needle) in [
            ("config.toml", 0o644, "config file"),
            ("server.key", 0o640, "server.tls_key"),
            ("toboe.db", 0o644, "sessions.db_path"),
            ("audit", 0o755, "audit.dir"),
            ("audit/audit-2026-01-01.jsonl", 0o604, "audit.dir"),
        ] {
            let s = setup();
            chmod(&s.root.join(rel), mode);
            let p = problems(&s);
            assert_eq!(p.len(), 1, "{rel} {mode:o}: {p:?}");
            assert!(p[0].contains(needle), "{p:?}");
        }
    }

    #[test]
    fn a_socket_or_its_directory_open_to_others_is_reported() {
        for (rel, mode) in [("run/herdr.sock", 0o666), ("run", 0o755), ("run", 0o757)] {
            let s = setup();
            chmod(&s.root.join(rel), mode);
            let p = problems(&s);
            assert_eq!(p.len(), 1, "{rel} {mode:o}: {p:?}");
            assert!(p[0].contains("runtime.herdr.socket"), "{p:?}");
        }
    }

    #[test]
    fn missing_files_are_skipped_and_symlinks_are_refused() {
        let s = setup();
        std::fs::remove_file(s.root.join("toboe.db")).unwrap();
        std::fs::remove_file(s.root.join("run/herdr.sock")).unwrap();
        assert_eq!(problems(&s), Vec::<String>::new());

        let s = setup();
        std::fs::remove_file(s.root.join("server.key")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", s.root.join("server.key")).unwrap();
        let p = problems(&s);
        assert!(p.iter().any(|m| m.contains("symbolic link")), "{p:?}");
    }

    #[test]
    fn a_file_owned_by_someone_else_is_reported() {
        // `/` 配下の、root 所有のファイルを指す（テストが root で動いていなければ）
        let mut s = setup();
        s.config.server.tls_key = PathBuf::from("/etc/hostname");
        if current_uid() != 0 && Path::new("/etc/hostname").exists() {
            let p = problems(&s);
            assert!(
                p.iter().any(|m| m.contains("not owned by the user")),
                "{p:?}"
            );
        }
    }
}
