//! `Idempotency-Key`（設計 8.3）。
//!
//! モバイル回線などで再送されても、エージェントが二重に起動したり、同じ指示が二度送られたり
//! しないようにする。キーは**端末ごと**に持つ（別の端末のキーとは、同じ文字列でも別物）。
//!
//! - 同じ端末から同じキーで、同じ内容のリクエストが来たら、最初の結果をそのまま返す
//! - 同じキーで内容（メソッド、パス、ボディ）が違えば、`422 idempotency_key_reused`
//! - 最初のリクエストがまだ処理中なら、`409 idempotency_key_in_progress`（二重に実行しない）
//! - 一時的な失敗（`429` と `5xx`）は、保存しない。同じキーで、やり直せる
//! - メモリ上にだけ保持する。toboe を再起動すると、忘れる（保存するのは、レスポンスの本文なので、
//!   ディスクには置かない）。保持期間は [`TTL`]
//! - 件数には上限がある。溢れたら、期限切れを捨て、それでも多ければ、一番古い完了済みを捨てる

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use sha2::{Digest, Sha256};

/// キーを保持する時間。
pub const TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// 保持する件数の上限（全端末の合計）。
const MAX_ENTRIES: usize = 10_000;
/// 1 台あたりの上限。1 台が、ほかの端末のキーを押し出さないようにする。
const MAX_PER_CLIENT: usize = 1_000;
/// キーの長さの上限。
pub const MAX_KEY_LEN: usize = 255;

/// キーとして使える文字列か。印字できる ASCII（空白を除く）の 1〜255 文字。
pub fn valid_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= MAX_KEY_LEN && key.bytes().all(|b| b.is_ascii_graphic())
}

/// リクエストの内容の指紋。メソッド、パス、ボディが同じなら、同じ値になる。
pub fn fingerprint(method: &str, path: &str, body: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    for part in [method.as_bytes(), path.as_bytes(), body] {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part);
    }
    h.finalize().into()
}

/// 保存したレスポンス。
#[derive(Clone)]
pub struct Saved {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
    /// 再生のときに付け直す、呼び出し側の情報（監査ログ用）。
    pub ext: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

/// 保存してよい結果か。成功（`2xx`）だけを保存する。
///
/// `4xx` は、セッションの状態などで決まる一時的なもの（`starting` のセッションへの `409` など）が
/// あり、副作用の前に返るので、保存せず、同じキーでやり直せるようにする。
/// `5xx` は、副作用が起きたかどうかが分からないことがある（エージェントを起動したあとに状態を
/// 取り直して失敗した、など）。それでも保存しない：保存すると、副作用が起きていなかった場合に、
/// 同じキーでは、24 時間やり直せなくなるため。起きたかどうかを確かめるのは、クライアントの役目
/// （設計 8.3）。
pub fn cacheable(status: StatusCode) -> bool {
    status.is_success()
}

enum State {
    InFlight,
    Done(Saved),
}

struct Entry {
    fingerprint: [u8; 32],
    at: Instant,
    state: State,
}

type Key = (Arc<str>, String);

pub struct IdempotencyStore {
    ttl: Duration,
    max: usize,
    max_per_client: usize,
    inner: Mutex<HashMap<Key, Entry>>,
}

/// `begin` の結果。
pub enum Begin {
    /// 初めてのキー。処理して、`Guard::finish` で結果を保存する。
    Run(Guard),
    /// 同じ内容を処理済み。保存したレスポンスを返す。
    Replay(Saved),
    /// 同じキーで、内容が違う。
    Reused,
    /// 同じキーの最初のリクエストが、まだ処理中。
    InProgress,
}

/// 処理中の印。`finish` せずに落とされたら（クライアントの切断など）、キーを忘れる。
pub struct Guard {
    store: Arc<IdempotencyStore>,
    key: Key,
    done: bool,
}

impl Guard {
    /// 結果を保存する。`None` なら、保存せずにキーを忘れる。
    pub fn finish(mut self, saved: Option<Saved>, now: Instant) {
        self.done = true;
        let mut map = self.store.inner.lock().expect("not poisoned");
        match (saved, map.get_mut(&self.key)) {
            (Some(saved), Some(e)) => {
                e.at = now;
                e.state = State::Done(saved);
            }
            _ => {
                map.remove(&self.key);
            }
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if !self.done {
            self.store
                .inner
                .lock()
                .expect("not poisoned")
                .remove(&self.key);
        }
    }
}

impl IdempotencyStore {
    pub fn new() -> Self {
        Self::with(TTL, MAX_ENTRIES, MAX_PER_CLIENT)
    }

