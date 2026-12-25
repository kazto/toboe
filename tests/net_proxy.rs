//! CONNECT プロキシと net-bridge の単体テスト（#43）。
//!
//! 外部のネットワークには出ない。宛先の判定と、名前解決と、接続は差し替え、
//! ローカルの待ち受けを「外」に見立てる。テスト用の `dial` は、ループバック以外へつながない。

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use toboe::runtime::net_proxy::{
    AllowFn, BridgeConfig, DialFn, FORWARD_IDLE_TIMEOUT, LocalNets, LocalNetsFn, ProxyConfig,
    ResolveFn, bind_unix, forward_limit, is_internal_ip, relay, serve_bridge, serve_forward,
    serve_proxy,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

fn dial_fn<F, Fut>(f: F) -> DialFn
where
    F: Fn(SocketAddr) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = io::Result<TcpStream>> + Send + 'static,
{
    Arc::new(move |addr| Box::pin(f(addr)))
}

/// ループバックだけ、実際につなぐ。それ以外は、パケットを出さずに失敗させる。
fn safe_dial() -> DialFn {
    dial_fn(|addr| async move {
        if !addr.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "test dial blocked a non-loopback address",
            ));
        }
        let stream = TcpStream::connect(addr).await?;
        let _ = stream.set_nodelay(true);
        Ok(stream)
    })
}

fn resolve_to(addrs: Vec<SocketAddr>) -> ResolveFn {
    Arc::new(move |_host, _port| {
        let addrs = addrs.clone();
        Box::pin(async move { Ok(addrs) })
    })
}

fn resolve_marked(flag: Arc<AtomicBool>, addrs: Vec<SocketAddr>) -> ResolveFn {
    Arc::new(move |_host, _port| {
        flag.store(true, Ordering::SeqCst);
        let addrs = addrs.clone();
        Box::pin(async move { Ok(addrs) })
    })
}

fn allow_addr(okay: SocketAddr) -> AllowFn {
    Arc::new(move |addr| addr == okay || !is_internal_ip(addr.ip()))
}

struct Running {
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
    path: PathBuf,
    _dir: tempfile::TempDir,
}

impl Running {
    async fn start(cfg: ProxyConfig) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.sock");
        let listener = bind_unix(&path).unwrap();
        let (tx, rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            serve_proxy(listener, cfg, async move {
                let _ = rx.await;
            })
            .await;
        });
        Self {
            shutdown: Some(tx),
            task,
            path,
            _dir: dir,
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

fn empty_local_nets() -> LocalNetsFn {
    Arc::new(|| Some(LocalNets::empty()))
}

fn with_safe_dial() -> ProxyConfig {
    ProxyConfig {
        dial: safe_dial(),
        local_nets: empty_local_nets(),
        ..ProxyConfig::default()
    }
}

async fn connect_unix(path: &Path) -> UnixStream {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        match UnixStream::connect(path).await {
            Ok(stream) => return stream,
            Err(_) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(e) => panic!("connect {}: {e}", path.display()),
        }
    }
}

async fn read_head(stream: &mut UnixStream) -> String {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 512];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remain.is_zero(),
            "timed out reading a response: {}",
            String::from_utf8_lossy(&buf)
        );
        let n = tokio::time::timeout(remain, stream.read(&mut tmp))
            .await
            .expect("timed out reading a response")
            .unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn connect_req(authority: &str) -> String {
    format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n")
}

fn spawn_echo(listener: TcpListener) {
    tokio::spawn(async move {
        let Ok(Ok((mut sock, _))) =
            tokio::time::timeout(Duration::from_secs(2), listener.accept()).await
        else {
            return;
        };
        let mut buf = [0u8; 32];
        let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut buf)).await
        else {
            return;
        };
        let _ = sock.write_all(&buf[..n]).await;
    });
}

async fn open_tunnel(path: &Path, authority: &str) -> UnixStream {
    let mut stream = connect_unix(path).await;
    stream
        .write_all(connect_req(authority).as_bytes())
        .await
        .unwrap();
    let head = read_head(&mut stream).await;
    assert!(
        head.starts_with("HTTP/1.1 200 "),
        "expected a tunnel, got {head}"
    );
    stream
}

