//! mTLS のテスト。本物の TLS 接続で、認証と許可リストの動作を確かめる。

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::routing::get;
use axum::{Extension, Router};
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use toboe::auth::{AllowList, ClientIdentity, SharedAllowList, spki_sha256};
use toboe::config::{Client, Spki};
use toboe::reload::reload_from_file;
use toboe::tls::{AllowListHandle, MtlsServer, server_config};

const TIMEOUT: Duration = Duration::from_secs(5);

// ---- テスト用の証明書 ----

struct Ca {
    params: CertificateParams,
    key: KeyPair,
    cert: Certificate,
}

fn make_ca(cn: &str) -> Ca {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.distinguished_name.push(DnType::CommonName, cn);
    let key = KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    Ca { params, key, cert }
}

fn issue(ca: &Ca, cn: &str, key: &KeyPair, usage: ExtendedKeyUsagePurpose) -> Certificate {
    let mut params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    params.distinguished_name.push(DnType::CommonName, cn);
    params.extended_key_usages = vec![usage];
    let issuer = Issuer::from_params(&ca.params, &ca.key);
    params.signed_by(key, &issuer).unwrap()
}

struct Device {
    key: KeyPair,
    cert: Certificate,
}

fn device(ca: &Ca, cn: &str) -> Device {
    let key = KeyPair::generate().unwrap();
    let cert = issue(ca, cn, &key, ExtendedKeyUsagePurpose::ClientAuth);
    Device { key, cert }
}

fn spki_of(cert: &Certificate) -> Spki {
    spki_sha256(cert.der()).unwrap()
}

fn client(name: &str, cert: &Certificate) -> Client {
    Client {
        name: name.to_string(),
        spki_sha256: spki_of(cert),
    }
}

// ---- テスト用のサーバ ----

struct Fixture {
    addr: SocketAddr,
    tls: Arc<rustls::ServerConfig>,
    handle: AllowListHandle,
    server_ca: Ca,
    client_ca: Ca,
    _dir: tempfile::TempDir,
}

fn write(dir: &Path, name: &str, contents: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, contents).unwrap();
    path
}

async fn start(client_ca: Ca, allowed: &[Client]) -> Fixture {
    let server_ca = make_ca("test server CA");
    let server_key = KeyPair::generate().unwrap();
    let server_cert = issue(
        &server_ca,
        "toboe",
        &server_key,
        ExtendedKeyUsagePurpose::ServerAuth,
    );

    let dir = tempfile::tempdir().unwrap();
    let cert_path = write(dir.path(), "server.crt", &server_cert.pem());
    let key_path = write(dir.path(), "server.key", &server_key.serialize_pem());
    let ca_path = write(dir.path(), "ca.crt", &client_ca.cert.pem());

    let allow = SharedAllowList::new(AllowList::from_clients(allowed));
    let tls = server_config(&cert_path, &key_path, &ca_path, allow.clone()).unwrap();
    let tls_for_tests = Arc::clone(&tls);
    let handle = AllowListHandle::new(allow);

    let router = Router::new().route(
        "/whoami",
        get(|Extension(id): Extension<ClientIdentity>| async move { id.name.to_string() }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = MtlsServer::new(listener, tls, handle.clone(), router);
    tokio::spawn(server.serve(std::future::pending()));

    Fixture {
        addr,
        tls: tls_for_tests,
        handle,
        server_ca,
        client_ca,
        _dir: dir,
    }
}

// ---- テスト用のクライアント ----

fn client_config(
    f: &Fixture,
    who: Option<(&Certificate, &KeyPair)>,
    alpn: &[&[u8]],
) -> ClientConfig {
    let mut roots = RootCertStore::empty();
    roots.add(f.server_ca.cert.der().clone()).unwrap();
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots);
    let mut config = match who {
        Some((cert, key)) => {
            let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.serialize_der()));
            builder
                .with_client_auth_cert(vec![CertificateDer::from(cert.der().to_vec())], key)
                .unwrap()
        }
        None => builder.with_no_client_auth(),
    };
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    config
}

async fn connect(
    f: &Fixture,
    who: Option<(&Certificate, &KeyPair)>,
) -> std::io::Result<TlsStream<TcpStream>> {
    connect_with(f, who, &[b"http/1.1"]).await
}

