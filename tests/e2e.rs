//! 実際の `toboe` バイナリを起動して、mTLS・bind・SIGHUP・SIGTERM を確かめる。

mod common;

use std::net::TcpListener as StdListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rcgen::{Certificate, ExtendedKeyUsagePurpose, KeyPair};
use rustls::pki_types::ServerName;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use common::*;

const TIMEOUT: Duration = Duration::from_secs(5);

struct Daemon {
    child: Child,
    port: u16,
    config_path: PathBuf,
    log_path: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Daemon {
    fn signal(&self, sig: &str) {
        let status = Command::new("kill")
            .args([&format!("-{sig}"), &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log_path).unwrap_or_default()
    }

    async fn wait_exit(&mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            if let Some(s) = self.child.try_wait().unwrap() {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("toboe did not exit in time; log:\n{}", self.log());
    }

    async fn wait_listening(&self) {
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            if TcpStream::connect(("127.0.0.1", self.port)).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("toboe did not start listening; log:\n{}", self.log());
    }
}

struct Pki {
    dir: tempfile::TempDir,
    client_ca: Ca,
    server_ca: Ca,
}

fn pki() -> Pki {
    let client_ca = make_ca("client CA");
    let server_ca = make_ca("server CA");
    let server_key = KeyPair::generate().unwrap();
    let server_cert = issue(
        &server_ca,
        "toboe",
        &server_key,
        ExtendedKeyUsagePurpose::ServerAuth,
    );
    let dir = tempfile::tempdir().unwrap();
    // toboe は、設定や鍵を置くディレクトリが、ほかのユーザーに開いていると起動しない
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    write(dir.path(), "server.crt", &server_cert.pem());
    write(dir.path(), "server.key", &server_key.serialize_pem());
    write(dir.path(), "ca.crt", &client_ca.cert.pem());
    Pki {
        dir,
        client_ca,
        server_ca,
    }
}

fn free_port() -> u16 {
    StdListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn config_text(
    dir: &Path,
    port: u16,
    listen_ip: &str,
    clients: &[(&str, &Certificate)],
    extra_server: &str,
) -> String {
    let d = dir.display();
    let mut text = format!(
        "[server]\nlisten = \"{listen_ip}:{port}\"\ntls_cert = \"{d}/server.crt\"\n\
         tls_key = \"{d}/server.key\"\nclient_ca = \"{d}/ca.crt\"\n{extra_server}\n\
         [sessions]\ndb_path = \"{d}/toboe.db\"\n\
         [audit]\ndir = \"{d}/audit\"\n\
         [sandbox]\n[runtime.herdr]\nsocket = \"/run/toboe-herdr/herdr.sock\"\n\
         [profiles.claude]\nagent = \"claude\"\nworkspace_roots = [\"/srv/src\"]\n"
    );
    for (name, cert) in clients {
        text.push_str(&format!(
            "[[clients]]\nname = {name:?}\nspki_sha256 = \"{}\"\n",
            spki_of(cert)
        ));
    }
    text
}

fn spawn(pki: &Pki, port: u16, config: &str) -> Daemon {
    spawn_env(pki, port, config, &[])
}

fn spawn_env(pki: &Pki, port: u16, config: &str, env: &[(&str, &str)]) -> Daemon {
    let config_path = write(pki.dir.path(), "config.toml", config);
    let log_path = pki.dir.path().join("toboe.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_toboe"))
        .args(["--config", config_path.to_str().unwrap()])
        .env_remove("TOBOE_PERMS_STRICT")
        .envs(env.iter().copied())
        .stderr(Stdio::from(log))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    Daemon {
        child,
        port,
        config_path,
        log_path,
    }
}

async fn connect(
    pki: &Pki,
    port: u16,
    who: Option<(&Certificate, &KeyPair)>,
) -> std::io::Result<TlsStream<TcpStream>> {
    let config = client_config(&pki.server_ca, who, &[b"http/1.1"]);
    let tcp = TcpStream::connect(("127.0.0.1", port)).await?;
    let name = ServerName::try_from("localhost").unwrap();
    tokio::time::timeout(
        TIMEOUT,
        TlsConnector::from(Arc::new(config)).connect(name, tcp),
    )
    .await
    .map_err(|_| std::io::Error::other("handshake timed out"))?
}

async fn get(stream: &mut TlsStream<TcpStream>, path: &str) -> std::io::Result<(u16, String)> {
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
    stream.write_all(req.as_bytes()).await?;
    tokio::time::timeout(TIMEOUT, read_response(stream))
        .await
        .map_err(|_| std::io::Error::other("response timed out"))?
}

async fn healthz(
    pki: &Pki,
    port: u16,
    who: Option<(&Certificate, &KeyPair)>,
) -> std::io::Result<(u16, String)> {
    let mut s = connect(pki, port, who).await?;
    get(&mut s, "/healthz").await
}

#[tokio::test]
async fn serves_healthz_only_to_allowed_clients() {
    let pki = pki();
    let laptop = device(&pki.client_ca, "laptop");
    let stranger = device(&pki.client_ca, "stranger");
    let port = free_port();
    let d = spawn(
        &pki,
        port,
        &config_text(
            pki.dir.path(),
            port,
            "127.0.0.1",
            &[("laptop", &laptop.cert)],
            "",
        ),
    );
    d.wait_listening().await;

    assert_eq!(
        healthz(&pki, port, Some((&laptop.cert, &laptop.key)))
            .await
            .unwrap(),
        (200, "ok".to_string()),
        "log:\n{}",
        d.log()
    );
    assert!(
        healthz(&pki, port, Some((&stranger.cert, &stranger.key)))
            .await
            .is_err()
    );
    assert!(healthz(&pki, port, None).await.is_err());
    // 認証はクライアント証明書だけ。トークンやクエリ文字列では通らない
    let mut s = connect(&pki, port, Some((&stranger.cert, &stranger.key))).await;
    if let Ok(s) = s.as_mut() {
        assert!(get(s, "/healthz?token=letmein").await.is_err());
    }
}

#[tokio::test]
async fn sighup_reloads_the_allow_list_and_cuts_off_removed_clients() {
    let pki = pki();
    let laptop = device(&pki.client_ca, "laptop");
    let phone = device(&pki.client_ca, "phone");
    let port = free_port();
    let both = config_text(
        pki.dir.path(),
        port,
        "127.0.0.1",
        &[("laptop", &laptop.cert), ("phone", &phone.cert)],
        "",
    );
    let d = spawn(&pki, port, &both);
    d.wait_listening().await;

    let mut open = connect(&pki, port, Some((&laptop.cert, &laptop.key)))
        .await
        .unwrap();
    assert_eq!(get(&mut open, "/healthz").await.unwrap().0, 200);

    // laptop を外して SIGHUP
    write(
        pki.dir.path(),
        "config.toml",
        &config_text(
            pki.dir.path(),
            port,
            "127.0.0.1",
            &[("phone", &phone.cert)],
            "",
        ),
    );
    d.signal("HUP");

    let deadline = Instant::now() + TIMEOUT;
    while get(&mut open, "/healthz").await.is_ok() {
        assert!(
            Instant::now() < deadline,
            "the open connection was not closed; log:\n{}",
            d.log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        healthz(&pki, port, Some((&laptop.cert, &laptop.key)))
            .await
            .is_err()
    );
    assert_eq!(
        healthz(&pki, port, Some((&phone.cert, &phone.key)))
            .await
            .unwrap()
            .0,
        200
    );

    // 不正な設定に書き換えて SIGHUP しても、今のリストは変わらず、プロセスも落ちない
    write(
        d.config_path.parent().unwrap(),
        "config.toml",
        "not = [valid",
    );
    d.signal("HUP");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        healthz(&pki, port, Some((&phone.cert, &phone.key)))
            .await
            .unwrap()
            .0,
        200
    );
    assert!(
        d.log().contains("keeping the current allow list"),
        "log:\n{}",
        d.log()
    );
}

#[tokio::test]
async fn retries_binding_until_the_address_is_free() {
    let pki = pki();
    let laptop = device(&pki.client_ca, "laptop");
    let blocker = StdListener::bind("127.0.0.1:0").unwrap();
    let port = blocker.local_addr().unwrap().port();
    let d = spawn(
        &pki,
        port,
        &config_text(
            pki.dir.path(),
            port,
            "127.0.0.1",
            &[("laptop", &laptop.cert)],
            "bind_timeout_secs = 10",
        ),
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;
    drop(blocker); // 起動の後で、ポートを空ける
    d.wait_listening().await;
    assert_eq!(
        healthz(&pki, port, Some((&laptop.cert, &laptop.key)))
            .await
            .unwrap()
            .0,
        200
    );
    assert!(
        d.log().contains("cannot bind yet; retrying"),
        "log:\n{}",
        d.log()
    );
}

#[tokio::test]
async fn exits_with_an_error_when_binding_keeps_failing() {
    let pki = pki();
    let laptop = device(&pki.client_ca, "laptop");
    let blocker = StdListener::bind("127.0.0.1:0").unwrap();
    let port = blocker.local_addr().unwrap().port();
    let mut d = spawn(
        &pki,
        port,
        &config_text(
            pki.dir.path(),
            port,
            "127.0.0.1",
            &[("laptop", &laptop.cert)],
            "bind_timeout_secs = 1",
        ),
    );
    let status = d.wait_exit().await;
    assert!(!status.success());
    assert!(d.log().contains("cannot bind"), "log:\n{}", d.log());
}

#[tokio::test]
async fn sigterm_stops_the_server_cleanly_even_while_waiting_to_bind() {
    let pki = pki();
    let laptop = device(&pki.client_ca, "laptop");

    // 起動済みのサーバ
    let port = free_port();
    let mut d = spawn(
        &pki,
        port,
        &config_text(
            pki.dir.path(),
            port,
            "127.0.0.1",
            &[("laptop", &laptop.cert)],
            "",
        ),
    );
    d.wait_listening().await;
    d.signal("TERM");
    assert!(d.wait_exit().await.success(), "log:\n{}", d.log());

    // bind をリトライしている最中のサーバ（リトライの待ち時間より早く終わる）
    let blocker = StdListener::bind("127.0.0.1:0").unwrap();
    let port = blocker.local_addr().unwrap().port();
    let mut d = spawn(
        &pki,
        port,
        &config_text(
            pki.dir.path(),
            port,
            "127.0.0.1",
            &[("laptop", &laptop.cert)],
            "bind_timeout_secs = 60",
        ),
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(d.log().contains("cannot bind yet"), "log:\n{}", d.log());
    d.signal("TERM");
    assert!(d.wait_exit().await.success(), "log:\n{}", d.log());
    drop(blocker);
}

#[tokio::test]
async fn refuses_to_start_with_an_unsafe_or_broken_config() {
    let pki = pki();
    let laptop = device(&pki.client_ca, "laptop");
    let port = free_port();

    // 全インターフェースへの bind
    let mut d = spawn(
        &pki,
        port,
        &config_text(
            pki.dir.path(),
            port,
            "0.0.0.0",
            &[("laptop", &laptop.cert)],
            "",
        ),
    );
    assert_eq!(d.wait_exit().await.code(), Some(1));
    assert!(
        d.log().contains("binds every interface"),
        "log:\n{}",
        d.log()
    );

    // サーバ鍵が無い
    std::fs::remove_file(pki.dir.path().join("server.key")).unwrap();
    let mut d = spawn(
        &pki,
        port,
        &config_text(
            pki.dir.path(),
            port,
            "127.0.0.1",
            &[("laptop", &laptop.cert)],
            "",
        ),
    );
    assert_eq!(d.wait_exit().await.code(), Some(1));
    assert!(d.log().contains("server.key"), "log:\n{}", d.log());
}

#[tokio::test]
async fn lists_profiles_without_internal_paths_and_uses_the_error_format() {
    let pki = pki();
    let laptop = device(&pki.client_ca, "laptop");
    let port = free_port();
    let d = spawn(
        &pki,
        port,
        &config_text(
            pki.dir.path(),
            port,
            "127.0.0.1",
            &[("laptop", &laptop.cert)],
            "",
        ),
    );
    d.wait_listening().await;
    let who = Some((&laptop.cert, &laptop.key));

    let mut s = connect(&pki, port, who).await.unwrap();
    let (status, body) = get(&mut s, "/v1/profiles").await.unwrap();
    assert_eq!(status, 200, "log:\n{}", d.log());
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"profiles": [
            {"name": "claude", "agent": "claude", "permission_mode": "default"}
        ]})
    );
    // サーバ内部のパス（ワークスペースのルート）は返さない
    assert!(!body.contains("/srv/src"), "{body}");

    // 存在しないパスは、決まった形式のエラー
    let (status, body) = get(&mut s, "/v1/nope").await.unwrap();
    assert_eq!(status, 404);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["error"]["code"], "not_found");
    assert!(json["error"]["message"].is_string());
}

/// 秘密鍵が group / other から読める状態では、起動しない（設計 5.5）。`TOBOE_PERMS_STRICT=0` なら、
/// 警告だけで起動する。
#[tokio::test]
async fn refuses_to_start_when_the_private_key_is_readable_by_others() {
    use std::os::unix::fs::PermissionsExt;
    let pki = pki();
    let laptop = device(&pki.client_ca, "laptop");
    let port = free_port();
    let key = pki.dir.path().join("server.key");
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
    let config = config_text(
        pki.dir.path(),
        port,
        "127.0.0.1",
        &[("laptop", &laptop.cert)],
        "",
    );

    let mut d = spawn(&pki, port, &config);
    assert_eq!(d.wait_exit().await.code(), Some(1));
    let log = d.log();
    assert!(
        log.contains("file permissions are too loose"),
        "log:\n{log}"
    );
    assert!(log.contains("server.tls_key"), "log:\n{log}");
    drop(d);

    let d = spawn_env(&pki, port, &config, &[("TOBOE_PERMS_STRICT", "0")]);
    d.wait_listening().await;
    assert!(
        d.log().contains("TOBOE_PERMS_STRICT=0"),
        "log:\n{}",
        d.log()
    );
}

/// `--check-config` も、権限を確かめる（`ExecStartPre=` で、起動の前に分かる）。
#[tokio::test]
async fn check_config_also_checks_permissions() {
    if rustix::process::geteuid().is_root() {
        eprintln!("skipped: running as root");
        return;
    }
    let pki = pki();
    let laptop = device(&pki.client_ca, "laptop");
    let port = free_port();
    let config = config_text(
        pki.dir.path(),
        port,
        "127.0.0.1",
        &[("laptop", &laptop.cert)],
        "",
    );
    let path = write(pki.dir.path(), "config.toml", &config);
    let run = |strict: Option<&str>| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_toboe"));
        c.args(["--config", path.to_str().unwrap(), "--check-config"])
            .env_remove("TOBOE_PERMS_STRICT");
        if let Some(v) = strict {
            c.env("TOBOE_PERMS_STRICT", v);
        }
        c.output().unwrap()
    };
    assert!(run(None).status.success());

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let out = run(None);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("config file") && err.contains("644"), "{err}");

    let out = run(Some("0"));
    assert!(
        out.status.success(),
        "warnings only with TOBOE_PERMS_STRICT=0"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("config file"));
}

