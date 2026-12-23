//! herdr（ターミナルマルチプレクサ）の Unix ソケット API を使う実行基盤（設計 6章、
//! `docs/herdr-api-notes.md`）。
//!
//! - 1 リクエストにつき 1 接続（NDJSON を 1 行送って、1 行受け取る）。状態を持たないので、
//!   herdr の再起動後も、そのまま使える
//! - 購読は、専用の接続を張り続ける。切れたら再接続し、購読者には [`RuntimeEvent::Resync`] を送る
//! - セッションの結び付けは、pane の `label`（セッション ID）で行う。`pane_id` は場所に基づく
//!   ID で再利用されうるので、永続的な識別子にしない

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;

use super::shell::exec_line;
use super::{
    AgentSpec, Answer, Inquiry, Key, Runtime, RuntimeAgent, RuntimeError, RuntimeEvent,
    RuntimeHandle, SessionId, Snapshot, Status, StopMode, StopOutcome,
};

/// 対応する herdr の API のバージョン（`ping` の `protocol`）。
pub const SUPPORTED_PROTOCOL: u32 = 22;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(200);
/// エージェントが検知されるまで待つ時間。
const START_TIMEOUT: Duration = Duration::from_secs(30);

/// herdr の `agent_status` を toboe の状態にする（設計 6.2）。
///
/// `agent` が `None`（エージェントが検知されていない）なら、`Starting`。起動の途中か、エージェントが
/// 終わってシェルに戻った状態で、どちらも「指示を受け付けない」ので同じ扱いにする。
pub fn map_status(agent_status: &str, agent: Option<&str>) -> Status {
    if agent.is_none() {
        return Status::Starting;
    }
    match agent_status {
        "working" => Status::Working,
        "idle" | "done" => Status::Idle,
        "blocked" => Status::Blocked,
        _ => Status::Unknown,
    }
}

pub struct HerdrRuntime {
    socket: PathBuf,
    version: Mutex<String>,
    /// `ping` の `protocol` を確認し終えたか。確認するまでは、他のメソッドを送らない。
    verified: AtomicBool,
    start_timeout: Duration,
    tx: broadcast::Sender<RuntimeEvent>,
}

impl HerdrRuntime {
    /// 接続して、API のバージョンを確かめる。対応していなければ、エラーにする（起動を拒否する）。
    pub async fn connect(socket: impl Into<PathBuf>) -> Result<Arc<Self>, RuntimeError> {
        Self::connect_with(socket, START_TIMEOUT).await
    }

    /// `start_timeout`：エージェントが検知されるまで待つ時間。
    pub async fn connect_with(
        socket: impl Into<PathBuf>,
        start_timeout: Duration,
    ) -> Result<Arc<Self>, RuntimeError> {
        let rt = Self::build(socket.into(), start_timeout);
        rt.verify().await?;
        rt.spawn_subscription();
        Ok(rt)
    }

    /// まだ確認せずに作る。herdr より先に toboe が起動しても、動けるようにするため。最初の呼び出しで
    /// `protocol` を確認し、対応していなければ、その呼び出しはエラーになる。
    pub fn lazy(socket: impl Into<PathBuf>) -> Arc<Self> {
        let rt = Self::build(socket.into(), START_TIMEOUT);
        rt.spawn_subscription();
        rt
    }

    fn build(socket: PathBuf, start_timeout: Duration) -> Arc<Self> {
        let (tx, _) = broadcast::channel(1024);
        Arc::new(Self {
            socket,
            version: Mutex::new("unknown".into()),
            verified: AtomicBool::new(false),
            start_timeout,
            tx,
        })
    }

    fn spawn_subscription(&self) {
        tokio::spawn(subscribe_loop(self.socket.clone(), self.tx.clone()));
    }

