//! HTTP API のルートと、エラーの形式（設計 8章）。
//!
//! ここに来るリクエストは、mTLS で認証された端末のものだけ（`tls` を参照）。

use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, FromRequest, MatchedPath, Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::audit::AuditLog;
use crate::auth::ClientIdentity;
use crate::config::{Config, Profile};
use crate::config::{ProfileBackend, Role};
use crate::idempotency::{self, Begin, IdempotencyStore, Saved};
use crate::limits::{RateLimiter, SseLimiter};
use crate::runtime::Backend;
use crate::runtime::{AgentSpec, Key, RuntimeError, SessionId, Status};
use crate::sessions::{AnswerError, Full, NewSession, Reply, SessionView, Sessions, StopStart};
use crate::workspace::{self, WorkspaceError};

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub sessions: Arc<Sessions>,
    pub rate: Arc<RateLimiter>,
    /// SSE の同時接続数の上限（#13 で使う）。
    pub sse: Arc<SseLimiter>,
    /// 監査ログ（設計 5.4）。
    pub audit: Arc<AuditLog>,
    /// `Idempotency-Key`（設計 8.3）。
    pub idempotency: Arc<IdempotencyStore>,
}

impl AppState {
    pub fn new(config: Arc<Config>, sessions: Arc<Sessions>) -> Self {
        let l = &config.limits;
        Self {
            rate: Arc::new(RateLimiter::new(l.rate_per_minute, l.rate_burst)),
            sse: Arc::new(SseLimiter::new(l.max_sse_per_client as usize)),
            config,
            sessions,
            audit: Arc::new(AuditLog::disabled()),
            idempotency: Arc::new(IdempotencyStore::new()),
        }
    }

    /// 監査ログを使う。
    pub fn with_audit(mut self, audit: Arc<AuditLog>) -> Self {
        self.audit = audit;
        self
    }
}

/// 監査ログに足す、本文を含まない補足。ハンドラがレスポンスの拡張に入れる。
#[derive(Clone)]
struct AuditDetail(serde_json::Value);

/// 監査ログの対象セッション。URI に ID がない操作（作成）で、ハンドラが渡す。
#[derive(Clone)]
struct AuditSession(String);

/// 監査ログに足す本文（プロンプト、キー）。`audit.log_payloads` のときだけ書かれる。
#[derive(Clone)]
struct AuditPayload(serde_json::Value);

/// エラーの形式：`{"error":{"code":"...","message":"..."}}`。
/// メッセージに、内部のパスやコマンドラインを含めない（設計 8.7）。
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: &'static str,
}

impl ApiError {
    pub const fn new(status: StatusCode, code: &'static str, message: &'static str) -> Self {
        Self {
            status,
            code,
            message,
        }
    }
}

#[derive(Serialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Serialize)]
struct ErrorDetail {
    code: &'static str,
    message: &'static str,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = ErrorBody {
            error: ErrorDetail {
                code: self.code,
                message: self.message,
            },
        };
        (self.status, Json(body)).into_response()
    }
}

pub fn router(state: AppState) -> Router {
    // ボディの上限。指示の上限に、JSON の枠の分を足す
    let body_limit = usize::try_from(state.config.limits.max_prompt_bytes)
        .unwrap_or(usize::MAX)
        .saturating_add(4096);
    Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/profiles", get(profiles))
        .route("/v1/sessions", get(list_sessions).post(create_session))
        .route("/v1/sessions/{id}", get(get_session).delete(stop_session))
        .route("/v1/sessions/{id}/prompts", post(prompt))
        .route("/v1/sessions/{id}/screen", get(screen))
        .route("/v1/sessions/{id}/keys", post(keys))
        .route("/v1/sessions/{id}/events", get(session_events))
        .route("/v1/events", get(all_events))
        .route("/v1/sessions/{id}/inquiries", get(list_inquiries))
        .route("/v1/sessions/{id}/inquiries/{iid}", post(answer_inquiry))
        .fallback(not_found)
        // 一番内側。再生したレスポンスも、レート制限と監査ログを通る
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            idempotency,
        ))
        .layer(DefaultBodyLimit::max(body_limit))
        // レート制限の内側。権限がなければ、ハンドラに届かない
        .layer(axum::middleware::from_fn(authorize))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            rate_limit,
        ))
        // 一番外側。レート制限で断った操作も記録する
        .layer(axum::middleware::from_fn_with_state(state.clone(), audit))
        .with_state(state)
}

async fn healthz() -> &'static str {
    "ok"
}

async fn not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_found", "not found")
}

/// JSON のボディ。不正なときも、決まった形式のエラーを返す（`axum::Json` の既定は平文）。
/// 未知のフィールドは、リクエストの型の `deny_unknown_fields` で拒否する。
pub struct ApiJson<T>(pub T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, ApiError> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(v)) => Ok(Self(v)),
            Err(JsonRejection::BytesRejection(e))
                if e.status() == StatusCode::PAYLOAD_TOO_LARGE =>
            {
                Err(ApiError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "payload_too_large",
                    "request body is too large",
                ))
            }
            Err(JsonRejection::MissingJsonContentType(_)) => Err(ApiError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported_media_type",
                "content-type must be application/json",
            )),
            Err(_) => Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "invalid request body",
            )),
        }
    }
}

// --- profiles ---

#[derive(Serialize)]
struct ProfileInfo<'a> {
    name: &'a str,
    agent: &'a str,
    permission_mode: &'a str,
}

#[derive(Serialize)]
struct ProfilesResponse<'a> {
    profiles: Vec<ProfileInfo<'a>>,
}