/// root（euid 0）で `--check-config` を実行したときは、権限の検査を飛ばしてその旨を表示し、終了コード 0 になる。
#[tokio::test]
async fn check_config_skips_permission_check_when_running_as_root() {
    if !rustix::process::geteuid().is_root() {
        eprintln!("skipped: not running as root");
        return;
    }
    let pki = pki();
    let laptop = device(&pki.client_ca, "laptop");
    let port = free_port();
    let config = config_text(
        pki.dir.path(),
        port,
        "127.0.0.1",
        &[("laptop", &laptop.cert)],
        "",
    );
    let path = write(pki.dir.path(), "config.toml", &config);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_toboe"))
        .args(["--config", path.to_str().unwrap(), "--check-config"])
        .env_remove("TOBOE_PERMS_STRICT")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("skipping the permission check (running as root)"),
        "{err}"
    );
}

/// 相対パスの `--config` でも、その親ディレクトリの権限を確かめる。
#[test]
fn check_config_checks_parent_directory_of_relative_config_path() {
    if rustix::process::geteuid().as_raw() == 0 {
        eprintln!("skipped: running as root");
        return;
    }
    let pki = pki();
    let laptop = device(&pki.client_ca, "laptop");
    let port = free_port();
    let config = config_text(
        pki.dir.path(),
        port,
        "127.0.0.1",
        &[("laptop", &laptop.cert)],
        "",
    );
    let conf_dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(conf_dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    write(conf_dir.path(), "c.toml", &config);

    let run = || {
        Command::new(env!("CARGO_BIN_EXE_toboe"))
            .current_dir(conf_dir.path())
            .args(["--config", "c.toml", "--check-config"])
            .env_remove("TOBOE_PERMS_STRICT")
            .output()
            .unwrap()
    };
    assert!(run().status.success());

    std::fs::set_permissions(conf_dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = run();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("config file") && err.contains("its directory") && err.contains("755"),
        "{err}"
    );
}

/// `bwrap` が動かない環境では、起動も `--check-config` も、拒否する（サンドボックスに、逃げ道はない）。
#[tokio::test]
async fn toboe_refuses_to_start_where_bwrap_does_not_work() {
    let pki = pki();
    let laptop = device(&pki.client_ca, "laptop");
    let port = free_port();
    let config = config_text(
        pki.dir.path(),
        port,
        "127.0.0.1",
        &[("laptop", &laptop.cert)],
        "",
    );
    let path = write(pki.dir.path(), "config.toml", &config);
    // PATH に `bwrap` がない。起動（サーバ）は、止まらずに動き続けないよう、時間で見切る
    for extra in [&["--check-config"][..], &[][..]] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_toboe"))
            .args(["--config", path.to_str().unwrap()])
            .args(extra)
            .env("PATH", "/nonexistent")
            .env_remove("TOBOE_PERMS_STRICT")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(s) = child.try_wait().unwrap() {
                break Some(s);
            }
            if std::time::Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut err = String::new();
        std::io::Read::read_to_string(child.stderr.as_mut().unwrap(), &mut err).unwrap();
        let status = status.unwrap_or_else(|| panic!("{extra:?}: still running (it must refuse)"));
        assert_eq!(status.code(), Some(1), "{extra:?}: {err}");
        assert!(
            err.contains("sandbox does not work here") && err.contains("install bubblewrap"),
            "{extra:?}: {err}"
        );
    }
    // 動くときは、通る
    let out = Command::new(env!("CARGO_BIN_EXE_toboe"))
        .args(["--config", path.to_str().unwrap(), "--check-config"])
        .env_remove("TOBOE_PERMS_STRICT")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `--check-config` も、起動の前の検査（`server::preflight`）を行う。プロキシのソケットのパスが長すぎる置き場所なら、失敗する。
#[test]
fn check_config_refuses_a_state_directory_too_deep_for_the_proxy_sockets() {
    if toboe::runtime::sandbox::self_test().is_err() {
        eprintln!("skipped: bwrap does not work here");
        return;
    }
    let pki = pki();
    let laptop = device(&pki.client_ca, "laptop");
    let config = config_text(
        pki.dir.path(),
        free_port(),
        "127.0.0.1",
        &[("laptop", &laptop.cert)],
        "",
    );
    let d = pki.dir.path().display().to_string();
    let deep = pki.dir.path().join("d".repeat(80));
    std::fs::create_dir(&deep).unwrap();
    std::fs::set_permissions(&deep, std::fs::Permissions::from_mode(0o700)).unwrap();
    let config = config.replace(
        &format!("db_path = \"{d}/toboe.db\""),
        &format!("db_path = \"{}/toboe.db\"", deep.display()),
    );
    let path = write(pki.dir.path(), "config.toml", &config);
    let out = Command::new(env!("CARGO_BIN_EXE_toboe"))
        .args(["--config", path.to_str().unwrap(), "--check-config"])
        .env_remove("TOBOE_PERMS_STRICT")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("over the limit of 107 bytes") && err.contains("[sessions].db_path"),
        "{err}"
    );
}