#[tokio::test]
async fn connect_uses_the_resolved_address() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    spawn_echo(listener);
    let resolved = Arc::new(AtomicBool::new(false));
    let running = Running::start(ProxyConfig {
        is_allowed: allow_addr(addr),
        resolver: resolve_marked(Arc::clone(&resolved), vec![addr]),
        dial: safe_dial(),
        local_nets: empty_local_nets(),
        ..ProxyConfig::default()
    })
    .await;

    // リクエストのポートは 443。つながるのは、解決結果のアドレス（別のポート）でなければならない。
    let mut client = open_tunnel(&running.path, "rebind.test.invalid:443").await;
    assert!(resolved.load(Ordering::SeqCst), "the name was not resolved");
    client.write_all(b"hello").await.unwrap();
    let mut buf = [0u8; 5];
    tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut buf))
        .await
        .expect("echo timed out")
        .unwrap();
    assert_eq!(&buf, b"hello");
}

#[tokio::test]
async fn ip_literal_connects_only_when_that_address_is_allowed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    spawn_echo(listener);
    let resolved = Arc::new(AtomicBool::new(false));
    let running = Running::start(ProxyConfig {
        is_allowed: allow_addr(addr),
        resolver: resolve_marked(Arc::clone(&resolved), vec![]),
        dial: safe_dial(),
        local_nets: empty_local_nets(),
        ..ProxyConfig::default()
    })
    .await;

    let authority = format!("127.0.0.1:{}", addr.port());
    let mut client = open_tunnel(&running.path, &authority).await;
    assert!(
        !resolved.load(Ordering::SeqCst),
        "an IP literal must not be resolved again"
    );
    client.write_all(b"ping!").await.unwrap();
    let mut buf = [0u8; 5];
    tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut buf))
        .await
        .expect("echo timed out")
        .unwrap();
    assert_eq!(&buf, b"ping!");
}

#[tokio::test]
async fn internal_ip_literal_is_rejected_without_connecting() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let resolved = Arc::new(AtomicBool::new(false));
    let running = Running::start(ProxyConfig {
        resolver: resolve_marked(Arc::clone(&resolved), vec![addr]),
        dial: safe_dial(),
        local_nets: empty_local_nets(),
        ..ProxyConfig::default()
    })
    .await;

    let mut client = connect_unix(&running.path).await;
    let authority = format!("127.0.0.1:{}", addr.port());
    client
        .write_all(connect_req(&authority).as_bytes())
        .await
        .unwrap();
    let head = read_head(&mut client).await;
    assert!(head.starts_with("HTTP/1.1 403 "), "{head}");
    assert!(!head.contains("127.0.0.1"), "{head}");
    assert!(!resolved.load(Ordering::SeqCst));
    // 拒否のあとにつながれると、ここに接続が残る。
    let accepted = tokio::time::timeout(Duration::from_millis(80), listener.accept()).await;
    assert!(
        accepted.is_err(),
        "the proxy connected to an internal literal"
    );
}

#[tokio::test]
async fn ipv6_loopback_literal_is_rejected() {
    let resolved = Arc::new(AtomicBool::new(false));
    let running = Running::start(ProxyConfig {
        resolver: resolve_marked(Arc::clone(&resolved), Vec::new()),
        dial: safe_dial(),
        local_nets: empty_local_nets(),
        ..ProxyConfig::default()
    })
    .await;
    let mut client = connect_unix(&running.path).await;
    client
        .write_all(connect_req("[::1]:443").as_bytes())
        .await
        .unwrap();
    let head = read_head(&mut client).await;
    assert!(head.starts_with("HTTP/1.1 403 "), "{head}");
    assert!(!resolved.load(Ordering::SeqCst));
}

#[tokio::test]
async fn mapped_internal_literal_is_rejected() {
    let running = Running::start(with_safe_dial()).await;
    let mut client = connect_unix(&running.path).await;
    client
        .write_all(connect_req("[::ffff:10.1.2.3]:443").as_bytes())
        .await
        .unwrap();
    let head = read_head(&mut client).await;
    assert!(head.starts_with("HTTP/1.1 403 "), "{head}");
}