/// 使えるプロファイルの一覧。クライアントが指定できるのは、この名前だけ。
/// ワークスペースのルート（サーバ内部のパス）は返さない。
async fn profiles(
    State(state): State<AppState>,
    Extension(who): Extension<ClientIdentity>,
) -> Response {
    // 使えるプロファイルだけ見せる
    let profiles = state
        .config
        .profiles
        .iter()
        .filter(|(name, _)| who.perms.may_use_profile(name))
        .map(|(name, p)| ProfileInfo {
            name,
            agent: &p.agent,
            permission_mode: &p.permission_mode,
        })
        .collect();
    Json(ProfilesResponse { profiles }).into_response()
}

// --- sessions ---

/// 実行基盤のエラーを、API のエラーにする。内部の詳細は、ログにだけ残す。
fn runtime_error(e: RuntimeError) -> ApiError {
    match e {
        RuntimeError::NotFound => ApiError::new(
            StatusCode::NOT_FOUND,
            "session_not_found",
            "session not found",
        ),
        RuntimeError::AgentBlocked => ApiError::new(
            StatusCode::CONFLICT,
            "agent_blocked",
            "the agent is waiting for an answer",
        ),
        RuntimeError::Unsupported(what) => {
            tracing::debug!(what, "not supported by the runtime");
            ApiError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_supported",
                "not supported by the runtime of this session",
            )
        }
        RuntimeError::InvalidKey(_) => {
            ApiError::new(StatusCode::BAD_REQUEST, "invalid_key", "unsupported key")
        }
        RuntimeError::AlreadyExists | RuntimeError::StartFailed(_) => {
            tracing::warn!(error = %e, "failed to start a session");
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "start_failed",
                "the agent could not be started",
            )
        }
        other => {
            tracing::error!(error = %other, "the runtime failed");
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "runtime_unavailable",
                "the agent runtime is unavailable",
            )
        }
    }
}

fn session_not_found() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "session_not_found",
        "session not found",
    )
}

fn parse_id(raw: &str) -> Result<SessionId, ApiError> {
    SessionId::parse(raw).ok_or_else(session_not_found)
}

