//! セッション API（#7）。実行基盤は、状態を自由に作れる偽物にして、HTTP の層だけを試す。
//! mTLS は、`tests/mtls.rs` と `tests/e2e.rs` で試している。ここでは、認証済みの端末を直接差し込む。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures::stream::{self, BoxStream};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use toboe::api::{AppState, router};
use toboe::auth::ClientIdentity;
use toboe::config::Config;
use toboe::runtime::{
    AgentSpec, Answer, Inquiry, Key, Runtime, RuntimeAgent, RuntimeError, RuntimeEvent,
    RuntimeHandle, SessionId, Snapshot, Status, StopMode, StopOutcome,
};
use toboe::sessions::Sessions;

#[derive(Default)]
struct Fake {
    agents: Mutex<Vec<RuntimeAgent>>,
    specs: Mutex<Vec<AgentSpec>>,
    prompts: Mutex<Vec<String>>,
    /// `prompt` が、記録したあとに待つ時間（ミリ秒）。
    prompt_delay_ms: Mutex<u64>,
    keys: Mutex<Vec<Vec<String>>>,
    fail_start: Mutex<bool>,
    down: Mutex<bool>,
    blocked: Mutex<bool>,
    graceful_works: Mutex<bool>,
    force_works: Mutex<bool>,
    stops: Mutex<Vec<String>>,
    /// `stop` にかかる時間（ミリ秒）。
    stop_delay_ms: Mutex<u64>,
    screen: Mutex<String>,
    answers: Mutex<Vec<Vec<String>>>,
    force_stale: Mutex<bool>,
    answer_fails: Mutex<bool>,
    /// 構造化された選択肢（ACP の許可要求）と、`option_id` での回答の記録。
    options: Mutex<Vec<toboe::runtime::ChoiceOption>>,
    option_answers: Mutex<Vec<String>>,
}

impl Fake {
    fn set(&self, id: &str, status: Status) {
        let mut a = self.agents.lock().unwrap();
        a.retain(|x| x.session_id.as_str() != id);
        a.push(RuntimeAgent {
            session_id: SessionId::parse(id).unwrap(),
            status,
            agent: Some("claude".into()),
            restore_error: None,
        });
    }
    fn remove(&self, id: &str) {
        self.agents
            .lock()
            .unwrap()
            .retain(|x| x.session_id.as_str() != id);
    }
}

#[async_trait]
impl Runtime for Fake {
    async fn start(&self, spec: &AgentSpec) -> Result<RuntimeHandle, RuntimeError> {
        if *self.down.lock().unwrap() {
            return Err(RuntimeError::Unavailable("/secret/path/herdr.sock".into()));
        }
        if *self.fail_start.lock().unwrap() {
            return Err(RuntimeError::StartFailed("/secret/path boom".into()));
        }
        self.specs.lock().unwrap().push(spec.clone());
        self.agents.lock().unwrap().push(RuntimeAgent {
            session_id: spec.session_id.clone(),
            status: Status::Idle,
            agent: Some(spec.agent.clone()),
            restore_error: None,
        });
        Ok(RuntimeHandle::new(spec.session_id.clone()))
    }
    async fn list(&self) -> Result<Vec<RuntimeAgent>, RuntimeError> {
        if *self.down.lock().unwrap() {
            return Err(RuntimeError::Unavailable("/secret/path/herdr.sock".into()));
        }
        Ok(self.agents.lock().unwrap().clone())
    }
    async fn prompt(&self, _: &RuntimeHandle, text: &str) -> Result<(), RuntimeError> {
        if *self.blocked.lock().unwrap() {
            return Err(RuntimeError::AgentBlocked);
        }
        self.prompts.lock().unwrap().push(text.into());
        let delay = *self.prompt_delay_ms.lock().unwrap();
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        Ok(())
    }
    async fn answer(
        &self,
        _: &RuntimeHandle,
        inquiry: &Inquiry,
        answer: &Answer,
    ) -> Result<(), RuntimeError> {
        if *self.answer_fails.lock().unwrap() {
            return Err(RuntimeError::Unavailable("/secret/sock".into()));
        }
        let text = {
            let s = self.screen.lock().unwrap();
            if s.is_empty() {
                "hello\nscreen".to_string()
            } else {
                s.clone()
            }
        };
        if *self.force_stale.lock().unwrap()
            || toboe::runtime::herdr::visible_hash(&text) != inquiry.screen_hash
        {
            return Err(RuntimeError::InquiryStale);
        }
        let keys = match answer {
            Answer::Keys(keys) => keys,
            Answer::OptionId(o) => {
                self.option_answers.lock().unwrap().push(o.clone());
                return Ok(());
            }
        };
        self.answers
            .lock()
            .unwrap()
            .push(keys.iter().map(|k| k.as_str().to_string()).collect());
        Ok(())
    }
    async fn send_keys(&self, _: &RuntimeHandle, keys: &[Key]) -> Result<(), RuntimeError> {
        if keys.iter().any(|k| k.as_str() == "bogus") {
            return Err(RuntimeError::InvalidKey("bogus".into()));
        }
        self.keys
            .lock()
            .unwrap()
            .push(keys.iter().map(|k| k.as_str().to_string()).collect());
        Ok(())
    }
    async fn snapshot(&self, _: &RuntimeHandle) -> Result<Snapshot, RuntimeError> {
        let text = {
            let s = self.screen.lock().unwrap();
            if s.is_empty() {
                "hello\nscreen".to_string()
            } else {
                s.clone()
            }
        };
        let hash = toboe::runtime::herdr::visible_hash(&text);
        Ok(Snapshot {
            text,
            hash,
            options: self.options.lock().unwrap().clone(),
        })
    }
    async fn stop(
        &self,
        h: &RuntimeHandle,
        mode: &StopMode,
        _: Duration,
    ) -> Result<StopOutcome, RuntimeError> {
        let (label, works) = match mode {
            StopMode::Graceful { keys } => (
                format!(
                    "graceful:{}",
                    keys.iter()
                        .map(|k| k.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                ),
                *self.graceful_works.lock().unwrap(),
            ),
            StopMode::Force => ("force".to_string(), *self.force_works.lock().unwrap()),
        };
        self.stops.lock().unwrap().push(label);
        let delay = *self.stop_delay_ms.lock().unwrap();
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if works {
            self.remove(h.session_id.as_str());
            Ok(StopOutcome::Gone)
        } else {
            Ok(StopOutcome::StillPresent)
        }
    }
    fn events(&self) -> BoxStream<'static, RuntimeEvent> {
        stream::empty().boxed()
    }
}

use futures::StreamExt;

/// 実在する TLS 鍵のファイル（エージェントから隠すものを、確かめるため）。テスト全体で 1 つ。
fn tls_key_path() -> &'static std::path::Path {
    static KEY: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    KEY.get_or_init(|| {
        let dir = tempfile::Builder::new()
            .prefix("apikey")
            .tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/target"))
            .unwrap();
        let p = std::fs::canonicalize(dir.path())
            .unwrap()
            .join("server.key");
        std::fs::write(&p, "key").unwrap();
        // ディレクトリは、プロセスの終わりまで残す
        std::mem::forget(dir);
        p
    })
}

/// セッションの状態を置くディレクトリ（鍵のディレクトリとは別。自動で隠すものが、重ならないように）。
fn state_dir() -> &'static std::path::Path {
    static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = tempfile::Builder::new()
            .prefix("apistate")
            .tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/target"))
            .unwrap();
        let p = std::fs::canonicalize(dir.path()).unwrap();
        std::mem::forget(dir);
        p
    })
}

fn config(extra: &str, claude_extra: &str) -> Config {
    let ws = std::env::temp_dir();
    Config::parse(&format!(
        r#"
[server]
listen = "100.64.0.10:8443"
tls_cert = "/etc/toboe/server.crt"
tls_key = "{tls_key}"
client_ca = "/etc/toboe/ca.crt"
[[clients]]
name = "phone"
spki_sha256 = "00000000000000000000000000000000000000000000000000000000000000aa"
{sandbox}{sessions}[runtime.herdr]
socket = "/run/toboe-herdr/herdr.sock"
[profiles.claude]
agent = "claude"
workspace_roots = ["{}"]
{claude_extra}
[profiles.other]
agent = "codex"
workspace_roots = ["{}"]
{extra}
"#,
        ws.display(),
        ws.display(),
        claude_extra = claude_extra,
        tls_key = tls_key_path().display(),
        // 既定は、空の [sandbox]（実際のホームを覆う）。テストが、自分の [sandbox] を足したときは、それを使う
        sessions = if extra.contains("[sessions]") {
            String::new()
        } else {
            // セッションごとのプロキシのソケットは、ここの下に作る（本物の状態のディレクトリを、使わない）
            format!(
                "[sessions]\ndb_path = \"{}\"\n",
                state_dir().join("toboe.db").display()
            )
        },
        sandbox = if extra.contains("[sandbox]") {
            ""
        } else {
            "[sandbox]\n"
        }
    ))
    .unwrap()
}

struct App {
    app: Router,
    fake: Arc<Fake>,
    root: std::path::PathBuf,
    db: std::path::PathBuf,
    extra: (String, String),
    /// 監査ログのディレクトリと、`log_payloads`。
    audit: Option<(std::path::PathBuf, bool)>,
    perms: Option<toboe::auth::Permissions>,
    sessions: Option<Arc<Sessions>>,
    _dir: Arc<tempfile::TempDir>,
    /// テストごとの状態のディレクトリ（DB と、プロキシのソケット）。`/tmp` は、サンドボックスで隠れるので、`target/` の下
    _state: Arc<tempfile::TempDir>,
    /// 起動の前の検査（`server::preflight`）を飛ばす。本物なら起動を拒む設定で、セッションの起動の失敗を確かめるテスト用。
    skip_preflight: bool,
}

fn app(extra: &str) -> App {
    app_with(extra, "")
}

fn app_with(extra: &str, claude_extra: &str) -> App {
    app_full(extra, claude_extra, false)
}

fn app_full(extra: &str, claude_extra: &str, skip_preflight: bool) -> App {
    let dir = Arc::new(tempfile::tempdir().unwrap());
    let root = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::create_dir_all(root.join("proj")).unwrap();
    let state = Arc::new(
        tempfile::Builder::new()
            .prefix("apistate")
            .tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/target"))
            .unwrap(),
    );
    let a = App {
        app: Router::new(),
        fake: Arc::new(Fake::default()),
        db: std::fs::canonicalize(state.path())
            .unwrap()
            .join("toboe.db"),
        _state: state,
        skip_preflight,
        root,
        extra: (extra.into(), claude_extra.into()),
        audit: None,
        perms: None,
        sessions: None,
        _dir: dir,
    };
    a.boot()
}

impl App {
    /// 設定。DB は、テストが `[sessions]` を書いていなければ、テストごとの場所にする。
    fn cfg(&self) -> Config {
        let mut cfg = config(&self.extra.0, &self.extra.1);
        for p in cfg.profiles.values_mut() {
            p.workspace_roots = vec![self.root.clone()];
        }
        if !self.extra.0.contains("[sessions]") {
            cfg.sessions.db_path = self.db.clone();
        }
        cfg
    }

    /// toboe を（再）起動する：同じ実行基盤と同じデータベースで、登録簿を作り直す。
    /// 起動の手順は、`server::run` と同じ関数（`preflight`・`open_sessions`）を使う：
    /// 前の実行のプロキシを片付け、生きているセッションのプロキシを作り直す。
    fn boot(mut self) -> App {
        // 前の実行は、先に終わっている（本物の再起動と同じ順序。前の登録簿を捨てると、ソケットが消える）
        self.app = Router::new();
        self.sessions = None;
        let cfg = self.cfg();
        self.db = cfg.sessions.db_path.clone();
        if !self.skip_preflight {
            toboe::server::preflight(&cfg).unwrap();
        }
        let sessions = toboe::server::open_sessions(&cfg, self.fake.clone()).unwrap();
        let who = self.who();
        let mut state = AppState::new(Arc::new(cfg), sessions);
        if let Some((dir, payloads)) = &self.audit {
            state = state.with_audit(Arc::new(
                toboe::audit::AuditLog::open(dir, *payloads, 30).unwrap(),
            ));
        }
        let handle = Arc::clone(&state.sessions);
        let app = router(state).layer(axum::Extension(who));
        App {
            app,
            sessions: Some(handle),
            ..self
        }
    }

    /// 既定の端末は、すべてできる（`/keys` も）。権限のテストは、`perms` を差し替える。
    fn who(&self) -> ClientIdentity {
        ClientIdentity {
            name: "phone".into(),
            spki: toboe::config::Spki([0u8; 32]),
            perms: self.perms.clone().unwrap_or(toboe::auth::Permissions {
                role: toboe::config::Role::Operator,
                allow_keys: true,
                profiles: None,
            }),
        }
    }

    fn restart(self) -> App {
        self.boot()
    }

    /// `boot` に、モニタを足したもの。
    fn restart_with_monitor(mut self) -> App {
        self.app = Router::new();
        self.sessions = None;
        let cfg = self.cfg();
        let sessions = toboe::server::open_sessions(&cfg, self.fake.clone()).unwrap();
        sessions.spawn_monitor(Duration::from_millis(30));
        let who = self.who();
        let app = router(AppState::new(Arc::new(cfg), sessions)).layer(axum::Extension(who));
        App { app, ..self }
    }
}

impl App {
    async fn send(&self, method: &str, path: &str, body: Option<&str>) -> (StatusCode, Value) {
        let mut b = Request::builder().method(method).uri(path);
        if body.is_some() {
            b = b.header("content-type", "application/json");
        }
        let req = b.body(Body::from(body.unwrap_or("").to_string())).unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let v = serde_json::from_slice(&bytes)
            .unwrap_or(Value::String(String::from_utf8_lossy(&bytes).into()));
        (status, v)
    }

