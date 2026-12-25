//! サンドボックス向けの HTTP CONNECT プロキシと、TCP から Unix ソケットへの中継（#43 の 1 段目）。
//!
//! ホスト側で Unix ソケット（`0600`）を待ち受け、`CONNECT` だけを通す。サンドボックスの中では
//! `toboe net-bridge` が `127.0.0.1:<port>` を待ち受け、そのソケットへ中継する。
//! `sandbox.rs` への組み込み（`--unshare-net`、ソケットの bind、`HTTPS_PROXY`）は、このモジュールの外。
//!
//! 呼び出し側が、終了後にソケットファイルを消す（ここは消さない。次の起動が、ソケットだけを置き換える）。
//!
//! 安全：
//! - `CONNECT` 以外（平文の HTTP）は拒否する
//! - 宛先のドメインは制限しない。名前解決の結果のどれか 1 つでも内部アドレスなら、全部拒否する。
//!   IP リテラルも同じ判定にかける。変則的な IP の書き方は、名前解決のあとで同じ判定にかける
//! - 宛先のポート 25（SMTP）は拒否する
//! - このホストのインターフェースのアドレスと、その on-link のプレフィックスも拒否する。
//!   NAT64、6to4、IPv4 互換、IPv4 変換、IPv4 射影に埋め込まれた IPv4 も同じ判定にかける。
//!   ルータの先の LAN など、このホストに on-link でない範囲は拒否できない（既知の制限）。
//!   インターフェースの一覧が一度も取れないときは、その接続を拒否する
//! - 接続には、判定に使った解決済みアドレスをそのまま使う（名前を引き直さない。DNS rebinding 対策）
//! - ヘッダの読み取り、名前解決、接続、無通信、同時接続数に上限がある。
//!   トンネルの書き込みにも無通信の上限を掛ける。読み取りの待ちが切れても、
//!   反対の向きでデータが流れていれば続ける
//! - ログに宛先のホスト名・IP・URL を出さない（結果と、拒否の理由の種類、件数だけ）

use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::sync::{Semaphore, watch};

const MAX_HEADER_BYTES: usize = 8192;
const DEFAULT_MAX_CONNECTIONS: usize = 128;
const DEFAULT_HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
const DEFAULT_BRIDGE_MAX_CONNECTIONS: usize = 256;
const DEFAULT_BRIDGE_DIAL_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_RETRY: Duration = Duration::from_millis(100);
/// 許可したポートへの転送（#69）の、無通信の上限。DB の接続プールや、長いクエリを切らないよう、プロキシより長くする。
pub const FORWARD_IDLE_TIMEOUT: Duration = Duration::from_secs(3600);
const LOCAL_NETS_TTL: Duration = Duration::from_secs(1);
/// 書き込み側の `shutdown` が、相手の読み取り待ちで止まらないようにする上限。
const SHUTDOWN_CAP: Duration = Duration::from_millis(200);
const SMTP_PORT: u16 = 25;

const STATUS_BAD_REQUEST: &[u8] = b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n";
const STATUS_FORBIDDEN: &[u8] = b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n";
const STATUS_METHOD_NOT_ALLOWED: &[u8] =
    b"HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\n\r\n";
const STATUS_REQUEST_TIMEOUT: &[u8] = b"HTTP/1.1 408 Request Timeout\r\nConnection: close\r\n\r\n";
const STATUS_BAD_GATEWAY: &[u8] = b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n";
const STATUS_UNAVAILABLE: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n";
const STATUS_GATEWAY_TIMEOUT: &[u8] = b"HTTP/1.1 504 Gateway Timeout\r\nConnection: close\r\n\r\n";
const STATUS_ESTABLISHED: &[u8] = b"HTTP/1.1 200 Connection Established\r\n\r\n";

pub type AllowFn = Arc<dyn Fn(SocketAddr) -> bool + Send + Sync>;
pub type ResolveFn = Arc<
    dyn Fn(&str, u16) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send>>
        + Send
        + Sync,
>;
/// 解決済みのアドレスへ接続する。テストは、ここを差し替えて外部へ出さない。
pub type DialFn = Arc<
    dyn Fn(SocketAddr) -> Pin<Box<dyn Future<Output = io::Result<TcpStream>> + Send>> + Send + Sync,
>;
/// このホストのアドレスと on-link の範囲。`None` は、一覧が一度も取れていないこと。
/// テストは空の一覧に差し替える。
pub type LocalNetsFn = Arc<dyn Fn() -> Option<LocalNets> + Send + Sync>;

/// プロキシの設定。テストでは `is_allowed` / `resolver` / `dial` / `local_nets` を差し替え、
/// ローカルの待ち受けを「外」に見立てる。
#[derive(Clone)]
pub struct ProxyConfig {
    pub max_connections: usize,
    /// `CONNECT` のヘッダを読み終わるまでの上限。
    pub header_timeout: Duration,
    /// 名前解決と、解決済みアドレスへの接続（全部合わせた予算）の上限。
    pub connect_timeout: Duration,
    /// トンネルが、どちらの向きにもデータを流さなかったときの上限。
    pub idle_timeout: Duration,
    pub is_allowed: AllowFn,
    pub resolver: ResolveFn,
    pub dial: DialFn,
    pub local_nets: LocalNetsFn,
    /// `CONNECT` とは別に、ホストの `127.0.0.1` へ通すポート（#69）。プロファイルの `forward_ports`。既定は空。
    pub forward_ports: Vec<u16>,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            max_connections: DEFAULT_MAX_CONNECTIONS,
            header_timeout: DEFAULT_HEADER_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            is_allowed: Arc::new(|addr| !is_internal_ip(addr.ip())),
            resolver: Arc::new(resolve_default),
            dial: Arc::new(dial_default),
            local_nets: default_local_nets(),
            forward_ports: Vec::new(),
        }
    }
}