/// 起動引数。権限モードは、プロファイルで固定し、起動引数で明示する（設計 5.3）。
/// 権限モードを引数で固定できないエージェントは、安全に起動できないので、起動しない。
fn agent_args(profile: &Profile) -> Option<Vec<String>> {
    match profile.agent.as_str() {
        "claude" => Some(vec![
            "--permission-mode".into(),
            profile.permission_mode.clone(),
        ]),
        _ => None,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateSession {
    profile: String,
    workspace: String,
    name: Option<String>,
}

async fn create_session(
    State(state): State<AppState>,
    Extension(who): Extension<ClientIdentity>,
    ApiJson(req): ApiJson<CreateSession>,
) -> Result<
    (
        StatusCode,
        Extension<AuditDetail>,
        Extension<AuditSession>,
        Json<SessionView>,
    ),
    ApiError,
> {
    let profile = state
        .config
        .profiles
        .get(&req.profile)
        .ok_or(ApiError::new(
            StatusCode::BAD_REQUEST,
            "unknown_profile",
            "unknown profile",
        ))?;
    if !who.perms.may_use_profile(&req.profile) {
        tracing::warn!(client = %who.name, profile = %req.profile, "profile not allowed for this client");
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "profile_not_allowed",
            "this client is not allowed to use that profile",
        ));
    }
    if let Some(name) = &req.name
        && (name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control))
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_name",
            "name must be 1-64 printable characters",
        ));
    }
    let resolved = workspace::resolve(&profile.workspace_roots, &req.workspace).map_err(|e| {
        if e == WorkspaceError::Outside {
            // クライアントには「ない」と返す。ログには、脱出を試みたことを残す
            tracing::warn!(client = %who.name, "workspace resolves outside of the roots");
        }
        let status = if e == WorkspaceError::Invalid {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::NOT_FOUND
        };
        ApiError::new(status, e.code(), e.client_message())
    })?;
    // ACP のアダプタは、プロファイルの `acp_command` で決める。ほかは、エージェントごとの起動引数
    let mut pane_env = std::collections::BTreeMap::new();
    let mut acp_env = std::collections::BTreeMap::new();
    // セッションのプロキシ（herdr のエージェント用。ACP は、host が持つ）。起動に失敗したら、捨てる（止めて、ソケットを消す）
    let mut net = None;
    let (agent, args, backend) = if profile.backend == ProfileBackend::Acp {
        // アダプタは、host が `bwrap` で包む。host は、直接起動するので、`env`・`env_pass` の値を、そのまま渡す
        // （host の環境は、toboe とは別なので、`env_pass` は、ここで、toboe の環境から取る）
        acp_env = profile.env.clone();
        for name in &profile.env_pass {
            if let Ok(v) = std::env::var(name) {
                acp_env.insert(name.clone(), v);
            }
        }
        (
            profile.acp_command[0].clone(),
            profile.acp_command[1..].to_vec(),
            Backend::Acp,
        )
    } else {
        let args = agent_args(profile).ok_or(ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "agent_not_supported",
            "this agent is not supported yet",
        ))?;
        // 必ず、`bwrap` で包む（逃げ道はない。設定の検査が、`[sandbox]` と `sandbox = true` を要求する）。
        // ワークスペースは、判定ずみのパスを bind mount する
        let internal = || {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "internal error",
            )
        };
        let sb = state.config.sandbox.as_ref().ok_or_else(internal)?;
        // 外への通信は、このセッションのプロキシ経由だけ。ソケットは、toboe の状態のディレクトリの下（エージェントから隠れる）
        let start_failed = || {
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "start_failed",
                "the agent could not be started",
            )
        };
        let session_net = crate::runtime::net_session::NetSession::start(
            &net_base(&state.config),
            crate::runtime::net_proxy::ProxyConfig {
                forward_ports: profile.forward_ports.clone(),
                ..Default::default()
            },
        )
        .map_err(|e| {
            tracing::error!(error = %e, "the network proxy could not be started");
            start_failed()
        })?;
        let attach = crate::runtime::sandbox::NetAttach::current(
            session_net.dir(),
            session_net.forward_ports(),
        )
        .map_err(|e| {
            tracing::error!(error = %e, "the sandbox could not be set up");
            start_failed()
        })?;
        net = Some(session_net);
        let w = crate::runtime::sandbox::wrap(
            sb,
            &resolved.path,
            &profile.workspace_roots,
            &profile.agent,
            &args,
            &crate::runtime::sandbox::EnvSpec {
                explicit: &profile.env,
                pass: &profile.env_pass,
            },
            crate::runtime::sandbox::auto_hidden(&state.config),
            attach,
        )
        .map_err(|e| {
            // 隠せないまま起動しない（パスは、ログに出さない）
            tracing::error!(error = %e, "the sandbox could not be set up");
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "start_failed",
                "the agent could not be started",
            )
        })?;
        pane_env = w.env;
        (w.command, w.args, Backend::Herdr)
    };

    // 終わったセッションが、枠を占めたままにならないよう、先に状態を更新する
    state.sessions.list().await.map_err(runtime_error)?;
    let id = state
        .sessions
        .reserve(NewSession {
            name: req.name,
            profile: req.profile,
            workspace: req.workspace,
            created_by: who.name.to_string(),
            profile_max: profile.max_sessions.map(|m| m as usize),
        })
        .map_err(|full| match full {
            Full::Global => ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_sessions",
                "the maximum number of sessions is reached",
            ),
            Full::Storage => ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_unavailable",
                "the session could not be recorded",
            ),
            Full::Profile => ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_sessions",
                "the maximum number of sessions for this profile is reached",
            ),
        })?;

    // プロキシは、セッションが終わるまで動かし続ける。ディレクトリ名は、起動の前に DB へ記録する
    // （toboe を再起動したとき、同じディレクトリに作り直せるように）。起動に失敗すれば、`release` が片付ける
    // 記録できなければ、起動しない（`reserve` の `Full::Storage` と同じ扱い）
    if let Some(net) = net
        && state.sessions.attach_net(&id, net).is_err()
    {
        state.sessions.release(&id);
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "storage_unavailable",
            "the session could not be recorded",
        ));
    }
    let spec = AgentSpec {
        session_id: id.clone(),
        agent,
        args,
        cwd: resolved.path,
        env: if backend == Backend::Acp {
            acp_env
        } else {
            pane_env
        },
        backend,
        roots: profile.workspace_roots.clone(),
        forward_ports: profile.forward_ports.clone(),
    };
    if let Err(e) = state.sessions.runtime().start(&spec).await {
        state.sessions.release(&id);
        return Err(runtime_error(e));
    }
    state.sessions.activate(&id);
    tracing::info!(client = %who.name, session = %id, profile = %spec.agent, "session started");
    let view = state
        .sessions
        .get(&id)
        .await
        .map_err(runtime_error)?
        .ok_or_else(session_not_found)?;
    let detail = AuditDetail(serde_json::json!({
        "profile": view.profile,
        "workspace": view.workspace,
    }));
    Ok((
        StatusCode::CREATED,
        Extension(detail),
        Extension(AuditSession(view.id.clone())),
        Json(view),
    ))
}

#[derive(Serialize)]
struct SessionList {
    sessions: Vec<SessionView>,
}

async fn list_sessions(State(state): State<AppState>) -> Result<Json<SessionList>, ApiError> {
    let sessions = state.sessions.list().await.map_err(runtime_error)?;
    Ok(Json(SessionList { sessions }))
}

async fn get_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<SessionView>, ApiError> {
    let id = parse_id(&id)?;
    let view = state.sessions.get(&id).await.map_err(runtime_error)?;
    view.map(Json).ok_or_else(session_not_found)
}

/// 入力を受け付けられる状態のセッションか確かめる（設計 6.2）。
async fn require_running(state: &AppState, id: &SessionId) -> Result<(), ApiError> {
    let view = state
        .sessions
        .get(id)
        .await
        .map_err(runtime_error)?
        .ok_or_else(session_not_found)?;
    match view.status {
        s if s == Status::Stopping.as_str()
            || s == Status::Exited.as_str()
            || s == Status::Lost.as_str()
            || s == Status::Starting.as_str() =>
        {
            Err(ApiError::new(
                StatusCode::CONFLICT,
                "session_not_running",
                "the session is not running",
            ))
        }
        _ => Ok(()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PromptRequest {
    text: String,
}

async fn prompt(
    State(state): State<AppState>,
    Extension(who): Extension<ClientIdentity>,
    Path(id): Path<String>,
    ApiJson(req): ApiJson<PromptRequest>,
) -> Result<
    (
        StatusCode,
        Extension<AuditDetail>,
        Extension<AuditPayload>,
        Json<Accepted>,
    ),
    ApiError,
> {
    let id = parse_id(&id)?;
    if req.text.is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "text must not be empty",
        ));
    }
    if req.text.len() as u64 > state.config.limits.max_prompt_bytes {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "the prompt is too large",
        ));
    }
    require_running(&state, &id).await?;
    let handle = crate::runtime::RuntimeHandle::new(id.clone());
    state
        .sessions
        .runtime()
        .prompt(&handle, &req.text)
        .await
        .map_err(runtime_error)?;
    // 本文は、記録しない（設計 5.4）。長さだけ
    tracing::info!(client = %who.name, session = %id, bytes = req.text.len(), "prompt sent");
    Ok((
        StatusCode::ACCEPTED,
        Extension(AuditDetail(serde_json::json!({ "bytes": req.text.len() }))),
        Extension(AuditPayload(serde_json::json!({ "text": req.text }))),
        Json(Accepted { accepted: true }),
    ))
}