#[tokio::test]
async fn plain_http_is_rejected_without_resolving() {
    let resolved = Arc::new(AtomicBool::new(false));
    let running = Running::start(ProxyConfig {
        resolver: resolve_marked(Arc::clone(&resolved), vec!["1.1.1.1:80".parse().unwrap()]),
        dial: safe_dial(),
        local_nets: empty_local_nets(),
        ..ProxyConfig::default()
    })
    .await;
    let mut client = connect_unix(&running.path).await;
    client
        .write_all(
            b"GET http://zz-secret-host.example/secret-path?token=hunter2 HTTP/1.1\r\n\
              Host: zz-secret-host.example\r\n\r\n",
        )
        .await
        .unwrap();
    let head = read_head(&mut client).await;
    assert!(head.starts_with("HTTP/1.1 405 "), "{head}");
    assert!(!head.contains("zz-secret-host"), "{head}");
    assert!(!head.contains("hunter2"), "{head}");
    assert!(!resolved.load(Ordering::SeqCst), "plain HTTP was resolved");
}

#[tokio::test]
async fn mixed_resolution_is_rejected_without_connecting() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // 許可されるアドレスを先に置く。先頭だけを見ると、通してしまう。
    let internal: SocketAddr = "10.9.8.7:443".parse().unwrap();
    let running = Running::start(ProxyConfig {
        is_allowed: allow_addr(addr),
        resolver: resolve_to(vec![addr, internal]),
        dial: safe_dial(),
        local_nets: empty_local_nets(),
        ..ProxyConfig::default()
    })
    .await;
    let mut client = connect_unix(&running.path).await;
    client
        .write_all(connect_req("mixed.test.invalid:443").as_bytes())
        .await
        .unwrap();
    let head = read_head(&mut client).await;
    assert!(head.starts_with("HTTP/1.1 403 "), "{head}");
    assert!(!head.contains("mixed.test"), "{head}");
    let accepted = tokio::time::timeout(Duration::from_millis(80), listener.accept()).await;
    assert!(
        accepted.is_err(),
        "a mixed result still connected to the public address"
    );
}

#[tokio::test]
async fn resolution_of_only_internal_addresses_is_rejected() {
    let running = Running::start(ProxyConfig {
        resolver: resolve_to(vec![
            "10.9.8.7:443".parse().unwrap(),
            "192.168.1.1:443".parse().unwrap(),
        ]),
        dial: safe_dial(),
        local_nets: empty_local_nets(),
        ..ProxyConfig::default()
    })
    .await;
    let mut client = connect_unix(&running.path).await;
    client
        .write_all(connect_req("only-internal.test.invalid:443").as_bytes())
        .await
        .unwrap();
    let head = read_head(&mut client).await;
    assert!(head.starts_with("HTTP/1.1 403 "), "{head}");
}

#[tokio::test]
async fn tries_the_next_resolved_address_after_a_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    spawn_echo(listener);
    let attempts = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&attempts);
    let running = Running::start(ProxyConfig {
        is_allowed: allow_addr(addr),
        resolver: resolve_to(vec![addr, addr]),
        dial: dial_fn(move |target| {
            let attempt = counted.fetch_add(1, Ordering::SeqCst);
            async move {
                if attempt == 0 {
                    Err(io::Error::new(io::ErrorKind::ConnectionRefused, "first"))
                } else if target.ip().is_loopback() {
                    TcpStream::connect(target).await
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "test dial blocked a non-loopback address",
                    ))
                }
            }
        }),
        local_nets: empty_local_nets(),
        ..ProxyConfig::default()
    })
    .await;
    let mut client = open_tunnel(&running.path, "fallback.test.invalid:443").await;
    client.write_all(b"next").await.unwrap();
    let mut buf = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut buf))
        .await
        .expect("echo timed out")
        .unwrap();
    assert_eq!(&buf, b"next");
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn header_timeout_is_rejected() {
    let running = Running::start(ProxyConfig {
        header_timeout: Duration::from_millis(150),
        dial: safe_dial(),
        local_nets: empty_local_nets(),
        ..ProxyConfig::default()
    })
    .await;
    let mut client = connect_unix(&running.path).await;
    let head = read_head(&mut client).await;
    assert!(head.starts_with("HTTP/1.1 408 "), "{head}");
}

#[tokio::test]
async fn dial_timeout_is_rejected_without_a_real_connect() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let running = Running::start(ProxyConfig {
        connect_timeout: Duration::from_millis(150),
        is_allowed: allow_addr(addr),
        resolver: resolve_to(vec![addr]),
        dial: dial_fn(|_addr| async { std::future::pending::<io::Result<TcpStream>>().await }),
        local_nets: empty_local_nets(),
        ..ProxyConfig::default()
    })
    .await;
    let mut client = connect_unix(&running.path).await;
    client
        .write_all(connect_req("slow.test.invalid:443").as_bytes())
        .await
        .unwrap();
    let head = read_head(&mut client).await;
    assert!(head.starts_with("HTTP/1.1 504 "), "{head}");
    let accepted = tokio::time::timeout(Duration::from_millis(80), listener.accept()).await;
    assert!(accepted.is_err(), "a timed-out dial still connected");
}

