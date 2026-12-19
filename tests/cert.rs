//! `toboe cert ...`（#20）。

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use toboe::certs::{self, add_client, fingerprint_pem, issue, remove_client};

mod common;
use common::make_ca;

const CONFIG: &str = r#"# 設定のコメントは、編集しても残る
[server]
listen = "100.64.0.10:8443"
tls_cert = "/etc/toboe/server.crt"
tls_key = "/etc/toboe/server.key"
client_ca = "/etc/toboe/ca.crt"

[[clients]]
name = "laptop"   # ノート PC
spki_sha256 = "0000000000000000000000000000000000000000000000000000000000000001"

[sandbox]
[runtime.herdr]
socket = "/run/toboe-herdr/herdr.sock"

[profiles.claude]
agent = "claude"
workspace_roots = ["/srv/src"]
"#;

fn run(args: &[&str]) -> Result<String, String> {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let mut out = Vec::new();
    certs::run(&args, &mut out).map_err(|e| e.to_string())?;
    Ok(String::from_utf8(out).unwrap())
}

fn p(path: &Path) -> &str {
    path.to_str().unwrap()
}

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ca = make_ca("client CA");
        std::fs::write(dir.path().join("ca.crt"), ca.cert.pem()).unwrap();
        std::fs::write(dir.path().join("ca.key"), ca.key.serialize_pem()).unwrap();
        std::fs::create_dir(dir.path().join("out")).unwrap();
        std::fs::write(dir.path().join("config.toml"), CONFIG).unwrap();
        Self { dir }
    }
    fn path(&self, n: &str) -> String {
        p(&self.dir.path().join(n)).to_string()
    }
}

