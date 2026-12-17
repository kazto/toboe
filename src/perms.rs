//! 起動時の権限の確認（設計 5.5）。
//!
//! 1 ユーザー構成では、`toboe`・`herdr`・`toboe acp-host` を同じユーザーで動かす。
//! toboe が持つ秘密（設定、TLS の秘密鍵、SQLite、監査ログ）や実行基盤のソケット（herdr・ACP）が、
//! ほかのユーザーから読み書きできる状態なら、起動を拒否する。
//!
//! 見るのは、所有者、グループの ID、モードのビットだけ（名前の解決はしない）。
//!
//! - 設定、秘密鍵、SQLite、監査ログ、herdr / ACP のソケット：自分の所有で、group / other に
//!   権限がない（`0600` / `0700`）。それらを置き換えられる場所（親ディレクトリ、祖先）も見る
//! - 証明書と CA：group / other が書き込めない
//!
//! `TOBOE_PERMS_STRICT=0` なら、拒否せずに警告だけ出す（移行時のみ）。存在しないものは、飛ばす
//! （SQLite と監査ログは、起動の途中で、正しい権限で作られる。herdr / ACP のソケットは、
//! それぞれのデーモンが起動してから現れる）。

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::config::Config;

/// 問題の一覧。空なら、問題なし。
pub fn check(config: &Config, config_path: &Path) -> Vec<String> {
    check_as(
        config,
        config_path,
        &Me::current(),
        herdr_config_path().as_deref(),
    )
}

fn check_as(
    config: &Config,
    config_path: &Path,
    me: &Me,
    herdr_config: Option<&Path>,
) -> Vec<String> {
    // 相対パスの親が空にならないように
    let config_path =
        std::path::absolute(config_path).unwrap_or_else(|_| config_path.to_path_buf());
    let config_path = config_path.as_path();
    let mut problems = Vec::new();

    // 自分だけが読み書きできるもの（設定・鍵・SQLite・監査ログ・実行基盤のソケット）
    let db = &config.sessions.db_path;
    let mut private: Vec<(&str, PathBuf)> = vec![
        ("config file", config_path.to_path_buf()),
        ("server.tls_key", config.server.tls_key.clone()),
        ("sessions.db_path", db.clone()),
        ("audit.dir", config.audit.dir.clone()),
        ("runtime.herdr.socket", config.runtime.herdr.socket.clone()),
    ];
    if let Some(acp) = &config.runtime.acp {
        private.push(("runtime.acp.socket", acp.socket.clone()));
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut side = db.as_os_str().to_owned();
        side.push(suffix);
        private.push(("sessions.db_path", PathBuf::from(side)));
    }
    for (what, path) in &private {
        check_private(what, path, me, &mut problems);
    }
    // それらを置き換えられる場所（親ディレクトリ）。ファイルのモードを守っても、親に書き込めれば、
    // 起動のあとで、別のファイルにすり替えられる（SIGHUP の再読み込みは、所有者を見ない）
    for (what, path) in &private {
        check_ancestors(what, path, me, &mut problems);
    }
    // 公開してよいが、書き換えられてはいけないもの
    for (what, path) in [
        ("server.tls_cert", &config.server.tls_cert),
        ("server.client_ca", &config.server.client_ca),
    ] {
        check_not_writable(what, path, me, &mut problems);
        check_ancestors(what, path, me, &mut problems);
    }

    // herdr が画面の履歴をディスク（0644）に保存する設定になっていれば拒否する（N3）
    if let Some(hc) = herdr_config {
        check_herdr_config(hc, &mut problems);
    }

    // 同じ親ディレクトリの指摘は、ファイルの数だけ出るので、重ねない
    let mut seen = std::collections::HashSet::new();
    problems.retain(|p| seen.insert(p.clone()));
    problems
}

/// `--check-config` の権限検査の結果。
#[derive(Debug, PartialEq, Eq)]
pub enum CheckConfigPerms {
    /// 検査を実行した（空なら問題なし）。
    Checked(Vec<String>),
    /// root（実効 UID 0）で実行されたため、検査を飛ばした。
    SkippedAsRoot,
}