#[tokio::test]
async fn resolve_timeout_is_rejected() {
    let running = Running::start(ProxyConfig {
        connect_timeout: Duration::from_millis(150),
        resolver: Arc::new(|_host, _port| {
            Box::pin(async { std::future::pending::<io::Result<Vec<SocketAddr>>>().await })
        }),
        dial: safe_dial(),
        local_nets: empty_local_nets(),
        ..ProxyConfig::default()
    })
    .await;
    let mut client = connect_unix(&running.path).await;
    client
        .write_all(connect_req("slow-name.test.invalid:443").as_bytes())
        .await
        .unwrap();
    let head = read_head(&mut client).await;
    assert!(head.starts_with("HTTP/1.1 504 "), "{head}");
}

#[tokio::test]
async fn idle_timeout_closes_the_tunnel() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // 上流は、プロキシが閉じるまで掴んでおく。ここで先に閉じると、無通信の上限を試せない。
    tokio::spawn(async move {
        let Ok(Ok((mut sock, _))) =
            tokio::time::timeout(Duration::from_secs(2), listener.accept()).await
        else {
            return;
        };
        let mut buf = [0u8; 8];
        let _ = sock.read(&mut buf).await;
    });
    let running = Running::start(ProxyConfig {
        idle_timeout: Duration::from_millis(200),
        is_allowed: allow_addr(addr),
        resolver: resolve_to(vec![addr]),
        dial: safe_dial(),
        local_nets: empty_local_nets(),
        ..ProxyConfig::default()
    })
    .await;
    let mut client = open_tunnel(&running.path, "idle.test.invalid:443").await;
    let mut buf = [0u8; 8];
    let read = tokio::time::timeout(Duration::from_secs(2), client.read(&mut buf))
        .await
        .expect("the idle tunnel stayed open");
    assert_eq!(read.unwrap(), 0);
}

#[tokio::test]
async fn concurrency_limit_rejects_the_extra_connection() {
    let running = Running::start(ProxyConfig {
        max_connections: 1,
        connect_timeout: Duration::from_secs(5),
        resolver: Arc::new(|_host, _port| {
            Box::pin(async { std::future::pending::<io::Result<Vec<SocketAddr>>>().await })
        }),
        dial: safe_dial(),
        local_nets: empty_local_nets(),
        ..ProxyConfig::default()
    })
    .await;

    async fn one(path: PathBuf) -> Option<String> {
        let mut stream = connect_unix(&path).await;
        stream
            .write_all(connect_req("held.test.invalid:443").as_bytes())
            .await
            .unwrap();
        let mut buf = vec![0u8; 256];
        match tokio::time::timeout(Duration::from_millis(500), stream.read(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => Some(String::from_utf8_lossy(&buf[..n]).into_owned()),
            _ => None,
        }
    }

    let (a, b) = tokio::join!(one(running.path.clone()), one(running.path.clone()));
    let responses = [a, b];
    let unavailable = responses
        .iter()
        .filter(|r| r.as_ref().is_some_and(|s| s.starts_with("HTTP/1.1 503 ")))
        .count();
    let held = responses.iter().filter(|r| r.is_none()).count();
    assert_eq!(unavailable, 1, "{responses:?}");
    assert_eq!(held, 1, "{responses:?}");
}

#[tokio::test]
async fn oversized_header_is_rejected() {
    let running = Running::start(with_safe_dial()).await;
    let client = connect_unix(&running.path).await;
    let (mut reader, mut writer) = client.into_split();
    let send = async {
        let _ =
            tokio::time::timeout(Duration::from_secs(2), writer.write_all(&vec![b'X'; 9000])).await;
    };
    let recv = async {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 512];
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
            let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remain.is_zero() {
                break;
            }
            let Ok(Ok(n)) = tokio::time::timeout(remain, reader.read(&mut tmp)).await else {
                break;
            };
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        String::from_utf8_lossy(&buf).into_owned()
    };
    let (_, head) = tokio::join!(send, recv);
    assert!(head.starts_with("HTTP/1.1 400 "), "{head}");
}

