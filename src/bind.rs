//! tailnet のアドレスへの bind（設計 5.1）。
//!
//! - `0.0.0.0` / `::` への bind は、`allow_unspecified` を明示しない限り拒否する
//!   （設定の検証でも拒否するが、ここでも守る）
//! - 起動時に tailscaled がまだアドレスを割り当てていない場合に備えて、bind に失敗したら、
//!   一定時間リトライする。リトライするのは、待てば直りうる失敗（アドレスがまだない、ポートが
//!   使用中）だけ。権限の不足などは、すぐに失敗させる

use std::io::{self, ErrorKind};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use tokio::net::TcpListener;

/// 待てば直りうる失敗か。
pub fn is_transient(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::AddrNotAvailable | ErrorKind::AddrInUse)
}

/// `addr` に bind する。失敗が一時的なものなら、`timeout` の間、`interval` ごとにリトライする。
pub async fn bind_with_retry(
    addr: SocketAddr,
    allow_unspecified: bool,
    timeout: Duration,
    interval: Duration,
) -> io::Result<TcpListener> {
    if addr.ip().is_unspecified() && !allow_unspecified {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "refusing to bind {addr}: it listens on every interface \
                 (set server.allow_unspecified_listen = true to allow it)"
            ),
        ));
    }

    let start = Instant::now();
    let mut attempts: u32 = 0;
    loop {
        attempts += 1;
        match TcpListener::bind(addr).await {
            Ok(listener) => {
                if attempts > 1 {
                    tracing::info!(%addr, attempts, "bound after retrying");
                }
                return Ok(listener);
            }
            Err(e) if is_transient(e.kind()) && start.elapsed() < timeout => {
                // 毎回は書かない（最初と、その後は 10 回ごと）
                if attempts == 1 || attempts.is_multiple_of(10) {
                    tracing::warn!(%addr, attempts, error = %e, "cannot bind yet; retrying");
                }
                let remaining = timeout.saturating_sub(start.elapsed());
                tokio::time::sleep(interval.min(remaining)).await;
            }
            Err(e) => return Err(e),
        }
    }
}