    async fn create(&self) -> String {
        let (s, v) = self
            .send(
                "POST",
                "/v1/sessions",
                Some(r#"{"profile":"claude","workspace":"proj","name":"n1"}"#),
            )
            .await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        v["id"].as_str().unwrap().to_string()
    }
}

fn code(v: &Value) -> &str {
    v["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("not an error body: {v}"))
}

#[tokio::test]
async fn starting_a_session_uses_the_server_side_profile_only() {
    let a = app("");
    let id = a.create().await;
    let spec = a.fake.specs.lock().unwrap()[0].clone();
    // いつも、`bwrap` で包まれる。エージェントと引数は、`--` のあと
    assert_eq!(spec.agent, "bwrap");
    let (agent, args) = inner_command(&spec);
    assert_eq!(agent, "claude");
    // 権限モードは、プロファイルから、起動引数で明示される
    assert_eq!(args, ["--permission-mode", "default"]);
    assert_eq!(spec.cwd, a.root.join("proj"));
    assert_eq!(spec.session_id.as_str(), id);

    let (s, v) = a.send("GET", &format!("/v1/sessions/{id}"), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["status"], "idle");
    assert_eq!(v["name"], "n1");
    assert_eq!(v["profile"], "claude");
    assert_eq!(
        v["workspace"], "proj",
        "the relative path, never the absolute one"
    );
    assert_eq!(v["created_by"], "phone");
    assert!(v["created_at"].as_str().unwrap().ends_with('Z'));
    assert!(!v.to_string().contains(a.root.to_str().unwrap()));
}

#[tokio::test]
async fn the_client_cannot_choose_commands_args_or_env() {
    let a = app("");
    for body in [
        r#"{"profile":"claude","workspace":"proj","command":"rm -rf /"}"#,
        r#"{"profile":"claude","workspace":"proj","args":["--dangerously-skip-permissions"]}"#,
        r#"{"profile":"claude","workspace":"proj","env":{"A":"b"}}"#,
        r#"{"profile":"claude","workspace":"proj","permission_mode":"bypassPermissions"}"#,
    ] {
        let (s, v) = a.send("POST", "/v1/sessions", Some(body)).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(code(&v), "invalid_request");
    }
    assert!(a.fake.specs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn start_validation_errors() {
    let a = app("");
    let post = |b: &'static str| {
        let a = &a;
        async move { a.send("POST", "/v1/sessions", Some(b)).await }
    };
    let (s, v) = post(r#"{"profile":"nope","workspace":"proj"}"#).await;
    assert_eq!((s, code(&v)), (StatusCode::BAD_REQUEST, "unknown_profile"));
    let (s, v) = post(r#"{"profile":"claude","workspace":"../etc"}"#).await;
    assert_eq!(
        (s, code(&v)),
        (StatusCode::BAD_REQUEST, "invalid_workspace")
    );
    let (s, v) = post(r#"{"profile":"claude","workspace":"missing"}"#).await;
    assert_eq!(
        (s, code(&v)),
        (StatusCode::NOT_FOUND, "workspace_not_found")
    );
    let (s, v) = post(r#"{"profile":"claude","workspace":"proj","name":""}"#).await;
    assert_eq!((s, code(&v)), (StatusCode::BAD_REQUEST, "invalid_name"));
    let (s, v) = post(r#"{"profile":"claude","workspace":"proj","name":"a\nb"}"#).await;
    assert_eq!((s, code(&v)), (StatusCode::BAD_REQUEST, "invalid_name"));
    // 権限モードを引数で固定できないエージェントは、起動しない
    let (s, v) = post(r#"{"profile":"other","workspace":"proj"}"#).await;
    assert_eq!(
        (s, code(&v)),
        (StatusCode::NOT_IMPLEMENTED, "agent_not_supported")
    );
    let (s, v) = post("not json").await;
    assert_eq!((s, code(&v)), (StatusCode::BAD_REQUEST, "invalid_request"));
    assert!(a.fake.specs.lock().unwrap().is_empty());
    // Content-Type がない
    let req = Request::post("/v1/sessions")
        .body(Body::from("{}"))
        .unwrap();
    let resp = a.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn a_symlink_escape_is_reported_as_not_found() {
    let a = app("");
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), a.root.join("escape")).unwrap();
    let (s, v) = a
        .send(
            "POST",
            "/v1/sessions",
            Some(r#"{"profile":"claude","workspace":"escape"}"#),
        )
        .await;
    assert_eq!(
        (s, code(&v)),
        (StatusCode::NOT_FOUND, "workspace_not_found")
    );
}

#[tokio::test]
async fn the_session_limit_is_enforced_and_failed_starts_release_the_slot() {
    let a = app("[limits]\nmax_sessions = 2\n");
    *a.fake.fail_start.lock().unwrap() = true;
    let (s, v) = a
        .send(
            "POST",
            "/v1/sessions",
            Some(r#"{"profile":"claude","workspace":"proj"}"#),
        )
        .await;
    assert_eq!((s, code(&v)), (StatusCode::BAD_GATEWAY, "start_failed"));
    assert!(
        !v.to_string().contains("secret"),
        "no internal details: {v}"
    );
    *a.fake.fail_start.lock().unwrap() = false;
    // 失敗した起動は、枠を使い続けない
    let first = a.create().await;
    let _second = a.create().await;
    let (s, v) = a
        .send(
            "POST",
            "/v1/sessions",
            Some(r#"{"profile":"claude","workspace":"proj"}"#),
        )
        .await;
    assert_eq!(
        (s, code(&v)),
        (StatusCode::TOO_MANY_REQUESTS, "too_many_sessions")
    );
    // 終了したセッションは、枠を空ける
    a.fake.remove(&first);
    let (_, v) = a.send("GET", &format!("/v1/sessions/{first}"), None).await;
    assert_eq!(v["status"], "exited");
    a.create().await;
}

#[tokio::test]
async fn list_and_get() {
    let a = app("");
    let (s, v) = a.send("GET", "/v1/sessions", None).await;
    assert_eq!(
        (s, v["sessions"].as_array().unwrap().len()),
        (StatusCode::OK, 0)
    );
    let first = a.create().await;
    let second = a.create().await;
    let (_, v) = a.send("GET", "/v1/sessions", None).await;
    let ids: Vec<_> = v["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [second.as_str(), first.as_str()], "newest first");

    for bad in [
        "nope",
        "ses_UPPER",
        "ses_short",
        "ses_0123456789abcdef",
        "..%2f",
    ] {
        let (s, v) = a.send("GET", &format!("/v1/sessions/{bad}"), None).await;
        assert_eq!(
            (s, code(&v)),
            (StatusCode::NOT_FOUND, "session_not_found"),
            "{bad}"
        );
    }
    // herdr に pane があっても、toboe が起動していないものは見えない
    a.fake.set("ses_ffffffffffffffff", Status::Idle);
    let (s, _) = a
        .send("GET", "/v1/sessions/ses_ffffffffffffffff", None)
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (_, v) = a.send("GET", "/v1/sessions", None).await;
    assert_eq!(v["sessions"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn status_follows_the_runtime_and_exited_is_sticky() {
    let a = app("");
    let id = a.create().await;
    for (st, want) in [
        (Status::Working, "working"),
        (Status::Blocked, "blocked"),
        (Status::Unknown, "unknown"),
        (Status::Idle, "idle"),
    ] {
        a.fake.set(&id, st);
        let (_, v) = a.send("GET", &format!("/v1/sessions/{id}"), None).await;
        assert_eq!(v["status"], want);
    }
    a.fake.remove(&id);
    let (_, v) = a.send("GET", &format!("/v1/sessions/{id}"), None).await;
    assert_eq!(v["status"], "exited");
    // 同じ label が現れても、終わったセッションは、終わったまま
    a.fake.set(&id, Status::Idle);
    let (_, v) = a.send("GET", &format!("/v1/sessions/{id}"), None).await;
    assert_eq!(v["status"], "exited");
}

#[tokio::test]
async fn prompts_screen_and_keys() {
    let a = app("");
    let id = a.create().await;
    let (s, v) = a
        .send(
            "POST",
            &format!("/v1/sessions/{id}/prompts"),
            Some(r#"{"text":"テストを追加して"}"#),
        )
        .await;
    assert_eq!(
        (s, v["accepted"].clone()),
        (StatusCode::ACCEPTED, json!(true))
    );
    assert_eq!(
        a.fake.prompts.lock().unwrap().as_slice(),
        ["テストを追加して"]
    );

    let (s, v) = a
        .send("GET", &format!("/v1/sessions/{id}/screen"), None)
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["text"], "hello\nscreen");
    assert_eq!(v["hash"].as_str().unwrap().len(), 64);

    let (s, _) = a
        .send(
            "POST",
            &format!("/v1/sessions/{id}/keys"),
            Some(r#"{"keys":["1","enter"]}"#),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(a.fake.keys.lock().unwrap()[0], ["1", "enter"]);
    let (s, v) = a
        .send(
            "POST",
            &format!("/v1/sessions/{id}/keys"),
            Some(r#"{"keys":["bogus"]}"#),
        )
        .await;
    assert_eq!((s, code(&v)), (StatusCode::BAD_REQUEST, "invalid_key"));
    for bad in [
        r#"{"keys":[]}"#,
        r#"{"keys":[""]}"#,
        r#"{"keys":["a\nb"]}"#,
        r#"{"text":"x"}"#,
    ] {
        let (s, _) = a
            .send("POST", &format!("/v1/sessions/{id}/keys"), Some(bad))
            .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}");
    }
    let many = format!(r#"{{"keys":[{}]}}"#, vec![r#""a""#; 65].join(","));
    let (s, _) = a
        .send("POST", &format!("/v1/sessions/{id}/keys"), Some(&many))
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(
        a.fake.keys.lock().unwrap().len(),
        1,
        "invalid requests send nothing"
    );
}

#[tokio::test]
async fn prompt_limits_and_blocked_agents() {
    let a = app("[limits]\nmax_prompt_bytes = 100\n");
    let id = a.create().await;
    let path = format!("/v1/sessions/{id}/prompts");
    let (s, v) = a.send("POST", &path, Some(r#"{"text":""}"#)).await;
    assert_eq!((s, code(&v)), (StatusCode::BAD_REQUEST, "invalid_request"));
    let big = format!(r#"{{"text":"{}"}}"#, "x".repeat(101));
    let (s, v) = a.send("POST", &path, Some(&big)).await;
    assert_eq!(
        (s, code(&v)),
        (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large")
    );
    // ボディ自体が、上限を大きく超える場合
    let huge = format!(r#"{{"text":"{}"}}"#, "x".repeat(100_000));
    let (s, v) = a.send("POST", &path, Some(&huge)).await;
    assert_eq!(
        (s, code(&v)),
        (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large")
    );
    let exact = format!(r#"{{"text":"{}"}}"#, "x".repeat(100));
    let (s, _) = a.send("POST", &path, Some(&exact)).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    assert_eq!(a.fake.prompts.lock().unwrap().len(), 1);
    // blocked のエージェントに、指示は送らない
    *a.fake.blocked.lock().unwrap() = true;
    let (s, v) = a.send("POST", &path, Some(r#"{"text":"hi"}"#)).await;
    assert_eq!((s, code(&v)), (StatusCode::CONFLICT, "agent_blocked"));
}

#[tokio::test]
async fn input_to_sessions_that_are_not_running_is_a_conflict() {
    let a = app("");
    let id = a.create().await;
    a.fake.remove(&id);
    let p = format!("/v1/sessions/{id}");
    for (m, path, body) in [
        ("POST", format!("{p}/prompts"), Some(r#"{"text":"x"}"#)),
        ("POST", format!("{p}/keys"), Some(r#"{"keys":["a"]}"#)),
        ("GET", format!("{p}/screen"), None),
    ] {
        let (s, v) = a.send(m, &path, body).await;
        assert_eq!(
            (s, code(&v)),
            (StatusCode::CONFLICT, "session_not_running"),
            "{path}"
        );
    }
    assert!(a.fake.prompts.lock().unwrap().is_empty() && a.fake.keys.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_dead_runtime_is_a_503_without_internal_details() {
    let a = app("");
    let id = a.create().await;
    *a.fake.down.lock().unwrap() = true;
    for path in ["/v1/sessions".to_string(), format!("/v1/sessions/{id}")] {
        let (s, v) = a.send("GET", &path, None).await;
        assert_eq!(
            (s, code(&v)),
            (StatusCode::SERVICE_UNAVAILABLE, "runtime_unavailable")
        );
        assert!(
            !v.to_string().contains("secret") && !v.to_string().contains("sock"),
            "{v}"
        );
    }
    let (s, v) = a
        .send(
            "POST",
            "/v1/sessions",
            Some(r#"{"profile":"claude","workspace":"proj"}"#),
        )
        .await;
    assert_eq!(
        (s, code(&v)),
        (StatusCode::SERVICE_UNAVAILABLE, "runtime_unavailable")
    );
}

#[tokio::test]
async fn unknown_routes_and_methods_use_the_error_format() {
    let a = app("");
    let (s, v) = a.send("GET", "/v1/nope", None).await;
    assert_eq!((s, code(&v)), (StatusCode::NOT_FOUND, "not_found"));
    let (s, _) = a.send("DELETE", "/v1/sessions", None).await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
}

async fn status_of(a: &App, id: &str) -> Value {
    a.send("GET", &format!("/v1/sessions/{id}"), None).await.1
}

async fn wait_status(a: &App, id: &str, want: &str) {
    for _ in 0..100 {
        if status_of(a, id).await["status"] == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never reached {want}: {}", status_of(a, id).await);
}

/// 停止の手順が、確認できずに終わるのを待つ（`stop_error` が付く）。
async fn wait_unconfirmed(a: &App, id: &str) -> Value {
    for _ in 0..100 {
        let v = status_of(a, id).await;
        if v.get("stop_error").is_some() {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the stop never gave up: {}", status_of(a, id).await);
}

#[tokio::test]
async fn a_graceful_stop_sends_the_profile_keys_and_never_closes_the_pane() {
    let a = app("");
    *a.fake.graceful_works.lock().unwrap() = true;
    let id = a.create().await;
    let (s, v) = a.send("DELETE", &format!("/v1/sessions/{id}"), None).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    wait_status(&a, &id, "exited").await;
    assert_eq!(
        a.fake.stops.lock().unwrap().as_slice(),
        ["graceful:ctrl+c,ctrl+c"]
    );
    // 終わったセッションへの DELETE は、何もしない
    let (s, v) = a.send("DELETE", &format!("/v1/sessions/{id}"), None).await;
    assert_eq!((s, v["status"].clone()), (StatusCode::OK, json!("exited")));
    assert_eq!(a.fake.stops.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_agent_that_ignores_the_request_gets_its_pane_closed() {
    let a = app("");
    *a.fake.force_works.lock().unwrap() = true;
    let id = a.create().await;
    let (s, _) = a.send("DELETE", &format!("/v1/sessions/{id}"), None).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    wait_status(&a, &id, "exited").await;
    assert_eq!(
        a.fake.stops.lock().unwrap().as_slice(),
        ["graceful:ctrl+c,ctrl+c", "force"]
    );
}

/// 終了を確認できなければ、`exited` とは記録しない。もう一度 `DELETE` できる。
#[tokio::test]
async fn an_unconfirmed_stop_stays_stopping_and_can_be_retried() {
    let a = app("");
    let id = a.create().await;
    let (s, _) = a.send("DELETE", &format!("/v1/sessions/{id}"), None).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    let v = wait_unconfirmed(&a, &id).await;
    assert_eq!(v["status"], "stopping", "{v}");
    assert!(v["stop_error"].is_string());
    // 入力は受け付けない
    let (s, r) = a
        .send(
            "POST",
            &format!("/v1/sessions/{id}/keys"),
            Some(r#"{"keys":["a"]}"#),
        )
        .await;
    assert_eq!((s, code(&r)), (StatusCode::CONFLICT, "session_not_running"));
    // 再試行
    *a.fake.force_works.lock().unwrap() = true;
    let (s, _) = a.send("DELETE", &format!("/v1/sessions/{id}"), None).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    wait_status(&a, &id, "exited").await;
    assert!(status_of(&a, &id).await.get("stop_error").is_none());
}

#[tokio::test]
async fn stopping_an_unknown_session_and_the_slot_of_an_unconfirmed_one() {
    let a = app("[limits]\nmax_sessions = 1\n");
    let (s, v) = a
        .send("DELETE", "/v1/sessions/ses_ffffffffffffffff", None)
        .await;
    assert_eq!((s, code(&v)), (StatusCode::NOT_FOUND, "session_not_found"));
    let id = a.create().await;
    a.send("DELETE", &format!("/v1/sessions/{id}"), None).await;
    wait_unconfirmed(&a, &id).await;
    // 確認できないまま残ったセッションは、枠を使い続ける（pane が残っているかもしれない）
    let (s, v) = a
        .send(
            "POST",
            "/v1/sessions",
            Some(r#"{"profile":"claude","workspace":"proj"}"#),
        )
        .await;
    assert_eq!(
        (s, code(&v)),
        (StatusCode::TOO_MANY_REQUESTS, "too_many_sessions")
    );
}

/// pane が外から閉じられていたら、確認できていなかった停止も、終了になる。
#[tokio::test]
async fn a_pane_that_disappears_later_completes_an_unconfirmed_stop() {
    let a = app("");
    let id = a.create().await;
    a.send("DELETE", &format!("/v1/sessions/{id}"), None).await;
    wait_unconfirmed(&a, &id).await;
    a.fake.remove(&id);
    assert_eq!(status_of(&a, &id).await["status"], "exited");
}

/// 手順が動いている間の `DELETE` は、二つ目の手順を始めない。再試行中は、前回の失敗を引きずらない。
#[tokio::test]
async fn delete_while_stopping_does_not_start_a_second_procedure() {
    let a = app("");
    let id = a.create().await;
    a.send("DELETE", &format!("/v1/sessions/{id}"), None).await;
    wait_unconfirmed(&a, &id).await;
    let before = a.fake.stops.lock().unwrap().len();

    *a.fake.stop_delay_ms.lock().unwrap() = 400;
    *a.fake.graceful_works.lock().unwrap() = true;
    let path = format!("/v1/sessions/{id}");
    let (s, v) = a.send("DELETE", &path, None).await;
    assert_eq!(
        (s, v["status"].clone()),
        (StatusCode::ACCEPTED, json!("stopping"))
    );
    assert!(
        v.get("stop_error").is_none(),
        "a retry in progress is not a failure: {v}"
    );
    for _ in 0..3 {
        let (s, v) = a.send("DELETE", &path, None).await;
        assert_eq!(
            (s, v["status"].clone()),
            (StatusCode::ACCEPTED, json!("stopping"))
        );
    }
    wait_status(&a, &id, "exited").await;
    assert_eq!(
        a.fake.stops.lock().unwrap().len(),
        before + 1,
        "exactly one more procedure"
    );
}

#[tokio::test]
async fn requests_are_rate_limited_per_client_with_retry_after() {
    let a = app("[limits]\nrate_per_minute = 60\nrate_burst = 3\n");
    for _ in 0..3 {
        let (s, _) = a.send("GET", "/healthz", None).await;
        assert_eq!(s, StatusCode::OK);
    }
    let req = Request::get("/v1/sessions").body(Body::empty()).unwrap();
    let resp = a.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry: u64 = resp.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=2).contains(&retry), "{retry}");
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(code(&v), "rate_limited");
    // 拒否されたリクエストは、何も実行しない
    let (s, _) = a
        .send(
            "POST",
            "/v1/sessions",
            Some(r#"{"profile":"claude","workspace":"proj"}"#),
        )
        .await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert!(a.fake.specs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_request_without_an_authenticated_client_is_refused() {
    let a = app("");
    // 認証済みの端末を差し込む層を通さない
    let cfg = Arc::new(config("", ""));
    let sessions = Arc::new(Sessions::new(a.fake.clone(), 8));
    let bare = router(AppState::new(cfg, sessions));
    let resp = bare
        .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_per_profile_session_limit_is_separate_from_the_global_one() {
    let a = app_with("", "max_sessions = 1");
    let first = a.create().await;
    let (s, v) = a
        .send(
            "POST",
            "/v1/sessions",
            Some(r#"{"profile":"claude","workspace":"proj"}"#),
        )
        .await;
    assert_eq!(
        (s, code(&v)),
        (StatusCode::TOO_MANY_REQUESTS, "too_many_sessions")
    );
    assert!(v["error"]["message"].as_str().unwrap().contains("profile"));
    // 終了したら、空く
    a.fake.remove(&first);
    a.create().await;
}

// ---- 永続化と、再起動後の復元（#16） ----

impl Fake {
    fn set_agent(&self, id: &str, agent: Option<&str>, restore_error: Option<&str>) {
        let mut a = self.agents.lock().unwrap();
        let x = a.iter_mut().find(|x| x.session_id.as_str() == id).unwrap();
        x.agent = agent.map(str::to_string);
        x.restore_error = restore_error.map(str::to_string);
    }
}

#[tokio::test]
async fn sessions_survive_a_restart_of_toboe() {
    let a = app("");
    let id = a.create().await;
    let before = status_of(&a, &id).await;
    let a = a.restart();
    let after = status_of(&a, &id).await;
    assert_eq!(after["status"], "idle");
    for k in [
        "id",
        "name",
        "profile",
        "workspace",
        "created_at",
        "created_by",
    ] {
        assert_eq!(after[k], before[k], "{k}");
    }
    let (_, v) = a.send("GET", "/v1/sessions", None).await;
    assert_eq!(v["sessions"].as_array().unwrap().len(), 1);
    // 復元したセッションを、そのまま操作できる
    let (s, _) = a
        .send(
            "POST",
            &format!("/v1/sessions/{id}/prompts"),
            Some(r#"{"text":"hi"}"#),
        )
        .await;
    assert_eq!(s, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn a_session_whose_pane_is_gone_after_a_restart_is_lost_and_stays_lost() {
    let a = app("");
    let id = a.create().await;
    a.fake.remove(&id); // herdr のクラッシュで、直近の pane が失われた
    let a = a.restart();
    assert_eq!(status_of(&a, &id).await["status"], "lost");
    // 入力は受け付けない
    let (s, v) = a
        .send(
            "POST",
            &format!("/v1/sessions/{id}/prompts"),
            Some(r#"{"text":"x"}"#),
        )
        .await;
    assert_eq!((s, code(&v)), (StatusCode::CONFLICT, "session_not_running"));
    // もう一度再起動しても、`lost` のまま（保存されている）。同じ label が現れても、戻らない
    a.fake.set(&id, Status::Idle);
    let a = a.restart();
    assert_eq!(status_of(&a, &id).await["status"], "lost");
}

/// マシンの再起動：pane と label は復元されるが、プロセスは戻らない。
#[tokio::test]
async fn a_restored_shell_without_the_agent_is_lost() {
    let a = app("");
    let id = a.create().await;
    a.fake.set_agent(&id, None, None);
    let a = a.restart();
    assert_eq!(status_of(&a, &id).await["status"], "lost");
    // 復元に失敗した pane も、同じ
    let b = app("");
    let id = b.create().await;
    b.fake
        .set_agent(&id, Some("claude"), Some("could not resume"));
    let b = b.restart();
    assert_eq!(status_of(&b, &id).await["status"], "lost");
}

/// herdr がまだ答えないうちに、`lost` と決めつけない。
#[tokio::test]
async fn nothing_is_decided_while_the_runtime_is_unreachable() {
    let a = app("");
    let id = a.create().await;
    let a = a.restart();
    *a.fake.down.lock().unwrap() = true;
    let (s, _) = a.send("GET", &format!("/v1/sessions/{id}"), None).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    *a.fake.down.lock().unwrap() = false;
    assert_eq!(status_of(&a, &id).await["status"], "idle");
}

#[tokio::test]
async fn exited_sessions_stay_exited_across_restarts() {
    let a = app("");
    *a.fake.graceful_works.lock().unwrap() = true;
    let id = a.create().await;
    a.send("DELETE", &format!("/v1/sessions/{id}"), None).await;
    wait_status(&a, &id, "exited").await;
    let a = a.restart();
    assert_eq!(status_of(&a, &id).await["status"], "exited");
    a.fake.set(&id, Status::Idle);
    assert_eq!(status_of(&a, &id).await["status"], "exited");
    // 枠を占めない
    let (_, v) = a.send("GET", "/v1/sessions", None).await;
    assert_eq!(v["sessions"].as_array().unwrap().len(), 1);
}

/// 停止の途中で toboe が止まった：もう一度 `DELETE` で、続きができる。
#[tokio::test]
async fn a_stop_interrupted_by_a_restart_can_be_resumed() {
    let a = app("");
    let id = a.create().await;
    *a.fake.stop_delay_ms.lock().unwrap() = 300;
    a.send("DELETE", &format!("/v1/sessions/{id}"), None).await;
    let a = a.restart(); // 手順は、旧プロセスのもの。ここでは、動いていない
    assert_eq!(status_of(&a, &id).await["status"], "stopping");
    *a.fake.stop_delay_ms.lock().unwrap() = 0;
    *a.fake.graceful_works.lock().unwrap() = true;
    let (s, _) = a.send("DELETE", &format!("/v1/sessions/{id}"), None).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    wait_status(&a, &id, "exited").await;
}

/// 見失ったセッションは、`DELETE` で片付けられ、枠を占めない。
#[tokio::test]
async fn a_lost_session_can_be_cleaned_up_and_does_not_hold_a_slot() {
    let a = app("[limits]\nmax_sessions = 1\n");
    let id = a.create().await;
    a.fake.remove(&id);
    let a = a.restart();
    assert_eq!(status_of(&a, &id).await["status"], "lost");
    let second = a.create().await; // 枠は空いている
    assert_ne!(second, id);
    *a.fake.graceful_works.lock().unwrap() = true;
    let (s, _) = a.send("DELETE", &format!("/v1/sessions/{id}"), None).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    wait_status(&a, &id, "exited").await;
}

/// 記録は、起動の前に書く。書けなければ、起動しない。
#[tokio::test]
async fn a_session_is_recorded_before_it_starts_and_not_started_if_that_fails() {
    let a = app("");
    // データベースを壊す
    rusqlite::Connection::open(&a.db)
        .unwrap()
        .execute_batch("DROP TABLE sessions;")
        .unwrap();
    let (s, v) = a
        .send(
            "POST",
            "/v1/sessions",
            Some(r#"{"profile":"claude","workspace":"proj"}"#),
        )
        .await;
    assert_eq!(
        (s, code(&v)),
        (StatusCode::SERVICE_UNAVAILABLE, "storage_unavailable")
    );
    assert!(
        a.fake.specs.lock().unwrap().is_empty(),
        "nothing was started"
    );
}

#[tokio::test]
async fn a_failed_start_leaves_no_record() {
    let a = app("");
    *a.fake.fail_start.lock().unwrap() = true;
    let (s, _) = a
        .send(
            "POST",
            "/v1/sessions",
            Some(r#"{"profile":"claude","workspace":"proj"}"#),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_GATEWAY);
    let store = toboe::store::Store::open(&a.db).unwrap();
    assert!(store.load_all().unwrap().is_empty());
}

/// 動いているセッションの pane が、エージェントのいないシェルになった（復元された pane など）。
#[tokio::test]
async fn a_running_session_whose_pane_lost_its_agent_is_reported_lost_but_can_recover() {
    let a = app("");
    let id = a.create().await;
    a.fake.set_agent(&id, None, None);
    assert_eq!(status_of(&a, &id).await["status"], "lost");
    // 検知が戻れば、元に戻る（一時的な揺れで、記録は変わらない）
    a.fake.set_agent(&id, Some("claude"), None);
    assert_eq!(status_of(&a, &id).await["status"], "idle");
}

// ---- SSE（#13） ----

#[derive(Debug, PartialEq)]
struct Ev {
    id: Option<String>,
    event: String,
    data: Value,
}

struct Sse {
    body: std::pin::Pin<
        Box<dyn futures::Stream<Item = Result<axum::body::Bytes, axum::Error>> + Send>,
    >,
    buf: String,
}

impl Sse {
    /// 次のイベント。コメント（keep-alive）は読み飛ばす。`None`：ストリームが閉じた。
    async fn next(&mut self) -> Option<Ev> {
        loop {
            if let Some(i) = self.buf.find("\n\n") {
                let block: String = self.buf.drain(..i + 2).collect();
                let (mut id, mut event, mut data) = (None, None, String::new());
                for line in block.lines() {
                    if let Some(v) = line.strip_prefix("id: ") {
                        id = Some(v.to_string());
                    } else if let Some(v) = line.strip_prefix("event: ") {
                        event = Some(v.to_string());
                    } else if let Some(v) = line.strip_prefix("data: ") {
                        data.push_str(v);
                    }
                }
                if let Some(event) = event {
                    return Some(Ev {
                        id,
                        event,
                        data: serde_json::from_str(&data).unwrap(),
                    });
                }
                continue; // コメントだけのブロック
            }
            let chunk = tokio::time::timeout(Duration::from_secs(5), self.body.next())
                .await
                .expect("timed out waiting for the stream");
            match chunk {
                Some(Ok(b)) => self.buf.push_str(std::str::from_utf8(&b).unwrap()),
                _ => return None,
            }
        }
    }

    async fn expect(&mut self) -> Ev {
        self.next().await.expect("the stream ended early")
    }

    /// 再送と今の状態を読み切って、最後の ID を返す。
    async fn catch_up(&mut self) -> Option<String> {
        let mut last = None;
        loop {
            let e = self.expect().await;
            if e.id.is_none() {
                return last;
            }
            last = e.id;
        }
    }
}

impl App {
    async fn sse(&self, id: &str, last: Option<&str>) -> Result<Sse, (StatusCode, Value)> {
        self.sse_at(&format!("/v1/sessions/{id}/events"), last)
            .await
    }

    async fn sse_all(&self, last: Option<&str>) -> Result<Sse, (StatusCode, Value)> {
        self.sse_at("/v1/events", last).await
    }

    async fn sse_at(&self, path: &str, last: Option<&str>) -> Result<Sse, (StatusCode, Value)> {
        let mut b = Request::get(path.to_string());
        if let Some(l) = last {
            b = b.header("last-event-id", l);
        }
        let resp = self
            .app
            .clone()
            .oneshot(b.body(Body::empty()).unwrap())
            .await
            .unwrap();
        if resp.status() != StatusCode::OK {
            let s = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            return Err((s, serde_json::from_slice(&bytes).unwrap()));
        }
        assert_eq!(resp.headers()["content-type"], "text/event-stream");
        Ok(Sse {
            body: Box::pin(resp.into_body().into_data_stream()),
            buf: String::new(),
        })
    }

    async fn change(&self, id: &str, st: Status) {
        self.fake.set(id, st);
        status_of(self, id).await; // 状態が更新され、知らせが出る
    }
}

#[tokio::test]
async fn a_new_stream_starts_with_the_current_status_and_follows_changes() {
    let a = app("");
    let id = a.create().await;
    let mut s = a.sse(&id, None).await.unwrap();
    let mut seen = vec![];
    loop {
        let e = s.expect().await;
        let last = e.id.is_none();
        seen.push((e.event.clone(), e.data["status"].clone()));
        if last {
            break;
        }
    }
    assert_eq!(seen.last().unwrap(), &("status".to_string(), json!("idle")));
    a.change(&id, Status::Working).await;
    let e = s.expect().await;
    assert_eq!(e.event, "status");
    assert_eq!(e.data["status"], "working");
    assert_eq!(e.data["session_id"], json!(id));
    assert!(e.id.is_some(), "ids are used for resuming");
}

#[tokio::test]
async fn resuming_replays_only_what_was_missed() {
    let a = app("");
    let id = a.create().await;
    let mut s = a.sse(&id, None).await.unwrap();
    let last_id = s.catch_up().await.unwrap();
    drop(s);
    a.change(&id, Status::Working).await;
    a.change(&id, Status::Blocked).await;
    let mut s = a.sse(&id, Some(&last_id)).await.unwrap();
    let e1 = s.expect().await;
    let e2 = s.expect().await;
    assert_eq!(
        (&e1.data["status"], &e2.data["status"]),
        (&json!("working"), &json!("blocked"))
    );
    assert!(e1.id.is_some() && e2.id.is_some());
    // 続いて、今の状態（ID なし）
    let cur = s.expect().await;
    assert_eq!((cur.id, &cur.data["status"]), (None, &json!("blocked")));
}

#[tokio::test]
async fn unusable_last_event_ids_get_a_reset_first() {
    let a = app("");
    let id = a.create().await;
    for (last, reason) in [
        ("0".repeat(32) + "-5", "server_restarted"),
        ("garbage".to_string(), "invalid_last_event_id"),
    ] {
        let mut s = a.sse(&id, Some(&last)).await.unwrap();
        let e = s.expect().await;
        assert_eq!(
            (e.event.as_str(), &e.data["reason"], e.id),
            ("reset", &json!(reason), None)
        );
        assert_eq!(s.expect().await.event, "status");
    }
}

#[tokio::test]
async fn an_overflowed_buffer_resets() {
    let a = app("[limits]\nevent_buffer = 2\n");
    let id = a.create().await;
    let mut s = a.sse(&id, None).await.unwrap();
    let old = s.catch_up().await.unwrap();
    drop(s);
    for st in [
        Status::Working,
        Status::Blocked,
        Status::Idle,
        Status::Working,
    ] {
        a.change(&id, st).await;
    }
    let mut s = a.sse(&id, Some(&old)).await.unwrap();
    assert_eq!(s.expect().await.data["reason"], "buffer_overflow");
}

#[tokio::test]
async fn a_client_that_falls_behind_gets_a_reset_and_is_disconnected() {
    let a = app("[limits]\nevent_buffer = 2\n");
    let id = a.create().await;
    let mut s = a.sse(&id, None).await.unwrap();
    // 読まないうちに、バッファの容量より多くのイベントが出る
    for st in [
        Status::Working,
        Status::Blocked,
        Status::Idle,
        Status::Working,
        Status::Blocked,
    ] {
        a.change(&id, st).await;
    }
    let mut last = None;
    while let Some(e) = s.next().await {
        last = Some((e.event, e.data["reason"].clone()));
    }
    assert_eq!(last.unwrap(), ("reset".to_string(), json!("lagged")));
}

#[tokio::test]
async fn exit_closes_the_stream_and_frees_the_buffer() {
    let a = app("");
    *a.fake.graceful_works.lock().unwrap() = true;
    let id = a.create().await;
    let mut s = a.sse(&id, None).await.unwrap();
    s.catch_up().await;
    a.send("DELETE", &format!("/v1/sessions/{id}"), None).await;
    let mut kinds = vec![];
    while let Some(e) = s.next().await {
        kinds.push((e.event, e.data["status"].clone()));
    }
    assert_eq!(kinds.last().unwrap().0, "exit", "{kinds:?}");
    assert!(kinds.iter().any(|k| k.1 == json!("exited")));
    // 終わったセッションに接続すると、今の状態だけを受け取って、閉じる
    let mut s = a.sse(&id, None).await.unwrap();
    let e = s.expect().await;
    assert_eq!(
        (e.event.as_str(), &e.data["status"]),
        ("status", &json!("exited"))
    );
    assert!(s.next().await.is_none());
}

#[tokio::test]
async fn output_is_sent_only_when_the_screen_changes_and_has_no_id() {
    let a = app("");
    let id = a.create().await;
    let mut s = a.sse(&id, None).await.unwrap();
    s.catch_up().await;
    let first = s.expect().await;
    assert_eq!(first.event, "output");
    assert_eq!(first.id, None, "output has no id, so it is never replayed");
    assert_eq!(first.data["text"], "hello\nscreen");
    // 変わらない間は、何も送らない（取り直しの間隔を、2 回分は超えて待つ）
    let quiet = tokio::time::timeout(Duration::from_millis(2300), s.next()).await;
    assert!(
        quiet.is_err(),
        "nothing is sent while the screen is unchanged: {quiet:?}"
    );
    // 変わったときに送る
    *a.fake.screen.lock().unwrap() = "changed".into();
    let next = s.expect().await;
    assert_eq!(
        (next.event.as_str(), &next.data["text"]),
        ("output", &json!("changed"))
    );
}

#[tokio::test]
async fn the_per_client_stream_limit_is_enforced_and_released_on_disconnect() {
    let a = app("[limits]\nmax_sse_per_client = 1\n");
    let id = a.create().await;
    let s = a.sse(&id, None).await.unwrap();
    let (st, v) = a.sse(&id, None).await.err().unwrap();
    assert_eq!((st, code(&v)), (StatusCode::TOO_MANY_REQUESTS, "sse_limit"));
    drop(s);
    for _ in 0..50 {
        if a.sse(&id, None).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the permit was never released");
}

#[tokio::test]
async fn streams_for_unknown_sessions_are_404_and_other_methods_are_refused() {
    let a = app("");
    for bad in ["ses_ffffffffffffffff", "bad"] {
        let (st, v) = a.sse(bad, None).await.err().unwrap();
        assert_eq!((st, code(&v)), (StatusCode::NOT_FOUND, "session_not_found"));
    }
    let id = a.create().await;
    let (s, _) = a
        .send("POST", &format!("/v1/sessions/{id}/events"), Some("{}"))
        .await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
}

/// 誰も問い合わせなくても、モニタが状態の変化を拾って、接続に届ける。
#[tokio::test]
async fn the_monitor_publishes_changes_nobody_asked_about() {
    let a = app("");
    let id = a.create().await;
    let a = a.restart_with_monitor();
    let mut s = a.sse(&id, None).await.unwrap();
    s.catch_up().await;
    a.fake.set(&id, Status::Blocked); // 誰も GET しない
    loop {
        let e = s.expect().await;
        if e.event == "status" && e.data["status"] == "blocked" {
            break;
        }
    }
}

// ---- 横断のストリーム（#14） ----

impl Sse {
    /// `pred` に合うイベントまで読み進める。
    async fn until(&mut self, what: &str, pred: impl Fn(&Ev) -> bool) -> Ev {
        for _ in 0..50 {
            let e = self.expect().await;
            if pred(&e) {
                return e;
            }
        }
        panic!("never saw {what}");
    }
}

fn is_status(e: &Ev, id: &str, status: &str) -> bool {
    e.event == "status" && e.data["session_id"] == id && e.data["status"] == status
}

#[tokio::test]
async fn the_all_sessions_stream_carries_every_session_with_its_id_and_never_output() {
    let a = app("");
    let one = a.create().await;
    let two = a.create().await;
    let mut s = a.sse_all(None).await.unwrap();
    // 今の状態が、終了していない全セッション分、ID なしで来る
    let mut now = std::collections::BTreeMap::new();
    loop {
        let e = s.expect().await;
        if e.id.is_none() {
            now.insert(
                e.data["session_id"].as_str().unwrap().to_string(),
                e.data["status"].clone(),
            );
            if now.len() == 2 {
                break;
            }
        }
    }
    assert_eq!(now[&one], "idle");
    assert_eq!(now[&two], "idle");
    a.change(&one, Status::Working).await;
    a.change(&two, Status::Blocked).await;
    let e1 = s
        .until("one working", |e| is_status(e, &one, "working"))
        .await;
    let e2 = s
        .until("two blocked", |e| is_status(e, &two, "blocked"))
        .await;
    assert!(e1.id.is_some() && e2.id.is_some());
    // `output` は送らない（接続ごとに画面を取る処理が、動かない）
    let quiet = tokio::time::timeout(Duration::from_millis(2300), async {
        loop {
            let e = s.next().await?;
            if e.event == "output" {
                return Some(e);
            }
        }
    })
    .await;
    assert!(
        quiet.is_err(),
        "no output on the all-sessions stream: {quiet:?}"
    );
}

#[tokio::test]
async fn resuming_the_all_sessions_stream_replays_the_events_of_every_session_in_order() {
    let a = app("");
    let one = a.create().await;
    let two = a.create().await;
    let mut s = a.sse_all(None).await.unwrap();
    let mut last_id = None;
    let mut now = 0;
    while now < 2 {
        let e = s.expect().await;
        if e.id.is_none() {
            now += 1;
        } else {
            last_id = e.id;
        }
    }
    let last_id = last_id.unwrap();
    drop(s);
    a.change(&one, Status::Working).await;
    a.change(&two, Status::Blocked).await;
    a.change(&one, Status::Idle).await;
    let mut s = a.sse_all(Some(&last_id)).await.unwrap();
    let got: Vec<Ev> = vec![s.expect().await, s.expect().await, s.expect().await];
    let seen: Vec<(String, Value)> = got
        .iter()
        .map(|e| {
            (
                e.data["session_id"].as_str().unwrap().to_string(),
                e.data["status"].clone(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            (one.clone(), json!("working")),
            (two.clone(), json!("blocked")),
            (one.clone(), json!("idle"))
        ]
    );
    let seqs: Vec<u64> = got
        .iter()
        .map(|e| {
            e.id.as_ref()
                .unwrap()
                .rsplit_once('-')
                .unwrap()
                .1
                .parse()
                .unwrap()
        })
        .collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
}

/// 1 つのセッションが終わっても、横断のストリームは閉じない。終わったセッションの `exit` も、再接続で受け取れる。
#[tokio::test]
async fn an_exit_does_not_close_the_all_sessions_stream() {
    let a = app("");
    *a.fake.graceful_works.lock().unwrap() = true;
    let one = a.create().await;
    let two = a.create().await;
    let mut s = a.sse_all(None).await.unwrap();
    let mut seen = 0;
    let mut last = None;
    while seen < 2 {
        let e = s.expect().await;
        if e.id.is_none() {
            seen += 1
        } else {
            last = e.id
        }
    }
    a.send("DELETE", &format!("/v1/sessions/{one}"), None).await;
    let exit = s.until("exit", |e| e.event == "exit").await;
    assert_eq!(exit.data["session_id"], json!(one));
    // 開いたまま、他のセッションの変化が届く
    a.change(&two, Status::Working).await;
    s.until("two working", |e| is_status(e, &two, "working"))
        .await;
    // あとから再接続しても、終わったセッションの `exit` を受け取れる
    let mut s2 = a.sse_all(last.as_deref()).await.unwrap();
    let e = s2.until("exit again", |e| e.event == "exit").await;
    assert_eq!(e.data["session_id"], json!(one));
    // 今の状態には、終わったセッションを含めない
    let mut s3 = a.sse_all(None).await.unwrap();
    let mut ids = vec![];
    loop {
        let e = s3.expect().await;
        if e.id.is_none() {
            ids.push(e.data["session_id"].clone());
            if !ids.is_empty() {
                break;
            }
        }
    }
    assert_eq!(ids, [json!(two)], "only sessions that are still alive");
}

#[tokio::test]
async fn the_all_sessions_stream_resets_like_the_session_stream() {
    let a = app("[limits]\nevent_buffer = 1\n"); // 横断のバッファは、その 4 倍
    let one = a.create().await;
    for (last, reason) in [
        ("0".repeat(32) + "-5", "server_restarted"),
        ("garbage".to_string(), "invalid_last_event_id"),
    ] {
        let mut s = a.sse_all(Some(&last)).await.unwrap();
        let e = s.expect().await;
        assert_eq!(
            (e.event.as_str(), &e.data["reason"], e.id),
            ("reset", &json!(reason), None)
        );
    }
    // 最初の ID を得る（再送されたイベントから）
    let mut first = None;
    let mut s0 = a.sse_all(None).await.unwrap();
    loop {
        let e = s0.expect().await;
        if let Some(i) = e.id {
            first.get_or_insert(i);
        } else {
            break;
        }
    }
    let first = first.unwrap();
    drop(s0);
    for st in [
        Status::Working,
        Status::Blocked,
        Status::Idle,
        Status::Working,
        Status::Blocked,
        Status::Idle,
    ] {
        a.change(&one, st).await;
    }
    let mut s = a.sse_all(Some(&first)).await.unwrap();
    assert_eq!(s.expect().await.data["reason"], "buffer_overflow");
}

#[tokio::test]
async fn the_all_sessions_stream_shares_the_per_client_limit() {
    let a = app("[limits]\nmax_sse_per_client = 1\n");
    let id = a.create().await;
    let s = a.sse_all(None).await.unwrap();
    let (st, v) = a.sse(&id, None).await.err().unwrap();
    assert_eq!((st, code(&v)), (StatusCode::TOO_MANY_REQUESTS, "sse_limit"));
    let (st, v) = a.sse_all(None).await.err().unwrap();
    assert_eq!((st, code(&v)), (StatusCode::TOO_MANY_REQUESTS, "sse_limit"));
    drop(s);
}

#[tokio::test]
async fn the_all_sessions_stream_works_with_no_sessions_and_when_the_runtime_is_down() {
    let a = app("");
    let mut s = a.sse_all(None).await.unwrap();
    // 何もない間は、イベントが来ない（keep-alive だけ）
    assert!(
        tokio::time::timeout(Duration::from_millis(300), s.next())
            .await
            .is_err()
    );
    *a.fake.down.lock().unwrap() = true;
    let (st, v) = a.sse_all(None).await.err().unwrap();
    assert_eq!(
        (st, code(&v)),
        (StatusCode::SERVICE_UNAVAILABLE, "runtime_unavailable")
    );
}

fn audit_rows(a: &App) -> Vec<Value> {
    let dir = &a.audit.as_ref().unwrap().0;
    let mut rows = Vec::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        for l in std::fs::read_to_string(e.path()).unwrap().lines() {
            rows.push(serde_json::from_str(l).unwrap());
        }
    }
    rows
}

#[tokio::test]
async fn operations_are_audited_without_bodies_by_default() {
    let mut a = app("");
    a.audit = Some((a.root.join("audit"), false));
    let a = a.boot();
    let id = a.create().await;
    let p = format!("/v1/sessions/{id}/prompts");
    a.send("POST", &p, Some(r#"{"text":"hunter2"}"#)).await;
    a.send(
        "POST",
        &format!("/v1/sessions/{id}/keys"),
        Some(r#"{"keys":["1"]}"#),
    )
    .await;
    a.send("GET", &format!("/v1/sessions/{id}/screen"), None)
        .await;
    a.send("GET", "/v1/sessions/ses_00000000000000000000000000/x", None)
        .await;
    a.send("GET", "/healthz", None).await;

    let rows = audit_rows(&a);
    let ops: Vec<_> = rows.iter().map(|r| r["op"].as_str().unwrap()).collect();
    assert_eq!(
        ops,
        [
            "session.create",
            "session.prompt",
            "session.keys",
            "session.screen",
            "other"
        ]
    );
    assert!(rows.iter().all(|r| r["client"] == "phone"));
    assert_eq!(rows[0]["session"], id, "a create row names the new session");
    assert_eq!(rows[0]["status"], 201);
    assert_eq!(rows[0]["result"], "ok");
    assert_eq!(rows[0]["detail"]["profile"], "claude");
    assert_eq!(rows[1]["session"], id);
    assert_eq!(rows[1]["detail"]["bytes"], 7);
    assert_eq!(rows[2]["detail"]["count"], 1);
    assert_eq!(rows[4]["result"], "error");
    // 本文は、どこにも書かない。画面の内容も
    let raw = serde_json::to_string(&rows).unwrap();
    assert!(!raw.contains("hunter2"));
    assert!(rows.iter().all(|r| r.get("payload").is_none()));
}

#[tokio::test]
async fn payloads_are_audited_only_when_enabled() {
    let mut a = app("");
    a.audit = Some((a.root.join("audit"), true));
    let a = a.boot();
    let id = a.create().await;
    a.send(
        "POST",
        &format!("/v1/sessions/{id}/prompts"),
        Some(r#"{"text":"hunter2"}"#),
    )
    .await;
    a.send(
        "POST",
        &format!("/v1/sessions/{id}/keys"),
        Some(r#"{"keys":["1","enter"]}"#),
    )
    .await;
    let rows = audit_rows(&a);
    assert_eq!(rows[1]["payload"]["text"], "hunter2");
    assert_eq!(rows[2]["payload"]["keys"], json!(["1", "enter"]));
}

#[tokio::test]
async fn streams_and_rate_limited_requests_are_audited() {
    let mut a = app("[limits]\nrate_per_minute = 60\nrate_burst = 4\n");
    a.audit = Some((a.root.join("audit"), false));
    let a = a.boot();
    let id = a.create().await; // 1
    drop(a.sse(&id, None).await.unwrap()); // 2
    drop(a.sse_all(None).await.unwrap()); // 3
    a.send("GET", &format!("/v1/sessions/{id}"), None).await; // 4
    let (s, _) = a.send("GET", &format!("/v1/sessions/{id}"), None).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    let rows = audit_rows(&a);
    let ops: Vec<_> = rows.iter().map(|r| r["op"].as_str().unwrap()).collect();
    assert_eq!(
        ops,
        [
            "session.create",
            "session.events",
            "events.stream",
            "session.get",
            "session.get"
        ]
    );
    assert_eq!(rows[1]["session"], id);
    assert!(rows[2].get("session").is_none());
    assert_eq!(rows[4]["status"], 429);
    assert_eq!(rows[4]["result"], "denied");
    assert_eq!(rows[4]["session"], id);
}

// ---- 問い合わせ（#15） ----

async fn inquiries(a: &App, id: &str) -> Vec<Value> {
    let (s, v) = a
        .send("GET", &format!("/v1/sessions/{id}/inquiries"), None)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v["inquiries"].as_array().unwrap().clone()
}

async fn answer(a: &App, id: &str, iid: &str, body: &str) -> (StatusCode, Value) {
    a.send(
        "POST",
        &format!("/v1/sessions/{id}/inquiries/{iid}"),
        Some(body),
    )
    .await
}

#[tokio::test]
async fn a_blocked_session_gets_one_open_inquiry_with_the_screen_and_its_hash() {
    let a = app("");
    let id = a.create().await;
    assert!(
        inquiries(&a, &id).await.is_empty(),
        "nothing is asked while the agent is idle"
    );
    a.fake.set(&id, Status::Blocked);
    *a.fake.screen.lock().unwrap() = "Do you want to proceed?\n 1. Yes\n 4. No".into();
    let list = inquiries(&a, &id).await;
    assert_eq!(list.len(), 1);
    let q = &list[0];
    assert_eq!(q["status"], "open");
    assert_eq!(q["screen"], "Do you want to proceed?\n 1. Yes\n 4. No");
    assert_eq!(q["screen_hash"].as_str().unwrap().len(), 64);
    assert!(q["id"].as_str().unwrap().starts_with("inq_"));
    // 何度見ても、同じ問い合わせ
    assert_eq!(inquiries(&a, &id).await, list);
}

#[tokio::test]
async fn leaving_blocked_or_a_new_prompt_makes_the_old_inquiry_stale_and_announces_it() {
    let a = app("");
    let id = a.create().await;
    let mut s = a.sse(&id, None).await.unwrap();
    s.catch_up().await;
    a.fake.set(&id, Status::Blocked);
    *a.fake.screen.lock().unwrap() = "first".into();
    let first = inquiries(&a, &id).await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let e = s.until("inquiry", |e| e.event == "inquiry").await;
    assert_eq!(e.data["inquiry_id"], json!(first));
    assert_eq!(e.data["screen"], "first");
    assert_eq!(e.data["session_id"], json!(id));
    assert!(e.id.is_some());

    // blocked のまま、画面が変わった（次の許可要求）
    *a.fake.screen.lock().unwrap() = "second".into();
    let list = inquiries(&a, &id).await;
    assert_eq!(list.len(), 1);
    let second = list[0]["id"].as_str().unwrap().to_string();
    assert_ne!(first, second);
    let closed = s.until("closed", |e| e.event == "inquiry_closed").await;
    assert_eq!(
        (&closed.data["inquiry_id"], &closed.data["status"]),
        (&json!(first), &json!("stale"))
    );
    s.until("second", |e| {
        e.event == "inquiry" && e.data["inquiry_id"] == json!(second)
    })
    .await;

    // blocked を抜けた
    a.change(&id, Status::Working).await;
    let closed = s.until("closed 2", |e| e.event == "inquiry_closed").await;
    assert_eq!(
        (&closed.data["inquiry_id"], &closed.data["status"]),
        (&json!(second), &json!("stale"))
    );
    assert!(inquiries(&a, &id).await.is_empty());
    // 古い問い合わせへの回答は、受け付けない
    let (st, v) = answer(&a, &id, &first, r#"{"keys":["1"]}"#).await;
    assert_eq!((st, code(&v)), (StatusCode::CONFLICT, "inquiry_not_open"));
    assert!(a.fake.answers.lock().unwrap().is_empty());
}

#[tokio::test]
async fn answering_sends_the_keys_once_and_does_not_reopen_the_same_screen() {
    let a = app("");
    let id = a.create().await;
    a.fake.set(&id, Status::Blocked);
    let q = inquiries(&a, &id).await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut s = a.all_events().await;
    let (st, v) = answer(&a, &id, &q, r#"{"keys":["1","enter"]}"#).await;
    assert_eq!(
        (st, v["accepted"].clone()),
        (StatusCode::OK, json!(true)),
        "{v}"
    );
    assert_eq!(a.fake.answers.lock().unwrap().as_slice(), [["1", "enter"]]);
    let closed = s.until("closed", |e| e.event == "inquiry_closed").await;
    assert_eq!(
        (&closed.data["inquiry_id"], &closed.data["status"]),
        (&json!(q), &json!("answered"))
    );
    // エージェントが動き出す前に同じ画面から、作り直さない
    assert!(inquiries(&a, &id).await.is_empty());
    // 二度目の回答は、受け付けない
    let (st, v) = answer(&a, &id, &q, r#"{"keys":["1"]}"#).await;
    assert_eq!((st, code(&v)), (StatusCode::CONFLICT, "inquiry_not_open"));
    assert_eq!(a.fake.answers.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn keys_that_widen_permissions_are_refused_before_anything_changes() {
    let a = app("");
    let id = a.create().await;
    a.fake.set(&id, Status::Blocked);
    let q = inquiries(&a, &id).await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    for body in [
        r#"{"keys":["2"]}"#,
        r#"{"keys":["3"]}"#,
        r#"{"keys":["1","3"]}"#,
        r#"{"keys":["ctrl+c"]}"#,
    ] {
        let (st, v) = answer(&a, &id, &q, body).await;
        assert_eq!(
            (st, code(&v)),
            (StatusCode::FORBIDDEN, "key_not_allowed"),
            "{body}"
        );
    }
    assert!(
        a.fake.answers.lock().unwrap().is_empty(),
        "nothing was sent"
    );
    // 問い合わせは、まだ `open`。許可されたキーで答えられる
    assert_eq!(inquiries(&a, &id).await.len(), 1);
    let (st, _) = answer(&a, &id, &q, r#"{"keys":["4"]}"#).await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn the_allowed_answer_keys_come_from_the_profile() {
    let a = app_with("", "answer_keys = [\"y\"]");
    let id = a.create().await;
    a.fake.set(&id, Status::Blocked);
    let q = inquiries(&a, &id).await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (st, v) = answer(&a, &id, &q, r#"{"keys":["1"]}"#).await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "key_not_allowed"));
    let (st, _) = answer(&a, &id, &q, r#"{"keys":["y"]}"#).await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn a_screen_that_changed_at_the_last_moment_is_not_answered() {
    let a = app("");
    let id = a.create().await;
    a.fake.set(&id, Status::Blocked);
    let q = inquiries(&a, &id).await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    // 回答の直前の確認で、画面が違っていた（実行基盤が `InquiryStale` を返す）
    *a.fake.force_stale.lock().unwrap() = true;
    let mut s = a.sse(&id, None).await.unwrap();
    s.catch_up().await;
    let (st, v) = answer(&a, &id, &q, r#"{"keys":["1"]}"#).await;
    assert_eq!((st, code(&v)), (StatusCode::CONFLICT, "inquiry_stale"));
    let closed = s.until("closed", |e| e.event == "inquiry_closed").await;
    assert_eq!(
        (&closed.data["inquiry_id"], &closed.data["status"]),
        (&json!(q), &json!("stale"))
    );
    assert!(
        a.fake.answers.lock().unwrap().is_empty(),
        "the keys were not sent"
    );
    // その問い合わせは、もう答えられない
    *a.fake.force_stale.lock().unwrap() = false;
    let (st, v) = answer(&a, &id, &q, r#"{"keys":["1"]}"#).await;
    assert_eq!((st, code(&v)), (StatusCode::CONFLICT, "inquiry_not_open"));
}

/// Claude Code は、許可を待つ間も、行頭の `●` を点滅させる。同じ質問なので、読んだ ID で答えられる。
#[tokio::test]
async fn a_blinking_marker_does_not_replace_the_inquiry() {
    let a = app("");
    let id = a.create().await;
    a.fake.set(&id, Status::Blocked);
    *a.fake.screen.lock().unwrap() = "● Creating a.txt\n 1. Yes\n 4. No".into();
    let q = inquiries(&a, &id).await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    *a.fake.screen.lock().unwrap() = "  Creating a.txt\n 1. Yes\n 4. No".into();
    let list = inquiries(&a, &id).await;
    assert_eq!((list.len(), &list[0]["id"]), (1, &json!(q)));
    let (st, v) = answer(&a, &id, &q, r#"{"keys":["1"]}"#).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(a.fake.answers.lock().unwrap().as_slice(), [["1"]]);
}

/// 画面が変わったことを、回答の前の確認で見つけた場合も、古い問い合わせには送らない。
#[tokio::test]
async fn an_answer_to_a_superseded_inquiry_is_not_sent() {
    let a = app("");
    let id = a.create().await;
    a.fake.set(&id, Status::Blocked);
    *a.fake.screen.lock().unwrap() = "one".into();
    let old = inquiries(&a, &id).await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    *a.fake.screen.lock().unwrap() = "two".into(); // 次の許可要求に移った。まだ誰も気づいていない
    let (st, v) = answer(&a, &id, &old, r#"{"keys":["1"]}"#).await;
    assert_eq!((st, code(&v)), (StatusCode::CONFLICT, "inquiry_not_open"));
    assert!(a.fake.answers.lock().unwrap().is_empty());
    // 新しい問い合わせには、答えられる
    let new = inquiries(&a, &id).await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(new, old);
    assert_eq!(
        answer(&a, &id, &new, r#"{"keys":["1"]}"#).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_failed_send_leaves_the_inquiry_open_for_a_retry() {
    let a = app("");
    let id = a.create().await;
    a.fake.set(&id, Status::Blocked);
    let q = inquiries(&a, &id).await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    *a.fake.answer_fails.lock().unwrap() = true;
    let (st, v) = answer(&a, &id, &q, r#"{"keys":["1"]}"#).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::SERVICE_UNAVAILABLE, "runtime_unavailable")
    );
    assert!(!v.to_string().contains("secret"));
    *a.fake.answer_fails.lock().unwrap() = false;
    assert_eq!(
        answer(&a, &id, &q, r#"{"keys":["1"]}"#).await.0,
        StatusCode::OK
    );
}

/// 2 台の端末が同時に答えても、送られるのは 1 つだけ。
#[tokio::test]
async fn simultaneous_answers_send_exactly_one() {
    let a = app("");
    let id = a.create().await;
    a.fake.set(&id, Status::Blocked);
    let q = inquiries(&a, &id).await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let attempts = (0..8).map(|_| answer(&a, &id, &q, r#"{"keys":["1"]}"#));
    let results = futures::future::join_all(attempts).await;
    let ok = results.iter().filter(|(s, _)| *s == StatusCode::OK).count();
    let conflict = results
        .iter()
        .filter(|(s, v)| *s == StatusCode::CONFLICT && code(v) == "inquiry_not_open")
        .count();
    assert_eq!((ok, conflict), (1, 7), "{results:?}");
    assert_eq!(a.fake.answers.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn inquiry_errors_and_validation() {
    let a = app("");
    let id = a.create().await;
    let (st, v) = a
        .send("GET", "/v1/sessions/ses_ffffffffffffffff/inquiries", None)
        .await;
    assert_eq!((st, code(&v)), (StatusCode::NOT_FOUND, "session_not_found"));
    for bad in ["x", "inq_UPPER", "inq_a"] {
        let (st, v) = answer(&a, &id, bad, r#"{"keys":["1"]}"#).await;
        assert_eq!(
            (st, code(&v)),
            (StatusCode::NOT_FOUND, "inquiry_not_found"),
            "{bad}"
        );
    }
    a.fake.set(&id, Status::Blocked);
    inquiries(&a, &id).await;
    let (st, v) = answer(&a, &id, "inq_0123456789abcdef", r#"{"keys":["1"]}"#).await;
    assert_eq!((st, code(&v)), (StatusCode::NOT_FOUND, "inquiry_not_found"));
    let q = inquiries(&a, &id).await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    for body in [
        r#"{"keys":[]}"#,
        r#"{"keys":[""]}"#,
        r#"{"keys":["1"],"option_id":"allow"}"#,
        r#"{"text":"1"}"#,
    ] {
        let (st, _) = answer(&a, &id, &q, body).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    }
    assert!(a.fake.answers.lock().unwrap().is_empty());
    // 終了したセッション
    a.fake.remove(&id);
    let (st, v) = answer(&a, &id, &q, r#"{"keys":["1"]}"#).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::CONFLICT, "session_not_running")
    );
    assert!(inquiries(&a, &id).await.is_empty());
}

#[tokio::test]
async fn the_monitor_opens_inquiries_without_anyone_asking() {
    let a = app("").restart_with_monitor();
    let id = a.create().await;
    let mut s = a.all_events().await;
    s.catch_up().await;
    a.fake.set(&id, Status::Blocked);
    *a.fake.screen.lock().unwrap() = "Allow edit?".into();
    let e = s.until("inquiry", |e| e.event == "inquiry").await;
    assert_eq!(
        (&e.data["session_id"], &e.data["screen"]),
        (&json!(id), &json!("Allow edit?"))
    );
    // 次の許可要求に移ると、これも誰も問い合わせなくても拾う
    *a.fake.screen.lock().unwrap() = "Allow bash?".into();
    s.until("closed", |e| e.event == "inquiry_closed").await;
    let e = s.until("inquiry 2", |e| e.event == "inquiry").await;
    assert_eq!(e.data["screen"], "Allow bash?");
}

impl App {
    async fn all_events(&self) -> Sse {
        self.sse_all(None).await.unwrap()
    }
}

/// 問い合わせの操作も、監査ログに残る。回答のキーは `log_payloads` のときだけ。画面は書かない。
#[tokio::test]
async fn inquiry_operations_are_audited_and_the_screen_never_is() {
    for payloads in [false, true] {
        let mut a = app("");
        a.audit = Some((a.root.join("audit"), payloads));
        let a = a.boot();
        let id = a.create().await;
        a.fake.set(&id, Status::Blocked);
        *a.fake.screen.lock().unwrap() = "SECRET-SCREEN-TEXT".into();
        let q = inquiries(&a, &id).await[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let (st, _) = answer(&a, &id, &q, r#"{"keys":["3"]}"#).await; // 許可されていない
        assert_eq!(st, StatusCode::FORBIDDEN);
        let (st, _) = answer(&a, &id, &q, r#"{"keys":["1"]}"#).await;
        assert_eq!(st, StatusCode::OK);
        let rows = audit_rows(&a);
        let ops: Vec<_> = rows.iter().map(|r| r["op"].as_str().unwrap()).collect();
        assert_eq!(
            ops,
            [
                "session.create",
                "inquiry.list",
                "inquiry.answer",
                "inquiry.answer"
            ]
        );
        assert_eq!(rows[2]["status"], 403);
        assert_eq!(rows[2]["result"], "denied");
        assert_eq!(
            (rows[3]["status"].clone(), rows[3]["session"].clone()),
            (json!(200), json!(id))
        );
        assert_eq!(rows[3]["detail"]["inquiry"], json!(q));
        assert_eq!(rows[3]["detail"]["count"], 1);
        let all = serde_json::to_string(&rows).unwrap();
        assert!(
            !all.contains("SECRET-SCREEN-TEXT"),
            "the screen is never audited"
        );
        if payloads {
            assert_eq!(rows[3]["payload"]["keys"], json!(["1"]));
        } else {
            assert!(rows[3].get("payload").is_none());
        }
    }
}

/// `Idempotency-Key` つきで送る。レスポンスのヘッダも返す。
async fn send_keyed(a: &App, path: &str, key: &str, body: &str) -> (StatusCode, Value, bool) {
    let req = Request::post(path.to_string())
        .header("content-type", "application/json")
        .header("idempotency-key", key)
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = a.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let replayed = resp.headers().contains_key("idempotent-replayed");
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap(), replayed)
}

const CREATE: &str = r#"{"profile":"claude","workspace":"proj","name":"n1"}"#;

#[tokio::test]
async fn a_retried_create_returns_the_first_result_and_starts_one_agent() {
    let a = app("");
    let (s1, v1, r1) = send_keyed(&a, "/v1/sessions", "key-1", CREATE).await;
    let (s2, v2, r2) = send_keyed(&a, "/v1/sessions", "key-1", CREATE).await;
    assert_eq!((s1, s2), (StatusCode::CREATED, StatusCode::CREATED));
    assert_eq!((r1, r2), (false, true));
    assert_eq!(v1["id"], v2["id"]);
    assert_eq!(a.fake.specs.lock().unwrap().len(), 1);
    // 別のキーなら、別のセッション
    let (_, v3, _) = send_keyed(&a, "/v1/sessions", "key-2", CREATE).await;
    assert_ne!(v1["id"], v3["id"]);
    assert_eq!(a.fake.specs.lock().unwrap().len(), 2);
    // キーなしは、これまでどおり
    a.create().await;
    assert_eq!(a.fake.specs.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn a_retried_prompt_is_sent_once() {
    let a = app("");
    let id = a.create().await;
    let p = format!("/v1/sessions/{id}/prompts");
    let (s1, _, _) = send_keyed(&a, &p, "k", r#"{"text":"hello"}"#).await;
    let (s2, _, r2) = send_keyed(&a, &p, "k", r#"{"text":"hello"}"#).await;
    assert_eq!(
        (s1, s2, r2),
        (StatusCode::ACCEPTED, StatusCode::ACCEPTED, true)
    );
    assert_eq!(a.fake.prompts.lock().unwrap().len(), 1);
    // 同じキーで、指示の内容が違う
    let (s3, v3, _) = send_keyed(&a, &p, "k", r#"{"text":"other"}"#).await;
    assert_eq!(
        (s3, code(&v3)),
        (StatusCode::UNPROCESSABLE_ENTITY, "idempotency_key_reused")
    );
    assert_eq!(a.fake.prompts.lock().unwrap().len(), 1);
    // 同じキーで、別のセッションへの指示も、別のリクエスト
    let other = a.create().await;
    let (s4, v4, _) = send_keyed(
        &a,
        &format!("/v1/sessions/{other}/prompts"),
        "k",
        r#"{"text":"hello"}"#,
    )
    .await;
    assert_eq!(
        (s4, code(&v4)),
        (StatusCode::UNPROCESSABLE_ENTITY, "idempotency_key_reused")
    );
}

#[tokio::test]
async fn transient_failures_are_not_remembered_and_bad_keys_are_rejected() {
    let a = app("");
    *a.fake.fail_start.lock().unwrap() = true;
    let (s, _, _) = send_keyed(&a, "/v1/sessions", "retry", CREATE).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY);
    *a.fake.fail_start.lock().unwrap() = false;
    let (s, _, replayed) = send_keyed(&a, "/v1/sessions", "retry", CREATE).await;
    assert_eq!((s, replayed), (StatusCode::CREATED, false));

    for bad in ["", "has space", &"x".repeat(256)] {
        let (s, v, _) = send_keyed(&a, "/v1/sessions", bad, CREATE).await;
        assert_eq!(
            (s, code(&v)),
            (StatusCode::BAD_REQUEST, "invalid_idempotency_key"),
            "{bad:?}"
        );
    }
}

#[tokio::test]
async fn replays_are_audited_with_the_original_session() {
    let mut a = app("");
    a.audit = Some((a.root.join("audit"), true));
    let a = a.boot();
    let (_, v, _) = send_keyed(&a, "/v1/sessions", "k", CREATE).await;
    send_keyed(&a, "/v1/sessions", "k", CREATE).await;
    let rows = audit_rows(&a);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["session"], v["id"]);
    assert_eq!(rows[1]["detail"]["replayed"], true);
    assert!(rows[0]["detail"].get("replayed").is_none());
}

fn keyed_post(path: &str, key: &str, body: &str) -> Request<Body> {
    Request::post(path.to_string())
        .header("content-type", "application/json")
        .header("idempotency-key", key)
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[tokio::test]
async fn a_duplicate_while_the_first_is_running_is_refused_not_run_twice() {
    let a = app("");
    let id = a.create().await;
    *a.fake.prompt_delay_ms.lock().unwrap() = 300;
    let p = format!("/v1/sessions/{id}/prompts");
    let first = {
        let (app, p) = (a.app.clone(), p.clone());
        tokio::spawn(async move {
            app.oneshot(keyed_post(&p, "k", r#"{"text":"hi"}"#))
                .await
                .unwrap()
                .status()
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (s, v, _) = send_keyed(&a, &p, "k", r#"{"text":"hi"}"#).await;
    assert_eq!(
        (s, code(&v)),
        (StatusCode::CONFLICT, "idempotency_key_in_progress")
    );
    assert_eq!(first.await.unwrap(), StatusCode::ACCEPTED);
    assert_eq!(a.fake.prompts.lock().unwrap().len(), 1);
}

/// クライアントが切断して future が落とされても、ハンドラは最後まで動き、再送は二重に実行されない。
#[tokio::test]
async fn a_disconnect_mid_request_does_not_make_the_retry_run_twice() {
    let a = app("");
    let id = a.create().await;
    *a.fake.prompt_delay_ms.lock().unwrap() = 300;
    let p = format!("/v1/sessions/{id}/prompts");
    let first = {
        let (app, p) = (a.app.clone(), p.clone());
        tokio::spawn(async move {
            let _ = app.oneshot(keyed_post(&p, "k", r#"{"text":"hi"}"#)).await;
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    first.abort(); // 切断
    // まだ処理中
    let (s, v, _) = send_keyed(&a, &p, "k", r#"{"text":"hi"}"#).await;
    assert_eq!(
        (s, code(&v)),
        (StatusCode::CONFLICT, "idempotency_key_in_progress")
    );
    // 終わったあとは、保存した結果が返る
    tokio::time::sleep(Duration::from_millis(400)).await;
    let (s, _, replayed) = send_keyed(&a, &p, "k", r#"{"text":"hi"}"#).await;
    assert_eq!((s, replayed), (StatusCode::ACCEPTED, true));
    assert_eq!(a.fake.prompts.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn only_successes_are_remembered_and_replays_spend_rate_tokens() {
    let a = app("[limits]\nrate_per_minute = 60\nrate_burst = 4\n");
    let id = a.create().await; // 1
    let p = format!("/v1/sessions/{id}/prompts");
    // blocked の間は 409。保存しないので、解けたあとの再送は送られる
    *a.fake.blocked.lock().unwrap() = true;
    let (s, _, _) = send_keyed(&a, &p, "k", r#"{"text":"hi"}"#).await; // 2
    assert_eq!(s, StatusCode::CONFLICT);
    *a.fake.blocked.lock().unwrap() = false;
    let (s, _, replayed) = send_keyed(&a, &p, "k", r#"{"text":"hi"}"#).await; // 3
    assert_eq!((s, replayed), (StatusCode::ACCEPTED, false));
    let (s, _, replayed) = send_keyed(&a, &p, "k", r#"{"text":"hi"}"#).await; // 4（再生）
    assert_eq!((s, replayed), (StatusCode::ACCEPTED, true));
    let (s, _, _) = send_keyed(&a, &p, "k", r#"{"text":"hi"}"#).await; // 5（制限）
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(a.fake.prompts.lock().unwrap().len(), 1);
}

// ---- 端末ごとの権限（#23） ----

fn with_perms(role: toboe::config::Role, allow_keys: bool, profiles: Option<&[&str]>) -> App {
    let mut a = app("");
    a.perms = Some(toboe::auth::Permissions {
        role,
        allow_keys,
        profiles: profiles.map(|l| l.iter().map(|s| s.to_string()).collect::<Vec<_>>().into()),
    });
    a.boot()
}

/// どのロールが、どの操作をできるか。拒否されるときは、ハンドラに届かない（副作用がない）。
#[tokio::test]
async fn roles_decide_which_operations_are_allowed() {
    use toboe::config::Role::*;
    for (role, answers, operates) in [
        (Viewer, false, false),
        (Responder, true, false),
        (Operator, true, true),
    ] {
        let a = with_perms(role, false, None);
        // 準備には、権限が要らない経路を使う（フェイクを直接動かす）
        a.fake.agents.lock().unwrap().push(RuntimeAgent {
            session_id: SessionId::parse("ses_00000000000000000001").unwrap(),
            status: Status::Blocked,
            agent: Some("claude".into()),
            restore_error: None,
        });
        let id = "ses_00000000000000000001".to_string();
        let check = |name: &str, st: StatusCode, v: &Value, allowed: bool| {
            if allowed {
                assert_ne!(st, StatusCode::FORBIDDEN, "{role:?} {name}: {v}");
            } else {
                assert_eq!(
                    (st, code(v)),
                    (StatusCode::FORBIDDEN, "forbidden"),
                    "{role:?} {name}"
                );
            }
        };
        for (name, path) in [
            ("profiles", "/v1/profiles".to_string()),
            ("list", "/v1/sessions".to_string()),
            ("screen", format!("/v1/sessions/{id}/screen")),
            ("inquiries", format!("/v1/sessions/{id}/inquiries")),
        ] {
            let (st, v) = a.send("GET", &path, None).await;
            check(name, st, &v, true);
        }
        let (st, v) = a
            .send(
                "POST",
                &format!("/v1/sessions/{id}/inquiries/inq_0123456789abcdef"),
                Some(r#"{"keys":["4"]}"#),
            )
            .await;
        check("answer", st, &v, answers);
        let (st, v) = a
            .send(
                "POST",
                &format!("/v1/sessions/{id}/prompts"),
                Some(r#"{"text":"x"}"#),
            )
            .await;
        check("prompt", st, &v, operates);
        let (st, v) = a
            .send(
                "POST",
                "/v1/sessions",
                Some(r#"{"profile":"claude","workspace":"w"}"#),
            )
            .await;
        check("create", st, &v, operates);
        let (st, v) = a.send("DELETE", &format!("/v1/sessions/{id}"), None).await;
        check("stop", st, &v, operates);
        if !operates {
            assert!(
                a.fake.prompts.lock().unwrap().is_empty(),
                "{role:?}: nothing was sent"
            );
            assert_eq!(
                a.fake.agents.lock().unwrap().len(),
                1,
                "{role:?}: nothing was started or stopped"
            );
        }
    }
}

#[tokio::test]
async fn raw_keys_need_their_own_permission_even_for_an_operator() {
    let a = with_perms(toboe::config::Role::Operator, false, None);
    let id = a.create().await;
    let (st, v) = a
        .send(
            "POST",
            &format!("/v1/sessions/{id}/keys"),
            Some(r#"{"keys":["2"]}"#),
        )
        .await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "keys_not_allowed"));
    assert!(a.fake.keys.lock().unwrap().is_empty(), "nothing was sent");
    let a = with_perms(toboe::config::Role::Operator, true, None);
    let id = a.create().await;
    let (st, _) = a
        .send(
            "POST",
            &format!("/v1/sessions/{id}/keys"),
            Some(r#"{"keys":["2"]}"#),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    // `allow_keys` だけでは、ほかの操作は増えない
    let a = with_perms(toboe::config::Role::Viewer, true, None);
    let (st, v) = a.send("GET", "/v1/sessions", None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (st, v) = a
        .send(
            "POST",
            "/v1/sessions",
            Some(r#"{"profile":"claude","workspace":"w"}"#),
        )
        .await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "forbidden"));
}

#[tokio::test]
async fn a_client_can_only_use_its_profiles() {
    let a = with_perms(toboe::config::Role::Operator, false, Some(&["other"]));
    let (_, v) = a.send("GET", "/v1/profiles", None).await;
    let names: Vec<_> = v["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["other"], "{v}");
    let body = format!(r#"{{"profile":"claude","workspace":"{}"}}"#, "w");
    let (st, v) = a.send("POST", "/v1/sessions", Some(&body)).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::FORBIDDEN, "profile_not_allowed")
    );
    // 存在しないプロファイルは、これまでどおり
    let (st, v) = a
        .send(
            "POST",
            "/v1/sessions",
            Some(r#"{"profile":"nope","workspace":"w"}"#),
        )
        .await;
    assert_eq!((st, code(&v)), (StatusCode::BAD_REQUEST, "unknown_profile"));
    assert!(
        a.fake.agents.lock().unwrap().is_empty(),
        "nothing was started"
    );
    // 使えるプロファイルなら、起動できる
    let a = with_perms(toboe::config::Role::Operator, false, Some(&["claude"]));
    let (_, v) = a.send("GET", "/v1/profiles", None).await;
    assert_eq!(v["profiles"].as_array().unwrap().len(), 1);
    a.create().await;
}

#[tokio::test]
async fn denied_operations_are_audited_as_denied() {
    let mut a = app("");
    a.perms = Some(toboe::auth::Permissions {
        role: toboe::config::Role::Viewer,
        allow_keys: false,
        profiles: None,
    });
    a.audit = Some((a.root.join("audit"), false));
    let a = a.boot();
    let (st, _) = a
        .send(
            "POST",
            "/v1/sessions",
            Some(r#"{"profile":"claude","workspace":"w"}"#),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let rows = audit_rows(&a);
    assert_eq!(
        (
            rows[0]["op"].clone(),
            rows[0]["result"].clone(),
            rows[0]["status"].clone()
        ),
        (json!("session.create"), json!("denied"), json!(403))
    );
}

// ---- 保持期間（#19） ----

#[tokio::test]
async fn expired_exited_sessions_are_purged_but_live_and_lost_ones_are_kept() {
    use time::OffsetDateTime;
    let a = app("");
    let gone = a.create().await;
    let live = a.create().await;
    let lost = a.create().await;
    // `gone` が終了する。`lost` は、実行基盤に agent のない pane が残っている
    a.fake.remove(&gone);
    a.fake.agents.lock().unwrap().iter_mut().for_each(|x| {
        if x.session_id.as_str() == lost {
            x.agent = None;
        }
    });
    let (_, v) = a.send("GET", &format!("/v1/sessions/{gone}"), None).await;
    assert_eq!(v["status"], "exited");
    let (_, v) = a.send("GET", &format!("/v1/sessions/{lost}"), None).await;
    assert_eq!(v["status"], "lost");

    let sessions = a.sessions.clone().unwrap();
    let day = Duration::from_secs(86_400);
    let now = OffsetDateTime::now_utc();
    // 期限の前は、消さない
    assert_eq!(sessions.purge_exited(now + day * 29, day * 30), 0);
    let (st, _) = a.send("GET", &format!("/v1/sessions/{gone}"), None).await;
    assert_eq!(st, StatusCode::OK);
    // 期限を過ぎたら、終了したものだけ消える
    assert_eq!(sessions.purge_exited(now + day * 31, day * 30), 1);
    let (st, v) = a.send("GET", &format!("/v1/sessions/{gone}"), None).await;
    assert_eq!((st, code(&v)), (StatusCode::NOT_FOUND, "session_not_found"));
    for id in [&live, &lost] {
        let (st, _) = a.send("GET", &format!("/v1/sessions/{id}"), None).await;
        assert_eq!(st, StatusCode::OK, "{id} is kept");
    }
    // 消した記録は、再起動しても戻らない
    let a = a.restart();
    let (st, _) = a.send("GET", &format!("/v1/sessions/{gone}"), None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    // 何もなければ、0 件
    assert_eq!(
        a.sessions
            .clone()
            .unwrap()
            .purge_exited(now + day * 99, day * 30),
        0
    );
}

#[tokio::test]
async fn exiting_frees_the_inquiries_and_the_event_buffer_at_once() {
    let a = app("");
    let id = a.create().await;
    a.fake.set(&id, Status::Blocked);
    let q = inquiries(&a, &id).await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    a.fake.remove(&id);
    let (_, v) = a.send("GET", &format!("/v1/sessions/{id}"), None).await;
    assert_eq!(v["status"], "exited");
    // 問い合わせは、なくなっている（`stale` で残らない）
    assert!(inquiries(&a, &id).await.is_empty());
    let (st, v) = answer(&a, &id, &q, r#"{"keys":["1"]}"#).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::CONFLICT, "session_not_running")
    );
}

#[tokio::test]
async fn purging_also_forgets_the_event_log_of_the_session() {
    use time::OffsetDateTime;
    let a = app("");
    let gone = a.create().await;
    a.fake.remove(&gone);
    let (_, v) = a.send("GET", &format!("/v1/sessions/{gone}"), None).await;
    assert_eq!(v["status"], "exited");
    let sessions = a.sessions.clone().unwrap();
    let sid = SessionId::parse(&gone).unwrap();
    // 終了したセッションのログは、閉じた印として残る（購読しても、live はない）
    assert!(sessions.hub().subscribe(&sid, None).live.is_none());
    let day = Duration::from_secs(86_400);
    let now = OffsetDateTime::now_utc();
    assert_eq!(sessions.purge_exited(now + day * 31, day * 30), 1);
    // 期限を過ぎて消したら、閉じた印も消える（新しく作り直される）
    assert!(sessions.hub().subscribe(&sid, None).live.is_some());
}

// ---- 切断されたリクエストの監査（#29） ----

/// 処理中に切断（future を落とす）しても、起きた操作は、監査ログに残る。
#[tokio::test]
async fn an_operation_that_ran_after_a_disconnect_is_still_audited() {
    for keyed in [false, true] {
        let mut a = app("");
        a.audit = Some((a.root.join("audit"), true));
        let a = a.boot();
        let id = a.create().await;
        *a.fake.prompt_delay_ms.lock().unwrap() = 300;
        let p = format!("/v1/sessions/{id}/prompts");
        let first = {
            let (app, p) = (a.app.clone(), p.clone());
            tokio::spawn(async move {
                let req = if keyed {
                    keyed_post(&p, "k", r#"{"text":"hi"}"#)
                } else {
                    Request::post(p)
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"text":"hi"}"#))
                        .unwrap()
                };
                let _ = app.oneshot(req).await;
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        first.abort(); // 切断
        tokio::time::sleep(Duration::from_millis(500)).await;
        // 指示は送られ（副作用は起きた）、記録も残る
        assert_eq!(a.fake.prompts.lock().unwrap().len(), 1, "keyed = {keyed}");
        let rows = audit_rows(&a);
        let ops: Vec<_> = rows.iter().map(|r| r["op"].as_str().unwrap()).collect();
        assert_eq!(ops, ["session.create", "session.prompt"], "keyed = {keyed}");
        assert_eq!(rows[1]["status"], 202);
        assert_eq!(rows[1]["session"], id);
        assert_eq!(rows[1]["payload"]["text"], "hi");
        if keyed {
            // 再送は、再生として記録される。元の行は、すでにある
            let (s, _, replayed) = send_keyed(&a, &p, "k", r#"{"text":"hi"}"#).await;
            assert_eq!((s, replayed), (StatusCode::ACCEPTED, true));
            let rows = audit_rows(&a);
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[2]["detail"]["replayed"], true);
            assert_eq!(a.fake.prompts.lock().unwrap().len(), 1);
        }
    }
}

// ---- ACP の問い合わせ（#22） ----

fn acp_app() -> App {
    app(r#"
[runtime.acp]
socket = "/run/toboe-acp/acp.sock"
[profiles.gemini]
agent = "gemini"
backend = "acp"
acp_command = ["/usr/bin/gemini", "--acp"]
acp_verified = true
workspace_roots = ["/tmp"]
"#)
}

fn set_options(a: &App) {
    use toboe::runtime::ChoiceOption;
    *a.fake.options.lock().unwrap() = [
        ("allow", "Allow once", "allow_once"),
        ("always", "Always allow", "allow_always"),
        ("deny", "Reject", "reject_once"),
    ]
    .map(|(id, name, kind)| ChoiceOption {
        id: id.into(),
        name: name.into(),
        kind: kind.into(),
    })
    .to_vec();
}

#[tokio::test]
async fn an_acp_profile_starts_the_adapter_from_its_command_through_the_acp_backend() {
    let a = acp_app();
    let (st, v) = a
        .send(
            "POST",
            "/v1/sessions",
            Some(r#"{"profile":"gemini","workspace":"proj"}"#),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let spec = a.fake.specs.lock().unwrap().last().cloned().unwrap();
    assert_eq!(spec.backend, toboe::runtime::Backend::Acp);
    assert_eq!(spec.agent, "/usr/bin/gemini");
    assert_eq!(spec.args, ["--acp"]);
    // ホストが `bwrap` で包むための材料：ワークスペースのルート。サーバ側のプロファイルから渡す
    assert_eq!(spec.roots.len(), 1);
    assert!(spec.cwd.starts_with(&spec.roots[0]), "{spec:?}");
    // herdr のプロファイルは、`bwrap` で包まれる
    a.create().await;
    let spec = a.fake.specs.lock().unwrap().last().cloned().unwrap();
    assert_eq!(spec.backend, toboe::runtime::Backend::Herdr);
    assert_eq!(spec.agent, "bwrap");
    assert_eq!(inner_command(&spec).0, "claude");
}

#[tokio::test]
async fn inquiries_carry_the_options_and_are_answered_by_option_id() {
    let a = acp_app();
    let id = a.create().await;
    a.fake.set(&id, Status::Blocked);
    *a.fake.screen.lock().unwrap() = "Permission requested (request 7)".into();
    set_options(&a);
    let mut s = a.sse(&id, None).await.unwrap();
    s.catch_up().await;
    let list = inquiries(&a, &id).await;
    assert_eq!(list.len(), 1);
    assert_eq!(
        list[0]["options"][0],
        json!({"id":"allow","name":"Allow once","kind":"allow_once"})
    );
    assert_eq!(list[0]["options"].as_array().unwrap().len(), 3);
    let e = s.until("inquiry", |e| e.event == "inquiry").await;
    assert_eq!(e.data["options"].as_array().unwrap().len(), 3, "{}", e.data);
    let q = list[0]["id"].as_str().unwrap().to_string();

    let (st, v) = answer(&a, &id, &q, r#"{"option_id":"allow"}"#).await;
    assert_eq!(
        (st, v["accepted"].clone()),
        (StatusCode::OK, json!(true)),
        "{v}"
    );
    assert_eq!(a.fake.option_answers.lock().unwrap().as_slice(), ["allow"]);
    assert!(
        a.fake.answers.lock().unwrap().is_empty(),
        "no keys were sent"
    );
}

#[tokio::test]
async fn options_that_widen_permissions_or_do_not_exist_are_refused_before_anything_changes() {
    let a = acp_app();
    let id = a.create().await;
    a.fake.set(&id, Status::Blocked);
    set_options(&a);
    let q = inquiries(&a, &id).await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    // `allow_always` は、既定では許可されない
    let (st, v) = answer(&a, &id, &q, r#"{"option_id":"always"}"#).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::FORBIDDEN, "option_not_allowed")
    );
    // 選択肢にない
    let (st, v) = answer(&a, &id, &q, r#"{"option_id":"nope"}"#).await;
    assert_eq!((st, code(&v)), (StatusCode::BAD_REQUEST, "invalid_option"));
    assert!(a.fake.option_answers.lock().unwrap().is_empty());
    // 問い合わせは、まだ `open`
    assert_eq!(inquiries(&a, &id).await.len(), 1);
    let (st, _) = answer(&a, &id, &q, r#"{"option_id":"deny"}"#).await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn the_allowed_option_kinds_come_from_the_profile() {
    let a = app_with("", "answer_kinds = [\"allow_always\"]");
    let id = a.create().await;
    a.fake.set(&id, Status::Blocked);
    set_options(&a);
    let q = inquiries(&a, &id).await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (st, v) = answer(&a, &id, &q, r#"{"option_id":"allow"}"#).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::FORBIDDEN, "option_not_allowed")
    );
    let (st, _) = answer(&a, &id, &q, r#"{"option_id":"always"}"#).await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn an_answer_needs_exactly_one_of_keys_and_option_id() {
    let a = acp_app();
    let id = a.create().await;
    a.fake.set(&id, Status::Blocked);
    set_options(&a);
    let q = inquiries(&a, &id).await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    for body in [
        r#"{}"#,
        r#"{"option_id":""}"#,
        r#"{"keys":["1"],"option_id":"allow"}"#,
    ] {
        let (st, _) = answer(&a, &id, &q, body).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    }
    assert!(a.fake.option_answers.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_option_answer_to_a_screen_runtime_has_no_such_option() {
    let a = app("");
    let id = a.create().await;
    a.fake.set(&id, Status::Blocked);
    let q = inquiries(&a, &id).await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    // 画面を読む実行基盤には、選択肢がない
    let (st, v) = answer(&a, &id, &q, r#"{"option_id":"allow"}"#).await;
    assert_eq!((st, code(&v)), (StatusCode::BAD_REQUEST, "invalid_option"));
}

#[tokio::test]
async fn a_sandbox_wraps_the_agent_unless_the_profile_opts_out() {
    let sb = "\n[sandbox]\nhide = [\"/usr\"]\n";
    let a = app_with(sb, "");
    a.create().await;
    let spec = a.fake.specs.lock().unwrap().last().cloned().unwrap();
    assert_eq!(spec.agent, "bwrap");
    assert_eq!(inner_command(&spec).0, "claude");
    assert!(spec.args.windows(2).any(|w| w == ["--tmpfs", "/usr"]));
    // ネットワークは、常に、分ける。外へは、セッションのプロキシ（Unix ソケット）と中継だけ
    assert!(spec.args.iter().any(|x| x == "--unshare-net"));
    assert!(
        spec.args
            .windows(3)
            .any(|w| w[0] == "--ro-bind" && w[2] == "/tmp/.toboe-net"),
        "{:?}",
        spec.args
    );
    let proxy = "http://127.0.0.1:3128";
    for k in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
        assert!(
            spec.args.windows(3).any(|w| w == ["--setenv", k, proxy]),
            "{k}"
        );
    }
    for k in ["NO_PROXY", "no_proxy"] {
        assert!(
            spec.args
                .windows(3)
                .any(|w| w == ["--setenv", k, "localhost,127.0.0.1,::1"]),
            "{k}"
        );
    }
    let i = spec.args.iter().position(|x| x == "--").unwrap();
    assert_eq!(
        spec.args[i + 3..i + 8],
        [
            "--listen",
            "127.0.0.1:3128",
            "--socket",
            "/tmp/.toboe-net/proxy.sock",
            "--"
        ]
    );
    // ワークスペースは、判定ずみのパスを bind mount する
    let ws = spec.cwd.to_string_lossy().into_owned();
    assert!(
        spec.args
            .windows(3)
            .any(|w| w == ["--bind", ws.as_str(), ws.as_str()]),
        "{:?}",
        spec.args
    );

    // 環境変数は、`--clearenv` のあと、許可したものだけ
    assert!(spec.args.iter().any(|x| x == "--clearenv"));
    for k in ["HOME", "TERM"] {
        assert!(
            spec.args
                .windows(2)
                .any(|w| w[0] == "--setenv" && w[1] == k),
            "{k}"
        );
    }
}

/// 包んだ起動の、エージェントと引数（`bwrap ... -- <agent> <args>` の、`--` のあと）。
/// `bwrap ... -- <toboe> net-bridge ... -- <agent> <args>` の、agent と引数。
fn inner_command(spec: &AgentSpec) -> (String, Vec<String>) {
    let i = spec.args.iter().position(|x| x == "--").unwrap();
    assert_eq!(spec.args[i + 2], "net-bridge", "{:?}", spec.args);
    let j = i + 1 + spec.args[i + 1..].iter().position(|x| x == "--").unwrap();
    (spec.args[j + 1].clone(), spec.args[j + 2..].to_vec())
}

#[tokio::test]
async fn a_sandbox_that_cannot_hide_a_path_does_not_start_the_agent() {
    // 設定の検査用のルート（/tmp）と重ならない場所に作る
    let dir = tempfile::Builder::new()
        .prefix("sb")
        .tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/target"))
        .unwrap();
    let (a, b) = (dir.path().join("a"), dir.path().join("b"));
    std::os::unix::fs::symlink(&b, &a).unwrap();
    std::os::unix::fs::symlink(&a, &b).unwrap();
    let sb = format!("\n[sandbox]\nhide = [\"{}\"]\n", a.display());
    // 起動の前の検査でも止まる（下で確かめる）。ここでは、起動のあとに解決できなくなった場合を見る
    let app = app_full(&sb, "", true);
    assert!(toboe::server::preflight(&app.cfg()).is_err());
    let (st, v) = app
        .send(
            "POST",
            "/v1/sessions",
            Some(r#"{"profile":"claude","workspace":"proj"}"#),
        )
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::BAD_GATEWAY, "start_failed"),
        "{v}"
    );
    assert!(
        !v.to_string().contains(a.to_str().unwrap()),
        "no path in the response: {v}"
    );
    assert!(
        app.fake.specs.lock().unwrap().is_empty(),
        "nothing was started"
    );
}

#[tokio::test]
async fn profile_variables_reach_the_agent_and_secrets_stay_off_the_typed_line() {
    // テストの実行中は、`CARGO_PKG_VERSION` が、環境にある（値は、秘密として扱う）
    let secret = std::env::var("CARGO_PKG_VERSION").unwrap();
    let a = app_with(
        "",
        "env = { CLAUDE_CONFIG_DIR = \"/data/claude\" }\nenv_pass = [\"CARGO_PKG_VERSION\"]",
    );
    a.create().await;
    let spec = a.fake.specs.lock().unwrap().last().cloned().unwrap();
    // 値まで書いたものは、`--setenv` で渡る
    assert!(
        spec.args
            .windows(3)
            .any(|w| w == ["--setenv", "CLAUDE_CONFIG_DIR", "/data/claude"]),
        "{:?}",
        spec.args
    );
    // `env_pass` の値は、pane の環境で渡り、入力する行には、名前の参照だけが出る
    assert_eq!(
        spec.env.get("CARGO_PKG_VERSION").map(String::as_str),
        Some(secret.as_str())
    );
    assert!(
        spec.args.iter().all(|x| !x.contains(&secret)),
        "{:?}",
        spec.args
    );
    assert!(spec.args.windows(3).any(|w| w[0] == "--setenv"
        && w[1] == "CARGO_PKG_VERSION"
        && w[2] == "\u{1}CARGO_PKG_VERSION"));
}

#[tokio::test]
async fn files_listed_in_the_config_are_hidden_from_every_agent_automatically() {
    let a = app("");
    a.create().await;
    let spec = a.fake.specs.lock().unwrap().last().cloned().unwrap();
    let key = tls_key_path().to_string_lossy().into_owned();
    // `[sandbox]` に何も書かなくても、TLS の鍵は、ファイルごと隠れる
    assert!(
        spec.args
            .windows(3)
            .any(|w| w == ["--ro-bind", "/dev/null", key.as_str()]),
        "{:?}",
        spec.args
    );
}

#[tokio::test]
async fn an_acp_profile_passes_its_variables_to_the_host_in_the_clear_only_for_that_profile() {
    let secret = std::env::var("CARGO_PKG_VERSION").unwrap();
    let a = app(r#"
[runtime.acp]
socket = "/run/toboe-acp/acp.sock"
[profiles.gemini]
agent = "gemini"
backend = "acp"
acp_command = ["/usr/bin/gemini", "--acp"]
acp_verified = true
workspace_roots = ["/tmp"]
env = { GEMINI_HOME = "/data/g" }
env_pass = ["CARGO_PKG_VERSION"]
"#);
    let (st, v) = a
        .send(
            "POST",
            "/v1/sessions",
            Some(r#"{"profile":"gemini","workspace":"proj"}"#),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let spec = a.fake.specs.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        spec.env.get("GEMINI_HOME").map(String::as_str),
        Some("/data/g")
    );
    assert_eq!(spec.env.get("CARGO_PKG_VERSION"), Some(&secret));
}

// ---- セッションごとのプロキシ（#43） ----

/// このテスト専用の状態のディレクトリ（セッションごとのプロキシは、この下の `net` に作られる）。
fn own_state() -> (tempfile::TempDir, std::path::PathBuf, String) {
    let dir = tempfile::Builder::new()
        .prefix("apinet")
        .tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/target"))
        .unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let extra = format!(
        "\n[sessions]\ndb_path = \"{}\"\n",
        root.join("toboe.db").display()
    );
    (dir, root.join("net"), extra)
}

fn entries(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir).map(|d| d.count()).unwrap_or(0)
}

#[tokio::test]
async fn the_session_proxy_lives_with_the_session_and_goes_with_it() {
    let (_keep, net, extra) = own_state();
    let a = app_with(&extra, "");
    *a.fake.graceful_works.lock().unwrap() = true;
    let id = a.create().await;
    let spec = a.fake.specs.lock().unwrap().last().cloned().unwrap();
    // サンドボックスへ bind されるのは、このセッションのディレクトリ（ソケットは、0600）
    let i = spec
        .args
        .iter()
        .position(|x| x == "/tmp/.toboe-net")
        .unwrap();
    let dir = std::path::PathBuf::from(&spec.args[i - 1]);
    assert_eq!(dir.parent(), Some(net.as_path()));
    assert!(dir.join("proxy.sock").exists());
    assert!(
        tokio::net::UnixStream::connect(dir.join("proxy.sock"))
            .await
            .is_ok()
    );
    assert_eq!(entries(&net), 1);
    // 別のセッションは、別のディレクトリ
    let _other = a.create().await;
    assert_eq!(entries(&net), 2);
    // 終わったら、プロキシを止めて、ソケットを消す
    let (s, v) = a.send("DELETE", &format!("/v1/sessions/{id}"), None).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    wait_status(&a, &id, "exited").await;
    assert!(!dir.exists(), "the session directory is removed");
    assert_eq!(entries(&net), 1, "the other session keeps its proxy");
}

#[tokio::test]
async fn a_failed_start_leaves_no_proxy_behind() {
    let (_keep, net, extra) = own_state();
    let a = app_with(&extra, "");
    *a.fake.fail_start.lock().unwrap() = true;
    let (s, v) = a
        .send(
            "POST",
            "/v1/sessions",
            Some(r#"{"profile":"claude","workspace":"proj"}"#),
        )
        .await;
    assert_eq!((s, code(&v)), (StatusCode::BAD_GATEWAY, "start_failed"));
    assert_eq!(entries(&net), 0);
}

#[tokio::test]
async fn a_session_that_cannot_get_its_proxy_does_not_start() {
    let (_keep, net, extra) = own_state();
    // プロキシの置き場所が、ディレクトリではない
    std::fs::write(&net, "").unwrap();
    let a = app_with(&extra, "");
    let (s, v) = a
        .send(
            "POST",
            "/v1/sessions",
            Some(r#"{"profile":"claude","workspace":"proj"}"#),
        )
        .await;
    assert_eq!((s, code(&v)), (StatusCode::BAD_GATEWAY, "start_failed"));
    assert!(a.fake.specs.lock().unwrap().is_empty());
    assert!(
        !v.to_string().contains("apinet"),
        "no path in the error: {v}"
    );
}

#[tokio::test]
async fn the_session_proxy_goes_when_the_agent_exits_on_its_own() {
    let (_keep, net, extra) = own_state();
    let a = app_with(&extra, "");
    let id = a.create().await;
    assert_eq!(entries(&net), 1);
    // エージェントが、自分で終わった（停止の要求なしに）。状態を更新したところで、プロキシを片付ける
    a.fake.set(&id, Status::Exited);
    assert_eq!(status_of(&a, &id).await["status"], "exited");
    assert_eq!(entries(&net), 0);
}

#[tokio::test]
async fn a_restart_of_toboe_keeps_the_proxy_directory_of_a_live_session() {
    let (_keep, net, extra) = own_state();
    let a = app_with(&extra, "");
    let live = a.create().await;
    let gone = a.create().await;
    let spec = a.fake.specs.lock().unwrap().clone();
    let dir_of = |s: &AgentSpec| {
        let i = s.args.iter().position(|x| x == "/tmp/.toboe-net").unwrap();
        std::path::PathBuf::from(&s.args[i - 1])
    };
    let (live_dir, gone_dir) = (dir_of(&spec[0]), dir_of(&spec[1]));
    let inode =
        |p: &std::path::Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap());
    let before = inode(&live_dir);
    // 前の実行の残り（対応するセッションがない）
    let orphan = net.join("ses_orphan");
    std::fs::create_dir_all(&orphan).unwrap();
    // 2 つ目は、toboe が止まっている間に終わった（DB では、まだ終わっていない）
    a.fake.set(&gone, Status::Exited);
    let a = a.restart();
    // 生きているセッションは、同じディレクトリ（同じ inode）で、ソケットを作り直す
    assert_eq!(inode(&live_dir), before);
    assert!(
        tokio::net::UnixStream::connect(live_dir.join("proxy.sock"))
            .await
            .is_ok()
    );
    assert!(!orphan.exists(), "a directory without a session is removed");
    // 終わっていたセッションは、最初の問い合わせで片付く
    assert_eq!(status_of(&a, &gone).await["status"], "exited");
    assert!(!gone_dir.exists());
    assert!(live_dir.exists());
    // セッションが終われば、復元したプロキシも片付く
    a.fake.set(&live, Status::Exited);
    assert_eq!(status_of(&a, &live).await["status"], "exited");
    assert!(!live_dir.exists());
}

/// プロファイルの `forward_ports`（#69）：書いたポートだけ、中継の引数と、ソケットになる。toboe の再起動でも、作り直す。
#[tokio::test]
async fn the_forward_ports_of_the_profile_get_a_socket_and_survive_a_restart() {
    let (_keep, _net, extra) = own_state();
    let a = app_with(&extra, "forward_ports = [54329, 54330]");
    a.create().await;
    let spec = a.fake.specs.lock().unwrap().last().cloned().unwrap();
    assert_eq!(spec.forward_ports, [54329, 54330]);
    let sep = spec.args.iter().position(|x| x == "--").unwrap();
    assert_eq!(
        spec.args[sep + 7..sep + 12],
        ["--forward", "54329", "--forward", "54330", "--"]
    );
    assert_eq!(inner_command(&spec).0, "claude");
    let i = spec
        .args
        .iter()
        .position(|x| x == "/tmp/.toboe-net")
        .unwrap();
    let dir = std::path::PathBuf::from(&spec.args[i - 1]);
    assert_eq!(entries(&dir), 3, "the proxy and the two ports");
    let _a = a.restart();
    for name in ["proxy.sock", "54329.sock", "54330.sock"] {
        assert!(
            tokio::net::UnixStream::connect(dir.join(name))
                .await
                .is_ok(),
            "{name}"
        );
    }
}

/// プロキシのディレクトリ名を記録できなければ、セッションを起動しない（fail-closed）。
/// 記録のないまま動かすと、次の toboe の起動で、そのディレクトリが消され、外へ出られなくなる。
#[tokio::test]
async fn a_session_whose_proxy_directory_cannot_be_recorded_is_not_started() {
    let (_keep, net, extra) = own_state();
    let a = app_with(&extra, "");
    // 記録（net_dir の UPDATE）だけを失敗させる
    rusqlite::Connection::open(&a.db)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER no_net_dir BEFORE UPDATE OF net_dir ON sessions
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
    let (st, v) = a
        .send(
            "POST",
            "/v1/sessions",
            Some(r#"{"profile":"claude","workspace":"proj"}"#),
        )
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::SERVICE_UNAVAILABLE, "storage_unavailable"),
        "{v}"
    );
    assert!(
        a.fake.specs.lock().unwrap().is_empty(),
        "nothing was started"
    );
    assert_eq!(entries(&net), 0, "the proxy directory is removed");
    let (_, list) = a.send("GET", "/v1/sessions", None).await;
    assert_eq!(list["sessions"].as_array().unwrap().len(), 0, "{list}");
}

/// プロキシのソケットのパスが Unix ソケットの上限を超える置き場所なら、起動の前の検査で止める。
#[test]
fn a_state_directory_too_deep_for_the_proxy_sockets_refuses_to_start() {
    let deep = format!("/{}", "d".repeat(80));
    let extra = format!("\n[sessions]\ndb_path = \"{deep}/toboe.db\"\n");
    let e = toboe::server::preflight(&config(&extra, ""))
        .unwrap_err()
        .to_string();
    assert!(e.contains("over the limit of 107 bytes"), "{e}");
    assert!(e.contains("[sessions].db_path"), "{e}");
    // 既定の置き場所くらいの長さなら、通る
    let extra = "\n[sessions]\ndb_path = \"/home/someone/.local/state/toboe/toboe.db\"\n";
    toboe::server::preflight(&config(extra, "")).unwrap();
}
