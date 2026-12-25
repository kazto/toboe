//! `toboe acp-host`: ACP のアダプタを持つ常駐プロセス。
//!
//! toboe とは、Unix ソケット上の NDJSON でつながる（1 行 1 リクエスト、`{"id","method","params"}` →
//! `{"id","result"}` または `{"id","error":{"code","message"}}`）。ホストは ACP のクライアントとして
//! アダプタと話し、状態・保留中の許可要求・直近の出力を覚える。toboe は、その状態を読み、回答を渡す。
//!
//! 安全：
//! - 起動できるのは、ホストの起動時に `--allow` で指定した実行ファイルだけ（ソケットに書けても、任意の
//!   コマンドは実行できない）
//! - アダプタの標準エラー出力は、捨てる（秘密を含みうる）。出力の内容は、ログに書かない
//! - アダプタの出力は、メモリ上の直近の分（32 KiB）だけ。ディスクには書かない

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::runtime::herdr::screen_hash;

/// 出力を覚える量。
const TAIL_MAX: usize = 32 * 1024;
/// アダプタが返す 1 行の上限。超えたら、そのセッションを終わらせる。
const LINE_MAX: usize = 4 * 1024 * 1024;
/// ホストのプロトコルの番号。client は、`session.start` の前に確かめる（合わなければ、起動しない）。
pub const PROTOCOL: u64 = 2;
const INIT_TIMEOUT: Duration = Duration::from_secs(30);
/// 保留できる許可要求の上限。超えた要求だけ、`cancelled` で答える。
const PERMISSION_QUEUE_MAX: usize = 16;

#[derive(Clone, Debug)]
pub struct HostConfig {
    /// 起動してよい実行ファイル（絶対パス）。
    pub allow: Vec<PathBuf>,
    /// アダプタを包む `bwrap` の設定（設定ファイルの `[sandbox]`）。逃げ道はない。
    pub sandbox: crate::config::Sandbox,
    /// 自動で隠すもの（設定ファイルから。ホスト自身のソケットのディレクトリを含む）。
    pub auto: crate::runtime::sandbox::AutoHidden,
    /// セッションごとのプロキシのソケットを置く場所（ホストのソケットのディレクトリの下など。エージェントから隠れる）。
    pub net_base: std::path::PathBuf,
    /// サンドボックスの中で、中継（`net-bridge`）を動かす `toboe`（ふつうは、動いている `toboe` 自身）。
    pub net_exe: std::path::PathBuf,
}

#[derive(Clone, Debug)]
enum Ev {
    Status {
        id: String,
        status: &'static str,
    },
    Exited {
        id: String,
    },
    /// 受け取りが遅れて、取りこぼした。
    Resync,
}

#[derive(Clone, Debug)]
struct Opt {
    id: String,
    name: String,
    kind: String,
}

struct Pending {
    rpc_id: Value,
    options: Vec<Opt>,
    text: String,
}

#[derive(Default)]
struct St {
    tail: String,
    /// 来た順の許可要求。問い合わせに見せるのは、先頭だけ。
    pending: VecDeque<Pending>,
    /// 上限を超えて `cancelled` にした件数。
    dropped: u64,
    /// graceful な `stop` を始めたあと。あとから来た許可要求は、すべて待ち行列に入れずに `cancelled` で答える。
    /// `stop` は `session/cancel` を送るとすぐに標準入力を閉じるので、答えが届くのは、
    /// 待ち行列を取り出してから標準入力を閉じるまでの狭いあいだに来た要求だけ。それでも、
    /// 取り消しを始めたあとの要求は（標準入力を閉じたあとのものも）待ち行列に入れないので、
    /// 誰も答えない問い合わせ（`blocked`）としては残らない。
    cancelling: bool,
    working: bool,
    starting: bool,
}

