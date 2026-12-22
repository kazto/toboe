//! `install.sh` を、一時的なホームで動かす（`--no-start`。systemd には触らない）。
//! claude の入れ方ごとに、サンドボックスから見える設定になることと、もう一度実行しても設定を壊さないことを確かめる。

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn bwrap_works() -> bool {
    Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "--unshare-net", "true"])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn script(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// 空のホームと、偽の herdr。プロキシのソケットのパスに長さの上限があるので、短い場所に置く
fn home(name: &str) -> PathBuf {
    let h = std::env::temp_dir().join(format!("tbi-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&h);
    fs::create_dir_all(&h).unwrap();
    fs::set_permissions(&h, fs::Permissions::from_mode(0o700)).unwrap();
    script(&h.join("stub/herdr"), "exit 0");
    h.canonicalize().unwrap()
}

/// 使い終えたホームを消す（失敗したときは、調べられるように残る）
fn cleanup(h: &Path) {
    fs::remove_dir_all(h).unwrap();
}

fn install(home: &Path, claude_dir: &Path, args: &[&str]) -> Output {
    Command::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh"))
        .args(["--no-start", "--binary", env!("CARGO_BIN_EXE_toboe")])
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env(
            "PATH",
            format!(
                "{}:{}:/usr/bin:/bin",
                claude_dir.display(),
                home.join("stub").display()
            ),
        )
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap()
}

fn fresh(home: &Path, claude_dir: &Path) -> String {
    let ws = home.join("src");
    let o = install(
        home,
        claude_dir,
        &[
            "--listen",
            "127.0.0.1:18443",
            "--workspace-root",
            ws.to_str().unwrap(),
        ],
    );
    assert!(
        o.status.success(),
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    fs::read_to_string(home.join(".config/toboe/config.toml")).unwrap()
}

fn mode(p: &Path) -> u32 {
    fs::metadata(p).unwrap().permissions().mode() & 0o777
}

#[test]
fn installs_and_keeps_the_config_when_run_again() {
    if !bwrap_works() {
        eprintln!("skipped: bwrap does not work here");
        return;
    }
    // npm のように、<prefix>/bin/claude が、同じ prefix の中の本体を指す
    let h = home("npm");
    script(&h.join("npm/lib/claude/cli"), "echo 1.0");
    fs::create_dir_all(h.join("npm/bin")).unwrap();
    symlink("../lib/claude/cli", h.join("npm/bin/claude")).unwrap();
    let bin = h.join("npm/bin");
    let conf = fresh(&h, &bin);
    assert!(
        conf.contains(&format!("share_ro = [\"{}\"]", h.join("npm").display())),
        "{conf}"
    );

    // 秘密のファイルは、自分だけが読める
    let dir = h.join(".config/toboe");
    assert_eq!(mode(&dir), 0o700);
    for f in ["config.toml", "server.key"] {
        assert_eq!(mode(&dir.join(f)), 0o600, "{f}");
    }
    let ca = h.join(".config/toboe-ca");
    assert_eq!(mode(&ca.join("ca.key")), 0o600);
    let client = ca.join("clients/laptop");
    assert_eq!(mode(&client.join("laptop.key")), 0o600);
    assert!(!client.join("ca.key").exists());

    // もう一度：設定・鍵・CA は、変わらない
    let files = [
        dir.join("config.toml"),
        dir.join("server.key"),
        ca.join("ca.key"),
    ];
    let before: Vec<_> = files.iter().map(|f| fs::read(f).unwrap()).collect();
    let again = install(&h, &bin, &[]);
    assert!(again.status.success(), "{again:?}");
    let after: Vec<_> = files.iter().map(|f| fs::read(f).unwrap()).collect();
    assert_eq!(before, after);

    // 設定があるのに値を渡したら、黙って無視せずに断る
    assert!(
        !install(&h, &bin, &["--listen", "127.0.0.1"])
            .status
            .success()
    );
    cleanup(&h);
}

#[test]
fn makes_claude_visible_for_other_ways_to_install_it() {
    if !bwrap_works() {
        eprintln!("skipped: bwrap does not work here");
        return;
    }
    // mise：版ごとの場所ではなく、latest を使う
    let h = home("mise");
    let tool = h.join(".local/share/mise/installs/claude");
    script(&tool.join("1.0/claude"), "echo 1.0");
    symlink("./1.0", tool.join("latest")).unwrap();
    let conf = fresh(&h, &tool.join("1.0"));
    assert!(
        conf.contains(&format!("PATH = \"{}/latest:", tool.display())),
        "{conf}"
    );

    cleanup(&h);

    // 公式のインストーラ：~/.local/bin/claude が、版の名前のファイルを指す
    let h = home("native");
    let versions = h.join(".local/share/claude/versions");
    script(&versions.join("1.0"), "echo 1.0");
    fs::create_dir_all(h.join(".local/bin")).unwrap();
    symlink(versions.join("1.0"), h.join(".local/bin/claude")).unwrap();
    let conf = fresh(&h, &h.join(".local/bin"));
    // ~/.local/bin 全体は見せない
    assert!(
        !conf.contains(&format!("\"{}\"", h.join(".local/bin").display())),
        "{conf}"
    );
    // 更新のあと、もう一度実行すると、新しい版を指す
    script(&versions.join("1.1"), "echo 1.1");
    fs::remove_file(h.join(".local/bin/claude")).unwrap();
    symlink(versions.join("1.1"), h.join(".local/bin/claude")).unwrap();
    assert!(install(&h, &h.join(".local/bin"), &[]).status.success());
    assert_eq!(
        fs::read_link(h.join(".local/share/toboe/bin/claude")).unwrap(),
        versions.join("1.1")
    );
    cleanup(&h);
}

#[test]
fn refuses_unsafe_values_before_writing_anything() {
    if !bwrap_works() {
        eprintln!("skipped: bwrap does not work here");
        return;
    }
    let h = home("refuse");
    script(&h.join("npm/bin/claude"), "echo 1.0");
    let bin = h.join("npm/bin");
    let home_dir = h.to_str().unwrap();
    for args in [
        ["--listen", "0.0.0.0", "--workspace-root", "/x"],
        ["--listen", "127.0.0.1", "--workspace-root", home_dir],
        ["--listen", "300.0.0.1", "--workspace-root", "/x"],
    ] {
        assert!(!install(&h, &bin, &args).status.success(), "{args:?}");
        assert!(!h.join(".config/toboe").exists(), "{args:?}");
    }
    cleanup(&h);
}
