//! サンドボックスのネットワーク（#43）：実際の `bwrap --unshare-net` の中から、外への口を確かめる。
//!
//! 外部のネットワークには出ない。プロキシの判定・名前解決は差し替え、ホストのループバックの待ち受けを「外」に見立てる。
//! `bwrap` か `python3` が動かない環境では、飛ばす。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use toboe::config::Sandbox;
use toboe::runtime::net_proxy::{LocalNets, ProxyConfig};
use toboe::runtime::net_session::NetSession;
use toboe::runtime::sandbox::{AutoHidden, Ctx, HostLaunch, NetAttach, wrap_host_with};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn usable() -> bool {
    if toboe::runtime::sandbox::self_test().is_err() {
        eprintln!("skipped: bwrap does not work here");
        return false;
    }
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipped: python3 not found");
        return false;
    }
    true
}

/// `/tmp` は、サンドボックスの中で空になるので、`target/` の下に作る。
fn base_dir() -> tempfile::TempDir {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/it");
    std::fs::create_dir_all(&root).unwrap();
    tempfile::Builder::new()
        .prefix("net")
        .tempdir_in(root)
        .unwrap()
}

struct Fx {
    _dir: tempfile::TempDir,
    ws: PathBuf,
    base: PathBuf,
}

fn fx() -> Fx {
    let dir = base_dir();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    Fx {
        base: root.join("net"),
        ws,
        _dir: dir,
    }
}

/// 実際の `toboe` を、中継に使う。
fn launch(fx: &Fx, net: &NetSession, script: &str) -> HostLaunch {
    let ctx = Ctx {
        runtime_dir: fx.base.join("no-runtime"),
        home: fx.base.join("no-home"),
        server_env: vec![("PATH".into(), "/usr/bin:/bin".into())],
        auto: AutoHidden::default(),
        net: NetAttach {
            dir: net.dir().to_path_buf(),
            exe: PathBuf::from(env!("CARGO_BIN_EXE_toboe")),
            forward_ports: net.forward_ports().to_vec(),
        },
    };
    let sandbox = Sandbox {
        hide: vec![],
        home: None,
        share: vec![],
        share_ro: vec![],
    };
    wrap_host_with(
        &sandbox,
        &fx.ws,
        &[],
        "python3",
        &["-c".into(), script.into()],
        &Default::default(),
        &ctx,
    )
    .unwrap()
}

async fn run(l: HostLaunch) -> (Option<i32>, String, String) {
    tokio::task::spawn_blocking(move || {
        let out = l.command().output().unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    })
    .await
    .unwrap()
}

/// 判定を、ループバックを通す形に差し替えたプロキシ（ホストのループバックの待ち受けを、「外」に見立てる）。
fn open_proxy() -> ProxyConfig {
    ProxyConfig {
        is_allowed: Arc::new(|_| true),
        local_nets: Arc::new(|| Some(LocalNets::empty())),
        ..ProxyConfig::default()
    }
}