fn resolve_default(
    host: &str,
    port: u16,
) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send>> {
    let target = (host.to_string(), port);
    Box::pin(async move {
        let addrs = tokio::net::lookup_host(target).await?;
        Ok(addrs.collect())
    })
}

fn dial_default(addr: SocketAddr) -> Pin<Box<dyn Future<Output = io::Result<TcpStream>> + Send>> {
    Box::pin(async move {
        let stream = TcpStream::connect(addr).await?;
        let _ = stream.set_nodelay(true);
        Ok(stream)
    })
}

/// このホストのインターフェースのアドレスと、その on-link の範囲。
///
/// プレフィックスはアドレスとネットマスクから求める。マスクが 0 のときは、そのアドレスだけを
/// 拒否する（インターネット全体は拒否しない）。一覧は接続のたびに取り、短い間だけ使い回す。
#[derive(Clone, Debug, Default)]
pub struct LocalNets {
    v4_addrs: Vec<Ipv4Addr>,
    v4_prefixes: Vec<(u32, u32)>,
    v6_addrs: Vec<Ipv6Addr>,
    v6_prefixes: Vec<(u128, u128)>,
}

impl LocalNets {
    pub fn empty() -> Self {
        Self::default()
    }

    /// `addr` を拒否対象に足す。`mask` が 0 でなければ、同じリンクの範囲も足す。
    pub fn include(&mut self, addr: IpAddr, mask: Option<IpAddr>) {
        match addr {
            IpAddr::V4(v4) => {
                self.v4_addrs.push(v4);
                if let Some(IpAddr::V4(m)) = mask {
                    let bits = u32::from(m);
                    if bits != 0 {
                        self.v4_prefixes.push((u32::from(v4), bits));
                    }
                }
            }
            IpAddr::V6(v6) => {
                self.v6_addrs.push(v6);
                if let Some(IpAddr::V6(m)) = mask {
                    let bits = u128::from(m);
                    if bits != 0 {
                        self.v6_prefixes.push((u128::from(v6), bits));
                    }
                }
            }
        }
    }

    pub fn blocks(&self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => self.blocks_v4(v4),
            IpAddr::V6(v6) => {
                if embedded_v4(v6).is_some_and(|v4| self.blocks_v4(v4)) {
                    return true;
                }
                self.blocks_v6(v6)
            }
        }
    }

    fn blocks_v4(&self, ip: Ipv4Addr) -> bool {
        if self.v4_addrs.contains(&ip) {
            return true;
        }
        let n = u32::from(ip);
        self.v4_prefixes
            .iter()
            .any(|(addr, mask)| *mask != 0 && (n & mask) == (addr & mask))
    }

    fn blocks_v6(&self, ip: Ipv6Addr) -> bool {
        if self.v6_addrs.contains(&ip) {
            return true;
        }
        let n = u128::from(ip);
        self.v6_prefixes
            .iter()
            .any(|(addr, mask)| *mask != 0 && (n & mask) == (addr & mask))
    }
}

/// `getifaddrs` で、このホストのアドレスと on-link の範囲を読む。
pub fn read_local_nets() -> io::Result<LocalNets> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: 成功時の `head` は `freeifaddrs` が解放する。失敗時は書き込まれない。
    let rc = unsafe { libc::getifaddrs(&mut head) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let _guard = IfAddrList(head);
    let mut nets = LocalNets::empty();
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: `cur` は `getifaddrs` のリストの要素で、`_guard` がまだ解放していない。
        let ifa = unsafe { &*cur };
        if let Some(addr) = sockaddr_ip(ifa.ifa_addr) {
            nets.include(addr, sockaddr_ip(ifa.ifa_netmask));
            let point_to_point = ifa.ifa_flags & (libc::IFF_POINTOPOINT as libc::c_uint) != 0;
            if point_to_point {
                // ポイントツーポイントでは、相手のアドレスが `ifa_ifu` に入る。
                if let Some(peer) = sockaddr_ip(ifa.ifa_ifu) {
                    nets.include(peer, None);
                }
            }
        }
        cur = ifa.ifa_next;
    }
    Ok(nets)
}

struct IfAddrList(*mut libc::ifaddrs);

impl Drop for IfAddrList {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: ポインタは `getifaddrs` が返したもので、ここで一度だけ解放する。
            unsafe { libc::freeifaddrs(self.0) }
        }
    }
}

fn sockaddr_ip(sa: *const libc::sockaddr) -> Option<IpAddr> {
    if sa.is_null() {
        return None;
    }
    // SAFETY: `getifaddrs` の `sockaddr` は、ファミリに合った大きさで並んでいる。
    unsafe {
        match (*sa).sa_family as i32 {
            libc::AF_INET => {
                let v4 = &*(sa.cast::<libc::sockaddr_in>());
                Some(IpAddr::V4(Ipv4Addr::from(v4.sin_addr.s_addr.to_ne_bytes())))
            }
            libc::AF_INET6 => {
                let v6 = &*(sa.cast::<libc::sockaddr_in6>());
                Some(IpAddr::V6(Ipv6Addr::from(v6.sin6_addr.s6_addr)))
            }
            _ => None,
        }
    }
}

struct LocalNetCache {
    fetch: Arc<dyn Fn() -> io::Result<LocalNets> + Send + Sync>,
    inner: Mutex<LocalNetCacheInner>,
}

struct LocalNetCacheInner {
    refreshed: Option<Instant>,
    nets: LocalNets,
}

impl LocalNetCache {
    fn new(fetch: Arc<dyn Fn() -> io::Result<LocalNets> + Send + Sync>) -> Self {
        Self {
            fetch,
            inner: Mutex::new(LocalNetCacheInner {
                refreshed: None,
                nets: LocalNets::empty(),
            }),
        }
    }