/// `toboe acp-host` は、`--config` が要る。`[sandbox]` がなくても、`bwrap` が動かなくても、起動しない。
#[test]
fn acp_host_refuses_to_start_without_a_working_sandbox() {
    let pki = pki();
    let laptop = device(&pki.client_ca, "laptop");
    let config = config_text(
        pki.dir.path(),
        free_port(),
        "127.0.0.1",
        &[("laptop", &laptop.cert)],
        "",
    );
    let path = write(pki.dir.path(), "config.toml", &config);
    let bare = write(
        pki.dir.path(),
        "bare.toml",
        &config.replace("[sandbox]\n", ""),
    );
    let sock = pki.dir.path().join("acp.sock");
    let run = |config: Option<&Path>, path_env: Option<&str>, socket: &str| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_toboe"));
        c.args(["acp-host", "--socket", socket, "--allow", "/bin/sh"]);
        if let Some(p) = config {
            c.args(["--config", p.to_str().unwrap()]);
        }
        if let Some(p) = path_env {
            c.env("PATH", p);
        }
        // 起動してしまうと、止まらない。時間で見切る
        let mut child = c
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(s) = child.try_wait().unwrap() {
                break Some(s);
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut err = String::new();
        std::io::Read::read_to_string(child.stderr.as_mut().unwrap(), &mut err).unwrap();
        (status.map_or(Some(-1), |s| s.code()), err)
    };
    let (code, err) = run(None, None, sock.to_str().unwrap());
    assert_eq!(code, Some(1));
    assert!(err.contains("--config is required"), "{err}");
    let (code, err) = run(Some(&bare), None, sock.to_str().unwrap());
    assert_eq!(code, Some(1));
    assert!(err.contains("[sandbox] section is required"), "{err}");
    let (code, err) = run(Some(&path), Some("/nonexistent"), sock.to_str().unwrap());
    assert_eq!(code, Some(1));
    assert!(err.contains("sandbox does not work here"), "{err}");
    // `--socket` は、絶対パス（親のディレクトリを隠すため）
    let (code, err) = run(Some(&path), None, "acp.sock");
    assert_eq!(code, Some(1));
    assert!(err.contains("--socket needs an absolute path"), "{err}");
    assert!(!sock.exists());
}
