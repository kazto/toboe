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

#[test]
fn a_certificate_that_is_not_a_ca_cannot_issue() {
    let ca = make_ca("client CA");
    let leaf = common::device(&ca, "leaf");
    let err = issue("phone", &leaf.cert.pem(), &leaf.key.serialize_pem(), 10)
        .err()
        .unwrap();
    assert!(err.to_string().contains("not a CA"), "{err}");
}