struct Sess {
    id: String,
    agent: String,
    st: Mutex<St>,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    next: AtomicU64,
    waiters: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
    acp_sid: Mutex<String>,
    kill: mpsc::UnboundedSender<()>,
    /// このセッションのネットワークのプロキシ（#43）。セッションが終わったら、捨てる（止めて、ソケットを消す）。
    net: Mutex<Option<crate::runtime::net_session::NetSession>>,
}

pub struct Host {
    cfg: HostConfig,
    sessions: Mutex<HashMap<String, Arc<Sess>>>,
    tx: broadcast::Sender<Ev>,
}

type Fail = (&'static str, String);

fn fail(code: &'static str, msg: impl Into<String>) -> Fail {
    (code, msg.into())
}

impl Sess {
    fn status(&self) -> &'static str {
        let st = self.st.lock().expect("not poisoned");
        if st.starting {
            "starting"
        } else if !st.pending.is_empty() {
            "blocked"
        } else if st.working {
            "working"
        } else {
            "idle"
        }
    }

    async fn send(&self, v: &Value) -> Result<(), Fail> {
        let mut line = serde_json::to_vec(v).expect("json serializes");
        line.push(b'\n');
        let mut g = self.stdin.lock().await;
        let w = g
            .as_mut()
            .ok_or_else(|| fail("not_found", "the agent is shutting down"))?;
        w.write_all(&line)
            .await
            .map_err(|e| fail("not_found", format!("cannot write to the agent: {e}")))?;
        w.flush().await.ok();
        Ok(())
    }

    /// リクエストを送り、応答の登録を返す。
    async fn request(&self, method: &str, params: Value) -> Result<oneshot::Receiver<Value>, Fail> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.waiters.lock().expect("not poisoned").insert(id, tx);
        let sent = self
            .send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await;
        if let Err(e) = sent {
            self.waiters.lock().expect("not poisoned").remove(&id);
            return Err(e);
        }
        Ok(rx)
    }

    fn append(&self, text: &str) {
        let mut st = self.st.lock().expect("not poisoned");
        st.tail.push_str(text);
        if st.tail.len() > TAIL_MAX {
            let mut cut = st.tail.len() - TAIL_MAX;
            while !st.tail.is_char_boundary(cut) {
                cut += 1;
            }
            st.tail.drain(..cut);
        }
    }

    /// 今の「画面」と選択肢。許可要求が保留中なら、その内容。そうでなければ、直近の出力。
    fn render(&self) -> (String, Vec<Opt>) {
        let st = self.st.lock().expect("not poisoned");
        match st.pending.front() {
            Some(p) => (p.text.clone(), p.options.clone()),
            None => (st.tail.clone(), Vec::new()),
        }
    }
}

impl Host {
    pub fn new(cfg: HostConfig) -> Arc<Self> {
        let (tx, _) = broadcast::channel(256);
        Arc::new(Self {
            cfg,
            sessions: Mutex::new(HashMap::new()),
            tx,
        })
    }

    fn get(&self, id: &str) -> Result<Arc<Sess>, Fail> {
        self.sessions
            .lock()
            .expect("not poisoned")
            .get(id)
            .cloned()
            .ok_or_else(|| fail("not_found", "no such session"))
    }

    fn finish(&self, s: &Arc<Sess>) {
        let removed = {
            let mut map = self.sessions.lock().expect("not poisoned");
            match map.get(&s.id) {
                Some(cur) if Arc::ptr_eq(cur, s) => map.remove(&s.id).is_some(),
                _ => false,
            }
        };
        s.waiters.lock().expect("not poisoned").clear();
        // プロキシを止めて、ソケットを消す（ロックの外で捨てる）
        let net = s.net.lock().expect("not poisoned").take();
        drop(net);
        if removed {
            let _ = self.tx.send(Ev::Exited { id: s.id.clone() });
        }
    }