    /// `ping` を送って、`protocol` が対応する値かを確かめる。
    pub async fn verify(&self) -> Result<(), RuntimeError> {
        let pong = call(&self.socket, "ping", json!({})).await?;
        let found = pong["protocol"]
            .as_u64()
            .ok_or_else(|| RuntimeError::Protocol("ping has no protocol".into()))?
            as u32;
        if found != SUPPORTED_PROTOCOL {
            return Err(RuntimeError::UnsupportedProtocol {
                found,
                expected: SUPPORTED_PROTOCOL,
            });
        }
        *self.version.lock().expect("not poisoned") =
            pong["version"].as_str().unwrap_or("unknown").to_string();
        self.verified.store(true, Ordering::Release);
        Ok(())
    }

    /// herdr のバージョン（監査ログ用）。確認する前は `unknown`。
    pub fn version(&self) -> String {
        self.version.lock().expect("not poisoned").clone()
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, RuntimeError> {
        if !self.verified.load(Ordering::Acquire) {
            self.verify().await?;
        }
        call(&self.socket, method, params).await
    }

    /// セッション ID の pane を探す。
    async fn find(&self, id: &SessionId) -> Result<Pane, RuntimeError> {
        let mut found: Vec<Pane> = self
            .panes()
            .await?
            .into_iter()
            .filter(|p| p.session.as_ref() == Some(id))
            .collect();
        match found.len() {
            0 => Err(RuntimeError::NotFound),
            1 => Ok(found.remove(0)),
            // 同じ label が複数ある。どれに送るかを決められないので、何もしない
            _ => Err(RuntimeError::Protocol("duplicate session label".into())),
        }
    }

    async fn panes(&self) -> Result<Vec<Pane>, RuntimeError> {
        let r = self.call("pane.list", json!({})).await?;
        let list = r["panes"]
            .as_array()
            .ok_or_else(|| RuntimeError::Protocol("pane.list has no panes".into()))?;
        Ok(list.iter().map(Pane::from_json).collect())
    }

    async fn read_visible(&self, pane_id: &str) -> Result<String, RuntimeError> {
        let r = self
            .call(
                "pane.read",
                json!({"pane_id": pane_id, "source": "visible", "strip_ansi": true}),
            )
            .await?;
        r["read"]["text"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| RuntimeError::Protocol("pane.read has no text".into()))
    }

    async fn send_keys_to(&self, pane_id: &str, keys: &[Key]) -> Result<(), RuntimeError> {
        let keys: Vec<&str> = keys.iter().map(Key::as_str).collect();
        self.call("pane.send_keys", json!({"pane_id": pane_id, "keys": keys}))
            .await
            .map(|_| ())
            .map_err(|e| match e {
                RuntimeError::Runtime { code, message } if code == "invalid_key" => {
                    RuntimeError::InvalidKey(message)
                }
                other => other,
            })
    }

    /// pane がなくなるまで、`wait` の間待つ。
    async fn wait_gone(&self, id: &SessionId, wait: Duration) -> Result<StopOutcome, RuntimeError> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            match self.find(id).await {
                Err(RuntimeError::NotFound) => return Ok(StopOutcome::Gone),
                Err(e) => return Err(e),
                Ok(_) => {}
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(StopOutcome::StillPresent);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
}

#[derive(Debug, Clone)]
struct Pane {
    pane_id: String,
    session: Option<SessionId>,
    agent: Option<String>,
    agent_status: String,
    restore_error: Option<String>,
}

impl Pane {
    fn from_json(v: &Value) -> Self {
        Self {
            pane_id: v["pane_id"].as_str().unwrap_or_default().to_string(),
            session: v["label"].as_str().and_then(SessionId::parse),
            agent: v["agent"].as_str().map(str::to_string),
            agent_status: v["agent_status"].as_str().unwrap_or("unknown").to_string(),
            restore_error: v["restore_error"].as_str().map(str::to_string),
        }
    }

    fn status(&self) -> Status {
        map_status(&self.agent_status, self.agent.as_deref())
    }
}

/// 1 リクエストを送って、`result` を返す。
async fn call(socket: &Path, method: &str, params: Value) -> Result<Value, RuntimeError> {
    let fut = async {
        let stream = UnixStream::connect(socket)
            .await
            .map_err(|e| RuntimeError::Unavailable(e.kind().to_string()))?;
        let (r, mut w) = stream.into_split();
        // `id` は文字列でなければならない（herdr の仕様）
        let req = json!({"id": "toboe", "method": method, "params": params});
        let mut line = serde_json::to_vec(&req).expect("a json value serializes");
        line.push(b'\n');
        w.write_all(&line)
            .await
            .map_err(|e| RuntimeError::Unavailable(e.kind().to_string()))?;
        let mut reader = BufReader::new(r);
        let mut resp = String::new();
        let n = reader
            .read_line(&mut resp)
            .await
            .map_err(|e| RuntimeError::Unavailable(e.kind().to_string()))?;
        if n == 0 {
            return Err(RuntimeError::Unavailable("connection closed".into()));
        }
        parse_response(&resp)
    };
    tokio::time::timeout(REQUEST_TIMEOUT, fut)
        .await
        .map_err(|_| RuntimeError::Unavailable("timeout".into()))?
}

fn parse_response(line: &str) -> Result<Value, RuntimeError> {
    let v: Value =
        serde_json::from_str(line).map_err(|_| RuntimeError::Protocol("not json".into()))?;
    if let Some(err) = v.get("error") {
        let code = err["code"].as_str().unwrap_or("unknown").to_string();
        let message = err["message"].as_str().unwrap_or_default().to_string();
        return Err(if code.ends_with("not_found") {
            RuntimeError::NotFound
        } else {
            RuntimeError::Runtime { code, message }
        });
    }
    v.get("result")
        .cloned()
        .ok_or_else(|| RuntimeError::Protocol("no result".into()))
}

/// 購読の接続を張り続ける。切れたら再接続し、そのたびに `Resync` を送る。
async fn subscribe_loop(socket: PathBuf, tx: broadcast::Sender<RuntimeEvent>) {
    let mut backoff = Duration::from_millis(200);
    loop {
        let _ = subscribe_once(&socket, &tx).await;
        // 切れている間のイベントは、取りこぼしている
        let _ = tx.send(RuntimeEvent::Resync);
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
}

async fn subscribe_once(
    socket: &Path,
    tx: &broadcast::Sender<RuntimeEvent>,
) -> std::io::Result<()> {
    let stream = UnixStream::connect(socket).await?;
    let (r, mut w) = stream.into_split();
    let req = json!({"id": "toboe-sub", "method": "events.subscribe", "params": {
    "subscriptions": [
        {"type": "pane.created"}, {"type": "pane.updated"},
        {"type": "pane.closed"}, {"type": "pane.exited"},
    ]}});
    let mut line = serde_json::to_vec(&req).expect("a json value serializes");
    line.push(b'\n');
    w.write_all(&line).await?;
    let mut lines = BufReader::new(r).lines();
    // pane_id と、セッション ID の対応（閉じた pane のイベントには label がないため）
    let mut known: HashMap<String, SessionId> = HashMap::new();
    let mut started = false;
    // 購読を始めた時点より前の状態は、`list()` で取る
    let _ = tx.send(RuntimeEvent::Resync);
    while let Some(line) = lines.next_line().await? {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if !started {
            if v.get("error").is_some() {
                return Err(std::io::Error::other("subscribe failed"));
            }
            started = true;
            continue;
        }
        for ev in translate_event(&v, &mut known) {
            let _ = tx.send(ev);
        }
    }
    Ok(())
}

/// herdr のイベントを、toboe のイベントにする。
fn translate_event(v: &Value, known: &mut HashMap<String, SessionId>) -> Vec<RuntimeEvent> {
    let data = &v["data"];
    match v["event"].as_str() {
        Some("pane_created" | "pane_updated") => {
            let pane = Pane::from_json(&data["pane"]);
            let Some(session_id) = pane.session.clone() else {
                return vec![];
            };
            known.insert(pane.pane_id.clone(), session_id.clone());
            vec![RuntimeEvent::Status {
                session_id,
                status: pane.status(),
                agent: pane.agent,
            }]
        }
        Some("pane_closed" | "pane_exited") => {
            let id = data["pane_id"]
                .as_str()
                .or_else(|| data["pane"]["pane_id"].as_str());
            match id.and_then(|id| known.remove(id)) {
                Some(session_id) => vec![RuntimeEvent::Exited { session_id }],
                // 対応が分からない閉じ方は、取りこぼしと同じに扱う
                None => vec![RuntimeEvent::Resync],
            }
        }
        _ => vec![],
    }
}

#[async_trait]
impl Runtime for HerdrRuntime {
    async fn start(&self, spec: &AgentSpec) -> Result<RuntimeHandle, RuntimeError> {
        match self.find(&spec.session_id).await {
            Ok(_) => return Err(RuntimeError::AlreadyExists),
            Err(RuntimeError::NotFound) => {}
            Err(e) => return Err(e),
        }
        let line = exec_line(&spec.agent, &spec.args)
            .map_err(|e| RuntimeError::StartFailed(e.to_string()))?;
        let cwd = spec
            .cwd
            .to_str()
            .ok_or_else(|| RuntimeError::StartFailed("workspace is not utf-8".into()))?;

        let created = self
            .call(
                "workspace.create",
                json!({"label": spec.session_id.as_str(), "cwd": cwd, "env": spec.env, "focus": false}),
            )
            .await?;
        let pane_id = created["root_pane"]["pane_id"]
            .as_str()
            .ok_or_else(|| RuntimeError::Protocol("workspace.create has no root pane".into()))?
            .to_string();

        // 以降の失敗では、作った pane を閉じる
        let started = async {
            self.call(
                "pane.rename",
                json!({"pane_id": pane_id, "label": spec.session_id.as_str()}),
            )
            .await?;
            self.call(
                "pane.send_input",
                json!({"pane_id": pane_id, "text": line, "keys": ["enter"]}),
            )
            .await?;
            let deadline = tokio::time::Instant::now() + self.start_timeout;
            loop {
                let info = self.call("pane.get", json!({"pane_id": pane_id})).await;
                match info {
                    Ok(v) if v["pane"]["agent"].is_string() => return Ok(()),
                    Ok(_) => {}
                    Err(RuntimeError::NotFound) => {
                        return Err(RuntimeError::StartFailed("the pane closed".into()));
                    }
                    Err(e) => return Err(e),
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(RuntimeError::StartFailed(
                        "the agent was not detected".into(),
                    ));
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        }
        .await;

        match started {
            Ok(()) => Ok(RuntimeHandle::new(spec.session_id.clone())),
            Err(e) => {
                let _ = self.call("pane.close", json!({"pane_id": pane_id})).await;
                Err(e)
            }
        }
    }

    async fn list(&self) -> Result<Vec<RuntimeAgent>, RuntimeError> {
        Ok(self
            .panes()
            .await?
            .into_iter()
            .filter_map(|p| {
                let status = p.status();
                Some(RuntimeAgent {
                    session_id: p.session?,
                    status,
                    agent: p.agent,
                    restore_error: p.restore_error,
                })
            })
            .collect())
    }

    async fn prompt(&self, h: &RuntimeHandle, text: &str) -> Result<(), RuntimeError> {
        let pane = self.find(&h.session_id).await?;
        match self
            .call(
                "agent.prompt",
                json!({"target": pane.pane_id, "text": text}),
            )
            .await
        {
            // `blocked` のときは、何も送られずに `agent_blocked` が返る
            Ok(v) if v["type"] == "agent_blocked" => Err(RuntimeError::AgentBlocked),
            Err(RuntimeError::Runtime { code, .. }) if code == "agent_blocked" => {
                Err(RuntimeError::AgentBlocked)
            }
            Ok(_) => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn answer(
        &self,
        h: &RuntimeHandle,
        inquiry: &Inquiry,
        answer: &Answer,
    ) -> Result<(), RuntimeError> {
        let keys = match answer {
            Answer::Keys(k) => k,
            Answer::OptionId(_) => {
                return Err(RuntimeError::Unsupported("answering by option id"));
            }
        };
        let pane = self.find(&h.session_id).await?;
        // 画面が変わっていたら、問い合わせは古い。別の質問に答えてしまわないよう、送らない
        let text = self.read_visible(&pane.pane_id).await?;
        if visible_hash(&text) != inquiry.screen_hash {
            return Err(RuntimeError::InquiryStale);
        }
        self.send_keys_to(&pane.pane_id, keys).await
    }

    async fn send_keys(&self, h: &RuntimeHandle, keys: &[Key]) -> Result<(), RuntimeError> {
        let pane = self.find(&h.session_id).await?;
        self.send_keys_to(&pane.pane_id, keys).await
    }

    async fn snapshot(&self, h: &RuntimeHandle) -> Result<Snapshot, RuntimeError> {
        let pane = self.find(&h.session_id).await?;
        let text = self.read_visible(&pane.pane_id).await?;
        let hash = visible_hash(&text);
        Ok(Snapshot {
            text,
            hash,
            options: Vec::new(),
        })
    }

    async fn stop(
        &self,
        h: &RuntimeHandle,
        mode: &StopMode,
        wait: Duration,
    ) -> Result<StopOutcome, RuntimeError> {
        let pane = match self.find(&h.session_id).await {
            Ok(p) => p,
            Err(RuntimeError::NotFound) => return Ok(StopOutcome::Gone),
            Err(e) => return Err(e),
        };
        match mode {
            StopMode::Graceful { keys } => {
                if let Err(e) = self.send_keys_to(&pane.pane_id, keys).await {
                    // 1 回目のキーでエージェントが終わって、pane が閉じることがある（2 回目の送信は失敗する）。
                    // pane がなくなっていれば、成功
                    // 閉じるのが、わずかに遅れることがあるので、少し待つ
                    for _ in 0..20 {
                        if matches!(self.find(&h.session_id).await, Err(RuntimeError::NotFound)) {
                            return Ok(StopOutcome::Gone);
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    return Err(e);
                }
            }
            StopMode::Force => {
                self.call("pane.close", json!({"pane_id": pane.pane_id}))
                    .await
                    .or_else(|e| match e {
                        RuntimeError::NotFound => Ok(Value::Null),
                        other => Err(other),
                    })?;
            }
        }
        self.wait_gone(&h.session_id, wait).await
    }

    fn events(&self) -> BoxStream<'static, RuntimeEvent> {
        BroadcastStream::new(self.tx.subscribe())
            .map(|r| match r {
                Ok(ev) => ev,
                // 受け取りが遅れて、取りこぼした
                Err(BroadcastStreamRecvError::Lagged(_)) => RuntimeEvent::Resync,
            })
            .boxed()
    }
}

/// 画面の内容のハッシュ。
pub fn screen_hash(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

/// 端末の画面のハッシュ。行頭の `●` の点滅を無視する。
///
/// Claude Code は、許可を待つ間も、実行中のツールの行頭の `●` を点滅させる（消えている間は空白）。
/// そのまま比べると、同じ質問が数秒ごとに別の問い合わせになり、読んでから答えることができない。
/// 無視するのは、この 1 文字だけ。コマンドや選択肢が変われば、ハッシュも変わる。
pub fn visible_hash(text: &str) -> [u8; 32] {
    let steady: Vec<String> = text
        .split('\n')
        .map(|line| match line.strip_prefix('●') {
            Some(rest) => format!(" {rest}"),
            None => line.to_string(),
        })
        .collect();
    screen_hash(&steady.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_mapping_follows_the_design_table() {
        let some = Some("claude");
        assert_eq!(map_status("working", some), Status::Working);
        assert_eq!(map_status("idle", some), Status::Idle);
        assert_eq!(map_status("done", some), Status::Idle);
        assert_eq!(map_status("blocked", some), Status::Blocked);
        assert_eq!(map_status("unknown", some), Status::Unknown);
        // 知らない値は、`unknown` に倒す（herdr に新しい状態が増えても API は変わらない）
        assert_eq!(map_status("brand-new", some), Status::Unknown);
        // エージェントが検知されていなければ、状態に関わらず `starting`
        assert_eq!(map_status("idle", None), Status::Starting);
        assert_eq!(map_status("blocked", None), Status::Starting);
    }

    #[test]
    fn only_the_blinking_marker_is_ignored_when_comparing_screens() {
        let on = "● Creating a.txt\n  $ echo hi\n ❯ 1. Yes\n   4. No";
        let off = "  Creating a.txt\n  $ echo hi\n ❯ 1. Yes\n   4. No";
        assert_ne!(screen_hash(on), screen_hash(off));
        assert_eq!(visible_hash(on), visible_hash(off));
        // 点滅していない画面では、`screen_hash` と同じ
        assert_eq!(visible_hash(off), screen_hash(off));
        // 質問、選択肢、選択の位置が変われば、別の画面。行の途中の `●` も、区別する
        for other in [
            on.replace("echo hi", "rm -rf x"),
            on.replace("1. Yes", "1. Always"),
            on.replace(" ❯ 1. Yes\n   4. No", "   1. Yes\n ❯ 4. No"),
            on.replace("echo hi", "echo ●"),
        ] {
            assert_ne!(visible_hash(on), visible_hash(&other), "{other}");
        }
    }

    fn sid() -> SessionId {
        SessionId::parse("ses_0123456789abcdef").unwrap()
    }

    #[test]
    fn events_are_translated_and_closed_panes_use_the_remembered_id() {
        let mut known = HashMap::new();
        let upd = json!({"event":"pane_updated","data":{"pane":{
            "pane_id":"w1:p1","label":"ses_0123456789abcdef","agent":"claude","agent_status":"blocked"}}});
        assert_eq!(
            translate_event(&upd, &mut known),
            vec![RuntimeEvent::Status {
                session_id: sid(),
                status: Status::Blocked,
                agent: Some("claude".into())
            }]
        );
        // label のない pane（toboe のものではない）は、無視する
        let other = json!({"event":"pane_updated","data":{"pane":{"pane_id":"w2:p1","agent_status":"idle"}}});
        assert!(translate_event(&other, &mut known).is_empty());

        let closed = json!({"event":"pane_closed","data":{"pane_id":"w1:p1"}});
        assert_eq!(
            translate_event(&closed, &mut known),
            vec![RuntimeEvent::Exited { session_id: sid() }]
        );
        // 対応が分からない pane の終了は、取りこぼしの可能性として扱う
        assert_eq!(
            translate_event(&closed, &mut known),
            vec![RuntimeEvent::Resync]
        );
    }

    #[test]
    fn responses_are_parsed() {
        assert_eq!(
            parse_response(r#"{"id":"x","result":{"a":1}}"#).unwrap()["a"],
            1
        );
        assert!(matches!(
            parse_response(r#"{"id":"x","error":{"code":"pane_not_found","message":"m"}}"#),
            Err(RuntimeError::NotFound)
        ));
        assert!(matches!(
            parse_response(r#"{"id":"x","error":{"code":"invalid_request","message":"m"}}"#),
            Err(RuntimeError::Runtime { .. })
        ));
        assert!(matches!(
            parse_response("garbage"),
            Err(RuntimeError::Protocol(_))
        ));
        assert!(matches!(
            parse_response("{}"),
            Err(RuntimeError::Protocol(_))
        ));
    }
}
