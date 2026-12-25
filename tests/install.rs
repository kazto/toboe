//! `install.sh` を、一時的なホームで動かす（`--no-start`。systemd には触らない）。
//! クライアントの導入は、偽の scp と、本物の toboe で確かめる。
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

fn run(home: &Path, claude_dir: &Path, args: &[&str]) -> Output {
    Command::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh"))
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

const BINARY: [&str; 2] = ["--binary", env!("CARGO_BIN_EXE_toboe")];

fn install(home: &Path, claude_dir: &Path, args: &[&str]) -> Output {
    run(
        home,
        claude_dir,
        &[&["--no-start"], &BINARY[..], args].concat(),
    )
}

fn ok(o: Output) {
    assert!(
        o.status.success(),
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
}

fn fresh(home: &Path, claude_dir: &Path) -> String {
    fresh_on(home, claude_dir, "127.0.0.1:18443")
}

fn fresh_on(home: &Path, claude_dir: &Path, listen: &str) -> String {
    let ws = home.join("src");
    ok(install(
        home,
        claude_dir,
        &["--listen", listen, "--workspace-root", ws.to_str().unwrap()],
    ));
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

/// テストが失敗しても、サーバを残さない
struct Server(std::process::Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn adds_a_client_and_installs_it_on_another_machine() {
    if !bwrap_works() {
        eprintln!("skipped: bwrap does not work here");
        return;
    }
    let s = home("server");
    script(&s.join("npm/bin/claude"), "echo 1.0");
    let bin = s.join("npm/bin");
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    fresh_on(&s, &bin, &format!("127.0.0.1:{port}"));

    ok(run(&s, &bin, &["--add-client", "tablet", "--no-start"]));
    let conf_path = s.join(".config/toboe/config.toml");
    let conf = fs::read_to_string(&conf_path).unwrap();
    assert!(conf.contains("name = \"laptop\""), "{conf}");
    assert!(conf.contains("name = \"tablet\""), "{conf}");
    let clients = s.join(".config/toboe-ca/clients");
    let key = fs::read(clients.join("tablet/tablet.key")).unwrap();

    // 同じ名前は断り、設定も鍵も変えない。許可リストにだけある名前でも、作りかけを残さない
    assert!(
        !run(&s, &bin, &["--add-client", "tablet", "--no-start"])
            .status
            .success()
    );
    assert_eq!(fs::read(clients.join("tablet/tablet.key")).unwrap(), key);
    fs::rename(clients.join("laptop"), s.join("laptop-moved")).unwrap();
    assert!(
        !run(&s, &bin, &["--add-client", "laptop", "--no-start"])
            .status
            .success()
    );
    assert!(!clients.join("laptop").exists());
    assert_eq!(fs::read_to_string(&conf_path).unwrap(), conf);

    let _server = Server(
        Command::new(s.join(".local/bin/toboe"))
            .arg("--config")
            .arg(&conf_path)
            .env("HOME", &s)
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    for _ in 0..100 {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // クライアント。herdr も claude も無い。scp は、サーバのホームからのコピーで代える
    let c = home("client");
    fs::remove_file(c.join("stub/herdr")).unwrap();
    script(
        &c.join("stub/scp"),
        &format!(
            "[ \"$1\" = -r ] || exit 1\ncase \"$2\" in me@host:*) ;; *) exit 1 ;; esac\nexec cp -r \"{}/${{2#me@host:}}\" \"$3\"",
            s.display()
        ),
    );
    let none = c.join("none");
    let client = |args: &[&str]| run(&c, &none, &[&["--client-only"], &BINARY[..], args].concat());

    // サーバに無い名前は失敗し、何も残さない
    assert!(
        !client(&["--from", "me@host", "--client", "nobody"])
            .status
            .success()
    );
    assert!(!c.join("toboe-client").exists());
    assert!(!client(&["--from", "-oProxyCommand=x"]).status.success());

    ok(client(&["--from", "me@host", "--client", "tablet"]));
    let bundle = c.join("toboe-client");
    assert_eq!(mode(&bundle), 0o700);
    assert_eq!(mode(&bundle.join("tablet.key")), 0o600);
    assert!(!c.join(".config").exists(), "no server files on a client");

    // scp を使わずに、1 つの文字列だけでもつながる。ファイルは置かない
    let secret = fs::read_to_string(clients.join("tablet/secret")).unwrap();
    assert_eq!(mode(&clients.join("tablet/secret")), 0o600);
    let ctl = |secret: &str, extra: &[(&str, &str)]| {
        Command::new(env!("CARGO_BIN_EXE_toboe"))
            .args(["ctl", "profiles"])
            .env_clear()
            .env("TOBOE_CLIENT", secret)
            .envs(extra.iter().copied())
            .output()
            .unwrap()
    };
    let o = ctl(&secret, &[]);
    assert_eq!(
        String::from_utf8_lossy(&o.stdout),
        "claude\tclaude\tdefault\n",
        "{o:?}"
    );
    // 壊れていたら断り、中身は出さない
    let cut = &secret[..secret.len() / 2];
    let o = ctl(cut, &[]);
    let e = String::from_utf8_lossy(&o.stderr).into_owned();
    assert!(!o.status.success() && e.contains("TOBOE_CLIENT"), "{e}");
    assert!(!e.contains(&cut[7..40]), "{e}");
    // 個別の指定が優先。証明書と鍵は、片方だけでは差し替えられない
    assert!(
        !ctl(&secret, &[("TOBOE_URL", "127.0.0.1:1")])
            .status
            .success()
    );
    let o = ctl(&secret, &[("TOBOE_CERT", "/nonexistent")]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("both --cert and --key"));

    // もう一度：実行ファイルだけを更新する。証明書は、黙って上書きしない
    ok(client(&[]));
    assert!(
        !client(&["--from", "me@host", "--client", "tablet"])
            .status
            .success()
    );
    assert_eq!(fs::read(bundle.join("tablet.key")).unwrap(), key);
    cleanup(&s);
    cleanup(&c);
}

#[test]
fn sets_up_github_with_a_dedicated_token() {
    if !bwrap_works() {
        eprintln!("skipped: bwrap does not work here");
        return;
    }
    let h = home("github");
    script(&h.join("npm/bin/claude"), "echo 1.0");
    let bin = h.join("npm/bin");
    // 偽の gh：good を含むトークンだけを受け取り、GH_CONFIG_DIR に置く
    script(
        &h.join("stub/gh"),
        r#"case "$1 $2" in
"auth login")
  read -r t
  case "$t" in *good*) ;; *) exit 1 ;; esac
  echo "$t" > "$GH_CONFIG_DIR/hosts.yml" ;;
"auth git-credential")
  [ "$3" = get ] || exit 0
  echo username=x; echo "password=$(cat "$GH_CONFIG_DIR/hosts.yml")" ;;
*) exit 1 ;;
esac"#,
    );
    fs::write(
        h.join(".gitconfig"),
        "[user]\n\tname = A \\\"B\\\" C\n\temail = a@example.invalid\n",
    )
    .unwrap();
    let setup = |token: &str, args: &[&str]| {
        use std::io::Write;
        let mut c = Command::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh"))
            .args(["--setup-github", "--no-start"])
            .args(BINARY)
            .args(args)
            .env_clear()
            .env("HOME", &h)
            .env(
                "PATH",
                format!(
                    "{}:{}:/usr/bin:/bin",
                    bin.display(),
                    h.join("stub").display()
                ),
            )
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // 読まずに終わることもある
        let _ = c.stdin.take().unwrap().write_all(token.as_bytes());
        c.wait_with_output().unwrap()
    };
    let gh_dir = h.join(".local/share/toboe/agents/github");

    // サーバを入れる前は断る
    assert!(!setup("github_pat_good1\n", &[]).status.success());
    let conf = fresh(&h, &bin);
    let conf_path = h.join(".config/toboe/config.toml");

    // 受け付けられないトークン、空のトークン、ほかのオプションとの組み合わせは断る
    assert!(!setup("github_pat_bad\n", &[]).status.success());
    assert!(!setup("", &[]).status.success());
    assert!(
        !setup("github_pat_good1\n", &["--client", "x"])
            .status
            .success()
    );
    assert!(!gh_dir.join("gh").exists());

    let o = setup("github_pat_good1\n", &[]);
    let out = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    ok(o);
    assert!(!out.contains("github_pat_good1"), "{out}");
    let hosts = gh_dir.join("gh/hosts.yml");
    assert_eq!(mode(&gh_dir), 0o700);
    assert_eq!(mode(&hosts), 0o600);
    let git = |args: &[&str]| {
        let o = Command::new("git")
            .args(args)
            .current_dir("/")
            .env("GIT_CONFIG_GLOBAL", gh_dir.join("gitconfig"))
            .output()
            .unwrap();
        String::from_utf8(o.stdout).unwrap()
    };
    assert_eq!(git(&["config", "--global", "user.name"]), "A \"B\" C\n");
    for url in [
        "git@github.com:kazto/toboe.git",
        "ssh://git@github.com/kazto/toboe.git",
    ] {
        assert_eq!(
            git(&["ls-remote", "--get-url", url]),
            "https://github.com/kazto/toboe.git\n"
        );
    }

    // 設定に足して、前のものを残す
    let d = gh_dir.display();
    let added = fs::read_to_string(&conf_path).unwrap();
    assert_eq!(mode(&conf_path), 0o600);
    for want in [
        format!("\"{d}\"]"),
        format!("GH_CONFIG_DIR = \"{d}/gh\""),
        format!("GIT_CONFIG_GLOBAL = \"{d}/gitconfig\""),
        format!("npm/bin:{d}/bin:/usr/local/bin:"),
    ] {
        assert!(added.contains(&want), "{want}\n{added}");
    }
    let files = || {
        let mut v: Vec<_> = fs::read_dir(h.join(".config/toboe"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.contains("config"))
            .collect();
        v.sort();
        v
    };
    let after_first = files();
    assert_eq!(after_first.len(), 2, "{after_first:?}");
    let backup = h.join(".config/toboe").join(&after_first[1]);
    assert_eq!(fs::read_to_string(backup).unwrap(), conf);

    // もう一度：失敗したら前のトークンが残り、空なら使い続け、通れば置き換わる。gitconfig は残す
    let gitconfig = fs::read_to_string(gh_dir.join("gitconfig")).unwrap() + "# mine\n";
    fs::write(gh_dir.join("gitconfig"), &gitconfig).unwrap();
    assert!(!setup("github_pat_bad\n", &[]).status.success());
    ok(setup("\n", &[]));
    assert_eq!(fs::read_to_string(&hosts).unwrap(), "github_pat_good1\n");
    let o = setup("github_pat_good2\n", &[]);
    ok(o);
    assert_eq!(fs::read_to_string(&hosts).unwrap(), "github_pat_good2\n");
    assert_eq!(
        fs::read_to_string(gh_dir.join("gitconfig")).unwrap(),
        gitconfig
    );
    // 設定は、二重に足さない
    assert_eq!(fs::read_to_string(&conf_path).unwrap(), added);
    assert_eq!(files(), after_first);

    // 利用者が別の値を書いていたら、変えずに断る
    let mine = added.replace(&format!("{d}/gitconfig"), "/etc/gitconfig");
    fs::write(&conf_path, &mine).unwrap();
    assert!(!setup("\n", &[]).status.success());
    assert_eq!(fs::read_to_string(&conf_path).unwrap(), mine);
    assert_eq!(files(), after_first);
    cleanup(&h);
}

#[test]
fn sets_up_the_tools_of_mise_without_showing_its_config() {
    if !bwrap_works() {
        eprintln!("skipped: bwrap does not work here");
        return;
    }
    let h = home("tools");
    script(&h.join("npm/bin/claude"), "echo 1.0");
    let bin = h.join("npm/bin");
    let conf = fresh(&h, &bin);
    let setup = || {
        run(
            &h,
            &bin,
            &[&["--setup-mise", "--no-start"], &BINARY[..]].concat(),
        )
    };
    let data = h.join(".local/share/mise");
    // 偽の mise：中で動くときは、見えるべきものと、見えてはいけないものを確かめる
    script(
        &h.join("stub/mise"),
        r#"case "$1" in
ls) cat "$HOME/ls.json" ;;
exec)
  [ ! -e "$HOME/.config/mise" ] && [ ! -e "$HOME/.cargo/credentials.toml" ] || exit 1
  [ -x "$HOME/.cargo/bin/cargo" ] && [ -d "$HOME/.rustup/toolchains" ] || exit 1
  grep -q node "$MISE_GLOBAL_CONFIG_FILE" && [ "$(tool)" = ok ] ;;
*) exit 1 ;;
esac"#,
    );
    let ls = |tool: &str| {
        fs::write(
            h.join("ls.json"),
            format!(
                r#"{{"{tool}":[{{"version":"1","requested_version":"latest","installed":true}}]}}"#
            ),
        )
        .unwrap();
    };
    ls("node");
    // ツールが無ければ、断る
    assert!(!setup().status.success());

    script(&data.join("shims/tool"), "echo ok");
    fs::create_dir_all(data.join("installs/rust")).unwrap();
    script(&h.join(".cargo/bin/cargo"), "echo 1.0");
    fs::write(h.join(".cargo/credentials.toml"), "secret").unwrap();
    fs::create_dir_all(h.join(".config/mise")).unwrap();
    symlink(h.join(".cargo/bin"), data.join("installs/rust/stable")).unwrap();
    // 中で足りないものがあれば、設定を変えない
    let conf_path = h.join(".config/toboe/config.toml");
    assert!(!setup().status.success());
    assert_eq!(fs::read_to_string(&conf_path).unwrap(), conf);

    fs::create_dir_all(h.join(".rustup/toolchains")).unwrap();
    ok(setup());
    let added = fs::read_to_string(&conf_path).unwrap();
    let mise_dir = h.join(".local/share/toboe/agents/mise");
    for want in [
        format!("\"{}\"", data.join("installs").display()),
        format!("\"{}\"", h.join(".cargo/bin").display()),
        format!("\"{}\"", h.join("stub/mise").display()),
        format!(
            "MISE_GLOBAL_CONFIG_FILE = \"{}/config.toml\"",
            mise_dir.display()
        ),
        format!("npm/bin:{}/shims:/usr/local/bin:", data.display()),
    ] {
        assert!(added.contains(&want), "{want}\n{added}");
    }
    assert!(!added.contains(&format!("\"{}\"", h.join(".cargo").display())));

    // もう一度：設定は変わらない。ツールの一覧は、普通の更新でも書き直す
    ok(setup());
    assert_eq!(fs::read_to_string(&conf_path).unwrap(), added);
    ls("node-new");
    ok(install(&h, &bin, &[]));
    let tools = fs::read_to_string(mise_dir.join("config.toml")).unwrap();
    assert!(tools.contains("node-new"), "{tools}");
    cleanup(&h);
}