#[derive(Serialize)]
struct Accepted {
    accepted: bool,
}

#[derive(Serialize)]
struct Screen {
    text: String,
    /// 画面の SHA-256（16 進）。端末の画面では、行頭の `●` の点滅を無視する。
    hash: String,
}

async fn screen(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Screen>, ApiError> {
    let id = parse_id(&id)?;
    // 終了したセッションの画面は、もうない
    require_running(&state, &id).await?;
    let handle = crate::runtime::RuntimeHandle::new(id);
    let snap = state
        .sessions
        .runtime()
        .snapshot(&handle)
        .await
        .map_err(runtime_error)?;
    Ok(Json(Screen {
        text: snap.text,
        hash: snap.hash.iter().map(|b| format!("{b:02x}")).collect(),
    }))
}

const MAX_KEYS: usize = 64;

/// 問い合わせへの回答。`keys`（画面を読む実行基盤）か、`option_id`（ACP）の、どちらか 1 つ。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnswerRequest {
    keys: Option<Vec<String>>,
    option_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeysRequest {
    keys: Vec<String>,
}

async fn keys(
    State(state): State<AppState>,
    Extension(who): Extension<ClientIdentity>,
    Path(id): Path<String>,
    ApiJson(req): ApiJson<KeysRequest>,
) -> Result<
    (
        Extension<AuditDetail>,
        Extension<AuditPayload>,
        Json<Accepted>,
    ),
    ApiError,
> {
    let id = parse_id(&id)?;
    if req.keys.is_empty() || req.keys.len() > MAX_KEYS {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "keys must have 1 to 64 entries",
        ));
    }
    let keys: Vec<Key> = req
        .keys
        .iter()
        .map(|k| {
            Key::parse(k).ok_or_else(|| {
                ApiError::new(StatusCode::BAD_REQUEST, "invalid_key", "unsupported key")
            })
        })
        .collect::<Result<_, _>>()?;
    require_running(&state, &id).await?;
    let handle = crate::runtime::RuntimeHandle::new(id.clone());
    state
        .sessions
        .runtime()
        .send_keys(&handle, &keys)
        .await
        .map_err(runtime_error)?;
    // どのキーかは、記録しない（回答の内容になりうる）。個数だけ
    tracing::info!(client = %who.name, session = %id, count = keys.len(), "keys sent");
    Ok((
        Extension(AuditDetail(serde_json::json!({ "count": keys.len() }))),
        Extension(AuditPayload(serde_json::json!({ "keys": req.keys }))),
        Json(Accepted { accepted: true }),
    ))
}

/// pane を閉じてから、なくなったことを確認するまで待つ時間。
const STOP_CONFIRM: std::time::Duration = std::time::Duration::from_secs(10);

/// 停止する（設計 6.5）。手順は時間がかかりうるので、`202` を返し、裏で進める。
/// 完了は、状態が `exited` になることで分かる（イベントでの通知は #13）。
async fn stop_session(
    State(state): State<AppState>,
    Extension(who): Extension<ClientIdentity>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<SessionView>), ApiError> {
    let id = parse_id(&id)?;
    let view = state
        .sessions
        .get(&id)
        .await
        .map_err(runtime_error)?
        .ok_or_else(session_not_found)?;
    let profile = state
        .config
        .profiles
        .get(&view.profile)
        .ok_or(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "internal error",
        ))?;
    match state.sessions.begin_stop(&id) {
        StopStart::NotFound => return Err(session_not_found()),
        // すでに終わっている。何もせず、今の状態を返す
        StopStart::Exited => return Ok((StatusCode::OK, Json(view))),
        StopStart::Starting => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "session_starting",
                "the session is still starting",
            ));
        }
        StopStart::InFlight => {}
        StopStart::Started => {
            tracing::info!(client = %who.name, session = %id, "stopping a session");
            // 設定の検証を通っているので、キーは必ず作れる
            let keys: Vec<Key> = profile
                .stop_keys
                .iter()
                .filter_map(|k| Key::parse(k))
                .collect();
            let grace = std::time::Duration::from_secs(u64::from(profile.stop_grace_secs));
            let sessions = state.sessions.clone();
            let id = id.clone();
            tokio::spawn(async move { sessions.run_stop(&id, keys, grace, STOP_CONFIRM).await });
        }
    }
    let view = state
        .sessions
        .get(&id)
        .await
        .map_err(runtime_error)?
        .ok_or_else(session_not_found)?;
    Ok((StatusCode::ACCEPTED, Json(view)))
}

/// 端末ごとのレート制限。認証済みの端末が分からないリクエストは、通さない（防御の二重化）。
async fn rate_limit(
    State(state): State<AppState>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    let Some(who) = req.extensions().get::<ClientIdentity>() else {
        return ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized", "unauthorized")
            .into_response();
    };
    match state.rate.check(&who.name, std::time::Instant::now()) {
        Ok(()) => next.run(req).await,
        Err(wait) => {
            tracing::warn!(client = %who.name, "rate limited");
            let mut resp = ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "too many requests",
            )
            .into_response();
            // 切り上げて、1 秒以上にする
            let secs = wait.as_secs_f64().ceil().max(1.0) as u64;
            if let Ok(v) = axum::http::HeaderValue::from_str(&secs.to_string()) {
                resp.headers_mut()
                    .insert(axum::http::header::RETRY_AFTER, v);
            }
            resp
        }
    }
}

