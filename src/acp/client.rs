//! toboe 側の `AcpRuntime`。`toboe acp-host` の Unix ソケットを呼ぶだけの薄い層（設計 7.2）。
//!
//! ACP の状態（保留中の許可要求、直近の出力）はホストが持つので、toboe を再起動しても失われない。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;

use crate::inquiries::hex;
use crate::runtime::herdr::screen_hash;
use crate::runtime::{
    AgentSpec, Answer, ChoiceOption, Inquiry, Key, Runtime, RuntimeAgent, RuntimeError,
    RuntimeEvent, RuntimeHandle, SessionId, Snapshot, Status, StopMode, StopOutcome,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// `start` は、アダプタの初期化を待つので、長めに。
const START_TIMEOUT: Duration = Duration::from_secs(60);

pub struct AcpRuntime {
    socket: PathBuf,
    tx: broadcast::Sender<RuntimeEvent>,
}

impl AcpRuntime {
    /// ホストが、まだ起動していなくても作れる（最初の呼び出しで、つなぐ）。
    pub fn new(socket: impl Into<PathBuf>) -> Arc<Self> {
        let (tx, _) = broadcast::channel(1024);
        let rt = Arc::new(Self {
            socket: socket.into(),
            tx,
        });
        let (socket, tx) = (rt.socket.clone(), rt.tx.clone());
        tokio::spawn(subscribe_loop(socket, tx));
        rt
    }

    async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RuntimeError> {
        let unavailable = |e: std::io::Error| {
            tracing::debug!(error = %e, "the acp host is not reachable");
            RuntimeError::Unavailable(self.socket.display().to_string())
        };
        let io = async {
            let stream = UnixStream::connect(&self.socket)
                .await
                .map_err(unavailable)?;
            let (r, mut w) = stream.into_split();
            let mut line = serde_json::to_vec(&json!({"id":"1","method":method,"params":params}))
                .expect("json serializes");
            line.push(b'\n');
            w.write_all(&line).await.map_err(unavailable)?;
            let mut lines = BufReader::new(r).lines();
            let reply = lines
                .next_line()
                .await
                .map_err(unavailable)?
                .ok_or_else(|| {
                    RuntimeError::Protocol("the acp host closed the connection".into())
                })?;
            serde_json::from_str::<Value>(&reply)
                .map_err(|e| RuntimeError::Protocol(format!("invalid response: {e}")))
        };
        let reply = tokio::time::timeout(timeout, io)
            .await
            .map_err(|_| RuntimeError::Unavailable(self.socket.display().to_string()))??;
        if let Some(err) = reply.get("error") {
            return Err(map_error(
                err["code"].as_str().unwrap_or("error"),
                err["message"].as_str().unwrap_or(""),
            ));
        }
        Ok(reply["result"].clone())
    }
}

fn map_error(code: &str, message: &str) -> RuntimeError {
    match code {
        "not_found" => RuntimeError::NotFound,
        "already_exists" => RuntimeError::AlreadyExists,
        "start_failed" | "not_allowed" => RuntimeError::StartFailed(message.to_string()),
        "blocked" => RuntimeError::AgentBlocked,
        "stale" => RuntimeError::InquiryStale,
        other => RuntimeError::Runtime {
            code: other.to_string(),
            message: message.to_string(),
        },
    }
}

fn map_status(s: &str) -> Status {
    match s {
        "starting" => Status::Starting,
        "working" => Status::Working,
        "idle" => Status::Idle,
        "blocked" => Status::Blocked,
        _ => Status::Unknown,
    }
}

#[async_trait]
impl Runtime for AcpRuntime {
    async fn start(&self, spec: &AgentSpec) -> Result<RuntimeHandle, RuntimeError> {
        // 古い host（包まずに起動する）や、新しすぎる host には、つながない（fail-closed）
        let hello = self.call("hello", json!({}), REQUEST_TIMEOUT).await;
        // `forward_ports`（#69）を知らない host は、黙って無視する。つながらない理由が分からなくなるので、起動しない
        if let Ok(h) = &hello
            && !spec.forward_ports.is_empty()
            && h["forward_ports"] != json!(true)
        {
            return Err(RuntimeError::StartFailed(
                "the acp host does not support forward_ports (restart toboe-acp-host.service after an update)"
                    .into(),
            ));
        }
        let ok = matches!(&hello, Ok(h) if h["protocol"] == json!(super::host::PROTOCOL) && h["sandbox"] == json!(true));
        match hello {
            Ok(_) if ok => {}
            Err(e @ RuntimeError::Unavailable(_)) => return Err(e),
            _ => {
                return Err(RuntimeError::StartFailed(
                    "the acp host does not match this toboe (restart toboe-acp-host.service after an update)"
                        .into(),
                ));
            }
        }
        let env: serde_json::Map<String, Value> = spec
            .env
            .iter()
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect();
        self.call(
            "session.start",
            json!({"session_id": spec.session_id.as_str(), "command": spec.agent,
                   "args": spec.args, "cwd": spec.cwd, "env": env,
                   "roots": spec.roots, "forward_ports": spec.forward_ports}),
            START_TIMEOUT,
        )
        .await?;
        Ok(RuntimeHandle::new(spec.session_id.clone()))
    }

    async fn list(&self) -> Result<Vec<RuntimeAgent>, RuntimeError> {
        let r = self
            .call("session.list", json!({}), REQUEST_TIMEOUT)
            .await?;
        Ok(r["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| {
                Some(RuntimeAgent {
                    session_id: SessionId::parse(s["session_id"].as_str()?)?,
                    status: map_status(s["status"].as_str().unwrap_or("")),
                    agent: s["agent"].as_str().map(str::to_string),
                    restore_error: None,
                })
            })
            .collect())
    }

    async fn prompt(&self, h: &RuntimeHandle, text: &str) -> Result<(), RuntimeError> {
        self.call(
            "session.prompt",
            json!({"session_id": h.session_id.as_str(), "text": text}),
            REQUEST_TIMEOUT,
        )
        .await
        .map(|_| ())
    }

    async fn answer(
        &self,
        h: &RuntimeHandle,
        inquiry: &Inquiry,
        answer: &Answer,
    ) -> Result<(), RuntimeError> {
        let Answer::OptionId(option) = answer else {
            return Err(RuntimeError::Unsupported(
                "answering with keys (use option_id)",
            ));
        };
        self.call(
            "session.answer",
            json!({"session_id": h.session_id.as_str(),
                   "screen_hash": hex(&inquiry.screen_hash), "option_id": option}),
            REQUEST_TIMEOUT,
        )
        .await
        .map(|_| ())
    }

    async fn send_keys(&self, _: &RuntimeHandle, _: &[Key]) -> Result<(), RuntimeError> {
        Err(RuntimeError::Unsupported("raw keys"))
    }

    async fn snapshot(&self, h: &RuntimeHandle) -> Result<Snapshot, RuntimeError> {
        let r = self
            .call(
                "session.snapshot",
                json!({"session_id": h.session_id.as_str()}),
                REQUEST_TIMEOUT,
            )
            .await?;
        let text = r["text"].as_str().unwrap_or_default().to_string();
        let options = r["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| {
                Some(ChoiceOption {
                    id: o["id"].as_str()?.to_string(),
                    name: o["name"].as_str().unwrap_or("").to_string(),
                    kind: o["kind"].as_str().unwrap_or("").to_string(),
                })
            })
            .collect();
        Ok(Snapshot {
            hash: screen_hash(&text),
            text,
            options,
        })
    }

    async fn stop(
        &self,
        h: &RuntimeHandle,
        mode: &StopMode,
        wait: Duration,
    ) -> Result<StopOutcome, RuntimeError> {
        let mode = match mode {
            StopMode::Graceful { .. } => "graceful",
            StopMode::Force => "force",
        };
        let wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
        let r = self
            .call(
                "session.stop",
                json!({"session_id": h.session_id.as_str(), "mode": mode, "wait_ms": wait_ms}),
                wait + REQUEST_TIMEOUT,
            )
            .await?;
        Ok(if r["gone"].as_bool().unwrap_or(false) {
            StopOutcome::Gone
        } else {
            StopOutcome::StillPresent
        })
    }

    fn events(&self) -> BoxStream<'static, RuntimeEvent> {
        BroadcastStream::new(self.tx.subscribe())
            .map(|r| match r {
                Ok(ev) => ev,
                Err(BroadcastStreamRecvError::Lagged(_)) => RuntimeEvent::Resync,
            })
            .boxed()
    }
}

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
    w.write_all(b"{\"id\":\"sub\",\"method\":\"events.subscribe\",\"params\":{}}\n")
        .await?;
    let mut lines = BufReader::new(r).lines();
    let _ = tx.send(RuntimeEvent::Resync);
    // 最初の 1 行は、購読の応答
    let _ = lines.next_line().await?;
    while let Some(line) = lines.next_line().await? {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let sid = v["session_id"].as_str().and_then(SessionId::parse);
        let ev = match (v["event"].as_str(), sid) {
            (Some("status"), Some(session_id)) => RuntimeEvent::Status {
                status: map_status(v["status"].as_str().unwrap_or("")),
                session_id,
                agent: None,
            },
            (Some("exited"), Some(session_id)) => RuntimeEvent::Exited { session_id },
            _ => RuntimeEvent::Resync,
        };
        let _ = tx.send(ev);
    }
    Ok(())
}