/// `--check-config` 用の権限検査。root（実効 UID 0）で実行したときは、「自分の所有」の検査が
/// すべて外れてしまうため、飛ばす。`toboe` ユーザーなど非 root で実行したときは、設定ファイルの
/// 所有者が違っていても検査する（所有者の誤りを `--check-config` の段階で拒否するため）。
pub fn check_for_check_config(config: &Config, config_path: &Path) -> CheckConfigPerms {
    check_for_check_config_as(
        config,
        config_path,
        &Me::current(),
        herdr_config_path().as_deref(),
    )
}

fn check_for_check_config_as(
    config: &Config,
    config_path: &Path,
    me: &Me,
    herdr_config: Option<&Path>,
) -> CheckConfigPerms {
    if me.uid == 0 {
        return CheckConfigPerms::SkippedAsRoot;
    }
    CheckConfigPerms::Checked(check_as(config, config_path, me, herdr_config))
}

/// 同じユーザーで動く herdr の設定ファイルの場所（`$XDG_CONFIG_HOME/herdr/config.toml`、
/// または `$HOME/.config/herdr/config.toml`）。
fn herdr_config_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("herdr/config.toml"));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join(".config/herdr/config.toml"))
}

/// herdr の `pane_history = true` は、画面の内容が `0644` でディスクに残るため拒否する（N3）。
fn check_herdr_config(path: &Path, out: &mut Vec<String>) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let Ok(val) = toml::from_str::<toml::Value>(&text) else {
        out.push(format!(
            "herdr config: {}: cannot parse as TOML; fix it to verify pane_history is disabled",
            path.display()
        ));
        return;
    };
    let enabled = val
        .get("experimental")
        .and_then(|e| e.get("pane_history"))
        .and_then(toml::Value::as_bool)
        == Some(true)
        || val.get("pane_history").and_then(toml::Value::as_bool) == Some(true);
    if enabled {
        out.push(format!(
            "herdr config: {}: pane_history = true writes screen contents to disk; disable it",
            path.display()
        ));
    }
}

/// 厳格に扱うか。`TOBOE_PERMS_STRICT=0` で、警告だけにする。
pub fn strict() -> bool {
    std::env::var("TOBOE_PERMS_STRICT").as_deref() != Ok("0")
}

/// toboe を動かしているユーザー（実効）。
struct Me {
    uid: u32,
    /// ユーザー名前空間の中で `uid 0` がマップされていないときの `overflowuid`。
    /// 名前空間の中では root 以外の他人の所有物（マップ外のすべての UID）も `overflowuid` に
    /// 見えるため、ここでの緩和は最小限の妥協（正確な検査は名前空間の外で動く
    /// `ExecStartPre=+` の `--check-config` が担う）。
    overflow_uid: Option<u32>,
}

impl Me {
    fn current() -> Self {
        Self {
            uid: rustix::process::geteuid().as_raw(),
            overflow_uid: current_overflow_uid(),
        }
    }

    /// 自分か root の所有（`uid 0` がマップされていない名前空間内では `overflowuid` も含む）。
    fn trusts(&self, uid: u32) -> bool {
        uid == self.uid || uid == 0 || self.overflow_uid == Some(uid)
    }
}

fn current_overflow_uid() -> Option<u32> {
    let uid_map = std::fs::read_to_string("/proc/self/uid_map").ok()?;
    let overflow = std::fs::read_to_string("/proc/sys/kernel/overflowuid")
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()?;
    unmapped_root_overflow_uid(&uid_map, overflow)
}

/// ユーザー名前空間の中で `uid 0` がマップされていないときだけ `overflow_uid` を返す。
/// 通常のホスト環境（`0 0 4294967295`）や `0` を含むマップ、解釈できない入力では `None`。
fn unmapped_root_overflow_uid(uid_map: &str, overflow_uid: u32) -> Option<u32> {
    let mut has_entry = false;
    for line in uid_map.lines() {
        let mut cols = line.split_whitespace();
        let inside: u64 = cols.next()?.parse().ok()?;
        let _outside: u64 = cols.next()?.parse().ok()?;
        let len: u64 = cols.next()?.parse().ok()?;
        if cols.next().is_some() {
            return None;
        }
        has_entry = true;
        if inside == 0 && len > 0 {
            return None;
        }
    }
    has_entry.then_some(overflow_uid)
}