/// エコーする、テスト用のサーバ。
async fn echo_server() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 256];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    addr
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sandbox_cannot_reach_abstract_sockets_or_the_hosts_loopback_or_the_network() {
    if !usable() {
        return;
    }
    use std::os::linux::net::SocketAddrExt;
    let fx = fx();
    // ホストの abstract ソケットと、ホストの 127.0.0.1 の待ち受け
    let name = format!("toboe-test-{}", std::process::id());
    let abstract_addr =
        std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
    let _abstract = std::os::unix::net::UnixListener::bind_addr(&abstract_addr).unwrap();
    let local = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = local.local_addr().unwrap().port();
    let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let a2 = accepted.clone();
    tokio::spawn(async move {
        while local.accept().await.is_ok() {
            a2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    let script = format!(
        r#"
import socket
def attempt(name, make):
    try:
        s = make()
        s.close()
        print(name + "=reached")
    except OSError as e:
        print(name + "=blocked")
def abstract():
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(3)
    s.connect("\0{name}")
    return s
def loopback():
    return socket.create_connection(("127.0.0.1", {port}), timeout=3)
def outside():
    return socket.create_connection(("192.0.2.1", 80), timeout=3)
attempt("abstract", abstract)
attempt("loopback", loopback)
attempt("outside", outside)
"#
    );
    // 前提：ホストからは、どれも届く
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_ok());
    assert!(std::os::unix::net::UnixStream::connect_addr(&abstract_addr).is_ok());
    // 前提の確認の接続が、数えられるのを待ってから、数える
    tokio::time::sleep(Duration::from_millis(200)).await;
    let before = accepted.load(std::sync::atomic::Ordering::SeqCst);
    let net = NetSession::start(&fx.base, open_proxy()).unwrap();
    let (code, out, err) = run(launch(&fx, &net, &script)).await;
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out, "abstract=blocked\nloopback=blocked\noutside=blocked\n");
    // ホストの待ち受けには、1 つもつながっていない
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_proxy_environment_is_set_and_the_exit_code_is_the_agents() {
    if !usable() {
        return;
    }
    let fx = fx();
    let net = NetSession::start(&fx.base, open_proxy()).unwrap();
    let script = r#"
import os, sys
for k in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "NO_PROXY", "no_proxy"]:
    print(k + "=" + os.environ.get(k, "unset"))
sys.exit(7)
"#;
    let (code, out, err) = run(launch(&fx, &net, script)).await;
    // 中継は、エージェントが終われば、終わる（コマンドが戻る）。終了コードは、エージェントのもの
    assert_eq!(code, Some(7), "{err}");
    let proxy = "http://127.0.0.1:3128";
    assert_eq!(
        out,
        format!(
            "HTTPS_PROXY={proxy}\nhttps_proxy={proxy}\nHTTP_PROXY={proxy}\nhttp_proxy={proxy}\n\
             NO_PROXY=localhost,127.0.0.1,::1\nno_proxy=localhost,127.0.0.1,::1\n"
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_only_way_out_is_the_session_proxy_through_the_bridge() {
    if !usable() {
        return;
    }
    let fx = fx();
    let echo = echo_server().await;
    // 名前は何でもよい。「外」は、ホストのループバックのエコーサーバ
    let cfg = ProxyConfig {
        resolver: Arc::new(move |_host, _port| Box::pin(async move { Ok(vec![echo]) })),
        ..open_proxy()
    };
    let net = NetSession::start(&fx.base, cfg).unwrap();
    let script = r#"
import os, socket, urllib.parse
p = urllib.parse.urlparse(os.environ["HTTPS_PROXY"])
s = socket.create_connection((p.hostname, p.port), timeout=5)
s.sendall(b"CONNECT outside.test:443 HTTP/1.1\r\nHost: outside.test:443\r\n\r\n")
buf = b""
while b"\r\n\r\n" not in buf:
    buf += s.recv(1024)
print(buf.split(b"\r\n")[0].decode())
s.sendall(b"ping")
print(s.recv(4).decode())
# 平文の HTTP は、拒否される
t = socket.create_connection((p.hostname, p.port), timeout=5)
t.sendall(b"GET http://outside.test/ HTTP/1.1\r\nHost: outside.test\r\n\r\n")
print(t.recv(1024).split(b"\r\n")[0].decode())
"#;
    let (code, out, err) = run(launch(&fx, &net, script)).await;
    assert_eq!(code, Some(0), "{err}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], "HTTP/1.1 200 Connection Established", "{out}");
    assert_eq!(lines[1], "ping");
    assert!(lines[2].starts_with("HTTP/1.1 405"), "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_default_proxy_refuses_the_hosts_loopback_even_through_the_bridge() {
    if !usable() {
        return;
    }
    let fx = fx();
    let echo = echo_server().await;
    // 判定は、既定のまま：ホストの 127.0.0.1 へは、プロキシ経由でも、つながない
    let net = NetSession::start(&fx.base, ProxyConfig::default()).unwrap();
    let script = format!(
        r#"
import os, socket, urllib.parse
p = urllib.parse.urlparse(os.environ["HTTPS_PROXY"])
s = socket.create_connection((p.hostname, p.port), timeout=5)
s.sendall(b"CONNECT 127.0.0.1:{} HTTP/1.1\r\n\r\n")
print(s.recv(1024).split(b"\r\n")[0].decode())
"#,
        echo.port()
    );
    let (code, out, err) = run(launch(&fx, &net, &script)).await;
    assert_eq!(code, Some(0), "{err}");
    assert!(out.starts_with("HTTP/1.1 403"), "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_session_stops_the_proxy_and_removes_the_socket() {
    let fx = fx();
    let net = NetSession::start(&fx.base, open_proxy()).unwrap();
    let (dir, socket) = (net.dir().to_path_buf(), net.socket());
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&fx.base), 0o700);
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&socket), 0o600);
    }
    // 動いている：つながる
    assert!(tokio::net::UnixStream::connect(&socket).await.is_ok());
    drop(net);
    assert!(!dir.exists(), "the session directory is removed");
    assert!(!socket.exists());
    // 待ち受けは、止まっている
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(tokio::net::UnixStream::connect(&socket).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_session_has_its_own_directory_and_stale_ones_are_removed_at_startup() {
    let fx = fx();
    let a = NetSession::start(&fx.base, open_proxy()).unwrap();
    let b = NetSession::start(&fx.base, open_proxy()).unwrap();
    assert_ne!(a.dir(), b.dir());
    assert_eq!(a.dir().parent(), b.dir().parent());
    // 前の実行の残り（プロキシは、もうない）は、起動のとき、消す
    let stale = fx.base.join("ses_stale");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("proxy.sock"), "").unwrap();
    assert_eq!(
        toboe::runtime::net_session::remove_stale(&fx.base, &Default::default()),
        3
    );
    assert!(!stale.exists());
    drop((a, b));
    assert_eq!(
        toboe::runtime::net_session::remove_stale(&fx.base, &Default::default()),
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_session_reaches_the_proxy_again_after_toboe_restarts() {
    if !usable() {
        return;
    }
    let fx = fx();
    let echo = echo_server().await;
    let cfg = || ProxyConfig {
        resolver: Arc::new(move |_host, _port| Box::pin(async move { Ok(vec![echo]) })),
        ..open_proxy()
    };
    let net = NetSession::start(&fx.base, cfg()).unwrap();
    let (name, dir) = (net.name(), net.dir().to_path_buf());
    // 中のエージェント：CONNECT をして、合図（ws/ready）を出し、合図（ws/go）を待って、もう一度 CONNECT をする
    let script = r#"
import os, socket, time, urllib.parse
p = urllib.parse.urlparse(os.environ["HTTPS_PROXY"])
def once():
    try:
        s = socket.create_connection((p.hostname, p.port), timeout=5)
        s.sendall(b"CONNECT outside.test:443 HTTP/1.1\r\n\r\n")
        buf = b""
        while b"\r\n\r\n" not in buf:
            chunk = s.recv(1024)
            if not chunk:
                break
            buf += chunk
        if not buf.startswith(b"HTTP/1.1 200"):
            return "refused"
        s.sendall(b"ping")
        return s.recv(4).decode()
    except OSError as e:
        return "error"
print("before=" + once(), flush=True)
open("ready", "w").close()
for _ in range(100):
    if os.path.exists("go"):
        break
    time.sleep(0.1)
print("after=" + once(), flush=True)
"#;
    let launch = launch(&fx, &net, script);
    let agent = tokio::task::spawn_blocking(move || launch.command().output().unwrap());
    for _ in 0..100 {
        if fx.ws.join("ready").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(fx.ws.join("ready").exists(), "the agent started");
    // toboe の再起動：終了では、ディレクトリを残す。次の起動で、同じディレクトリに、ソケットを作り直す
    let inode = |p: &Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap());
    let before = inode(&dir);
    let mut net = net;
    net.persist();
    drop(net);
    assert!(dir.exists(), "the directory stays");
    assert!(
        !dir.join("proxy.sock").exists(),
        "the socket goes with the proxy"
    );
    let net = NetSession::resume(&fx.base, &name, cfg()).unwrap();
    assert_eq!(net.dir(), dir);
    assert_eq!(inode(&dir), before, "the same directory, not a new one");
    std::fs::write(fx.ws.join("go"), "").unwrap();
    let out = agent.await.unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "before=ping\nafter=ping\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    drop(net);
    assert!(!dir.exists(), "the end of the session removes it");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_refuses_names_that_leave_the_base_and_missing_directories() {
    let fx = fx();
    std::fs::create_dir_all(&fx.base).unwrap();
    for bad in ["", ".", "..", "a/b", "/etc", "../x"] {
        assert!(
            NetSession::resume(&fx.base, bad, open_proxy()).is_err(),
            "{bad:?}"
        );
    }
    assert!(NetSession::resume(&fx.base, "ses_none", open_proxy()).is_err());
    // ファイルや、リンクも、ディレクトリとして使わない
    std::fs::write(fx.base.join("file"), "").unwrap();
    assert!(NetSession::resume(&fx.base, "file", open_proxy()).is_err());
    std::os::unix::fs::symlink("/", fx.base.join("link")).unwrap();
    assert!(NetSession::resume(&fx.base, "link", open_proxy()).is_err());
}

/// 起動のときの長さの検査は、実際に bind できる長さと一致する（`sun_path` は 108 バイト、終端の NUL を含む）。
#[tokio::test]
async fn the_socket_path_check_matches_what_bind_accepts() {
    use toboe::runtime::net_session::{check_socket_path_len, socket_path_len};
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    // 長さ n の base（root + "/" + p…）
    let pad = |n: usize| root.join("p".repeat(n - root.as_os_str().len() - 1));
    // base の後ろに付く分（"/" + 名前 + "/proxy.sock"）
    let tail = socket_path_len(&root) - root.as_os_str().len();
    // ぎりぎり収まる base と、1 バイト長い base
    let ok = pad(107 - tail);
    let long = pad(108 - tail);
    assert_eq!(socket_path_len(&ok), 107);
    assert_eq!(socket_path_len(&long), 108);

    assert!(check_socket_path_len(&ok).is_ok());
    let net = NetSession::start(&ok, ProxyConfig::default()).unwrap();
    assert_eq!(net.socket().as_os_str().len(), 107);
    assert!(net.socket().exists());
    drop(net);

    let e = check_socket_path_len(&long).unwrap_err();
    assert!(
        e.contains("108 bytes long") && e.contains("limit of 107"),
        "{e}"
    );
    assert!(
        NetSession::start(&long, ProxyConfig::default()).is_err(),
        "bind really fails there"
    );
}

/// ACP のホストも、ホストのソケットの置き場所が深すぎれば、起動しない。
#[test]
fn the_acp_host_refuses_a_socket_directory_too_deep_for_the_proxy_sockets() {
    let deep = format!("/{}/acp.sock", "d".repeat(80));
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_toboe"))
        .args([
            "acp-host",
            "--socket",
            &deep,
            "--allow",
            "/bin/true",
            "--config",
            "/nonexistent",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("over the limit of 107 bytes"), "{err}");
    assert!(err.contains("use a shorter --socket path"), "{err}");
}

/// 許可したポート（#69）だけが、ホストの同じ番号の待ち受けに届く。CONNECT プロキシの方針は、変わらない。
/// toboe の再起動のあとは、そのときの設定に従う（外したポートは、使えなくなる）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_forwarded_ports_reach_the_hosts_loopback() {
    if !usable() {
        return;
    }
    let fx = fx();
    let (kept, dropped, other) = (
        echo_server().await.port(),
        echo_server().await.port(),
        echo_server().await.port(),
    );
    // 許可したが、ホストでは誰も待ち受けていないポート
    let down = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    };
    // プロキシは、本物の判定（内部のアドレスを拒否する）のまま
    let cfg = |ports: &[u16]| ProxyConfig {
        forward_ports: ports.to_vec(),
        ..ProxyConfig::default()
    };
    let script = format!(
        r#"
import os, socket, time
# IPv6 が使えない環境では、`127.0.0.1` だけになる
try:
    socket.create_server(("::1", 0), family=socket.AF_INET6).close()
    has_v6 = True
except OSError:
    has_v6 = False
def echo(port, host="127.0.0.1"):
    start = time.time()
    try:
        s = socket.create_connection((host, port), timeout=5)
        s.sendall(b"ping")
        got = s.recv(4).decode() or "closed"
    except OSError as e:
        got = "closed" if isinstance(e, ConnectionResetError) else "refused"
    return got if time.time() - start < 3 else "slow"
def show(tag):
    # 誰もいないポートは、テストの間に、ほかのプロセスが使うことがありうるので、「すぐに終わり、応答がない」だけを見る
    none = "none" if echo({down}) not in ("ping", "slow") else "unexpected"
    print(tag, echo({kept}), echo({dropped}), none, echo({other}), flush=True)
    print("v6", echo({kept}, "::1") if has_v6 else "ping", flush=True)
show("before")
s = socket.create_connection(("127.0.0.1", 3128), timeout=5)
s.sendall(b"CONNECT 127.0.0.1:{kept} HTTP/1.1\r\n\r\n")
print("proxy", s.recv(64).split()[1].decode(), flush=True)
open("ready", "w").close()
for _ in range(100):
    if os.path.exists("go"):
        break
    time.sleep(0.1)
show("after")
"#
    );
    let mut net = NetSession::start(&fx.base, cfg(&[kept, dropped, down])).unwrap();
    let (name, dir) = (net.name(), net.dir().to_path_buf());
    for port in [kept, dropped, down] {
        let meta = std::fs::metadata(dir.join(format!("{port}.sock"))).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::mode(&meta.permissions());
        assert_eq!(mode & 0o777, 0o600);
    }
    let launch = launch(&fx, &net, &script);
    let agent = tokio::task::spawn_blocking(move || launch.command().output().unwrap());
    for _ in 0..200 {
        if fx.ws.join("ready").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // 再起動。設定から 1 つ外した。異常終了で残ったソケットも、片付ける
    net.persist();
    drop(net);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    drop(std::os::unix::net::UnixListener::bind(dir.join(format!("{dropped}.sock"))).unwrap());
    let net = NetSession::resume(&fx.base, &name, cfg(&[kept, down])).unwrap();
    assert!(!dir.join(format!("{dropped}.sock")).exists());
    std::fs::write(fx.ws.join("go"), "").unwrap();
    let out = agent.await.unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "before ping ping none refused\nv6 ping\nproxy 403\nafter ping closed none refused\nv6 ping\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    drop(net);
    assert!(!dir.exists(), "the end of the session removes the sockets");
}