    /// 一覧。一度も取れていなければ `None`。失敗しても `refreshed` は進めない。
    fn get(&self) -> Option<LocalNets> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = guard.refreshed
            && at.elapsed() < LOCAL_NETS_TTL
        {
            return Some(guard.nets.clone());
        }
        match (self.fetch)() {
            Ok(nets) => {
                guard.refreshed = Some(Instant::now());
                guard.nets = nets.clone();
                Some(nets)
            }
            Err(_) => {
                tracing::warn!(
                    reason = "local_nets_unavailable",
                    "net proxy could not list interfaces"
                );
                // 一度でも取れていれば、前回の一覧を使う。取れていなければ拒否する。
                guard.refreshed.map(|_| guard.nets.clone())
            }
        }
    }
}

fn default_local_nets() -> LocalNetsFn {
    let cache = Arc::new(LocalNetCache::new(Arc::new(read_local_nets)));
    Arc::new(move || cache.get())
}

/// 中継（`toboe net-bridge`）の設定。
#[derive(Clone, Copy)]
pub struct BridgeConfig {
    pub max_connections: usize,
    pub idle_timeout: Duration,
    /// Unix ソケットへつなぐまでの上限。
    pub dial_timeout: Duration,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            max_connections: DEFAULT_BRIDGE_MAX_CONNECTIONS,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            dial_timeout: DEFAULT_BRIDGE_DIAL_TIMEOUT,
        }
    }
}

impl BridgeConfig {
    /// 許可したポートへの転送（#69）の、中の側の設定。
    pub fn forward() -> Self {
        Self {
            idle_timeout: FORWARD_IDLE_TIMEOUT,
            ..Self::default()
        }
    }
}

/// 内部・予約済みのアドレスか。
///
/// 仕様の範囲（ループバック、プライベート、リンクローカル、CGNAT / tailnet、`0.0.0.0/8`、
/// IPv4 を埋め込んだ IPv6）に加え、そこへ届きうる形も拒否する。マルチキャスト、ブロードキャスト、
/// クラス E、ベンチマーク用、IETF プロトコル割当、廃止された site-local、IPv4 互換・IPv4 変換・
/// 6to4・よく知られた NAT64。`64:ff9b:1::/48`（NAT64 のローカル用）はプレフィックス全体を拒否する。
/// それ以外で、埋め込みの IPv4 が公開アドレスなら、その IPv6 アドレスは拒否しない。
///
/// このホスト自身のアドレスと on-link の範囲は、ここではなく [`LocalNets`] が拒否する。
pub fn is_internal_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_internal_v4(v4),
        IpAddr::V6(v6) => is_internal_v6(v6),
    }
}

fn is_internal_v4(v4: Ipv4Addr) -> bool {
    let [a, b, c, _] = v4.octets();
    a == 0 // 0.0.0.0/8
        || a == 10 // 10.0.0.0/8
        || a == 127 // 127.0.0.0/8
        || (a == 100 && (64..=127).contains(&b)) // 100.64.0.0/10
        || (a == 169 && b == 254) // 169.254.0.0/16
        || (a == 172 && (16..=31).contains(&b)) // 172.16.0.0/12
        || (a == 192 && b == 168) // 192.168.0.0/16
        || (a == 192 && b == 0 && c == 0) // 192.0.0.0/24（IETF、DNS64）
        || (a == 198 && (b == 18 || b == 19)) // 198.18.0.0/15（ベンチマーク）
        || (a & 0xf0) == 0xe0 // 224.0.0.0/4 マルチキャスト
        || (a & 0xf0) == 0xf0 // 240.0.0.0/4
        || v4.is_broadcast() // 255.255.255.255
}

fn is_internal_v6(v6: Ipv6Addr) -> bool {
    if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
        return true;
    }
    let seg = v6.segments();
    // IPv4 射影（::ffff:a.b.c.d）
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_internal_v4(v4);
    }
    // IPv4 互換（::a.b.c.d）。先頭 96 ビットが 0
    if seg[..6] == [0, 0, 0, 0, 0, 0] {
        return is_internal_v4(v4_from(seg[6], seg[7]));
    }
    // IPv4 変換（RFC 2765、::ffff:0:a.b.c.d）。射影（::ffff:a.b.c.d）とは別
    if seg[..4] == [0, 0, 0, 0] && seg[4] == 0xffff && seg[5] == 0 {
        return is_internal_v4(v4_from(seg[6], seg[7]));
    }
    // fc00::/7（ULA）
    if (seg[0] & 0xfe00) == 0xfc00 {
        return true;
    }
    // fe80::/10（リンクローカル）
    if (seg[0] & 0xffc0) == 0xfe80 {
        return true;
    }
    // fec0::/10（site-local、廃止済み）
    if (seg[0] & 0xffc0) == 0xfec0 {
        return true;
    }
    // 64:ff9b::/96（よく知られた NAT64）。下位 32 ビットが IPv4
    if seg[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return is_internal_v4(v4_from(seg[6], seg[7]));
    }
    // 64:ff9b:1::/48（NAT64 のローカル用）。埋め込み位置は下位 32 ビットとは限らない（RFC 6052）。
    if seg[0] == 0x64 && seg[1] == 0xff9b && seg[2] == 1 {
        return true;
    }
    // 2002::/16（6to4）。16 ビット目から 32 ビットが IPv4
    if seg[0] == 0x2002 {
        return is_internal_v4(v4_from(seg[1], seg[2]));
    }
    false
}

fn v4_from(hi: u16, lo: u16) -> Ipv4Addr {
    let [a, b] = hi.to_be_bytes();
    let [c, d] = lo.to_be_bytes();
    Ipv4Addr::new(a, b, c, d)
}