/// 自分の所有で、group / other に権限がないこと。ディレクトリは、配下も見る。
fn check_private(what: &str, path: &Path, me: &Me, out: &mut Vec<String>) {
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
    if meta.uid() != me.uid {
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

/// 自分か root の所有で、group / other が書き込めないこと（読めるのは、かまわない）。
fn check_not_writable(what: &str, path: &Path, me: &Me, out: &mut Vec<String>) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if !me.trusts(meta.uid()) {
        out.push(format!(
            "{what}: {} is owned by neither the user running toboe nor root",
            path.display()
        ));
    }
    let mode = meta.mode() & 0o777;
    if mode & 0o022 != 0 {
        out.push(format!(
            "{what}: {} has mode {mode:o}; group and other must not be able to write",
            path.display()
        ));
    }
}

/// `path` を置き換えられる場所を確かめる。
///
/// - 直接の親が自分の所有なら、group / other に権限がないこと（`/etc/toboe`、`/var/lib/toboe`）
/// - それより上の祖先は、自分か root の所有で、group / other が書き込めないこと。ただし、スティッキー
///   ビットのあるディレクトリ（`/tmp` など）は、ほかのユーザーのエントリを置き換えられないので、よい
fn check_ancestors(what: &str, path: &Path, me: &Me, out: &mut Vec<String>) {
    let mut parents = path
        .ancestors()
        .skip(1)
        .filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parents.next()
        && let Ok(meta) = std::fs::metadata(parent)
        && meta.uid() == me.uid
    {
        let mode = meta.mode() & 0o777;
        if mode & 0o077 != 0 {
            out.push(format!(
                "{what}: its directory {} has mode {mode:o}; group and other must have no permissions",
                parent.display()
            ));
        }
    } else if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        check_ancestor(what, parent, me, out);
    }
    for dir in parents {
        check_ancestor(what, dir, me, out);
    }
}