#[tokio::test]
async fn socket_is_owner_only_and_does_not_replace_other_files() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("proxy.sock");
    let listener = bind_unix(&path).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    drop(listener);
    let listener = bind_unix(&path).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    drop(listener);

    let file = dir.path().join("not-a-socket");
    std::fs::write(&file, b"keep").unwrap();
    let err = bind_unix(&file).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&file).unwrap(), b"keep");

    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    let err = bind_unix(&link).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(std::fs::read(&file).unwrap(), b"keep");
}

#[tokio::test]
async fn shutdown_stops_accepting_and_leaves_the_socket_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("proxy.sock");
    let listener = bind_unix(&path).unwrap();
    let (tx, rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        serve_proxy(
            listener,
            ProxyConfig {
                header_timeout: Duration::from_millis(200),
                dial: safe_dial(),
                local_nets: empty_local_nets(),
                ..ProxyConfig::default()
            },
            async move {
                let _ = rx.await;
            },
        )
        .await;
    });
    let probe = connect_unix(&path).await;
    drop(probe);
    let _ = tx.send(());
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("proxy did not stop")
        .unwrap();
    assert!(path.exists(), "the caller removes the socket file");
    assert!(UnixStream::connect(&path).await.is_err());
}

#[tokio::test]
async fn bridge_relays_bytes_both_ways() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("bridge.sock");
    let unix = UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = unix.accept().await.unwrap();
        let mut buf = [0u8; 4];
        stream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        stream.write_all(b"pong").await.unwrap();
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = oneshot::channel();
    let path = sock.clone();
    tokio::spawn(async move {
        serve_bridge(listener, path, BridgeConfig::default(), async move {
            let _ = rx.await;
        })
        .await;
    });

    let mut tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    tcp.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(2), tcp.read_exact(&mut buf))
        .await
        .expect("bridge timed out")
        .unwrap();
    assert_eq!(&buf, b"pong");
    let _ = tx.send(());
}

#[tokio::test]
async fn bridge_drops_connections_past_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("bridge.sock");
    let unix = UnixListener::bind(&sock).unwrap();
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let (mut stream, _) = unix.accept().await.unwrap();
        let mut buf = [0u8; 1];
        stream.read_exact(&mut buf).await.unwrap();
        let _ = tx.send(buf[0]);
        let _ = stream.read(&mut [0u8; 8]).await;
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        serve_bridge(
            listener,
            sock,
            BridgeConfig {
                max_connections: 1,
                ..BridgeConfig::default()
            },
            std::future::pending::<()>(),
        )
        .await;
    });

    let mut first = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    first.write_all(b"A").await.unwrap();
    let got = tokio::time::timeout(Duration::from_secs(2), rx)
        .await
        .expect("the first connection did not arrive")
        .unwrap();
    assert_eq!(got, b'A');

    let mut second = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut buf = [0u8; 4];
    let n = tokio::time::timeout(Duration::from_secs(1), second.read(&mut buf))
        .await
        .expect("the extra connection was held open");
    assert_eq!(n.unwrap(), 0);
}

#[tokio::test]
async fn bridge_closes_when_the_unix_socket_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("missing.sock");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        serve_bridge(
            listener,
            sock,
            BridgeConfig {
                dial_timeout: Duration::from_millis(200),
                ..BridgeConfig::default()
            },
            std::future::pending::<()>(),
        )
        .await;
    });
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    tcp.write_all(b"x").await.unwrap();
    let mut buf = [0u8; 4];
    // 未読のバイトを残したまま閉じると、RST（Connection reset）になる。EOF でも、切れていればよい。
    let n = tokio::time::timeout(Duration::from_secs(2), tcp.read(&mut buf))
        .await
        .expect("the bridge kept a dead connection open");
    match n {
        Ok(0) => {}
        Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
        other => panic!("expected the connection to close, got {other:?}"),
    }
}