    async fn start(self: &Arc<Self>, p: &Value) -> Result<Value, Fail> {
        let id = p["session_id"].as_str().unwrap_or_default().to_string();
        let command = PathBuf::from(p["command"].as_str().unwrap_or_default());
        let args: Vec<String> = p["args"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let cwd = PathBuf::from(p["cwd"].as_str().unwrap_or_default());
        if id.is_empty() {
            return Err(fail("bad_request", "session_id is required"));
        }
        if !self.cfg.allow.contains(&command) {
            tracing::warn!(session = %id, "refused to start a command that is not allowed");
            return Err(fail(
                "not_allowed",
                "the command is not on the allow list of the host",
            ));
        }
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err(fail(
                "bad_request",
                "cwd must be an existing absolute directory",
            ));
        }
        // 環境変数：名前と値を検査する（`bwrap` のプロセスの環境になる。`HOME` は、固定）。文字列でない値は、拒否
        let mut env = std::collections::BTreeMap::new();
        if let Some(o) = p["env"].as_object() {
            for (k, v) in o {
                let Some(v) = v.as_str() else {
                    return Err(fail(
                        "bad_request",
                        "an environment variable is not allowed",
                    ));
                };
                if !crate::runtime::shell::is_env_name(k)
                    || k == "HOME"
                    || v.len() > 4096
                    || v.chars().any(char::is_control)
                {
                    return Err(fail(
                        "bad_request",
                        "an environment variable is not allowed",
                    ));
                }
                env.insert(k.clone(), v.to_string());
            }
        }
        // `roots` は必須（古い toboe は、これを送らない。送らない要求を、ほかのルートが見えるまま、通さない）
        let Some(roots) = p["roots"].as_array().and_then(|a| {
            a.iter()
                .map(|v| v.as_str().map(PathBuf::from))
                .collect::<Option<Vec<PathBuf>>>()
        }) else {
            return Err(fail(
                "bad_request",
                "roots is required (an array of strings)",
            ));
        };
        // 転送するポート（#69）。ない要求（古い toboe）は、何も通さない
        let forward_ports: Vec<u16> = match &p["forward_ports"] {
            Value::Null => Vec::new(),
            v => serde_json::from_value(v.clone())
                .ok()
                .filter(|ports: &Vec<u16>| crate::config::check_forward_ports(ports).is_ok())
                .ok_or_else(|| fail("bad_request", "forward_ports is not allowed"))?,
        };
        // 必ず `bwrap` で包む。隠せないまま起動しない（パスは、ログに出さない）
        // 外への通信は、このセッションのプロキシ経由だけ（host が、プロキシを持つ）
        let session_net = crate::runtime::net_session::NetSession::start(
            &self.cfg.net_base,
            crate::runtime::net_proxy::ProxyConfig {
                forward_ports: forward_ports.clone(),
                ..Default::default()
            },
        )
        .map_err(|e| {
            tracing::error!(session = %id, error = %e, "the network proxy could not be started");
            fail("start_failed", "the agent could not be started")
        })?;
        let attach = crate::runtime::sandbox::NetAttach {
            dir: session_net.dir().to_path_buf(),
            exe: self.cfg.net_exe.clone(),
            forward_ports,
        };
        let wrapped = crate::runtime::sandbox::wrap_host(
            &self.cfg.sandbox,
            &cwd,
            &roots,
            &command.to_string_lossy(),
            &args,
            &env,
            self.cfg.auto.clone(),
            attach,
        )
        .map_err(|e| {
            tracing::error!(session = %id, error = %e, "the sandbox could not be set up");
            fail("start_failed", "the agent could not be started")
        })?;
        // 値は、`bwrap` の引数ではなく、プロセスの環境で渡す（`/proc/<pid>/cmdline`・`ps` に出さない）
        // 環境は、`HostLaunch::command` が、空にしてから許可した変数だけを入れる
        let mut cmd = Command::from(wrapped.command());
        cmd.current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| fail("start_failed", format!("cannot start the agent: {e}")))?;
        let stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let (kill_tx, mut kill_rx) = mpsc::unbounded_channel::<()>();
        let sess = Arc::new(Sess {
            agent: command
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("agent")
                .to_string(),
            id: id.clone(),
            st: Mutex::new(St {
                starting: true,
                ..St::default()
            }),
            stdin: tokio::sync::Mutex::new(Some(stdin)),
            next: AtomicU64::new(1),
            waiters: Mutex::new(HashMap::new()),
            acp_sid: Mutex::new(String::new()),
            kill: kill_tx,
            net: Mutex::new(Some(session_net)),
        });
        {
            let mut map = self.sessions.lock().expect("not poisoned");
            if map.contains_key(&id) {
                let _ = child.start_kill();
                return Err(fail("already_exists", "session already exists"));
            }
            map.insert(id.clone(), Arc::clone(&sess));
        }
        // プロセスの終了を見張る（kill の要求も、ここで受ける）
        {
            let host = Arc::clone(self);
            let sess = Arc::clone(&sess);
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = child.wait() => break,
                        k = kill_rx.recv() => {
                            if k.is_some() {
                                let _ = child.start_kill();
                            } else {
                                // 送り手がいなくなった（セッションが消えた）
                                let _ = child.wait().await;
                                break;
                            }
                        }
                    }
                }
                host.finish(&sess);
            });
        }
        {
            let host = Arc::clone(self);
            let sess = Arc::clone(&sess);
            tokio::spawn(async move {
                host.read_loop(&sess, stdout).await;
                // 出力が閉じた。プロセスが残っていれば、止める
                let _ = sess.kill.send(());
            });
        }

        let init = async {
            let rx = sess
                .request(
                    "initialize",
                    json!({"protocolVersion":1,"clientCapabilities":{},
                           "clientInfo":{"name":"toboe","title":"toboe","version":env!("CARGO_PKG_VERSION")}}),
                )
                .await?;
            let r = wait_reply(rx, INIT_TIMEOUT).await?;
            if r.get("error").is_some() {
                return Err(fail("start_failed", "the agent refused initialize"));
            }
            let rx = sess
                .request("session/new", json!({"cwd": cwd, "mcpServers": []}))
                .await?;
            let r = wait_reply(rx, INIT_TIMEOUT).await?;
            match r["result"]["sessionId"].as_str() {
                Some(sid) => {
                    *sess.acp_sid.lock().expect("not poisoned") = sid.to_string();
                    Ok(())
                }
                None => Err(fail(
                    "start_failed",
                    "the agent did not create a session (authentication may be required)",
                )),
            }
        }
        .await;
        match init {
            Ok(()) => {
                sess.st.lock().expect("not poisoned").starting = false;
                let _ = self.tx.send(Ev::Status { id, status: "idle" });
                Ok(json!({}))
            }
            Err(e) => {
                let _ = sess.kill.send(());
                self.finish(&sess);
                Err(e)
            }
        }
    }

    async fn read_loop(self: &Arc<Self>, s: &Arc<Sess>, out: impl AsyncRead + Unpin) {
        let mut r = BufReader::new(out);
        loop {
            let Some(line) = read_line_capped(&mut r, LINE_MAX).await else {
                return;
            };
            let Ok(v) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if let Some(method) = v["method"].as_str() {
                if v.get("id").is_some() {
                    self.on_request(s, method, &v).await;
                } else {
                    self.on_notification(s, method, &v["params"]);
                }
            } else if let Some(id) = v["id"].as_u64() {
                let w = s.waiters.lock().expect("not poisoned").remove(&id);
                if let Some(w) = w {
                    let _ = w.send(v);
                }
            }
        }
    }

    fn on_notification(&self, s: &Sess, method: &str, params: &Value) {
        if method != "session/update" {
            return;
        }
        let u = &params["update"];
        match u["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => {
                if let Some(t) = u["content"]["text"].as_str() {
                    s.append(t);
                }
            }
            Some("tool_call") => {
                if let Some(t) = u["title"].as_str() {
                    s.append(&format!("\n[tool] {t}\n"));
                }
            }
            _ => {}
        }
    }

    async fn on_request(self: &Arc<Self>, s: &Arc<Sess>, method: &str, v: &Value) {
        let rpc_id = v["id"].clone();
        if method != "session/request_permission" {
            // fs や terminal は、能力として宣言していない
            let _ = s
                .send(&json!({"jsonrpc":"2.0","id":rpc_id,"error":{"code":-32601,"message":"method not supported"}}))
                .await;
            return;
        }
        let p = &v["params"];
        let options: Vec<Opt> = p["options"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|o| {
                        Some(Opt {
                            id: o["optionId"].as_str()?.to_string(),
                            name: o["name"].as_str().unwrap_or("").to_string(),
                            kind: o["kind"].as_str().unwrap_or("").to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let text = render_permission(&rpc_id, &p["toolCall"], &options);
        let dropped = {
            let mut st = s.st.lock().expect("not poisoned");
            if st.cancelling {
                Some(None)
            } else if st.pending.len() >= PERMISSION_QUEUE_MAX {
                st.dropped += 1;
                Some(Some(st.dropped))
            } else {
                st.pending.push_back(Pending {
                    rpc_id: rpc_id.clone(),
                    options,
                    text,
                });
                None
            }
        };
        if let Some(dropped) = dropped {
            // 上限を超えた要求と、取り消し中に来た要求は、その要求だけ cancelled
            if let Some(dropped) = dropped {
                tracing::warn!(
                    session = %s.id,
                    dropped,
                    "permission request queue is full"
                );
            }
            let _ = s.send(&cancelled(&rpc_id)).await;
            return;
        }
        let _ = self.tx.send(Ev::Status {
            id: s.id.clone(),
            status: "blocked",
        });
    }

    async fn prompt(self: &Arc<Self>, p: &Value) -> Result<Value, Fail> {
        let s = self.get(p["session_id"].as_str().unwrap_or_default())?;
        let text = p["text"].as_str().unwrap_or_default().to_string();
        if s.status() == "blocked" {
            return Err(fail("blocked", "the agent is waiting for an answer"));
        }
        let sid = s.acp_sid.lock().expect("not poisoned").clone();
        {
            s.st.lock().expect("not poisoned").working = true;
        }
        s.append(&format!("\n> {text}\n"));
        let rx = match s
            .request(
                "session/prompt",
                json!({"sessionId": sid, "prompt": [{"type":"text","text":text}]}),
            )
            .await
        {
            Ok(rx) => rx,
            Err(e) => {
                s.st.lock().expect("not poisoned").working = false;
                return Err(e);
            }
        };
        let _ = self.tx.send(Ev::Status {
            id: s.id.clone(),
            status: "working",
        });
        let host = Arc::clone(self);
        tokio::spawn(async move {
            let reply = rx.await.ok();
            let note = match &reply {
                Some(r) if r.get("error").is_some() => {
                    "\n[the agent reported an error]\n".to_string()
                }
                Some(r) => format!(
                    "\n[end: {}]\n",
                    r["result"]["stopReason"].as_str().unwrap_or("done")
                ),
                None => return, // プロセスが終わった
            };
            s.append(&note);
            let status = {
                let mut st = s.st.lock().expect("not poisoned");
                st.working = false;
                if !st.pending.is_empty() {
                    "blocked"
                } else {
                    "idle"
                }
            };
            let _ = host.tx.send(Ev::Status {
                id: s.id.clone(),
                status,
            });
        });
        Ok(json!({}))
    }

    async fn answer(&self, p: &Value) -> Result<Value, Fail> {
        let s = self.get(p["session_id"].as_str().unwrap_or_default())?;
        let want = p["screen_hash"].as_str().unwrap_or_default();
        let option = p["option_id"].as_str().unwrap_or_default();
        let rpc_id = {
            let mut st = s.st.lock().expect("not poisoned");
            let Some(pend) = st.pending.front() else {
                return Err(fail("stale", "no permission request is pending"));
            };
            // 画面（許可要求の内容と、JSON-RPC の ID）が、問い合わせのときと同じか
            if crate::inquiries::hex(&screen_hash(&pend.text)) != want {
                return Err(fail("stale", "the permission request changed"));
            }
            if !pend.options.iter().any(|o| o.id == option) {
                return Err(fail("invalid_option", "no such option"));
            }
            st.pending.pop_front().expect("checked").rpc_id
        };
        s.send(&json!({"jsonrpc":"2.0","id":rpc_id,
                "result":{"outcome":{"outcome":"selected","optionId":option}}}))
            .await?;
        let status = if s.st.lock().expect("not poisoned").pending.is_empty() {
            "working"
        } else {
            "blocked"
        };
        let _ = self.tx.send(Ev::Status {
            id: s.id.clone(),
            status,
        });
        Ok(json!({}))
    }

    async fn stop(&self, p: &Value) -> Result<Value, Fail> {
        let id = p["session_id"].as_str().unwrap_or_default().to_string();
        let s = match self.get(&id) {
            Ok(s) => s,
            Err(_) => return Ok(json!({"gone": true})),
        };
        let wait = Duration::from_millis(p["wait_ms"].as_u64().unwrap_or(5000).min(60_000));
        if p["mode"].as_str() == Some("force") {
            let _ = s.kill.send(());
        } else {
            // 仕様：取り消したら、保留中の許可要求のすべてに `cancelled` で答える
            let queued: Vec<Pending> = {
                let mut st = s.st.lock().expect("not poisoned");
                st.cancelling = true;
                st.pending.drain(..).collect()
            };
            for pend in queued {
                let _ = s.send(&cancelled(&pend.rpc_id)).await;
            }
            let sid = s.acp_sid.lock().expect("not poisoned").clone();
            let _ = s
                .send(
                    &json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}),
                )
                .await;
            // 標準入力を閉じる。アダプタは、これで終わるのが普通
            s.stdin.lock().await.take();
        }
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            if self.get(&id).is_err() {
                return Ok(json!({"gone": true}));
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(json!({"gone": false}));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn list(&self) -> Value {
        let map = self.sessions.lock().expect("not poisoned");
        let mut v: Vec<_> = map
            .values()
            .map(|s| json!({"session_id": s.id, "status": s.status(), "agent": s.agent}))
            .collect();
        v.sort_by_key(|x| x["session_id"].as_str().unwrap_or_default().to_string());
        json!({"sessions": v})
    }

    async fn call(self: &Arc<Self>, method: &str, p: &Value) -> Result<Value, Fail> {
        match method {
            // 2：アダプタを必ず `bwrap` で包み、`roots` を要る要求にする。古い host（1）は、包まない
            "hello" => Ok(json!({"protocol": PROTOCOL, "sandbox": true, "forward_ports": true})),
            "session.start" => self.start(p).await,
            "session.list" => Ok(self.list()),
            "session.prompt" => self.prompt(p).await,
            "session.answer" => self.answer(p).await,
            "session.stop" => self.stop(p).await,
            "session.snapshot" => {
                let s = self.get(p["session_id"].as_str().unwrap_or_default())?;
                let (text, options) = s.render();
                let options: Vec<Value> = options
                    .into_iter()
                    .map(|o| json!({"id": o.id, "name": o.name, "kind": o.kind}))
                    .collect();
                Ok(json!({"text": text, "options": options}))
            }
            _ => Err(fail("bad_request", "unknown method")),
        }
    }

    /// ソケットで待ち受ける。`shutdown` が完了したら、返る（アダプタは、止める）。
    pub async fn serve(
        self: Arc<Self>,
        listener: UnixListener,
        shutdown: impl std::future::Future<Output = ()>,
    ) {
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                () = &mut shutdown => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let host = Arc::clone(&self);
                    tokio::spawn(async move { host.connection(stream).await });
                }
            }
        }
        // 止めるときは、アダプタも止める（kill_on_drop と合わせて）
        let all: Vec<_> = self
            .sessions
            .lock()
            .expect("not poisoned")
            .values()
            .cloned()
            .collect();
        for s in all {
            let _ = s.kill.send(());
        }
    }

    async fn connection(self: Arc<Self>, stream: UnixStream) {
        let (r, mut w) = stream.into_split();
        let mut r = BufReader::new(r);
        while let Some(line) = read_line_capped(&mut r, 1024 * 1024).await {
            let Ok(req) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            let id = req["id"].clone();
            let method = req["method"].as_str().unwrap_or_default();
            if method == "events.subscribe" {
                // 先に購読してから、応答する（応答のあとのイベントを取りこぼさない）
                let mut rx = self.tx.subscribe();
                if write_json(&mut w, &json!({"id": id, "result": {}}))
                    .await
                    .is_err()
                {
                    return;
                }
                loop {
                    let ev = match rx.recv().await {
                        Ok(ev) => ev,
                        Err(broadcast::error::RecvError::Lagged(_)) => Ev::Resync,
                        Err(_) => return,
                    };
                    let msg = match ev {
                        Ev::Status { id, status } => {
                            json!({"event":"status","session_id":id,"status":status})
                        }
                        Ev::Exited { id } => json!({"event":"exited","session_id":id}),
                        Ev::Resync => json!({"event":"resync"}),
                    };
                    if write_json(&mut w, &msg).await.is_err() {
                        return;
                    }
                }
            }
            let reply = match self.call(method, &req["params"]).await {
                Ok(result) => json!({"id": id, "result": result}),
                Err((code, message)) => {
                    json!({"id": id, "error": {"code": code, "message": message}})
                }
            };
            if write_json(&mut w, &reply).await.is_err() {
                return;
            }
        }
    }
}