/// IPv6 に埋め込まれた IPv4。射影、互換、変換、よく知られた NAT64、6to4。
fn embedded_v4(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return Some(v4);
    }
    let seg = v6.segments();
    // IPv4 互換（::a.b.c.d）
    if seg[..6] == [0, 0, 0, 0, 0, 0] {
        return Some(v4_from(seg[6], seg[7]));
    }
    // IPv4 変換（::ffff:0:a.b.c.d）
    if seg[..4] == [0, 0, 0, 0] && seg[4] == 0xffff && seg[5] == 0 {
        return Some(v4_from(seg[6], seg[7]));
    }
    // 64:ff9b::/96
    if seg[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return Some(v4_from(seg[6], seg[7]));
    }
    // 2002::/16
    if seg[0] == 0x2002 {
        return Some(v4_from(seg[1], seg[2]));
    }
    None
}

/// Unix ソケットを `0600` で作って待ち受ける。既存のソケットファイルだけ置き換える。
/// ふつうのファイルやシンボリックリンクは、消さない。
pub fn bind_unix(path: &Path) -> io::Result<UnixListener> {
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::fs::PermissionsExt;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => std::fs::remove_file(path)?,
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the path exists and is not a socket",
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(path)?;
    if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    Ok(listener)
}

/// `accept` の一時的な失敗（EMFILE など）なら、少し待って続ける。それ以外は待ち受けを終える。
fn accept_retry_delay(err: &io::Error) -> Option<Duration> {
    let transient = matches!(
        err.kind(),
        io::ErrorKind::ConnectionAborted | io::ErrorKind::Interrupted
    ) || matches!(
        err.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
    );
    transient.then_some(ACCEPT_RETRY)
}

/// プロキシと中継が共有する待ち受け。一時的な `accept` の失敗では終わらない。
async fn serve_accepted<T, A, S, H, Fut>(mut accept: A, shutdown: S, mut on_conn: H)
where
    A: FnMut() -> Fut,
    Fut: Future<Output = io::Result<T>>,
    S: Future<Output = ()>,
    H: FnMut(T),
{
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            res = accept() => {
                match res {
                    Ok(conn) => on_conn(conn),
                    Err(e) => {
                        let Some(delay) = accept_retry_delay(&e) else {
                            tracing::warn!(reason = "accept_failed", "listener stopped");
                            break;
                        };
                        tracing::warn!(reason = "accept_retry", "listener accept failed");
                        tokio::select! {
                            _ = &mut shutdown => break,
                            _ = tokio::time::sleep(delay) => {}
                        }
                    }
                }
            }
        }
    }
}

/// HTTP CONNECT プロキシを実行する。`shutdown` が完了すると、新しい接続を受け付けない。
/// 受け付け済みの接続は、それぞれの上限まで続く。
pub async fn serve_proxy<F>(listener: UnixListener, cfg: ProxyConfig, shutdown: F)
where
    F: Future<Output = ()> + Send,
{
    let cfg = Arc::new(cfg);
    let sem = Arc::new(Semaphore::new(cfg.max_connections.max(1)));
    let listener = Arc::new(listener);
    let accept_listener = Arc::clone(&listener);
    serve_accepted(
        move || {
            let listener = Arc::clone(&accept_listener);
            async move { listener.accept().await.map(|(stream, _)| stream) }
        },
        shutdown,
        move |stream| {
            let Ok(permit) = sem.clone().try_acquire_owned() else {
                tracing::warn!(
                    reason = "concurrency_limit",
                    "net proxy rejected connection"
                );
                tokio::spawn(async move {
                    let mut stream = stream;
                    let _ = stream.write_all(STATUS_UNAVAILABLE).await;
                });
                return;
            };
            let cfg = Arc::clone(&cfg);
            tokio::spawn(async move {
                let _permit = permit;
                handle_client(stream, &cfg).await;
            });
        },
    )
    .await;
}

/// 許可したポートへの転送（#69）の、同時接続の上限。セッションのすべてのポートで、共有する。
pub fn forward_limit() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(DEFAULT_MAX_CONNECTIONS))
}