/// 画面（`output`）を取り直す間隔。変わっていなければ、送らない（間引き）。
const OUTPUT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

fn sse_event(
    hub: &crate::events::EventHub,
    ev: &crate::events::Event,
) -> axum::response::sse::Event {
    axum::response::sse::Event::default()
        .id(hub.event_id(ev))
        .event(ev.kind)
        .data(&*ev.data)
}

/// ID のないイベント。`Last-Event-ID` を進めたくないもの（`reset`、今の状態、画面）に使う。
fn plain_event(kind: &str, data: String) -> axum::response::sse::Event {
    axum::response::sse::Event::default().event(kind).data(data)
}

/// 購読の結果から、SSE のストリームを作る。
///
/// 送る順：`reset`（再送できないときだけ）、`Last-Event-ID` より後のイベント、今の状態（`status`、ID なし）、
/// 以後のイベント。`output_of` があれば、画面の更新（`output`）も送る。`close_on_exit` なら、`exit` を
/// 送ったあとで閉じる。画面は、接続ごとに取って送るだけで、保存も再送もしない（設計 5.4）。
fn event_stream(
    hub: Arc<crate::events::EventHub>,
    sub: crate::events::Subscription,
    permit: crate::limits::SsePermit,
    output_of: Option<(Arc<dyn crate::runtime::Runtime>, SessionId)>,
    close_on_exit: bool,
) -> Response {
    use futures::StreamExt;
    use tokio_stream::wrappers::BroadcastStream;
    use tokio_stream::wrappers::errors::BroadcastStreamRecvError;

    let stream = async_stream::stream! {
        let _permit = permit; // 接続が続く間、枠を持つ
        if let Some(reason) = sub.reset {
            yield Ok::<_, std::convert::Infallible>(plain_event("reset", serde_json::json!({"reason": reason}).to_string()));
        }
        for ev in &sub.replay {
            yield Ok(sse_event(&hub, ev));
        }
        for (id, (status, stop_error)) in &sub.current {
            let mut data = serde_json::json!({"session_id": id.as_str(), "status": status});
            if *stop_error {
                data["stop_error"] = serde_json::json!("could not confirm that the session ended");
            }
            yield Ok(plain_event("status", data.to_string()));
        }
        let Some(rx) = sub.live else { return };
        let mut live = BroadcastStream::new(rx);
        let mut tick = tokio::time::interval(OUTPUT_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_hash: Option<[u8; 32]> = None;
        loop {
            tokio::select! {
                item = live.next() => match item {
                    Some(Ok(ev)) => {
                        let done = close_on_exit && ev.kind == "exit";
                        yield Ok(sse_event(&hub, &ev));
                        if done { break; }
                    }
                    // 送信が追いつかない：黙って止めず、取り直すよう伝えてから切る
                    Some(Err(BroadcastStreamRecvError::Lagged(_))) => {
                        yield Ok(plain_event("reset", serde_json::json!({"reason": "lagged"}).to_string()));
                        break;
                    }
                    None => break,
                },
                _ = tick.tick(), if output_of.is_some() => {
                    let Some((runtime, id)) = &output_of else { continue };
                    let handle = crate::runtime::RuntimeHandle::new(id.clone());
                    // 画面が変わったときだけ送る。取れなければ、次の機会に
                    if let Ok(snap) = runtime.snapshot(&handle).await
                        && last_hash != Some(snap.hash)
                    {
                        last_hash = Some(snap.hash);
                        let hash: String = snap.hash.iter().map(|b| format!("{b:02x}")).collect();
                        yield Ok(plain_event(
                            "output",
                            serde_json::json!({"session_id": id.as_str(), "text": snap.text, "hash": hash}).to_string(),
                        ));
                    }
                }
            }
        }
    };
    axum::response::sse::Sse::new(stream)
        .keep_alive(axum::response::sse::KeepAlive::default())
        .into_response()
}

fn last_event_id(headers: &axum::http::HeaderMap) -> Option<String> {
    headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

fn sse_permit(
    state: &AppState,
    who: &ClientIdentity,
) -> Result<crate::limits::SsePermit, ApiError> {
    state.sse.acquire(&who.name).ok_or(ApiError::new(
        StatusCode::TOO_MANY_REQUESTS,
        "sse_limit",
        "too many event streams",
    ))
}

/// セッションのイベントストリーム（SSE、設計 8.5）。`output` を含む。
async fn session_events(
    State(state): State<AppState>,
    Extension(who): Extension<ClientIdentity>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    let id = parse_id(&id)?;
    // 存在の確認を兼ねて、状態を最新にする（`status` が、まだ出ていないセッションのために）
    state
        .sessions
        .get(&id)
        .await
        .map_err(runtime_error)?
        .ok_or_else(session_not_found)?;
    let permit = sse_permit(&state, &who)?;
    let last = last_event_id(&headers);
    let hub = state.sessions.hub().clone();
    let sub = hub.subscribe(&id, last.as_deref());
    tracing::info!(client = %who.name, session = %id, resumed = last.is_some(), "event stream opened");
    let runtime = state.sessions.runtime().clone();
    Ok(event_stream(hub, sub, permit, Some((runtime, id)), true))
}

/// 全セッションを横断するイベントストリーム。`output` は送らない（設計 8.5）。
/// クライアントは、1 本の接続（HTTP/2 でなくても）で、すべてのセッションを見られる。
async fn all_events(
    State(state): State<AppState>,
    Extension(who): Extension<ClientIdentity>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    // 状態を最新にしてから、購読する（まだ知らせていない変化を、先に出す）
    state.sessions.list().await.map_err(runtime_error)?;
    let permit = sse_permit(&state, &who)?;
    let last = last_event_id(&headers);
    let hub = state.sessions.hub().clone();
    let sub = hub.subscribe_all(last.as_deref());
    tracing::info!(client = %who.name, resumed = last.is_some(), "all-sessions event stream opened");
    Ok(event_stream(hub, sub, permit, None, false))
}

/// 操作に必要な権限（設計 5.3）。
fn required(op: &str) -> Need {
    match op {
        "session.create" | "session.stop" | "session.prompt" => Need::Role(Role::Operator),
        "inquiry.answer" => Need::Role(Role::Responder),
        "session.keys" => Need::Keys,
        // 一覧、取得、画面、イベント、問い合わせの一覧
        _ => Need::Role(Role::Viewer),
    }
}

enum Need {
    Role(Role),
    Keys,
}

/// 端末の権限を確かめる。足りなければ `403 forbidden`（`session.keys` は `keys_not_allowed`）。
async fn authorize(req: Request, next: axum::middleware::Next) -> Response {
    let op = operation(
        req.method(),
        req.extensions()
            .get::<MatchedPath>()
            .map(MatchedPath::as_str),
    );
    if let (Some(op), Some(who)) = (op, req.extensions().get::<ClientIdentity>()) {
        let (ok, code, message) = match required(op) {
            Need::Role(r) => (
                who.perms.role >= r,
                "forbidden",
                "this client is not allowed to do that",
            ),
            Need::Keys => (
                who.perms.allow_keys,
                "keys_not_allowed",
                "this client is not allowed to send raw keys",
            ),
        };
        if !ok {
            tracing::warn!(client = %who.name, op, "denied: not permitted");
            return ApiError::new(StatusCode::FORBIDDEN, code, message).into_response();
        }
    }
    next.run(req).await
}

/// 操作の名前。ルートの形（`MatchedPath`）と、メソッドから決める。
fn operation(method: &axum::http::Method, route: Option<&str>) -> Option<&'static str> {
    use axum::http::Method;
    Some(match (method, route?) {
        (&Method::GET, "/healthz") => return None,
        (&Method::GET, "/v1/profiles") => "profile.list",
        (&Method::GET, "/v1/sessions") => "session.list",
        (&Method::POST, "/v1/sessions") => "session.create",
        (&Method::GET, "/v1/sessions/{id}") => "session.get",
        (&Method::DELETE, "/v1/sessions/{id}") => "session.stop",
        (&Method::POST, "/v1/sessions/{id}/prompts") => "session.prompt",
        (&Method::GET, "/v1/sessions/{id}/screen") => "session.screen",
        // ストリームの開始だけを記録する（終わりは記録しない。設計 5.4）
        (&Method::GET, "/v1/sessions/{id}/events") => "session.events",
        (&Method::GET, "/v1/events") => "events.stream",
        (&Method::POST, "/v1/sessions/{id}/keys") => "session.keys",
        (&Method::GET, "/v1/sessions/{id}/inquiries") => "inquiry.list",
        (&Method::POST, "/v1/sessions/{id}/inquiries/{iid}") => "inquiry.answer",
        _ => "other",
    })
}

/// 監査ログ（設計 5.4）。「時刻、端末名、操作、対象セッション、結果」を、操作のたびに記録する。
/// 本文は、ハンドラが拡張で渡したものだけを、`audit.log_payloads` のときに書く。
async fn audit(
    State(state): State<AppState>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    let who = req
        .extensions()
        .get::<ClientIdentity>()
        .map(|w| w.name.clone());
    let method = req.method().clone();
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_owned());
    // 対象のセッション。形が正しいものだけ（クライアントの入力を、そのまま書かない）
    let session = req
        .uri()
        .path()
        .strip_prefix("/v1/sessions/")
        .and_then(|rest| rest.split('/').next())
        .and_then(SessionId::parse);
    let (Some(who), Some(op)) = (who, operation(&method, route.as_deref().or(Some("-")))) else {
        return next.run(req).await;
    };
    // 処理と記録は、別のタスクで最後まで行う。クライアントが切断すると、このリクエストの future は
    // 落とされるが、副作用（指示の送信、エージェントの起動）は、すでに起きていることがある。
    // ここで記録まで落とされると、起きた操作が監査ログに残らない
    let audit = state.audit.clone();
    let task = {
        let (who, session) = (who.clone(), session.clone());
        tokio::spawn(async move {
            let resp = next.run(req).await;
            audit.record(
                &who,
                op,
                session.as_ref().map(SessionId::as_str).or_else(|| {
                    resp.extensions()
                        .get::<AuditSession>()
                        .map(|s| s.0.as_str())
                }),
                resp.status().as_u16(),
                resp.extensions().get::<AuditDetail>().map(|d| &d.0),
                resp.extensions().get::<AuditPayload>().map(|d| &d.0),
            );
            resp
        })
    };
    match task.await {
        Ok(resp) => resp,
        Err(_) => {
            // 処理が panic した。結果は分からないが、操作があったことは残す
            state.audit.record(
                &who,
                op,
                session.as_ref().map(SessionId::as_str),
                500,
                None,
                None,
            );
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "internal error",
            )
            .into_response()
        }
    }
}