    pub fn with(ttl: Duration, max: usize, max_per_client: usize) -> Self {
        Self {
            ttl,
            max,
            max_per_client,
            inner: Mutex::new(HashMap::new()),
        }
    }

    pub fn begin(
        self: &Arc<Self>,
        client: &Arc<str>,
        key: &str,
        fingerprint: [u8; 32],
        now: Instant,
    ) -> Begin {
        let k: Key = (Arc::clone(client), key.to_owned());
        let mut map = self.inner.lock().expect("not poisoned");
        if let Some(e) = map.get(&k) {
            if now.duration_since(e.at) < self.ttl {
                return if e.fingerprint != fingerprint {
                    Begin::Reused
                } else {
                    match &e.state {
                        State::InFlight => Begin::InProgress,
                        State::Done(s) => Begin::Replay(s.clone()),
                    }
                };
            }
            map.remove(&k);
        }
        self.make_room(&mut map, client, now);
        map.insert(
            k.clone(),
            Entry {
                fingerprint,
                at: now,
                state: State::InFlight,
            },
        );
        Begin::Run(Guard {
            store: Arc::clone(self),
            key: k,
            done: false,
        })
    }

    /// 端末ごとの上限と全体の上限を超えそうなら、期限切れを捨て、それでも多ければ、一番古い完了済みを
    /// 捨てる。処理中のものは、捨てない。
    fn make_room(&self, map: &mut HashMap<Key, Entry>, client: &Arc<str>, now: Instant) {
        let ttl = self.ttl;
        let own = |m: &HashMap<Key, Entry>| m.keys().filter(|k| &k.0 == client).count();
        if own(map) >= self.max_per_client {
            map.retain(|k, e| &k.0 != client || now.duration_since(e.at) < ttl);
            if own(map) >= self.max_per_client {
                Self::evict_oldest(map, Some(client));
            }
        }
        if map.len() >= self.max {
            map.retain(|_, e| now.duration_since(e.at) < ttl);
            if map.len() >= self.max {
                Self::evict_oldest(map, None);
            }
        }
    }

    fn evict_oldest(map: &mut HashMap<Key, Entry>, only: Option<&Arc<str>>) {
        let oldest = map
            .iter()
            .filter(|(k, e)| matches!(e.state, State::Done(_)) && only.is_none_or(|c| &k.0 == c))
            .min_by_key(|(_, e)| e.at)
            .map(|(k, _)| k.clone());
        if let Some(old) = oldest {
            map.remove(&old);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner.lock().expect("not poisoned").len()
    }
}

impl Default for IdempotencyStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(code: u16) -> Saved {
        Saved {
            status: StatusCode::from_u16(code).unwrap(),
            headers: HeaderMap::new(),
            body: Bytes::from_static(b"{}"),
            ext: None,
        }
    }

    fn who(n: &str) -> Arc<str> {
        n.into()
    }

    #[test]
    fn replays_the_first_result_and_isolates_clients() {
        let s = Arc::new(IdempotencyStore::new());
        let t = Instant::now();
        let fp = fingerprint("POST", "/v1/sessions", b"a");
        let Begin::Run(g) = s.begin(&who("phone"), "k1", fp, t) else {
            panic!("first use runs")
        };
        // 処理中
        assert!(matches!(
            s.begin(&who("phone"), "k1", fp, t),
            Begin::InProgress
        ));
        g.finish(Some(saved(201)), t);
        let Begin::Replay(r) = s.begin(&who("phone"), "k1", fp, t) else {
            panic!("replay")
        };
        assert_eq!(r.status, 201);
        // 別の端末の同じキーは、別物
        assert!(matches!(
            s.begin(&who("laptop"), "k1", fp, t),
            Begin::Run(_)
        ));
    }