/// Unix ソケットへの接続を、ホストの `127.0.0.1:<port>` だけに中継する（#69）。捨てられるまで続く。
///
/// 宛先は、設定のポートで決まる（接続する側からは、選べない）。つながらないときと、`limit` を超えたときは、すぐに閉じる。
/// `idle` は、無通信の上限（ふつうは `FORWARD_IDLE_TIMEOUT`）。
pub async fn serve_forward(
    listener: UnixListener,
    port: u16,
    limit: Arc<Semaphore>,
    idle: Duration,
) {
    let listener = Arc::new(listener);
    serve_accepted(
        move || {
            let listener = Arc::clone(&listener);
            async move { listener.accept().await.map(|(stream, _)| stream) }
        },
        std::future::pending(),
        move |client| {
            let Ok(permit) = limit.clone().try_acquire_owned() else {
                tracing::warn!(
                    port,
                    reason = "concurrency_limit",
                    "port forward rejected connection"
                );
                return;
            };
            tokio::spawn(async move {
                let _permit = permit;
                let dial = dial_default(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
                match tokio::time::timeout(DEFAULT_CONNECT_TIMEOUT, dial).await {
                    Ok(Ok(upstream)) => {
                        // 接続プールやテストでは、接続が多いので、`debug`
                        tracing::debug!(port, result = "connected", "port forward established");
                        relay(client, upstream, idle).await;
                    }
                    Ok(Err(_)) | Err(_) => {
                        tracing::info!(port, reason = "connect_failed", "port forward failed");
                    }
                }
            });
        },
    )
    .await;
}

async fn handle_client(mut client: UnixStream, cfg: &ProxyConfig) {
    let (head, leftover) =
        match tokio::time::timeout(cfg.header_timeout, read_headers(&mut client)).await {
            Ok(Ok(parts)) => parts,
            Ok(Err(reason)) => {
                tracing::info!(reason, "net proxy rejected request");
                let _ = client.write_all(STATUS_BAD_REQUEST).await;
                return;
            }
            Err(_) => {
                tracing::info!(reason = "header_timeout", "net proxy rejected request");
                let _ = client.write_all(STATUS_REQUEST_TIMEOUT).await;
                return;
            }
        };

    let (method, target) = match parse_request_line(&head) {
        Ok(v) => v,
        Err(()) => {
            tracing::info!(reason = "bad_request", "net proxy rejected request");
            let _ = client.write_all(STATUS_BAD_REQUEST).await;
            return;
        }
    };
    if method != "CONNECT" {
        tracing::info!(reason = "method_not_allowed", "net proxy rejected request");
        let _ = client.write_all(STATUS_METHOD_NOT_ALLOWED).await;
        return;
    }

    let Some((host, port)) = parse_authority(target) else {
        tracing::info!(reason = "bad_target", "net proxy rejected request");
        let _ = client.write_all(STATUS_BAD_REQUEST).await;
        return;
    };
    if port == SMTP_PORT {
        tracing::info!(reason = "smtp_port", "net proxy rejected destination");
        let _ = client.write_all(STATUS_FORBIDDEN).await;
        return;
    }

    let Some(nets) = (cfg.local_nets)() else {
        tracing::warn!(
            reason = "local_nets_unavailable",
            "net proxy rejected request"
        );
        let _ = client.write_all(STATUS_UNAVAILABLE).await;
        return;
    };

    // IP リテラルは名前解決しない。名前は、渡された resolver で 1 回だけ引く。
    let resolved: Vec<SocketAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        match tokio::time::timeout(cfg.connect_timeout, (cfg.resolver)(host, port)).await {
            Ok(Ok(addrs)) if !addrs.is_empty() => addrs,
            Ok(Ok(_)) | Ok(Err(_)) => {
                tracing::info!(reason = "resolve_failed", "net proxy rejected request");
                let _ = client.write_all(STATUS_BAD_GATEWAY).await;
                return;
            }
            Err(_) => {
                tracing::info!(reason = "resolve_timeout", "net proxy rejected request");
                let _ = client.write_all(STATUS_GATEWAY_TIMEOUT).await;
                return;
            }
        }
    };

    let blocked = resolved
        .iter()
        .filter(|addr| !(cfg.is_allowed)(**addr))
        .count();
    if blocked > 0 {
        tracing::warn!(
            reason = "internal_address",
            addresses = resolved.len(),
            blocked,
            "net proxy blocked destination"
        );
        let _ = client.write_all(STATUS_FORBIDDEN).await;
        return;
    }

    let local = resolved
        .iter()
        .filter(|addr| nets.blocks(addr.ip()))
        .count();
    if local > 0 {
        tracing::warn!(
            reason = "local_network",
            addresses = resolved.len(),
            blocked = local,
            "net proxy blocked destination"
        );
        let _ = client.write_all(STATUS_FORBIDDEN).await;
        return;
    }

    let mut upstream =
        match tokio::time::timeout(cfg.connect_timeout, connect_any(&cfg.dial, &resolved)).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(_)) => {
                tracing::info!(reason = "connect_failed", "net proxy upstream error");
                let _ = client.write_all(STATUS_BAD_GATEWAY).await;
                return;
            }
            Err(_) => {
                tracing::info!(reason = "connect_timeout", "net proxy upstream error");
                let _ = client.write_all(STATUS_GATEWAY_TIMEOUT).await;
                return;
            }
        };

    // ヘッダの後ろまで読んでしまった分（先に送られた TLS の ClientHello など）は、そのまま宛先へ送る。
    if !leftover.is_empty() && upstream.write_all(&leftover).await.is_err() {
        return;
    }
    if client.write_all(STATUS_ESTABLISHED).await.is_err() {
        return;
    }

    tracing::info!(result = "connected", "net proxy tunnel established");
    relay(client, upstream, cfg.idle_timeout).await;
}

/// 双方向に中継する。
///
/// 読み取りにも書き込みにも、無通信の上限を掛ける。読み取りの待ちが切れても、
/// 反対の向きでデータが流れていれば続ける。エラーか、書き込みの時間切れで片方が終わったら、
/// もう片方もすぐ閉じる。EOF のときは、その向きの書き込みを閉じ、もう片方は
/// 最後にデータが流れてから無通信の上限まで続ける。どちらの場合も `relay` は戻る。
pub async fn relay<A, B>(a: A, b: B, idle: Duration)
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let (stop_tx, stop_rx) = watch::channel(false);
    let state = Arc::new(RelayState {
        start: Instant::now(),
        last: AtomicU64::new(0),
        stop: stop_tx,
    });
    let (mut ar, mut aw) = tokio::io::split(a);
    let (mut br, mut bw) = tokio::io::split(b);
    let left = Arc::clone(&state);
    tokio::join!(
        pump(&mut ar, &mut bw, idle, &left, stop_rx.clone()),
        pump(&mut br, &mut aw, idle, &state, stop_rx),
    );
}

/// 最後にデータが届いた時刻（開始からのミリ秒）。
struct RelayState {
    start: Instant,
    last: AtomicU64,
    stop: watch::Sender<bool>,
}