#[derive(Serialize)]
struct InquiryList {
    inquiries: Vec<crate::inquiries::InquiryView>,
}

/// 未回答（`open`）の問い合わせ。`blocked` のセッションでは、今の画面で作る。
async fn list_inquiries(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<InquiryList>, ApiError> {
    let id = parse_id(&id)?;
    state
        .sessions
        .get(&id)
        .await
        .map_err(runtime_error)?
        .ok_or_else(session_not_found)?;
    let inquiries = state
        .sessions
        .open_inquiries(&id)
        .await
        .map_err(runtime_error)?;
    Ok(Json(InquiryList { inquiries }))
}

/// 問い合わせに回答する（設計 6.4、8.6）。
///
/// キーは、プロファイルの `answer_keys` にあるものだけ。それ以外（権限を永続的に広げる選択肢など）は
/// `403 key_not_allowed`。`open` でなければ `409 inquiry_not_open`、送る直前に画面が変わっていれば
/// `409 inquiry_stale`（キーは送らない）。
async fn answer_inquiry(
    State(state): State<AppState>,
    Extension(who): Extension<ClientIdentity>,
    Path((id, iid)): Path<(String, String)>,
    ApiJson(req): ApiJson<AnswerRequest>,
) -> Result<
    (
        Extension<AuditDetail>,
        Extension<AuditPayload>,
        Json<Accepted>,
    ),
    ApiError,
> {
    let id = parse_id(&id)?;
    let not_found = || {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "inquiry_not_found",
            "inquiry not found",
        )
    };
    if !crate::inquiries::is_inquiry_id(&iid) {
        return Err(not_found());
    }
    // `keys` か `option_id`、どちらか 1 つ
    let bad_request =
        |m: &'static str| ApiError::new(StatusCode::BAD_REQUEST, "invalid_request", m);
    let (keys, option): (Vec<Key>, Option<String>) = match (&req.keys, &req.option_id) {
        (Some(keys), None) => {
            if keys.is_empty() || keys.len() > MAX_KEYS {
                return Err(bad_request("keys must have 1 to 64 entries"));
            }
            let parsed = keys
                .iter()
                .map(|k| {
                    Key::parse(k).ok_or_else(|| {
                        ApiError::new(StatusCode::BAD_REQUEST, "invalid_key", "unsupported key")
                    })
                })
                .collect::<Result<_, _>>()?;
            (parsed, None)
        }
        (None, Some(o)) => {
            if o.is_empty() || o.chars().count() > 128 || o.chars().any(char::is_control) {
                return Err(bad_request("option_id must be 1-128 printable characters"));
            }
            (Vec::new(), Some(o.clone()))
        }
        _ => return Err(bad_request("give either keys or option_id")),
    };
    let view = state
        .sessions
        .get(&id)
        .await
        .map_err(runtime_error)?
        .ok_or_else(session_not_found)?;
    let profile = state
        .config
        .profiles
        .get(&view.profile)
        .ok_or(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "internal error",
        ))?;
    // 許可していないキーは、問い合わせの状態を変える前に断る
    if let Some(bad) = keys
        .iter()
        .find(|k| !profile.answer_keys.iter().any(|a| a == k.as_str()))
    {
        tracing::warn!(client = %who.name, session = %id, key = %bad.as_str(), "answer key not allowed");
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "key_not_allowed",
            "this key cannot be used to answer",
        ));
    }
    require_running(&state, &id).await?;
    let count = keys.len().max(1);
    let reply = match option {
        Some(id) => Reply::Option {
            id,
            allowed_kinds: profile.answer_kinds.clone(),
        },
        None => Reply::Keys(keys),
    };
    state
        .sessions
        .answer(&id, &iid, reply)
        .await
        .map_err(|e| match e {
            AnswerError::NotFound => not_found(),
            AnswerError::NotOpen => ApiError::new(
                StatusCode::CONFLICT,
                "inquiry_not_open",
                "the inquiry is not open",
            ),
            AnswerError::Stale => ApiError::new(
                StatusCode::CONFLICT,
                "inquiry_stale",
                "the screen changed since the inquiry was created",
            ),
            AnswerError::InvalidOption => ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_option",
                "the inquiry has no such option",
            ),
            AnswerError::OptionNotAllowed => ApiError::new(
                StatusCode::FORBIDDEN,
                "option_not_allowed",
                "this option cannot be used to answer",
            ),
            AnswerError::Runtime(e) => runtime_error(e),
        })?;
    // どのキーかは、記録しない（回答の内容）。個数だけ
    tracing::info!(client = %who.name, session = %id, inquiry = %iid, count, "inquiry answered");
    // 回答のキーは、`audit.log_payloads` のときだけ、監査ログに書かれる
    Ok((
        Extension(AuditDetail(
            serde_json::json!({ "inquiry": iid, "count": count }),
        )),
        Extension(AuditPayload(
            serde_json::json!({ "keys": req.keys, "option_id": req.option_id }),
        )),
        Json(Accepted { accepted: true }),
    ))
}

