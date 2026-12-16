use std::io::ErrorKind;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use toboe::bind::{bind_with_retry, is_transient};
use tokio::net::TcpListener;

const FAST: Duration = Duration::from_millis(50);

async fn occupied() -> (TcpListener, SocketAddr) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    (l, addr)
}

#[tokio::test]
async fn binds_a_free_address_immediately() {
    let start = Instant::now();
    let l = bind_with_retry(
        "127.0.0.1:0".parse().unwrap(),
        false,
        Duration::from_secs(5),
        FAST,
    )
    .await
    .unwrap();
    assert!(l.local_addr().unwrap().port() != 0);
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn refuses_to_listen_on_every_interface_unless_allowed() {
    for addr in ["0.0.0.0:0", "[::]:0"] {
        let err = bind_with_retry(addr.parse().unwrap(), false, Duration::from_secs(5), FAST)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput, "{addr}: {err}");
    }
    // 明示すれば bind できる
    bind_with_retry(
        "0.0.0.0:0".parse().unwrap(),
        true,
        Duration::from_secs(5),
        FAST,
    )
    .await
    .expect("explicitly allowed");
}

#[tokio::test]
async fn retries_until_the_address_becomes_available() {
    let (blocker, addr) = occupied().await;
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        drop(blocker); // 400ms 後にポートが空く
    });
    let start = Instant::now();
    bind_with_retry(addr, false, Duration::from_secs(5), FAST)
        .await
        .expect("must succeed once the port is free");
    assert!(
        start.elapsed() >= Duration::from_millis(300),
        "it did retry"
    );
}

#[tokio::test]
async fn gives_up_after_the_timeout() {
    let (_blocker, addr) = occupied().await; // 空かない
    let start = Instant::now();
    let err = bind_with_retry(addr, false, Duration::from_millis(400), FAST)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::AddrInUse);
    let took = start.elapsed();
    assert!(took >= Duration::from_millis(400), "{took:?}");
    assert!(took < Duration::from_secs(3), "{took:?}");
}

#[tokio::test]
async fn zero_timeout_does_not_retry() {
    let (_blocker, addr) = occupied().await;
    let start = Instant::now();
    assert!(
        bind_with_retry(addr, false, Duration::ZERO, FAST)
            .await
            .is_err()
    );
    assert!(start.elapsed() < Duration::from_millis(300));
}

/// tailscaled がまだアドレスを割り当てていない状況（このマシンに無いアドレス）。
#[tokio::test]
async fn retries_when_the_address_does_not_exist_yet() {
    let addr: SocketAddr = "192.0.2.1:8443".parse().unwrap(); // TEST-NET-1。ローカルには無い
    let start = Instant::now();
    let err = bind_with_retry(addr, false, Duration::from_millis(400), FAST)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::AddrNotAvailable);
    assert!(start.elapsed() >= Duration::from_millis(400));
}

#[test]
fn only_errors_that_can_clear_up_are_retried() {
    assert!(is_transient(ErrorKind::AddrNotAvailable));
    assert!(is_transient(ErrorKind::AddrInUse));
    assert!(!is_transient(ErrorKind::PermissionDenied));
    assert!(!is_transient(ErrorKind::InvalidInput));
}