impl RelayState {
    fn now(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn touch(&self) {
        self.last.store(self.now(), Ordering::Release);
    }

    fn halt(&self) {
        let _ = self.stop.send(true);
    }

    /// 次の読み書きに使える時間。最後にデータが流れてから `idle` を超えていれば `None`。
    fn budget(&self, idle: Duration) -> Option<Duration> {
        let idle_ms = u64::try_from(idle.as_millis()).unwrap_or(u64::MAX);
        let now = self.now();
        let since_data = now.saturating_sub(self.last.load(Ordering::Acquire));
        if since_data >= idle_ms {
            return None;
        }
        Some(Duration::from_millis((idle_ms - since_data).max(1)))
    }
}

async fn pump<R, W>(
    reader: &mut R,
    writer: &mut W,
    idle: Duration,
    state: &RelayState,
    mut stop: watch::Receiver<bool>,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let Some(wait) = state.budget(idle) else {
            state.halt();
            return;
        };
        let read = tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => return,
            read = tokio::time::timeout(wait, reader.read(&mut buf)) => read,
        };
        match read {
            Ok(Ok(0)) => {
                shutdown_bounded(writer).await;
                return;
            }
            Ok(Err(_)) => {
                state.halt();
                shutdown_bounded(writer).await;
                return;
            }
            Ok(Ok(n)) => {
                let Some(wait) = state.budget(idle) else {
                    state.halt();
                    return;
                };
                if !write_bounded(writer, &buf[..n], wait, &mut stop).await {
                    state.halt();
                    shutdown_bounded(writer).await;
                    return;
                }
                state.touch();
            }
            Err(_) => {
                // 反対の向きでデータが流れていれば、次の周で budget を計算し直す。
            }
        }
    }
}

/// 書き込みにも時間切れを掛ける。止める合図が先に来たら、書き込みを中断する。
async fn write_bounded<W>(
    writer: &mut W,
    bytes: &[u8],
    limit: Duration,
    stop: &mut watch::Receiver<bool>,
) -> bool
where
    W: AsyncWrite + Unpin,
{
    tokio::select! {
        biased;
        _ = stop.wait_for(|stopped| *stopped) => false,
        result = tokio::time::timeout(limit, writer.write_all(bytes)) => {
            matches!(result, Ok(Ok(())))
        }
    }
}

async fn shutdown_bounded<W>(writer: &mut W)
where
    W: AsyncWrite + Unpin,
{
    let _ = tokio::time::timeout(SHUTDOWN_CAP, writer.shutdown()).await;
}

