//! HTTP API のルートと、エラーの形式（設計 8章）。
//!
//! ここに来るリクエストは、mTLS で認証された端末のものだけ（`tls` を参照）。

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;

use crate::config::Config;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
}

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
    Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/profiles", get(profiles))
        .fallback(not_found)
        .with_state(state)
}

async fn healthz() -> &'static str {
    "ok"
}

async fn not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_found", "not found")
}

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
async fn profiles(State(state): State<AppState>) -> Response {
    let profiles = state
        .config
        .profiles
        .iter()
        .map(|(name, p)| ProfileInfo {
            name,
            agent: &p.agent,
            permission_mode: &p.permission_mode,
        })
        .collect();
    Json(ProfilesResponse { profiles }).into_response()
}