    #[test]
    fn a_different_request_with_the_same_key_is_rejected() {
        let s = Arc::new(IdempotencyStore::new());
        let t = Instant::now();
        let a = fingerprint("POST", "/v1/sessions", b"a");
        let b = fingerprint("POST", "/v1/sessions", b"b");
        let Begin::Run(g) = s.begin(&who("p"), "k", a, t) else {
            panic!()
        };
        // 処理中でも、内容が違えば、再利用の誤り
        assert!(matches!(s.begin(&who("p"), "k", b, t), Begin::Reused));
        g.finish(Some(saved(201)), t);
        assert!(matches!(s.begin(&who("p"), "k", b, t), Begin::Reused));
        // パスが違っても、違うリクエスト
        let c = fingerprint("POST", "/v1/sessions/x/prompts", b"a");
        assert!(matches!(s.begin(&who("p"), "k", c, t), Begin::Reused));
    }

    #[test]
    fn dropped_and_unsaved_attempts_can_be_retried() {
        let s = Arc::new(IdempotencyStore::new());
        let t = Instant::now();
        let fp = fingerprint("POST", "/p", b"");
        drop(s.begin(&who("p"), "k", fp, t)); // 切断
        assert_eq!(s.len(), 0);
        let Begin::Run(g) = s.begin(&who("p"), "k", fp, t) else {
            panic!()
        };
        g.finish(None, t); // 一時的な失敗
        assert!(matches!(s.begin(&who("p"), "k", fp, t), Begin::Run(_)));
    }

    #[test]
    fn keys_expire_and_the_store_is_bounded() {
        let s = Arc::new(IdempotencyStore::with(Duration::from_secs(10), 2, 2));
        let t = Instant::now();
        let fp = fingerprint("POST", "/p", b"");
        let Begin::Run(g) = s.begin(&who("p"), "k", fp, t) else {
            panic!()
        };
        g.finish(Some(saved(200)), t);
        let later = t + Duration::from_secs(11);
        assert!(matches!(s.begin(&who("p"), "k", fp, later), Begin::Run(_)));

        for (i, k) in ["a", "b", "c", "d"].iter().enumerate() {
            let now = t + Duration::from_secs(i as u64);
            if let Begin::Run(g) = s.begin(&who("p"), k, fp, now) {
                g.finish(Some(saved(200)), now);
            }
        }
        assert!(s.len() <= 2, "len = {}", s.len());
    }

    #[test]
    fn one_client_cannot_push_out_anothers_keys() {
        let s = Arc::new(IdempotencyStore::with(TTL, 100, 2));
        let t = Instant::now();
        let fp = fingerprint("POST", "/p", b"");
        let Begin::Run(g) = s.begin(&who("quiet"), "mine", fp, t) else {
            panic!()
        };
        g.finish(Some(saved(200)), t);
        for k in ["a", "b", "c", "d"] {
            if let Begin::Run(g) = s.begin(&who("noisy"), k, fp, t) {
                g.finish(Some(saved(200)), t);
            }
        }
        assert!(matches!(
            s.begin(&who("quiet"), "mine", fp, t),
            Begin::Replay(_)
        ));
        assert!(s.len() <= 3, "len = {}", s.len());
    }

    #[test]
    fn transient_failures_are_not_cached() {
        assert!(cacheable(StatusCode::CREATED));
        assert!(!cacheable(StatusCode::CONFLICT));
        assert!(!cacheable(StatusCode::NOT_FOUND));
        assert!(!cacheable(StatusCode::BAD_REQUEST));
        assert!(!cacheable(StatusCode::TOO_MANY_REQUESTS));
        assert!(!cacheable(StatusCode::SERVICE_UNAVAILABLE));
        assert!(!cacheable(StatusCode::BAD_GATEWAY));
    }

    #[test]
    fn key_format() {
        assert!(valid_key("3f2a-8c"));
        assert!(!valid_key(""));
        assert!(!valid_key("has space"));
        assert!(!valid_key("日本語"));
        assert!(!valid_key(&"x".repeat(256)));
        assert!(valid_key(&"x".repeat(255)));
    }
}