async fn connect_with(
    f: &Fixture,
    who: Option<(&Certificate, &KeyPair)>,
    alpn: &[&[u8]],
) -> std::io::Result<TlsStream<TcpStream>> {
    let connector = TlsConnector::from(Arc::new(client_config(f, who, alpn)));
    let tcp = TcpStream::connect(f.addr).await?;
    let name = ServerName::try_from("localhost").unwrap();
    tokio::time::timeout(TIMEOUT, connector.connect(name, tcp))
        .await
        .map_err(|_| std::io::Error::other("handshake timed out"))?
}

/// `GET /whoami` を送り、(ステータス, 本文) を返す。接続が切れていれば `Err`。
async fn whoami(stream: &mut TlsStream<TcpStream>) -> std::io::Result<(u16, String)> {
    let req = "GET /whoami HTTP/1.1\r\nHost: localhost\r\n\r\n";
    stream.write_all(req.as_bytes()).await?;
    tokio::time::timeout(TIMEOUT, read_response(stream))
        .await
        .map_err(|_| std::io::Error::other("response timed out"))?
}

async fn read_response(stream: &mut TlsStream<TcpStream>) -> std::io::Result<(u16, String)> {
    let mut buf = Vec::new();
    let header_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let mut chunk = [0u8; 1024];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let status: u16 = head.split(' ').nth(1).unwrap().parse().unwrap();
    let len: usize = head
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|v| v.trim().parse().unwrap())
        })
        .unwrap_or(0);
    while buf.len() < header_end + len {
        let mut chunk = [0u8; 1024];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok((
        status,
        String::from_utf8_lossy(&buf[header_end..header_end + len]).to_string(),
    ))
}

/// 接続して `/whoami` を呼ぶ。拒否されたら `Err`（TLS 1.3 では、拒否はハンドシェイクの後の
/// 最初の読み取りで分かることがある）。
async fn try_whoami(
    f: &Fixture,
    who: Option<(&Certificate, &KeyPair)>,
) -> std::io::Result<(u16, String)> {
    let mut stream = connect(f, who).await?;
    whoami(&mut stream).await
}

// ---- テスト ----

#[tokio::test]
async fn allowed_client_is_named_by_the_allow_list_not_the_certificate_cn() {
    let ca = make_ca("client CA");
    // 証明書の CN は "evil-admin" だが、許可リストの名前は "laptop"
    let laptop = device(&ca, "evil-admin");
    let f = start(ca, &[client("laptop", &laptop.cert)]).await;

    let (status, body) = try_whoami(&f, Some((&laptop.cert, &laptop.key)))
        .await
        .unwrap();
    assert_eq!(status, 200);
    assert_eq!(body, "laptop");
}

#[tokio::test]
async fn client_without_a_certificate_is_rejected() {
    let ca = make_ca("client CA");
    let laptop = device(&ca, "laptop");
    let f = start(ca, &[client("laptop", &laptop.cert)]).await;

    assert!(try_whoami(&f, None).await.is_err());
}