/// 端末（擬似端末）から実行して、`input` を打ち込む。
fn on_terminal(home: &Path, claude_dir: &Path, args: &[&str], input: &str) -> String {
    use std::io::Write;
    let cmd = [
        &[
            concat!(env!("CARGO_MANIFEST_DIR"), "/install.sh"),
            "--no-start",
        ],
        &BINARY[..],
        args,
    ]
    .concat()
    .iter()
    .map(|a| format!("'{a}'"))
    .collect::<Vec<_>>()
    .join(" ");
    let mut child = Command::new("timeout")
        .args(["60", "script", "-qec", &cmd, "/dev/null"])
        .env_clear()
        .env("HOME", home)
        .env("SHELL", "/bin/sh")
        .env(
            "PATH",
            format!(
                "{}:{}:/usr/bin:/bin",
                claude_dir.display(),
                home.join("stub").display()
            ),
        )
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // 終わるまで開いておく（閉じると、`script` が端末を閉じる）
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    drop(stdin);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{text}");
    text
}

#[test]
fn offers_the_setups_on_a_terminal() {
    if !bwrap_works() {
        eprintln!("skipped: bwrap does not work here");
        return;
    }
    let h = home("offer");
    script(&h.join("npm/bin/claude"), "echo 1.0");
    let bin = h.join("npm/bin");
    let conf = fresh(&h, &bin);
    let conf_path = h.join(".config/toboe/config.toml");
    // 偽の gh と mise（本物がこのマシンにあっても、こちらが先に見つかる）
    script(&h.join("stub/gh"), "exit 1");
    script(
        &h.join("stub/mise"),
        r#"case "$1" in
ls) echo '{"node":[{"version":"1","requested_version":"latest","installed":true}]}' ;;
exec) exit 0 ;;
*) exit 1 ;;
esac"#,
    );
    script(&h.join(".local/share/mise/shims/tool"), "echo ok");
    fs::create_dir_all(h.join(".local/share/mise/installs")).unwrap();

    // 断れば（Enter だけも同じ）、設定は変わらない
    let out = on_terminal(&h, &bin, &[], "\nn\n");
    assert!(out.contains("--setup-github"), "{out}");
    assert!(out.contains("--setup-mise"), "{out}");
    assert_eq!(fs::read_to_string(&conf_path).unwrap(), conf);

    // 失敗しても（トークンが空）、インストールは成功のまま、次を尋ねる
    let out = on_terminal(&h, &bin, &[], "y\n\ny\n");
    assert!(out.contains("--setup-github は終わらなかった"), "{out}");
    let added = fs::read_to_string(&conf_path).unwrap();
    assert!(added.contains("MISE_GLOBAL_CONFIG_FILE"), "{added}");
    assert!(!added.contains("GH_CONFIG_DIR"), "{added}");

    // --no-start は、セットアップにも引き継ぐ（引き継がないと、systemd に触って失敗する）
    assert!(!out.contains("--setup-mise は終わらなかった"), "{out}");

    // 設定済みのものは、尋ねない
    let out = on_terminal(&h, &bin, &[], "n\n");
    assert!(out.contains("--setup-github"), "{out}");
    assert!(!out.contains("--setup-mise"), "{out}");

    // 初めて入れるときも尋ねる。残りの作業は、質問の前に出す（途中でやめても読めるように）
    fs::remove_dir_all(h.join(".config")).unwrap();
    let ws = h.join("src");
    let out = on_terminal(
        &h,
        &bin,
        &[
            "--listen",
            "127.0.0.1:18443",
            "--workspace-root",
            ws.to_str().unwrap(),
        ],
        "n\nn\n",
    );
    let at = |s: &str| out.find(s).unwrap_or_else(|| panic!("{s} not in {out}"));
    assert!(at("残りの作業") < at("--setup-github"), "{out}");
    assert!(at("--setup-github") < at("--setup-mise"), "{out}");
    cleanup(&h);
}