#[test]
fn net_bridge_rejects_bad_arguments() {
    let bin = env!("CARGO_BIN_EXE_toboe");
    let cases = [
        (
            vec!["net-bridge", "--listen", "192.0.2.1:9", "--socket", "x"],
            "loopback",
        ),
        (
            vec!["net-bridge", "--listen", "127.0.0.1:9"],
            "--socket is required",
        ),
        (vec!["net-bridge", "--nope"], "unknown argument"),
    ];
    for (args, needle) in cases {
        let out = Command::new(bin).args(&args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(err.contains(needle), "{args:?}: {err}");
        assert!(err.contains("usage:"), "{args:?}: {err}");
    }
}

#[tokio::test]
async fn relay_keeps_a_one_way_stream_past_the_idle_timeout() {
    let (client, mut client_peer) = tokio::io::duplex(1024);
    let (upstream, mut upstream_peer) = tokio::io::duplex(1024);
    let finished = tokio::spawn(async move {
        relay(client, upstream, Duration::from_millis(300)).await;
    });
    let reader = tokio::spawn(async move {
        let mut got = Vec::new();
        let mut buf = [0u8; 16];
        loop {
            match client_peer.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => got.extend_from_slice(&buf[..n]),
            }
        }
        got
    });
    for _ in 0..30 {
        upstream_peer.write_all(&[1, 2, 3, 4]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(upstream_peer);
    let got = tokio::time::timeout(Duration::from_secs(2), reader)
        .await
        .expect("the one-way stream did not finish")
        .unwrap();
    assert_eq!(
        got.len(),
        120,
        "received {} of 120 bytes; the one-way stream was cut",
        got.len()
    );
    tokio::time::timeout(Duration::from_secs(2), finished)
        .await
        .expect("relay did not return")
        .unwrap();
}

#[tokio::test]
async fn relay_keeps_a_one_way_stream_after_the_other_side_closes() {
    let (client, mut client_peer) = tokio::io::duplex(1024);
    let (upstream, mut upstream_peer) = tokio::io::duplex(1024);
    let finished = tokio::spawn(async move {
        relay(client, upstream, Duration::from_millis(300)).await;
    });
    client_peer.shutdown().await.unwrap();
    let reader = tokio::spawn(async move {
        let mut got = Vec::new();
        let mut buf = [0u8; 16];
        loop {
            match client_peer.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => got.extend_from_slice(&buf[..n]),
            }
        }
        got
    });
    for _ in 0..30 {
        upstream_peer.write_all(&[1, 2, 3, 4]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(upstream_peer);
    let got = tokio::time::timeout(Duration::from_secs(2), reader)
        .await
        .expect("the stream after the half-close did not finish")
        .unwrap();
    assert_eq!(
        got.len(),
        120,
        "received {} of 120 bytes after the other side closed",
        got.len()
    );
    tokio::time::timeout(Duration::from_secs(2), finished)
        .await
        .expect("relay did not return")
        .unwrap();
}

#[tokio::test]
async fn relay_ends_when_the_peer_never_reads() {
    let (a, mut a_peer) = tokio::io::duplex(1024);
    let (b, _b_peer) = tokio::io::duplex(1024);
    let finished = tokio::spawn(async move {
        relay(a, b, Duration::from_millis(300)).await;
    });
    let writer = tokio::spawn(async move {
        let chunk = vec![0u8; 64 * 1024];
        while a_peer.write_all(&chunk).await.is_ok() {}
    });
    tokio::time::timeout(Duration::from_secs(3), finished)
        .await
        .expect("relay is stuck in write_all")
        .unwrap();
    writer.abort();
}

/// 片方の読み取りはすぐ失敗し、もう片方の読み取りは戻ってこない。
struct End {
    fail_read: bool,
}

impl AsyncRead for End {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.fail_read {
            Poll::Ready(Err(io::Error::new(io::ErrorKind::ConnectionReset, "reset")))
        } else {
            Poll::Pending
        }
    }
}

impl AsyncWrite for End {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Pending
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Pending
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Pending
    }
}

/// 1 バイトだけ読んで、そのあとの読み書きは戻ってこない。
struct ChunkThenStuck {
    sent: bool,
}

impl AsyncRead for ChunkThenStuck {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.sent {
            this.sent = true;
            buf.put_slice(&[1]);
            Poll::Ready(Ok(()))
        } else {
            Poll::Pending
        }
    }
}

impl AsyncWrite for ChunkThenStuck {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Pending
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Pending
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Pending
    }
}

#[tokio::test]
async fn relay_write_times_out_when_both_directions_block() {
    tokio::time::timeout(
        Duration::from_secs(3),
        relay(
            ChunkThenStuck { sent: false },
            ChunkThenStuck { sent: false },
            Duration::from_millis(300),
        ),
    )
    .await
    .expect("relay is stuck in write_all");
}