async fn write_json(w: &mut tokio::net::unix::OwnedWriteHalf, v: &Value) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(v).expect("json serializes");
    line.push(b'\n');
    w.write_all(&line).await
}

fn cancelled(rpc_id: &Value) -> Value {
    json!({"jsonrpc":"2.0","id":rpc_id,"result":{"outcome":{"outcome":"cancelled"}}})
}

async fn wait_reply(rx: oneshot::Receiver<Value>, timeout: Duration) -> Result<Value, Fail> {
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(_)) => Err(fail("start_failed", "the agent exited")),
        Err(_) => Err(fail("start_failed", "the agent did not answer in time")),
    }
}

/// 許可要求を、人が読める画面にする。JSON-RPC の ID を含めるので、次の許可要求とは、別のハッシュになる。
fn render_permission(rpc_id: &Value, tool: &Value, options: &[Opt]) -> String {
    let mut s = format!("Permission requested (request {rpc_id})\n");
    s.push_str(&format!(
        "tool: {} ({})\n",
        tool["title"].as_str().unwrap_or("unknown"),
        tool["kind"].as_str().unwrap_or("other")
    ));
    if !tool["rawInput"].is_null() {
        let raw = tool["rawInput"].to_string();
        let cut: String = raw.chars().take(2000).collect();
        s.push_str(&format!("input: {cut}\n"));
    }
    s.push_str("options:\n");
    for o in options {
        s.push_str(&format!("  [{}] {} ({})\n", o.id, o.name, o.kind));
    }
    s
}

/// 1 行を読む。上限を超えたら `None`（接続を閉じる）。EOF でも `None`。
async fn read_line_capped<R: AsyncBufReadExt + Unpin>(r: &mut R, max: usize) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    loop {
        let chunk = r.fill_buf().await.ok()?;
        if chunk.is_empty() {
            return None;
        }
        match chunk.iter().position(|b| *b == b'\n') {
            Some(i) => {
                buf.extend_from_slice(&chunk[..i]);
                r.consume(i + 1);
                return Some(buf);
            }
            None => {
                let n = chunk.len();
                buf.extend_from_slice(chunk);
                r.consume(n);
                if buf.len() > max {
                    return None;
                }
            }
        }
    }
}

/// ソケットを作って、待ち受ける。既存のソケットファイルは、作り直す。
pub fn bind(path: &Path, mode: u32) -> std::io::Result<UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(listener)
}