#[test]
fn issue_writes_a_private_key_and_a_certificate_and_prints_the_fingerprint() {
    let e = Env::new();
    let out = run(&[
        "issue",
        "phone",
        "--ca-cert",
        &e.path("ca.crt"),
        "--ca-key",
        &e.path("ca.key"),
        "--out-dir",
        &e.path("out"),
        "--days",
        "30",
    ])
    .unwrap();
    let key = e.dir.path().join("out/phone.key");
    let crt = e.dir.path().join("out/phone.crt");
    assert_eq!(
        std::fs::metadata(&key).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let fp = fingerprint_pem(&std::fs::read_to_string(&crt).unwrap()).unwrap();
    assert!(out.contains(&format!("fingerprint: {fp}")), "{out}");
    assert!(
        out.contains("[[clients]]") && out.contains("name = \"phone\""),
        "{out}"
    );
    // 秘密鍵は、出力に出ない
    let key_text = std::fs::read_to_string(&key).unwrap();
    let body: String = key_text.lines().filter(|l| !l.starts_with("---")).collect();
    assert!(
        !out.contains(&body[..32]),
        "the private key must never be printed"
    );
    // `fingerprint` サブコマンドも同じ値
    assert_eq!(
        run(&["fingerprint", p(&crt)]).unwrap().trim(),
        fp.to_string()
    );
}

#[test]
fn the_certificate_is_a_client_certificate_valid_for_the_requested_days() {
    let ca = make_ca("client CA");
    let i = issue("phone", &ca.cert.pem(), &ca.key.serialize_pem(), 10).unwrap();
    let (_, der) = x509_parser::pem::parse_x509_pem(i.cert_pem.as_bytes()).unwrap();
    let (_, c) = x509_parser::parse_x509_certificate(&der.contents).unwrap();
    assert_eq!(c.subject().to_string(), "CN=phone");
    assert!(!c.is_ca());
    let eku = c.extended_key_usage().unwrap().unwrap().value;
    assert!(eku.client_auth && !eku.server_auth);
    let secs =
        c.validity().not_after.timestamp() - time::OffsetDateTime::now_utc().unix_timestamp();
    assert!((9 * 86_400..=10 * 86_400 + 60).contains(&secs), "{secs}");
    // 鍵は毎回新しい
    let j = issue("phone", &ca.cert.pem(), &ca.key.serialize_pem(), 10).unwrap();
    assert_ne!(i.spki, j.spki);
}

#[test]
fn a_key_that_does_not_belong_to_the_ca_certificate_is_refused() {
    let ca = make_ca("client CA");
    let other = make_ca("someone else");
    let err = issue("phone", &ca.cert.pem(), &other.key.serialize_pem(), 10)
        .err()
        .unwrap();
    assert!(err.to_string().contains("does not belong"), "{err}");
}

#[test]
fn bad_names_and_days_are_refused() {
    let ca = make_ca("client CA");
    for name in ["", "a b", "x/y", "名前", &"a".repeat(65)] {
        assert!(
            issue(name, &ca.cert.pem(), &ca.key.serialize_pem(), 10).is_err(),
            "{name:?}"
        );
    }
    for days in [0, 3651] {
        assert!(issue("ok", &ca.cert.pem(), &ca.key.serialize_pem(), days).is_err());
    }
}

#[test]
fn issue_with_config_adds_the_client_and_keeps_comments() {
    let e = Env::new();
    let out = run(&[
        "issue",
        "phone",
        "--ca-cert",
        &e.path("ca.crt"),
        "--ca-key",
        &e.path("ca.key"),
        "--out-dir",
        &e.path("out"),
        "--config",
        &e.path("config.toml"),
    ])
    .unwrap();
    assert!(out.contains("systemctl reload"), "{out}");
    let text = std::fs::read_to_string(e.path("config.toml")).unwrap();
    assert!(text.contains("# 設定のコメントは、編集しても残る") && text.contains("# ノート PC"));
    let cfg = toboe::config::Config::parse(&text).unwrap();
    assert_eq!(cfg.clients.len(), 2);
    let fp = fingerprint_pem(&std::fs::read_to_string(e.path("out/phone.crt")).unwrap()).unwrap();
    assert_eq!(cfg.clients[1].name, "phone");
    assert_eq!(cfg.clients[1].spki_sha256, fp);
}

#[test]
fn a_duplicate_name_changes_nothing() {
    let e = Env::new();
    let err = run(&[
        "issue",
        "laptop",
        "--ca-cert",
        &e.path("ca.crt"),
        "--ca-key",
        &e.path("ca.key"),
        "--out-dir",
        &e.path("out"),
        "--config",
        &e.path("config.toml"),
    ])
    .unwrap_err();
    assert!(err.contains("already exists"), "{err}");
    assert!(
        std::fs::read_dir(e.path("out")).unwrap().next().is_none(),
        "no files were written"
    );
    assert_eq!(
        std::fs::read_to_string(e.path("config.toml")).unwrap(),
        CONFIG
    );
}

#[test]
fn issue_never_overwrites_an_existing_key() {
    let e = Env::new();
    std::fs::write(e.path("out/phone.key"), "precious").unwrap();
    let err = run(&[
        "issue",
        "phone",
        "--ca-cert",
        &e.path("ca.crt"),
        "--ca-key",
        &e.path("ca.key"),
        "--out-dir",
        &e.path("out"),
        "--config",
        &e.path("config.toml"),
    ])
    .unwrap_err();
    assert!(err.contains("phone.key"), "{err}");
    assert_eq!(
        std::fs::read_to_string(e.path("config.toml")).unwrap(),
        CONFIG,
        "the config is untouched"
    );
    assert_eq!(
        std::fs::read_to_string(e.path("out/phone.key")).unwrap(),
        "precious"
    );
    assert!(!Path::new(&e.path("out/phone.crt")).exists());
}

#[test]
fn revoke_removes_the_client_and_refuses_unknown_names_and_the_last_client() {
    let e = Env::new();
    // 最後の 1 台は、外せない（設定が不正になる）
    let err = run(&["revoke", "laptop", "--config", &e.path("config.toml")]).unwrap_err();
    assert!(err.contains("invalid"), "{err}");
    assert_eq!(
        std::fs::read_to_string(e.path("config.toml")).unwrap(),
        CONFIG
    );

    run(&[
        "issue",
        "phone",
        "--ca-cert",
        &e.path("ca.crt"),
        "--ca-key",
        &e.path("ca.key"),
        "--out-dir",
        &e.path("out"),
        "--config",
        &e.path("config.toml"),
    ])
    .unwrap();
    let out = run(&["revoke", "laptop", "--config", &e.path("config.toml")]).unwrap();
    assert!(out.contains("laptop") && out.contains("reload"), "{out}");
    let text = std::fs::read_to_string(e.path("config.toml")).unwrap();
    let cfg = toboe::config::Config::parse(&text).unwrap();
    assert_eq!(cfg.clients.len(), 1);
    assert_eq!(cfg.clients[0].name, "phone");
    assert!(text.contains("# 設定のコメントは、編集しても残る"));

    let err = run(&["revoke", "ghost", "--config", &e.path("config.toml")]).unwrap_err();
    assert!(err.contains("no client named"), "{err}");
}

#[test]
fn editing_keeps_the_mode_of_the_config_and_leaves_no_temp_file() {
    let e = Env::new();
    let cfg = e.path("config.toml");
    std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o660)).unwrap();
    let spki: toboe::config::Spki =
        "00000000000000000000000000000000000000000000000000000000000000ff"
            .parse()
            .unwrap();
    let text = add_client(CONFIG, "tablet", &spki).unwrap();
    certs::replace_file(Path::new(&cfg), &text).unwrap();
    assert_eq!(
        std::fs::metadata(&cfg).unwrap().permissions().mode() & 0o777,
        0o660
    );
    let names: Vec<_> = std::fs::read_dir(e.dir.path())
        .unwrap()
        .map(|f| f.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(!names.iter().any(|n| n.contains("tmp")), "{names:?}");
    // 同じ指紋は、別の名前でも断る
    assert!(
        add_client(&text, "other", &spki)
            .unwrap_err()
            .to_string()
            .contains("fingerprint already exists")
    );
}

