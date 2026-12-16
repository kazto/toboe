//! セッションのイベント（SSE の土台、設計 8.5）。
//!
//! - イベント ID は `<起動ID>-<連番>`。起動 ID は、toboe を起動するたびに新しく作る。連番は、
//!   全セッションを通して増える（横断のストリーム #14 で、同じ ID を使えるように）
//! - イベントは、セッションごとのリングバッファ（メモリ上、`event_buffer` 件）に持つ。永続化しない
//! - 再接続したクライアントには、`Last-Event-ID` より後のイベントを再送する。送り直せないとき
//!   （起動 ID が違う、バッファから溢れた、ID が読めない）は、`reset` を送って、状態を取り直させる
//! - 画面の内容（`output`）は、ここに入れない。接続ごとに、その場で作って送るだけで、保存も
//!   再送もしない（設計 5.4）

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use serde_json::json;
use tokio::sync::broadcast;

use crate::runtime::SessionId;

/// 状態と、停止の失敗の有無。変わったときだけ、`status` を出す。
type Last = (&'static str, bool);

#[derive(Clone, Debug)]
pub struct Event {
    pub seq: u64,
    pub kind: &'static str,
    /// JSON。
    pub data: Arc<str>,
}

struct Log {
    ring: VecDeque<Event>,
    /// バッファから追い出した、最も新しいイベントの連番。これ以前のイベントは、再送できない。
    dropped_to: u64,
    /// `None`：終了して、閉じた。
    tx: Option<broadcast::Sender<Event>>,
    last: Option<Last>,
}

struct Inner {
    next: u64,
    logs: HashMap<SessionId, Log>,
}

pub struct EventHub {
    boot: String,
    cap: usize,
    inner: Mutex<Inner>,
}

/// `subscribe` の結果。
pub struct Subscription {
    /// 送り直せない理由。あれば、最初に `reset` を送る。
    pub reset: Option<&'static str>,
    pub replay: Vec<Event>,
    /// 今の状態（`replay` の後に、ID なしで送る。クライアントが最新の状態を得られるように）。
    pub current: Option<Last>,
    /// `None`：セッションはすでに終了している。
    pub live: Option<broadcast::Receiver<Event>>,
}

impl EventHub {
    pub fn new(cap: usize) -> Self {
        Self {
            boot: uuid::Uuid::now_v7().simple().to_string(),
            cap: cap.max(1),
            inner: Mutex::new(Inner {
                next: 1,
                logs: HashMap::new(),
            }),
        }
    }

    pub fn event_id(&self, ev: &Event) -> String {
        format!("{}-{}", self.boot, ev.seq)
    }

    fn new_log(&self) -> Log {
        Log {
            ring: VecDeque::new(),
            dropped_to: 0,
            tx: Some(broadcast::channel(self.cap).0),
            last: None,
        }
    }

    fn push(&self, inner: &mut Inner, id: &SessionId, kind: &'static str, data: String) {
        let seq = inner.next;
        inner.next += 1;
        let log = inner
            .logs
            .entry(id.clone())
            .or_insert_with(|| self.new_log());
        let ev = Event {
            seq,
            kind,
            data: data.into(),
        };
        log.ring.push_back(ev.clone());
        while log.ring.len() > self.cap {
            if let Some(old) = log.ring.pop_front() {
                log.dropped_to = old.seq;
            }
        }
        if let Some(tx) = &log.tx {
            // 受け取る側がいなくても、エラーではない
            let _ = tx.send(ev);
        }
    }

    /// 状態を知らせる。前に出したものと同じなら、何もしない。`exited` になったら、`exit` も出して、
    /// バッファを解放し、ストリームを閉じる。
    pub fn announce_status(&self, id: &SessionId, status: &'static str, stop_error: bool) {
        let mut inner = self.inner.lock().expect("not poisoned");
        let log = inner
            .logs
            .entry(id.clone())
            .or_insert_with(|| self.new_log());
        if log.last == Some((status, stop_error)) {
            return;
        }
        log.last = Some((status, stop_error));
        if log.tx.is_none() {
            return; // すでに閉じている
        }
        let mut data = json!({"session_id": id.as_str(), "status": status});
        if stop_error {
            data["stop_error"] = json!("could not confirm that the session ended");
        }
        self.push(&mut inner, id, "status", data.to_string());
        if status == "exited" {
            self.push(
                &mut inner,
                id,
                "exit",
                json!({"session_id": id.as_str()}).to_string(),
            );
            // 終了したセッションのバッファは、すぐに解放する（設計 6.6）
            let last_seq = inner.next - 1;
            if let Some(log) = inner.logs.get_mut(id) {
                log.ring.clear();
                log.dropped_to = last_seq;
                log.tx = None; // 受信側は、残りのイベントを受け取ったあと、閉じる
            }
        }
    }

    /// 購読する。`Last-Event-ID` があれば、それより後のイベントを `replay` に入れる。
    /// 再送と、以後のイベントの間に、抜けも重複もない（同じ鍵の中で行う）。
    pub fn subscribe(&self, id: &SessionId, last_event_id: Option<&str>) -> Subscription {
        let mut inner = self.inner.lock().expect("not poisoned");
        let log = inner
            .logs
            .entry(id.clone())
            .or_insert_with(|| self.new_log());
        let mut reset = None;
        let mut after = 0;
        if let Some(raw) = last_event_id {
            match raw.rsplit_once('-') {
                Some((boot, seq)) if boot == self.boot => match seq.parse::<u64>() {
                    // 追い出したあとのイベントを含めて、続きを受け取れない
                    Ok(seq) if seq < log.dropped_to => reset = Some("buffer_overflow"),
                    Ok(seq) => after = seq,
                    Err(_) => reset = Some("invalid_last_event_id"),
                },
                // toboe が再起動した
                Some((boot, _)) if boot.len() == self.boot.len() => {
                    reset = Some("server_restarted")
                }
                _ => reset = Some("invalid_last_event_id"),
            }
        }
        let replay = if reset.is_some() {
            Vec::new()
        } else {
            log.ring.iter().filter(|e| e.seq > after).cloned().collect()
        };
        Subscription {
            reset,
            replay,
            current: log.last,
            live: log.tx.as_ref().map(|tx| tx.subscribe()),
        }
    }

    /// 動作確認用：保持しているイベントの数。
    pub fn buffered(&self, id: &SessionId) -> usize {
        self.inner
            .lock()
            .expect("not poisoned")
            .logs
            .get(id)
            .map_or(0, |l| l.ring.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> SessionId {
        SessionId::parse("ses_0123456789abcdef").unwrap()
    }

    #[test]
    fn unchanged_status_is_not_repeated() {
        let hub = EventHub::new(10);
        hub.announce_status(&id(), "idle", false);
        hub.announce_status(&id(), "idle", false);
        hub.announce_status(&id(), "working", false);
        assert_eq!(hub.buffered(&id()), 2);
        // 停止の失敗が付いたら、変化として出す
        hub.announce_status(&id(), "stopping", false);
        hub.announce_status(&id(), "stopping", true);
        assert_eq!(hub.buffered(&id()), 4);
    }

    #[test]
    fn the_buffer_is_capped_and_exit_frees_it() {
        let hub = EventHub::new(3);
        for s in ["a", "b", "c", "d", "e"] {
            hub.announce_status(&id(), Box::leak(s.to_string().into_boxed_str()), false);
        }
        assert_eq!(hub.buffered(&id()), 3);
        hub.announce_status(&id(), "exited", false);
        assert_eq!(hub.buffered(&id()), 0, "freed at exit");
        // 終わったあとの知らせは、出さない
        hub.announce_status(&id(), "exited", false);
        hub.announce_status(&id(), "idle", false);
        assert_eq!(hub.buffered(&id()), 0);
        assert!(hub.subscribe(&id(), None).live.is_none());
    }

    #[test]
    fn ids_have_the_boot_id_and_replay_is_exact() {
        let hub = EventHub::new(10);
        hub.announce_status(&id(), "idle", false);
        hub.announce_status(&id(), "working", false);
        hub.announce_status(&id(), "blocked", false);
        let all = hub.subscribe(&id(), None);
        assert!(all.reset.is_none());
        assert_eq!(all.replay.len(), 3);
        assert_eq!(all.current, Some(("blocked", false)));
        let first = hub.event_id(&all.replay[0]);
        assert!(first.ends_with(&format!("-{}", all.replay[0].seq)));
        let later = hub.subscribe(&id(), Some(&first));
        assert!(later.reset.is_none());
        assert_eq!(later.replay.len(), 2);
        let last = hub.event_id(&all.replay[2]);
        assert!(hub.subscribe(&id(), Some(&last)).replay.is_empty());
    }

    #[test]
    fn unusable_last_event_ids_reset() {
        let hub = EventHub::new(2);
        for s in ["a", "b", "c", "d"] {
            hub.announce_status(&id(), Box::leak(s.to_string().into_boxed_str()), false);
        }
        let old = format!("{}-1", hub.boot);
        assert_eq!(
            hub.subscribe(&id(), Some(&old)).reset,
            Some("buffer_overflow")
        );
        let other_boot = format!("{}-3", "0".repeat(hub.boot.len()));
        assert_eq!(
            hub.subscribe(&id(), Some(&other_boot)).reset,
            Some("server_restarted")
        );
        for bad in ["", "x", "abc-def", "-", &format!("{}-x", hub.boot), "1-2-3"] {
            assert_eq!(
                hub.subscribe(&id(), Some(bad)).reset,
                Some("invalid_last_event_id"),
                "{bad:?}"
            );
        }
        // reset のときは、再送しない
        assert!(hub.subscribe(&id(), Some(&old)).replay.is_empty());
    }

    #[test]
    fn events_of_different_sessions_are_separate_but_share_one_sequence() {
        let hub = EventHub::new(10);
        let other = SessionId::parse("ses_fedcba9876543210").unwrap();
        hub.announce_status(&id(), "idle", false);
        hub.announce_status(&other, "idle", false);
        hub.announce_status(&id(), "working", false);
        let a = hub.subscribe(&id(), None).replay;
        let b = hub.subscribe(&other, None).replay;
        assert_eq!((a.len(), b.len()), (2, 1));
        assert!(a[0].seq < b[0].seq && b[0].seq < a[1].seq);
    }
}