async fn connect_any(dial: &DialFn, addrs: &[SocketAddr]) -> io::Result<TcpStream> {
    let mut last_err = None;
    for addr in addrs {
        match dial(*addr).await {
            Ok(stream) => return Ok(stream),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err
        .unwrap_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no resolved addresses")))
}

/// ヘッダ（空行まで）を読む。返すのは、ヘッダと、空行の後ろまで読んでしまった分。
async fn read_headers(stream: &mut UnixStream) -> Result<(String, Vec<u8>), &'static str> {
    let mut buf = Vec::with_capacity(512);
    let mut tmp = [0u8; 512];
    loop {
        let n = stream.read(&mut tmp).await.map_err(|_| "io_error")?;
        if n == 0 {
            return Err("eof");
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            if i > MAX_HEADER_BYTES {
                return Err("header_too_large");
            }
            let leftover = buf.split_off(i + 4);
            let head = String::from_utf8(buf).map_err(|_| "invalid_utf8")?;
            return Ok((head, leftover));
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err("header_too_large");
        }
    }
}

fn parse_request_line(head: &str) -> Result<(&str, &str), ()> {
    let line = head.split("\r\n").next().ok_or(())?;
    let mut parts = line.split(' ');
    let method = parts.next().ok_or(())?;
    let target = parts.next().ok_or(())?;
    let version = parts.next().ok_or(())?;
    if parts.next().is_some() || !version.starts_with("HTTP/1.") {
        return Err(());
    }
    Ok((method, target))
}

fn parse_authority(target: &str) -> Option<(&str, u16)> {
    let (host, port_str) = target.rsplit_once(':')?;
    let port: u16 = port_str.parse().ok()?;
    if port == 0 {
        return None;
    }
    let host = if host.starts_with('[') && host.ends_with(']') && host.len() >= 2 {
        &host[1..host.len() - 1]
    } else if host.contains(':') {
        return None;
    } else {
        host
    };
    if !destination_ok(host) {
        return None;
    }
    Some((host, port))
}

/// ホスト名か IP として扱う。`@` や `/` を含む形（ユーザー情報、平文 HTTP の URL）は拒否する。
/// 非 ASCII の名前は、そのまま名前解決へ渡す（ドメインは制限しない）。
fn destination_ok(host: &str) -> bool {
    !host.is_empty()
        && !host.chars().any(|c| {
            c.is_ascii_control() || c.is_whitespace() || matches!(c, '/' | '\\' | '@' | '?' | '#')
        })
}

/// サンドボックスの中で TCP を待ち受け、Unix ソケットへ中継する（`toboe net-bridge`）。
pub async fn serve_bridge<F>(
    listener: TcpListener,
    socket_path: PathBuf,
    cfg: BridgeConfig,
    shutdown: F,
) where
    F: Future<Output = ()> + Send,
{
    let sem = Arc::new(Semaphore::new(cfg.max_connections.max(1)));
    let listener = Arc::new(listener);
    let accept_listener = Arc::clone(&listener);
    serve_accepted(
        move || {
            let listener = Arc::clone(&accept_listener);
            async move { listener.accept().await.map(|(stream, _)| stream) }
        },
        shutdown,
        move |tcp| {
            let Ok(permit) = sem.clone().try_acquire_owned() else {
                tracing::warn!(
                    reason = "concurrency_limit",
                    "net bridge rejected connection"
                );
                return;
            };
            let path = socket_path.clone();
            let dial_timeout = cfg.dial_timeout;
            let idle = cfg.idle_timeout;
            tokio::spawn(async move {
                let _permit = permit;
                let _ = tcp.set_nodelay(true);
                let Ok(Ok(unix)) =
                    tokio::time::timeout(dial_timeout, UnixStream::connect(&path)).await
                else {
                    tracing::info!(
                        reason = "upstream_unavailable",
                        "net bridge did not connect"
                    );
                    return;
                };
                relay(tcp, unix, idle).await;
            });
        },
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn internal(s: &str) -> bool {
        is_internal_ip(s.parse().unwrap())
    }

    #[test]
    fn internal_addresses_are_recognised() {
        for a in [
            "0.0.0.0",
            "0.1.2.3",
            "0.255.255.255",
            "10.0.0.1",
            "10.255.255.255",
            "100.64.0.0",
            "100.64.0.1",
            "100.127.255.255",
            "127.0.0.0",
            "127.0.0.1",
            "127.255.255.254",
            "169.254.0.1",
            "169.254.169.254",
            "172.16.0.0",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.0.1",
            "192.168.255.255",
            "192.0.0.0",
            "192.0.0.170",
            "192.0.0.255",
            "198.18.0.0",
            "198.18.0.1",
            "198.19.255.255",
            "224.0.0.1",
            "239.255.255.255",
            "240.0.0.1",
            "255.1.2.3",
            "255.255.255.255",
            "::",
            "::1",
            "::10.0.0.1",
            "::127.0.0.1",
            "::ffff:10.1.2.3",
            "::ffff:100.64.0.1",
            "::ffff:127.0.0.1",
            "::ffff:0:10.0.0.1",
            "::ffff:0:127.0.0.1",
            "2002:0a00:1::",
            "2002:7f00:1::",
            "64:ff9b::a00:1",
            "64:ff9b::7f00:1",
            "64:ff9b:1::a00:1",
            "64:ff9b:1::7f00:1",
            "64:ff9b:1::808:808",
            "64:ff9b:1:a00:1::",
            "fc00::1",
            "fd00::1",
            "fdff::1",
            "fe80::1",
            "febf::1",
            "fec0::1",
            "ff02::1",
        ] {
            assert!(internal(a), "{a} must be internal");
        }
    }

    #[test]
    fn public_addresses_are_not_internal() {
        for a in [
            "1.1.1.1",
            "8.8.8.8",
            "8.8.4.4",
            "11.0.0.1",
            "100.63.255.255",
            "100.128.0.1",
            "169.253.0.1",
            "172.15.255.255",
            "172.32.0.1",
            "192.0.1.1",
            "192.0.2.1",
            "192.167.1.1",
            "198.17.255.255",
            "198.20.0.1",
            "198.51.100.1",
            "203.0.113.5",
            "::8.8.8.8",
            "::ffff:8.8.8.8",
            "::ffff:0:8.8.8.8",
            "2001:4860:4860::8888",
            "2001:db8::1",
            "2002:0808:0808::",
            "2606:4700::1111",
            "64:ff9b::808:808",
            "fbff::1",
            "fe7f::1",
        ] {
            assert!(!internal(a), "{a} must be public");
        }
    }

    #[test]
    fn authorities_are_parsed_strictly() {
        assert_eq!(
            parse_authority("example.com:443"),
            Some(("example.com", 443))
        );
        assert_eq!(
            parse_authority("[2001:db8::1]:8443"),
            Some(("2001:db8::1", 8443))
        );
        assert_eq!(parse_authority("例え.jp:443"), Some(("例え.jp", 443)));
        for bad in [
            "example.com",
            "example.com:0",
            "example.com:99999",
            ":443",
            "a:b:443",
            "[::1]",
            "",
            "user@example.com:443",
            "example.com/x:80",
            "http://example.com:80",
            "example.com?:443",
            "exam ple.com:443",
        ] {
            assert_eq!(parse_authority(bad), None, "{bad}");
        }
    }

    #[test]
    fn request_lines_need_http_1() {
        assert_eq!(
            parse_request_line("CONNECT a:1 HTTP/1.1\r\nHost: a\r\n\r\n"),
            Ok(("CONNECT", "a:1"))
        );
        assert!(parse_request_line("CONNECT a:1\r\n\r\n").is_err());
        assert!(parse_request_line("CONNECT a:1 HTTP/2\r\n\r\n").is_err());
        assert!(parse_request_line("CONNECT a:1 HTTP/1.1 x\r\n\r\n").is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn logs_omit_the_destination() {
        use std::fmt::Write as _;
        use std::sync::Mutex;
        use tracing::Subscriber;
        use tracing::field::{Field, Visit};
        use tracing_subscriber::layer::Context;
        use tracing_subscriber::prelude::*;

        struct Capture(Arc<Mutex<String>>);
        struct Visitor<'a>(&'a mut String);
        impl Visit for Visitor<'_> {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                let _ = write!(self.0, " {}={value:?}", field.name());
            }
        }
        impl<S: Subscriber> tracing_subscriber::Layer<S> for Capture {
            fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
                let mut line = format!("{level} ", level = event.metadata().level());
                event.record(&mut Visitor(&mut line));
                line.push('\n');
                self.0.lock().unwrap().push_str(&line);
            }
        }

        async fn once(cfg: &ProxyConfig, request: &[u8]) -> String {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.write_all(request).await.unwrap();
            handle_client(server, cfg).await;
            let mut buf = vec![0u8; 512];
            let n = client.read(&mut buf).await.unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        }

        let buf = Arc::new(Mutex::new(String::new()));
        let subscriber = tracing_subscriber::Registry::default().with(Capture(Arc::clone(&buf)));
        let _guard = tracing::subscriber::set_default(subscriber);
        // 判定を外しても、このテストからは外へ出ない。
        let cfg = ProxyConfig {
            resolver: Arc::new(|_host, _port| {
                Box::pin(async { Ok(vec!["10.9.8.7:443".parse().unwrap()]) })
            }),
            dial: Arc::new(|_addr| Box::pin(async { Err(io::Error::other("no dial")) })),
            local_nets: Arc::new(|| Some(LocalNets::empty())),
            ..ProxyConfig::default()
        };

        let response = once(
            &cfg,
            b"CONNECT zz-secret-host.example:443 HTTP/1.1\r\n\
                Host: zz-secret-host.example:443\r\n\r\n",
        )
        .await;
        assert!(response.starts_with("HTTP/1.1 403 "), "{response}");
        assert!(!response.contains("zz-secret-host"), "{response}");
        assert!(!response.contains("10.9.8.7"), "{response}");

        let response = once(
            &cfg,
            b"GET http://zz-secret-host.example/secret-path?token=hunter2 HTTP/1.1\r\n\
                Host: zz-secret-host.example\r\n\r\n",
        )
        .await;
        assert!(response.starts_with("HTTP/1.1 405 "), "{response}");
        assert!(!response.contains("hunter2"), "{response}");
        assert!(!response.contains("zz-secret-host"), "{response}");

        let log = buf.lock().unwrap().clone();
        assert!(log.contains("internal_address"), "{log}");
        assert!(log.contains("method_not_allowed"), "{log}");
        for secret in ["zz-secret-host", "10.9.8.7", "hunter2", "secret-path"] {
            assert!(!log.contains(secret), "{secret} leaked into the log: {log}");
        }
    }

    #[test]
    fn on_link_prefix_blocks_only_that_prefix() {
        let mut nets = LocalNets::empty();
        nets.include(
            "203.0.113.10".parse().unwrap(),
            Some("255.255.255.0".parse().unwrap()),
        );
        assert!(nets.blocks("203.0.113.10".parse().unwrap()));
        assert!(nets.blocks("203.0.113.1".parse().unwrap()));
        assert!(nets.blocks("203.0.113.255".parse().unwrap()));
        assert!(nets.blocks("::ffff:203.0.113.5".parse().unwrap()));
        assert!(!nets.blocks("203.0.114.10".parse().unwrap()));
        assert!(!nets.blocks("8.8.8.8".parse().unwrap()));

        let mut one = LocalNets::empty();
        one.include(
            "203.0.113.10".parse().unwrap(),
            Some("255.255.255.255".parse().unwrap()),
        );
        assert!(one.blocks("203.0.113.10".parse().unwrap()));
        assert!(!one.blocks("203.0.113.11".parse().unwrap()));

        let mut zero = LocalNets::empty();
        zero.include(
            "203.0.113.10".parse().unwrap(),
            Some("0.0.0.0".parse().unwrap()),
        );
        assert!(zero.blocks("203.0.113.10".parse().unwrap()));
        assert!(!zero.blocks("8.8.8.8".parse().unwrap()));

        let mut v6 = LocalNets::empty();
        v6.include(
            "2001:db8:9::1".parse().unwrap(),
            Some("ffff:ffff:ffff:ffff::".parse().unwrap()),
        );
        assert!(v6.blocks("2001:db8:9::1".parse().unwrap()));
        assert!(v6.blocks("2001:db8:9::99".parse().unwrap()));
        assert!(!v6.blocks("2001:db8:a::1".parse().unwrap()));

        let mut host = LocalNets::empty();
        host.include(
            "2001:db8:9::1".parse().unwrap(),
            Some("::".parse().unwrap()),
        );
        assert!(host.blocks("2001:db8:9::1".parse().unwrap()));
        assert!(!host.blocks("2001:db8:9::2".parse().unwrap()));
    }

    #[test]
    fn embedded_host_addresses_are_blocked() {
        let mut nets = LocalNets::empty();
        nets.include(
            "203.0.113.10".parse().unwrap(),
            Some("255.255.255.255".parse().unwrap()),
        );
        // 203.0.113.10 = cb00:710a
        for addr in [
            "::ffff:203.0.113.10",
            "::203.0.113.10",
            "::ffff:0:203.0.113.10",
            "64:ff9b::cb00:710a",
            "2002:cb00:710a::1",
        ] {
            assert!(nets.blocks(addr.parse().unwrap()), "{addr}");
        }
        assert!(!nets.blocks("64:ff9b::808:808".parse().unwrap()));
        assert!(!nets.blocks("2002:0808:0808::".parse().unwrap()));
    }

    #[test]
    fn local_nets_are_retried_until_the_first_success() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_in_fetch = Arc::clone(&calls);
        let cache = LocalNetCache::new(Arc::new(move || {
            let n = calls_in_fetch.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Err(io::Error::other("no list"))
            } else {
                let mut nets = LocalNets::empty();
                nets.include("203.0.113.10".parse().unwrap(), None);
                Ok(nets)
            }
        }));
        assert!(
            cache.get().is_none(),
            "a failed first read must not look empty"
        );
        let nets = cache.get().expect("the next read should retry");
        assert!(nets.blocks("203.0.113.10".parse().unwrap()));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn this_host_addresses_come_from_the_interfaces() {
        let nets = read_local_nets().unwrap();
        assert!(
            nets.blocks("127.0.0.1".parse().unwrap()),
            "loopback was not listed"
        );
    }

    #[tokio::test]
    async fn transient_accept_error_is_retried() {
        let left = Arc::new(Mutex::new(vec![
            Err(io::Error::from_raw_os_error(libc::EMFILE)),
            Ok(7u8),
        ]));
        let got = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let got_task = Arc::clone(&got);
        let left_task = Arc::clone(&left);
        let task = tokio::spawn(async move {
            serve_accepted(
                move || {
                    let left = Arc::clone(&left_task);
                    async move {
                        let next = {
                            let mut guard = left.lock().unwrap();
                            if guard.is_empty() {
                                None
                            } else {
                                Some(guard.remove(0))
                            }
                        };
                        match next {
                            Some(item) => item,
                            None => std::future::pending().await,
                        }
                    }
                },
                async move {
                    let _ = rx.await;
                },
                move |_| {
                    got_task.fetch_add(1, Ordering::SeqCst);
                },
            )
            .await;
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while got.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the listener stopped on the first accept error");
        let _ = tx.send(());
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("serve_accepted did not return")
            .unwrap();
    }
}