#[test]
fn usage_errors_are_reported() {
    for args in [
        &[][..],
        &["nope"],
        &["issue"],
        &["issue", "x"],
        &["revoke", "x"],
        &["fingerprint"],
        &["issue", "x", "--bogus", "1"],
        &["export", "phone"],
    ] {
        assert!(run(args).is_err(), "{args:?}");
    }
    let (t, spki) = remove_client(
        &add_client(
            CONFIG,
            "t",
            &"00000000000000000000000000000000000000000000000000000000000000ee"
                .parse()
                .unwrap(),
        )
        .unwrap(),
        "t",
    )
    .unwrap();
    assert_eq!(t, CONFIG);
    assert_eq!(spki.to_string().len(), 64);
}

fn issue_phone(e: &Env) {
    run(&[
        "issue",
        "phone",
        "--ca-cert",
        &e.path("ca.crt"),
        "--ca-key",
        &e.path("ca.key"),
        "--out-dir",
        &e.path("out"),
    ])
    .unwrap();
}

fn openssl_pkcs12(p12: &Path, password: &str, legacy: bool) -> std::process::Output {
    let mut cmd = std::process::Command::new("openssl");
    cmd.args(["pkcs12", "-in"])
        .arg(p12)
        .args(["-passin", "stdin", "-info", "-noout"]);
    if legacy {
        cmd.arg("-legacy");
    }
    let mut child = cmd
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{password}\n").as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn export_phone(e: &Env, p12: &str, extra: &[&str]) -> Result<String, String> {
    let pw = e.path("pw");
    std::fs::write(&pw, "correct horse\n").unwrap();
    let cert = e.path("out/phone.crt");
    let key = e.path("out/phone.key");
    let out = e.path(p12);
    let ca = e.path("ca.crt");
    let mut args = vec![
        "export",
        "phone",
        "--cert",
        &cert,
        "--key",
        &key,
        "--p12",
        &out,
        "--ca-cert",
        &ca,
        "--password-file",
        &pw,
    ];
    args.extend_from_slice(extra);
    run(&args)
}

#[test]
fn export_writes_a_legacy_pkcs12_that_openssl_can_read() {
    let e = Env::new();
    issue_phone(&e);
    let out = export_phone(&e, "phone.p12", &[]).unwrap();
    let p12 = e.dir.path().join("phone.p12");
    assert_eq!(
        std::fs::metadata(&p12).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(out.contains("legacy"), "{out}");
    assert!(!out.contains("correct horse"), "{out}");
    let key = std::fs::read_to_string(e.dir.path().join("out/phone.key")).unwrap();
    let body: String = key.lines().filter(|l| !l.starts_with("---")).collect();
    assert!(
        !out.contains(&body[..32]),
        "the private key must never be printed"
    );
    let info = openssl_pkcs12(&p12, "correct horse", true);
    assert!(
        info.status.success(),
        "{}",
        String::from_utf8_lossy(&info.stderr)
    );
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&info.stdout),
        String::from_utf8_lossy(&info.stderr)
    );
    assert!(text.contains("pbeWithSHA1And3-KeyTripleDES-CBC"), "{text}");
    assert!(text.contains("pbeWithSHA1And40BitRC2-CBC"), "{text}");
    assert!(text.contains("MAC: sha1"), "{text}");
    let bad = openssl_pkcs12(&p12, "wrong password", true);
    assert!(!bad.status.success());
}

#[test]
fn export_aes_writes_a_pkcs12_that_openssl_can_read() {
    let e = Env::new();
    issue_phone(&e);
    let out = export_phone(&e, "phone-aes.p12", &["--aes"]).unwrap();
    let p12 = e.dir.path().join("phone-aes.p12");
    assert_eq!(
        std::fs::metadata(&p12).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(out.contains("AES-256-CBC"), "{out}");
    let info = openssl_pkcs12(&p12, "correct horse", false);
    assert!(
        info.status.success(),
        "{}",
        String::from_utf8_lossy(&info.stderr)
    );
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&info.stdout),
        String::from_utf8_lossy(&info.stderr)
    );
    assert!(text.contains("AES-256-CBC"), "{text}");
    assert!(text.contains("PBKDF2"), "{text}");
    assert!(text.contains("MAC: sha256"), "{text}");
    let bad = openssl_pkcs12(&p12, "wrong password", false);
    assert!(!bad.status.success());
}

