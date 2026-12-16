//! 端末ごとのリソースの上限（設計 5.6）。
//!
//! tailnet の中でも、端末が乗っ取られたときに、できることを絞るためのもの。数える単位は、
//! 許可リストの端末名（証明書の CN ではない）。端末の数は許可リストで決まるので、状態は増え続けない。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 端末ごとのレート制限（トークンバケット）。
///
/// 1 分あたり `per_minute` 回で、一度に `burst` 回まで。満たないときは、何も消費せずに、
/// 次に通るまでの時間を返す。
pub struct RateLimiter {
    per_sec: f64,
    burst: f64,
    buckets: Mutex<HashMap<Arc<str>, Bucket>>,
}

struct Bucket {
    tokens: f64,
    at: Instant,
}

impl RateLimiter {
    pub fn new(per_minute: u32, burst: u32) -> Self {
        Self {
            per_sec: f64::from(per_minute) / 60.0,
            burst: f64::from(burst),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// 1 回分を消費する。通せなければ、あと何秒で通るかを返す。
    pub fn check(&self, client: &Arc<str>, now: Instant) -> Result<(), Duration> {
        let mut map = self.buckets.lock().expect("not poisoned");
        let b = map.entry(Arc::clone(client)).or_insert(Bucket {
            tokens: self.burst,
            at: now,
        });
        let elapsed = now.saturating_duration_since(b.at).as_secs_f64();
        b.tokens = (b.tokens + elapsed * self.per_sec).min(self.burst);
        b.at = now;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            Ok(())
        } else {
            Err(Duration::from_secs_f64((1.0 - b.tokens) / self.per_sec))
        }
    }
}

/// 端末ごとの SSE の同時接続数の上限。`acquire` で得た許可を持っている間だけ、1 本と数える。
/// 許可は、落とした（接続が切れた）ときに返る。
pub struct SseLimiter {
    max: usize,
    counts: Arc<Mutex<HashMap<Arc<str>, usize>>>,
}

pub struct SsePermit {
    client: Arc<str>,
    counts: Arc<Mutex<HashMap<Arc<str>, usize>>>,
}

impl SseLimiter {
    pub fn new(max: usize) -> Self {
        Self {
            max,
            counts: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 上限に達していれば `None`。
    pub fn acquire(&self, client: &Arc<str>) -> Option<SsePermit> {
        let mut map = self.counts.lock().expect("not poisoned");
        let n = map.entry(Arc::clone(client)).or_insert(0);
        if *n >= self.max {
            return None;
        }
        *n += 1;
        Some(SsePermit {
            client: Arc::clone(client),
            counts: Arc::clone(&self.counts),
        })
    }

    pub fn active(&self, client: &Arc<str>) -> usize {
        *self
            .counts
            .lock()
            .expect("not poisoned")
            .get(client)
            .unwrap_or(&0)
    }
}

impl Drop for SsePermit {
    fn drop(&mut self) {
        let mut map = self.counts.lock().expect("not poisoned");
        if let Some(n) = map.get_mut(&self.client) {
            *n -= 1;
            if *n == 0 {
                map.remove(&self.client);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(s: &str) -> Arc<str> {
        s.into()
    }

    #[test]
    fn the_burst_passes_then_requests_wait_for_refill() {
        let rl = RateLimiter::new(60, 3); // 毎秒 1 回、一度に 3 回まで
        let t0 = Instant::now();
        let a = name("a");
        for _ in 0..3 {
            assert!(rl.check(&a, t0).is_ok());
        }
        let wait = rl.check(&a, t0).unwrap_err();
        assert!(
            wait > Duration::from_millis(900) && wait <= Duration::from_secs(1),
            "{wait:?}"
        );
        // 失敗は、トークンを消費しない（待てば、予告のとおりに通る）
        assert!(rl.check(&a, t0 + Duration::from_millis(500)).is_err());
        assert!(rl.check(&a, t0 + Duration::from_millis(1000)).is_ok());
        assert!(rl.check(&a, t0 + Duration::from_millis(1000)).is_err());
    }

    #[test]
    fn refill_is_capped_at_the_burst() {
        let rl = RateLimiter::new(60, 2);
        let t0 = Instant::now();
        let a = name("a");
        assert!(rl.check(&a, t0).is_ok());
        // 長く待っても、たまるのは burst まで
        let later = t0 + Duration::from_secs(3600);
        assert!(rl.check(&a, later).is_ok());
        assert!(rl.check(&a, later).is_ok());
        assert!(rl.check(&a, later).is_err());
    }

    #[test]
    fn clients_are_counted_separately() {
        let rl = RateLimiter::new(60, 1);
        let t0 = Instant::now();
        assert!(rl.check(&name("a"), t0).is_ok());
        assert!(rl.check(&name("a"), t0).is_err());
        assert!(
            rl.check(&name("b"), t0).is_ok(),
            "another device is not affected"
        );
    }

    #[test]
    fn sse_permits_are_limited_per_client_and_returned_on_drop() {
        let l = SseLimiter::new(2);
        let (a, b) = (name("a"), name("b"));
        let p1 = l.acquire(&a).unwrap();
        let _p2 = l.acquire(&a).unwrap();
        assert!(l.acquire(&a).is_none());
        assert!(l.acquire(&b).is_some(), "another device is not affected");
        assert_eq!(l.active(&a), 2);
        drop(p1);
        assert_eq!(l.active(&a), 1);
        assert!(l.acquire(&a).is_some());
    }

    #[test]
    fn sse_state_does_not_grow_after_everything_is_released() {
        let l = SseLimiter::new(1);
        for i in 0..100 {
            let c = name(&format!("c{i}"));
            drop(l.acquire(&c));
        }
        assert!(l.counts.lock().unwrap().is_empty());
    }
}