#[tokio::test]
async fn certificate_from_the_right_ca_but_not_in_the_allow_list_is_rejected() {
    let ca = make_ca("client CA");
    let laptop = device(&ca, "laptop");
    let stranger = device(&ca, "stranger"); // 同じ CA で署名されているが、許可リストにない
    let f = start(ca, &[client("laptop", &laptop.cert)]).await;

    assert!(
        try_whoami(&f, Some((&stranger.cert, &stranger.key)))
            .await
            .is_err()
    );
    // 許可された端末は通る
    assert!(
        try_whoami(&f, Some((&laptop.cert, &laptop.key)))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn certificate_from_another_ca_is_rejected_even_with_an_allowed_key() {
    let ca = make_ca("client CA");
    let laptop = device(&ca, "laptop");
    let f = start(ca, &[client("laptop", &laptop.cert)]).await;

    // 許可された鍵で、別の（攻撃者の）CA が証明書を発行した
    let rogue_ca = make_ca("rogue CA");
    let forged = issue(
        &rogue_ca,
        "laptop",
        &laptop.key,
        ExtendedKeyUsagePurpose::ClientAuth,
    );
    assert_eq!(spki_of(&forged), spki_of(&laptop.cert), "same public key");
    assert!(try_whoami(&f, Some((&forged, &laptop.key))).await.is_err());
}

#[tokio::test]
async fn renewed_certificate_with_the_same_key_is_accepted() {
    let ca = make_ca("client CA");
    let laptop = device(&ca, "laptop");
    let f = start(ca, &[client("laptop", &laptop.cert)]).await;

    // 同じ鍵で、別の証明書（別の CN・シリアル）を発行し直した
    let renewed = issue(
        &f.client_ca,
        "laptop-2027",
        &laptop.key,
        ExtendedKeyUsagePurpose::ClientAuth,
    );
    assert_ne!(renewed.der(), laptop.cert.der());
    assert_eq!(spki_of(&renewed), spki_of(&laptop.cert));
    let (_, body) = try_whoami(&f, Some((&renewed, &laptop.key))).await.unwrap();
    assert_eq!(body, "laptop");
}

#[tokio::test]
async fn different_keys_have_different_fingerprints() {
    let ca = make_ca("client CA");
    let a = device(&ca, "same-cn");
    let b = device(&ca, "same-cn");
    assert_ne!(spki_of(&a.cert), spki_of(&b.cert));
}

#[tokio::test]
async fn removing_a_client_closes_its_open_connection_and_blocks_new_ones() {
    let ca = make_ca("client CA");
    let laptop = device(&ca, "laptop");
    let phone = device(&ca, "phone");
    let f = start(
        ca,
        &[client("laptop", &laptop.cert), client("phone", &phone.cert)],
    )
    .await;

    // laptop が接続を開いたままにする（SSE のような長い接続の代わり）
    let mut open = connect(&f, Some((&laptop.cert, &laptop.key)))
        .await
        .unwrap();
    assert_eq!(whoami(&mut open).await.unwrap().1, "laptop");

    // 許可リストから laptop を外す
    f.handle.reload(&[client("phone", &phone.cert)]);

    // 開いていた接続は切断される
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        whoami(&mut open).await.is_err(),
        "the open connection must be closed"
    );
    // 新しい接続も拒否される
    assert!(
        try_whoami(&f, Some((&laptop.cert, &laptop.key)))
            .await
            .is_err()
    );
    // 残った端末は影響を受けない
    assert_eq!(
        try_whoami(&f, Some((&phone.cert, &phone.key)))
            .await
            .unwrap()
            .1,
        "phone"
    );
}

#[tokio::test]
async fn adding_a_client_allows_new_connections_without_a_restart() {
    let ca = make_ca("client CA");
    let laptop = device(&ca, "laptop");
    let phone = device(&ca, "phone");
    let f = start(ca, &[client("laptop", &laptop.cert)]).await;

    assert!(
        try_whoami(&f, Some((&phone.cert, &phone.key)))
            .await
            .is_err()
    );
    f.handle
        .reload(&[client("laptop", &laptop.cert), client("phone", &phone.cert)]);
    assert_eq!(
        try_whoami(&f, Some((&phone.cert, &phone.key)))
            .await
            .unwrap()
            .1,
        "phone"
    );
}

#[tokio::test]
async fn http2_is_negotiated_with_alpn() {
    let ca = make_ca("client CA");
    let laptop = device(&ca, "laptop");
    let f = start(ca, &[client("laptop", &laptop.cert)]).await;

    let stream = connect_with(&f, Some((&laptop.cert, &laptop.key)), &[b"h2", b"http/1.1"])
        .await
        .unwrap();
    assert_eq!(stream.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
}

#[tokio::test]
async fn reload_from_file_swaps_the_list_and_keeps_it_when_the_file_is_invalid() {
    let ca = make_ca("client CA");
    let laptop = device(&ca, "laptop");
    let phone = device(&ca, "phone");
    let f = start(ca, &[client("laptop", &laptop.cert)]).await;

    let config = |clients: &[(&str, &Certificate)]| {
        let mut text = String::from(
            "[server]\nlisten = \"100.64.0.10:8443\"\ntls_cert = \"/etc/toboe/server.crt\"\n\
             tls_key = \"/etc/toboe/server.key\"\nclient_ca = \"/etc/toboe/ca.crt\"\n\
             [runtime.herdr]\nsocket = \"/run/toboe-herdr/herdr.sock\"\n\
             [profiles.claude]\nagent = \"claude\"\nworkspace_roots = [\"/srv/src\"]\n",
        );
        for (name, cert) in clients {
            text.push_str(&format!(
                "[[clients]]\nname = {name:?}\nspki_sha256 = \"{}\"\n",
                spki_of(cert)
            ));
        }
        text
    };
    let dir = tempfile::tempdir().unwrap();

    // phone だけにする
    let path = write(
        dir.path(),
        "config.toml",
        &config(&[("phone", &phone.cert)]),
    );
    assert_eq!(reload_from_file(&f.handle, &path).unwrap(), 1);
    assert!(
        try_whoami(&f, Some((&laptop.cert, &laptop.key)))
            .await
            .is_err()
    );
    assert_eq!(
        try_whoami(&f, Some((&phone.cert, &phone.key)))
            .await
            .unwrap()
            .1,
        "phone"
    );

    // 不正な設定（端末が 0 件）では、今のリストを変えない
    let path = write(dir.path(), "bad.toml", &config(&[]));
    assert!(reload_from_file(&f.handle, &path).is_err());
    assert_eq!(
        try_whoami(&f, Some((&phone.cert, &phone.key)))
            .await
            .unwrap()
            .1,
        "phone"
    );
    assert!(reload_from_file(&f.handle, &dir.path().join("missing.toml")).is_err());
    assert_eq!(f.handle.allow_list().load().len(), 1);
}

/// ネットワークを使わずに、クライアントとサーバの TLS ハンドシェイクを最後まで進める。
/// サーバ側がハンドシェイクを失敗させたら、そのエラーを返す。
fn server_side_handshake(
    f: &Fixture,
    who: Option<(&Certificate, &KeyPair)>,
) -> Result<(), rustls::Error> {
    let mut client = rustls::ClientConnection::new(
        Arc::new(client_config(f, who, &[b"http/1.1"])),
        ServerName::try_from("localhost").unwrap(),
    )
    .unwrap();
    let mut server = rustls::ServerConnection::new(Arc::clone(&f.tls)).unwrap();
    for _ in 0..20 {
        // クライアント → サーバ
        let mut buf = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut buf).unwrap();
        }
        if !buf.is_empty() {
            let mut rd = std::io::Cursor::new(buf);
            while (rd.position() as usize) < rd.get_ref().len() {
                server.read_tls(&mut rd).unwrap();
                server.process_new_packets()?;
            }
        }
        // サーバ → クライアント
        let mut buf = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut buf).unwrap();
        }
        if !buf.is_empty() {
            let mut rd = std::io::Cursor::new(buf);
            while (rd.position() as usize) < rd.get_ref().len() {
                client.read_tls(&mut rd).unwrap();
                if client.process_new_packets().is_err() {
                    // クライアントが先に失敗した場合は、サーバの結果を待たずに終わる
                    return Ok(());
                }
            }
        }
        if !server.is_handshaking() && !client.is_handshaking() {
            return Ok(());
        }
    }
    panic!("the handshake did not finish");
}

/// 許可リストにない端末は、HTTP に到達する前に、**ハンドシェイクの段階で**拒否される。
#[tokio::test]
async fn clients_outside_the_allow_list_fail_the_server_side_handshake() {
    let ca = make_ca("client CA");
    let laptop = device(&ca, "laptop");
    let stranger = device(&ca, "stranger");
    let f = start(ca, &[client("laptop", &laptop.cert)]).await;

    // 許可された端末は、ハンドシェイクを終えられる
    server_side_handshake(&f, Some((&laptop.cert, &laptop.key))).expect("allowed client");
    // 許可リストにない端末は、サーバ側のハンドシェイクが失敗する
    let err = server_side_handshake(&f, Some((&stranger.cert, &stranger.key))).unwrap_err();
    assert!(
        matches!(
            err,
            rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure
            )
        ),
        "unexpected error: {err:?}"
    );
    // 証明書がない場合も、ハンドシェイクで失敗する
    assert!(server_side_handshake(&f, None).is_err());
    // 外した後は、以前許可していた端末も失敗する
    f.handle.reload(&[]);
    assert!(server_side_handshake(&f, Some((&laptop.cert, &laptop.key))).is_err());
}