fn check_ancestor(what: &str, dir: &Path, me: &Me, out: &mut Vec<String>) {
    let Ok(meta) = std::fs::metadata(dir) else {
        return;
    };
    let mode = meta.mode();
    if !me.trusts(meta.uid()) {
        out.push(format!(
            "{what}: its directory {} is owned by neither the user running toboe nor root",
            dir.display()
        ));
    } else if mode & 0o022 != 0 && mode & 0o1000 == 0 {
        out.push(format!(
            "{what}: its directory {} has mode {:o}; group and other must not be able to write",
            dir.display(),
            mode & 0o7777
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
        chmod(&root, 0o700);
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
        chmod(&r("run"), 0o700);
        chmod(&r("run/herdr.sock"), 0o600);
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
[sandbox]
[runtime.herdr]
socket = "{root}/run/herdr.sock"
[sessions]
db_path = "{root}/toboe.db"
[audit]
dir = "{root}/audit"
[profiles.claude]
agent = "claude"
workspace_roots = ["/srv/perms-test-workspace"]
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
        check_as(&s.config, &s.config_path, &Me::current(), None)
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
    fn sockets_and_their_directories_must_be_private() {
        for (rel, mode) in [
            ("run/herdr.sock", 0o660),
            ("run/herdr.sock", 0o640),
            ("run/herdr.sock", 0o666),
            ("run", 0o750),
            ("run", 0o755),
            ("run", 0o757),
        ] {
            let s = setup();
            chmod(&s.root.join(rel), mode);
            let p = problems(&s);
            assert_eq!(p.len(), 1, "{rel} {mode:o}: {p:?}");
            assert!(p[0].contains("runtime.herdr.socket"), "{p:?}");
        }

        // ACP のソケットとそのディレクトリも同じ（0600 / 0700 のみ許可）
        let mut s = setup();
        let acp_dir = s.root.join("acp");
        let acp_sock = acp_dir.join("acp.sock");
        std::fs::create_dir(&acp_dir).unwrap();
        std::fs::write(&acp_sock, "").unwrap();
        chmod(&acp_dir, 0o700);
        chmod(&acp_sock, 0o600);
        s.config.runtime.acp = Some(crate::config::AcpHost {
            socket: acp_sock.clone(),
        });
        assert_eq!(problems(&s), Vec::<String>::new());

        for (target, mode) in [(&acp_sock, 0o660), (&acp_dir, 0o750)] {
            chmod(&acp_dir, 0o700);
            chmod(&acp_sock, 0o600);
            chmod(target, mode);
            let p = problems(&s);
            assert_eq!(p.len(), 1, "{mode:o}: {p:?}");
            assert!(p[0].contains("runtime.acp.socket"), "{p:?}");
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
    fn a_wal_file_and_the_certificates_are_checked_too() {
        let s = setup();
        let wal = s.root.join("toboe.db-wal");
        std::fs::write(&wal, "").unwrap();
        chmod(&wal, 0o644);
        let p = problems(&s);
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(
            p[0].contains("sessions.db_path") && p[0].contains("db-wal"),
            "{p:?}"
        );

        // 証明書と CA は、読めてよいが、書き換えられてはいけない
        for (f, name) in [
            ("server.crt", "server.tls_cert"),
            ("ca.crt", "server.client_ca"),
        ] {
            let s = setup();
            let path = s.root.join(f);
            std::fs::write(&path, "").unwrap();
            chmod(&path, 0o644);
            assert_eq!(problems(&s), Vec::<String>::new(), "{f} readable is fine");
            // group だけでも、other だけでも、書き込めれば報告する
            for mode in [0o666, 0o664, 0o646] {
                chmod(&path, mode);
                let p = problems(&s);
                assert_eq!(p.len(), 1, "{f} {mode:o}: {p:?}");
                assert!(p[0].contains(name), "{p:?}");
            }
        }
    }

    #[test]
    fn a_directory_others_can_write_to_is_reported_for_every_file_it_could_replace() {
        // 直接の親（自分の所有）が、group / other に開いている
        let s = setup();
        chmod(&s.root, 0o755);
        let p = problems(&s);
        for what in [
            "config file",
            "server.tls_key",
            "sessions.db_path",
            "audit.dir",
        ] {
            assert!(
                p.iter()
                    .any(|m| m.contains(what) && m.contains("its directory")),
                "{what}: {p:?}"
            );
        }

        // もっと上の祖先が、group に書き込める（スティッキービットなし）
        let mut s = setup();
        let deep = s.root.join("a/b");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("config.toml"), "").unwrap();
        chmod(&deep.join("config.toml"), 0o600);
        chmod(&deep, 0o700);
        chmod(&s.root.join("a"), 0o700);
        chmod(&s.root, 0o770);
        s.config_path = deep.join("config.toml");
        let p = problems(&s);
        assert!(
            p.iter().any(|m| m.starts_with("config file")
                && m.contains(&s.root.display().to_string())
                && m.contains("must not be able to write")),
            "{p:?}"
        );
        // スティッキービットがあれば、よい（`/tmp` のように、置き換えられない）
        chmod(&s.root, 0o1770);
        let p = problems(&s);
        assert!(
            !p.iter()
                .any(|m| m.starts_with("config file") && m.contains("must not be able to write")),
            "{p:?}"
        );
    }

    #[test]
    fn a_file_owned_by_someone_else_is_reported() {
        let mut s = setup();
        s.config.server.tls_key = PathBuf::from("/etc/hostname");
        if Me::current().uid == 0 || !Path::new("/etc/hostname").exists() {
            eprintln!("skipped: running as root, or /etc/hostname is missing");
            return;
        }
        let p = problems(&s);
        assert!(
            p.iter().any(|m| m.contains("not owned by the user")),
            "{p:?}"
        );
    }

    #[test]
    fn check_config_skips_only_as_root_and_rejects_wrong_owner_as_non_root() {
        let s = setup();
        let cur = Me::current();

        // root（euid 0）なら検査を飛ばす（設定ファイルの所有者が違っていても）
        let root = Me {
            uid: 0,
            overflow_uid: None,
        };
        assert_eq!(
            check_for_check_config_as(&s.config, &s.config_path, &root, None),
            CheckConfigPerms::SkippedAsRoot
        );

        // 非 root なら、設定ファイルの所有者が違っていても検査を実行し、所有者の違いを報告する
        let other = Me {
            uid: if cur.uid == 1000 { 1001 } else { 1000 },
            overflow_uid: None,
        };
        let CheckConfigPerms::Checked(p) =
            check_for_check_config_as(&s.config, &s.config_path, &other, None)
        else {
            panic!("non-root must not skip permission check");
        };
        assert!(
            p.iter()
                .any(|m| m.contains("config file") && m.contains("not owned by the user")),
            "{p:?}"
        );

        if cur.uid != 0 {
            assert_eq!(
                check_for_check_config_as(&s.config, &s.config_path, &cur, None),
                CheckConfigPerms::Checked(Vec::new())
            );
        }
    }

    #[test]
    fn herdr_pane_history_true_is_rejected() {
        let s = setup();
        let hc = s.root.join("herdr-config.toml");

        // コメントや false は許可
        std::fs::write(
            &hc,
            "# pane_history = true\n[experimental]\npane_history = false\n",
        )
        .unwrap();
        assert_eq!(
            check_as(&s.config, &s.config_path, &Me::current(), Some(&hc)),
            Vec::<String>::new()
        );

        // [experimental] pane_history = true は拒否
        std::fs::write(&hc, "[experimental]\npane_history = true\n").unwrap();
        let p = check_as(&s.config, &s.config_path, &Me::current(), Some(&hc));
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].contains("pane_history = true"), "{p:?}");

        // トップレベルの pane_history = true も拒否
        std::fs::write(&hc, "pane_history = true\n").unwrap();
        let p = check_as(&s.config, &s.config_path, &Me::current(), Some(&hc));
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].contains("pane_history = true"), "{p:?}");

        // TOML として解析できない場合も安全側で失敗とし、中身は出さない
        std::fs::write(&hc, "not_valid_toml = [\"SECRET_VALUE\"\n").unwrap();
        let p = check_as(&s.config, &s.config_path, &Me::current(), Some(&hc));
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].contains("cannot parse as TOML"), "{p:?}");
        assert!(!p[0].contains("SECRET_VALUE"), "{p:?}");
    }

    #[test]
    fn overflow_uid_is_trusted_only_when_uid_zero_is_unmapped() {
        // マップなし（名前空間の外＝全 UID マップ）や、解釈できない入力は None
        assert_eq!(
            unmapped_root_overflow_uid("         0          0 4294967295\n", 65534),
            None
        );
        assert_eq!(unmapped_root_overflow_uid("", 65534), None);
        assert_eq!(unmapped_root_overflow_uid("invalid\n", 65534), None);

        // 自分だけのマップ（uid 0 がない）なら overflowuid を返す
        assert_eq!(
            unmapped_root_overflow_uid("      1000       1000          1\n", 65534),
            Some(65534)
        );

        // 0 を含むマップなら None
        assert_eq!(
            unmapped_root_overflow_uid("         0       1000          1\n", 65534),
            None
        );
        assert_eq!(
            unmapped_root_overflow_uid(
                "      1000       1000          1\n         0       1000          1\n",
                65534
            ),
            None
        );

        let outside = Me {
            uid: 1000,
            overflow_uid: None,
        };
        assert!(outside.trusts(1000));
        assert!(outside.trusts(0));
        assert!(!outside.trusts(65534));

        let in_ns = Me {
            uid: 1000,
            overflow_uid: Some(65534),
        };
        assert!(in_ns.trusts(65534));
    }
}