/// 再生のときに付け直す、監査ログ用の情報。本文（`AuditPayload`）は、メモリにも残さない。
struct AuditExt {
    detail: Option<AuditDetail>,
    session: Option<AuditSession>,
}

/// 保存したレスポンスを返す。ハンドラは動かさない。
fn replay(saved: Saved) -> Response {
    let mut resp = Response::new(axum::body::Body::from(saved.body));
    *resp.status_mut() = saved.status;
    *resp.headers_mut() = saved.headers;
    resp.headers_mut().insert(
        "idempotent-replayed",
        axum::http::HeaderValue::from_static("true"),
    );
    if let Some(ext) = saved.ext.and_then(|e| e.downcast::<AuditExt>().ok()) {
        let mut detail = ext
            .detail
            .as_ref()
            .map_or_else(|| serde_json::json!({}), |d| d.0.clone());
        if let Some(o) = detail.as_object_mut() {
            o.insert("replayed".into(), true.into());
        }
        resp.extensions_mut().insert(AuditDetail(detail));
        if let Some(s) = &ext.session {
            resp.extensions_mut().insert(s.clone());
        }
    }
    resp
}

/// `Idempotency-Key` を受け付けるルート（設計 8.3）。
fn accepts_idempotency_key(method: &axum::http::Method, route: Option<&str>) -> bool {
    *method == axum::http::Method::POST
        && matches!(route, Some("/v1/sessions" | "/v1/sessions/{id}/prompts"))
}