#[tokio::test]
async fn relay_closes_the_other_direction_when_one_side_errors() {
    tokio::time::timeout(
        Duration::from_secs(2),
        relay(
            End { fail_read: true },
            End { fail_read: false },
            Duration::from_secs(30),
        ),
    )
    .await
    .expect("relay did not close the other direction");
}

#[tokio::test]
async fn on_link_prefix_is_rejected_without_connecting() {
    let dialled = Arc::new(AtomicBool::new(false));
    let dialled_in_dial = Arc::clone(&dialled);
    let mut nets = LocalNets::empty();
    nets.include(
        "203.0.113.10".parse().unwrap(),
        Some("255.255.255.0".parse().unwrap()),
    );
    nets.include(
        "2001:db8:9::1".parse().unwrap(),
        Some("ffff:ffff:ffff:ffff::".parse().unwrap()),
    );
    let running = Running::start(ProxyConfig {
        resolver: Arc::new(|host: &str, port: u16| {
            let host = host.to_string();
            Box::pin(async move {
                let ip = match host.as_str() {
                    "v4.on-link.test" => "203.0.113.50".parse().unwrap(),
                    "v6.on-link.test" => "2001:db8:9::20".parse().unwrap(),
                    _ => "8.8.8.8".parse().unwrap(),
                };
                Ok(vec![SocketAddr::new(ip, port)])
            })
        }),
        dial: dial_fn(move |addr| {
            dialled_in_dial.store(true, Ordering::SeqCst);
            async move {
                if !addr.ip().is_loopback() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "test dial blocked a non-loopback address",
                    ));
                }
                TcpStream::connect(addr).await
            }
        }),
        local_nets: Arc::new(move || Some(nets.clone())),
        connect_timeout: Duration::from_secs(2),
        ..ProxyConfig::default()
    })
    .await;

    for authority in ["v4.on-link.test:443", "v6.on-link.test:443"] {
        let mut client = connect_unix(&running.path).await;
        client
            .write_all(connect_req(authority).as_bytes())
            .await
            .unwrap();
        let head = read_head(&mut client).await;
        assert!(head.starts_with("HTTP/1.1 403 "), "{authority} -> {head}");
    }
    assert!(
        !dialled.load(Ordering::SeqCst),
        "dialled an on-link address"
    );
}

#[tokio::test]
async fn missing_local_nets_are_rejected_with_503() {
    let dialled = Arc::new(AtomicBool::new(false));
    let dialled_in_dial = Arc::clone(&dialled);
    let resolved = Arc::new(AtomicBool::new(false));
    let running = Running::start(ProxyConfig {
        resolver: resolve_marked(
            Arc::clone(&resolved),
            vec!["203.0.113.50:443".parse().unwrap()],
        ),
        dial: dial_fn(move |_addr| {
            dialled_in_dial.store(true, Ordering::SeqCst);
            async move {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "test dial should not run",
                ))
            }
        }),
        local_nets: Arc::new(|| None),
        connect_timeout: Duration::from_secs(2),
        ..ProxyConfig::default()
    })
    .await;
    let mut client = connect_unix(&running.path).await;
    client
        .write_all(connect_req("outside.example:443").as_bytes())
        .await
        .unwrap();
    let head = read_head(&mut client).await;
    assert!(head.starts_with("HTTP/1.1 503 "), "{head}");
    assert!(
        !resolved.load(Ordering::SeqCst),
        "resolved while the interface list was missing"
    );
    assert!(
        !dialled.load(Ordering::SeqCst),
        "dialled while the interface list was missing"
    );
}

#[tokio::test]
async fn smtp_port_is_rejected_without_resolving() {
    let resolved = Arc::new(AtomicBool::new(false));
    let running = Running::start(ProxyConfig {
        resolver: resolve_marked(Arc::clone(&resolved), vec!["1.2.3.4:25".parse().unwrap()]),
        dial: safe_dial(),
        local_nets: empty_local_nets(),
        ..ProxyConfig::default()
    })
    .await;
    let mut client = connect_unix(&running.path).await;
    client
        .write_all(connect_req("mail.example:25").as_bytes())
        .await
        .unwrap();
    let head = read_head(&mut client).await;
    assert!(head.starts_with("HTTP/1.1 403 "), "{head}");
    assert!(!resolved.load(Ordering::SeqCst), "port 25 was resolved");
}