#[test]
fn export_refuses_a_password_on_the_command_line_and_does_not_overwrite() {
    let e = Env::new();
    issue_phone(&e);
    export_phone(&e, "phone.p12", &[]).unwrap();
    let err = export_phone(&e, "phone.p12", &[]).unwrap_err();
    assert!(
        err.contains("already exists") || err.contains("cannot write"),
        "{err}"
    );
    let cert = e.path("out/phone.crt");
    let key = e.path("out/phone.key");
    let p12 = e.path("other.p12");
    let err = run(&[
        "export",
        "phone",
        "--cert",
        &cert,
        "--key",
        &key,
        "--p12",
        &p12,
        "--password",
        "secret",
    ])
    .unwrap_err();
    assert!(err.contains("not taken from arguments"), "{err}");
    assert!(!e.dir.path().join("other.p12").exists());
}

#[test]
fn export_refuses_a_key_that_does_not_match_the_certificate() {
    let e = Env::new();
    issue_phone(&e);
    run(&[
        "issue",
        "other",
        "--ca-cert",
        &e.path("ca.crt"),
        "--ca-key",
        &e.path("ca.key"),
        "--out-dir",
        &e.path("out"),
    ])
    .unwrap();
    let pw = e.path("pw");
    std::fs::write(&pw, "correct horse\n").unwrap();
    let err = run(&[
        "export",
        "phone",
        "--cert",
        &e.path("out/phone.crt"),
        "--key",
        &e.path("out/other.key"),
        "--p12",
        &e.path("phone.p12"),
        "--password-file",
        &pw,
    ])
    .unwrap_err();
    assert!(err.contains("does not belong"), "{err}");
}

#[test]
fn a_certificate_that_is_not_a_ca_cannot_issue() {
    let ca = make_ca("client CA");
    let leaf = common::device(&ca, "leaf");
    let err = issue("phone", &leaf.cert.pem(), &leaf.key.serialize_pem(), 10)
        .err()
        .unwrap();
    assert!(err.to_string().contains("not a CA"), "{err}");
}

/// パスワードの入力中に Ctrl-C で止めても、端末のエコーは戻っている（本物の端末で確かめる）。
#[test]
fn ctrl_c_at_the_password_prompt_restores_the_terminal_echo() {
    at_the_password_prompt("plain");
}

/// 呼び出し元が無視しているシグナル（`nohup` の SIGHUP）は、入力中も無視されたまま。
#[test]
fn an_ignored_sighup_stays_ignored_at_the_password_prompt() {
    at_the_password_prompt("ignore-hup");
}

fn at_the_password_prompt(mode: &str) {
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipped: python3 not found");
        return;
    }
    let e = Env::new();
    issue_phone(&e);
    let script = r#"
import os, select, signal, sys, termios, time
bin, cert, key, p12, mode = sys.argv[1:6]
master, slave = os.openpty()
if mode == "ignore-hup":
    # 無視の設定は、exec の先にも引き継がれる
    signal.signal(signal.SIGHUP, signal.SIG_IGN)
pid = os.fork()
if pid == 0:
    os.close(master)
    os.login_tty(slave)
    os.execv(bin, [bin, "cert", "export", "phone", "--cert", cert, "--key", key, "--p12", p12])
buf = b""
deadline = time.time() + 20
while b"password: " not in buf:
    if time.time() > deadline:
        print("no prompt:", buf); sys.exit(2)
    r, _, _ = select.select([master], [], [], 0.2)
    if r:
        buf += os.read(master, 1024)
# プロンプトのあとにエコーを切るので、切れるまで待つ
while termios.tcgetattr(slave)[3] & termios.ECHO:
    if time.time() > deadline:
        print("echo was never turned off"); sys.exit(2)
    time.sleep(0.02)
if mode == "ignore-hup":
    os.kill(pid, signal.SIGHUP)
    time.sleep(0.3)
    if os.waitpid(pid, os.WNOHANG) != (0, 0):
        print("an ignored SIGHUP ended it"); sys.exit(1)
os.write(master, b"\x03")
_, status = os.waitpid(pid, 0)
if not (os.WIFSIGNALED(status) and os.WTERMSIG(status) == signal.SIGINT):
    print("not killed by SIGINT:", status); sys.exit(2)
if not termios.tcgetattr(slave)[3] & termios.ECHO:
    print("echo is still off"); sys.exit(1)
print("ok")
"#;
    let out = std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(env!("CARGO_BIN_EXE_toboe"))
        .arg(e.path("out/phone.crt"))
        .arg(e.path("out/phone.key"))
        .arg(e.path("phone.p12"))
        .arg(mode)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!e.dir.path().join("phone.p12").exists());
}