/// `Idempotency-Key`（設計 8.3）。同じ端末から同じキーで、同じ内容のリクエストが来たら、最初の
/// 結果を返す。内容が違えば `422`、最初のリクエストが処理中なら `409`。
async fn idempotency(
    State(state): State<AppState>,
    mut req: Request,
    next: axum::middleware::Next,
) -> Response {
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_owned());
    if !accepts_idempotency_key(req.method(), route.as_deref()) {
        return next.run(req).await;
    }
    let Some(raw) = req.headers().get("idempotency-key") else {
        return next.run(req).await;
    };
    let key = match raw.to_str() {
        Ok(k) if idempotency::valid_key(k) => k.to_owned(),
        _ => {
            return ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_idempotency_key",
                "Idempotency-Key must be 1-255 printable ASCII characters",
            )
            .into_response();
        }
    };
    let Some(who) = req
        .extensions()
        .get::<ClientIdentity>()
        .map(|w| w.name.clone())
    else {
        return ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized", "unauthorized")
            .into_response();
    };

    // 内容の指紋を取るため、ボディを読む（上限は、ボディの上限と同じ）
    let limit = usize::try_from(state.config.limits.max_prompt_bytes)
        .unwrap_or(usize::MAX)
        .saturating_add(4096);
    let (parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, limit).await {
        Ok(b) => b,
        // 上限を超えたときだけ `413`。途中で切れたなど、ほかの失敗は `400`
        Err(e)
            if std::error::Error::source(&e)
                .is_some_and(|s| s.is::<http_body_util::LengthLimitError>()) =>
        {
            return ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "request body is too large",
            )
            .into_response();
        }
        Err(_) => {
            return ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "invalid request body",
            )
            .into_response();
        }
    };
    let fp = idempotency::fingerprint(parts.method.as_str(), parts.uri.path(), &bytes);
    let guard = match state
        .idempotency
        .begin(&who, &key, fp, std::time::Instant::now())
    {
        Begin::Run(g) => g,
        Begin::Replay(saved) => return replay(saved),
        Begin::Reused => {
            return ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "idempotency_key_reused",
                "the Idempotency-Key was used with a different request",
            )
            .into_response();
        }
        Begin::InProgress => {
            return ApiError::new(
                StatusCode::CONFLICT,
                "idempotency_key_in_progress",
                "a request with this Idempotency-Key is still being processed",
            )
            .into_response();
        }
    };
    req = Request::from_parts(parts, axum::body::Body::from(bytes));

    // ハンドラは、別のタスクで最後まで動かす。クライアントが切断すると、このリクエストの future は
    // 落とされるが、副作用（指示の送信、エージェントの起動）はすでに起きていることがある。ここで
    // キーを忘れると、再送が二重に実行される。タスクは結果を保存するまで動き、再送は、処理中なら
    // `409`、終わっていれば保存した結果を受け取る
    let task = tokio::spawn(async move {
        let resp = next.run(req).await;
        if !idempotency::cacheable(resp.status()) {
            guard.finish(None, std::time::Instant::now());
            return resp;
        }
        // 保存するために、レスポンスのボディを読む（小さい JSON だけ）
        let (parts, body) = resp.into_parts();
        let Ok(body) = axum::body::to_bytes(body, 1 << 20).await else {
            guard.finish(None, std::time::Instant::now());
            return ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "internal error",
            )
            .into_response();
        };
        let mut headers = axum::http::HeaderMap::new();
        if let Some(ct) = parts.headers.get(axum::http::header::CONTENT_TYPE) {
            headers.insert(axum::http::header::CONTENT_TYPE, ct.clone());
        }
        // 監査ログに渡す拡張も、再生のときに付け直す。本文（`AuditPayload`）は、持たない
        let audit_ext = AuditExt {
            detail: parts.extensions.get::<AuditDetail>().cloned(),
            session: parts.extensions.get::<AuditSession>().cloned(),
        };
        guard.finish(
            Some(Saved {
                status: parts.status,
                headers,
                body: body.clone(),
                ext: Some(Arc::new(audit_ext)),
            }),
            std::time::Instant::now(),
        );
        Response::from_parts(parts, axum::body::Body::from(body))
    });
    // タスクが panic したときは、`guard` が落ちてキーを忘れる
    task.await.unwrap_or_else(|_| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "internal error",
        )
        .into_response()
    })
}

/// セッションごとのプロキシのソケットを置く場所（`sessions.db_path` と同じディレクトリの下）。
/// そのディレクトリは、エージェントから常に隠れる（自動で隠すもの）。
pub fn net_base(config: &crate::config::Config) -> std::path::PathBuf {
    config
        .sessions
        .db_path
        .parent()
        .unwrap_or(std::path::Path::new("/"))
        .join("net")
}