#[tokio::test]
async fn unusual_ip_literals_are_rejected_after_resolution() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicBool::new(false));
    let accepted_in_task = Arc::clone(&accepted);
    tokio::spawn(async move {
        if listener.accept().await.is_ok() {
            accepted_in_task.store(true, Ordering::SeqCst);
        }
    });
    let dialled = Arc::new(AtomicBool::new(false));
    let dialled_in_dial = Arc::clone(&dialled);
    let running = Running::start(ProxyConfig {
        connect_timeout: Duration::from_secs(2),
        dial: dial_fn(move |addr| {
            dialled_in_dial.store(true, Ordering::SeqCst);
            async move {
                if !addr.ip().is_loopback() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "test dial blocked a non-loopback address",
                    ));
                }
                TcpStream::connect(addr).await
            }
        }),
        local_nets: empty_local_nets(),
        ..ProxyConfig::default()
    })
    .await;

    for host in [
        "2130706433",
        "127.1",
        "0177.0.0.1",
        "0x7f.1",
        "0x7f000001",
        "0",
        "0x0a.1",
    ] {
        let mut client = connect_unix(&running.path).await;
        let authority = format!("{host}:{port}");
        client
            .write_all(connect_req(&authority).as_bytes())
            .await
            .unwrap();
        let head = read_head(&mut client).await;
        assert!(
            head.starts_with("HTTP/1.1 403 "),
            "{host} should be rejected after resolution, got {head}"
        );
    }
    assert!(
        !accepted.load(Ordering::SeqCst),
        "a literal connected to the local listener"
    );
    assert!(!dialled.load(Ordering::SeqCst), "a literal was dialled");
}

// ---- 許可したポートへの転送（#69） ----

/// 転送の既定の上限。DB の接続プールと長いクエリを切らないよう、無通信はプロキシより長い。
#[tokio::test]
async fn the_forward_limits_are_128_connections_and_one_hour() {
    assert_eq!(forward_limit().available_permits(), 128);
    assert_eq!(FORWARD_IDLE_TIMEOUT, Duration::from_secs(3600));
    assert_eq!(BridgeConfig::forward().idle_timeout, FORWARD_IDLE_TIMEOUT);
}

/// つないだら `hi` を送り、相手が閉じるまで掴んでおくサーバ。
async fn greeter() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            tokio::spawn(async move {
                let _ = s.write_all(b"hi").await;
                let _ = s.read(&mut [0u8; 8]).await;
            });
        }
    });
    port
}

/// 2 秒以内に届いた分（`None` は、閉じられた）。
async fn next(s: &mut UnixStream) -> Option<Vec<u8>> {
    let mut buf = [0u8; 8];
    let n = tokio::time::timeout(Duration::from_secs(2), s.read(&mut buf))
        .await
        .expect("neither data nor the end came in time")
        .unwrap_or(0);
    (n > 0).then(|| buf[..n].to_vec())
}

/// 同時接続の上限は、セッションのすべてのポートで共有する。超えた接続は、すぐに閉じる。空けば、またつながる。
#[tokio::test]
async fn the_forward_limit_is_shared_by_the_ports() {
    let dir = tempfile::tempdir().unwrap();
    let limit = Arc::new(tokio::sync::Semaphore::new(1));
    let (a, b) = (dir.path().join("a.sock"), dir.path().join("b.sock"));
    for path in [&a, &b] {
        tokio::spawn(serve_forward(
            bind_unix(path).unwrap(),
            greeter().await,
            limit.clone(),
            Duration::from_secs(30),
        ));
    }
    let mut first = connect_unix(&a).await;
    assert_eq!(next(&mut first).await.as_deref(), Some(&b"hi"[..]));
    let mut second = connect_unix(&b).await;
    assert_eq!(next(&mut second).await, None, "over the limit");
    drop(first);
    for _ in 0..100 {
        if limit.available_permits() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut third = connect_unix(&b).await;
    assert_eq!(next(&mut third).await.as_deref(), Some(&b"hi"[..]));
}

#[tokio::test]
async fn an_idle_forward_is_closed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.sock");
    tokio::spawn(serve_forward(
        bind_unix(&path).unwrap(),
        greeter().await,
        forward_limit(),
        Duration::from_millis(200),
    ));
    let mut s = connect_unix(&path).await;
    assert_eq!(next(&mut s).await.as_deref(), Some(&b"hi"[..]));
    assert_eq!(next(&mut s).await, None, "closed after the idle timeout");
}
