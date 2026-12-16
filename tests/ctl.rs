//! `toboe ctl`（#21）。本物の mTLS サーバ（見せかけの API つき）に、クライアントをつなぐ。

mod common;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::Path;
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use common::*;
use rcgen::{ExtendedKeyUsagePurpose, KeyPair};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use toboe::auth::{AllowList, SharedAllowList};
use toboe::ctl::{self, CtlError};
use toboe::tls::{AllowListHandle, MtlsServer, server_config};

type Log = Arc<Mutex<Vec<String>>>;

struct Fx {
    port: u16,
    log: Log,
    dir: tempfile::TempDir,
}

impl Fx {
    fn path(&self, n: &str) -> String {
        self.dir.path().join(n).to_str().unwrap().to_string()
    }

    async fn run(&self, args: &[&str]) -> Result<String, CtlError> {
        let mut all: Vec<String> = vec![
            "--url".into(),
            format!("127.0.0.1:{}", self.port),
            "--server-name".into(),
            "localhost".into(),
            "--ca".into(),
            self.path("server-ca.crt"),
            "--cert".into(),
            self.path("client.crt"),
            "--key".into(),
            self.path("client.key"),
        ];
        all.extend(args.iter().map(|s| s.to_string()));
        let mut out = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(15), ctl::run(&all, &mut out))
            .await
            .expect("ctl did not finish in time")?;
        Ok(String::from_utf8(out).unwrap())
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

fn err(code: &str, status: StatusCode) -> Response {
    (
        status,
        axum::Json(json!({"error": {"code": code, "message": "nope"}})),
    )
        .into_response()
}

async fn start() -> Fx {
    let client_ca = make_ca("client CA");
    let server_ca = make_ca("server CA");
    let phone = device(&client_ca, "phone");
    let server_key = KeyPair::generate().unwrap();
    let server_cert = issue(
        &server_ca,
        "toboe",
        &server_key,
        ExtendedKeyUsagePurpose::ServerAuth,
    );
    let dir = tempfile::tempdir().unwrap();
    let w = |n: &str, c: &str| write(dir.path(), n, c);
    w("server.crt", &server_cert.pem());
    w("server.key", &server_key.serialize_pem());
    w("client-ca.crt", &client_ca.cert.pem());
    w("server-ca.crt", &server_ca.cert.pem());
    w("client.crt", &phone.cert.pem());
    w("client.key", &phone.key.serialize_pem());

    let allow = SharedAllowList::new(AllowList::from_clients(&[client("phone", &phone.cert)]));
    let tls = server_config(
        &dir.path().join("server.crt"),
        &dir.path().join("server.key"),
        &dir.path().join("client-ca.crt"),
        allow.clone(),
    )
    .unwrap();
    let log: Log = Arc::default();
    let l = |log: &Log, s: String| log.lock().unwrap().push(s);

    let (l1, l2, l3, l4, l5) = (
        log.clone(),
        log.clone(),
        log.clone(),
        log.clone(),
        log.clone(),
    );
    let router = Router::new()
        .route("/v1/profiles", get(|| async { axum::Json(json!({"profiles":[{"name":"claude","agent":"claude","permission_mode":"default"}]})) }))
        .route(
            "/v1/sessions",
            get(|| async {
                axum::Json(json!({"sessions":[
                    {"id":"ses_aaaaaaaa","name":"fix","profile":"claude","workspace":"proj","status":"idle"},
                    {"id":"ses_bbbbbbbb","name":null,"profile":"claude","workspace":"other","status":"blocked"}]}))
            })
            .post(move |headers: HeaderMap, body: String| {
                let log = l1.clone();
                async move {
                    let key = headers.get("idempotency-key").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                    log.lock().unwrap().push(format!("POST /v1/sessions {body} key={key}"));
                    (StatusCode::ACCEPTED, axum::Json(json!({"id":"ses_cccccccc"})))
                }
            }),
        )
        .route(
            "/v1/sessions/{id}/prompts",
            post(move |Path(id): Path<String>, headers: HeaderMap, body: String| {
                let log = l2.clone();
                async move {
                    let has_key = headers.contains_key("idempotency-key");
                    log.lock().unwrap().push(format!("POST {id} prompts {body} key={has_key}"));
                    axum::Json(json!({"accepted": true}))
                }
            }),
        )
        .route("/v1/sessions/{id}/screen", get(|| async { axum::Json(json!({"text":"line1\nline2","hash":"00"})) }))
        .route(
            "/v1/sessions/{id}/inquiries",
            get(|| async {
                axum::Json(json!({"inquiries":[
                    {"id":"inq_00000001","status":"open","screen":"old"},
                    {"id":"inq_00000002","status":"open","screen":"Allow edit?"}]}))
            }),
        )
        .route(
            "/v1/sessions/{id}/inquiries/{iid}",
            post(move |Path((id, iid)): Path<(String, String)>, body: String| {
                let log = l3.clone();
                async move {
                    log.lock().unwrap().push(format!("POST {id} inquiry {iid} {body}"));
                    if iid == "inq_stale000" {
                        return err("inquiry_stale", StatusCode::CONFLICT);
                    }
                    axum::Json(json!({"accepted": true})).into_response()
                }
            }),
        )
        .route(
            "/v1/sessions/{id}/keys",
            post(|| async { err("keys_not_allowed", StatusCode::FORBIDDEN) }),
        )
        .route(
            "/v1/sessions/{id}/events",
            get(move |headers: HeaderMap| {
                let log = l4.clone();
                async move {
                    let last = headers.get("last-event-id").and_then(|v| v.to_str().ok()).map(str::to_string);
                    log.lock().unwrap().push(format!("events last={last:?}"));
                    // 1 回目: status（ID 1）のあと切れる。つなぎ直したら: exit（ID 2）
                    let ev = if last.is_none() {
                        Event::default().id("1").event("status").data(r#"{"status":"working"}"#)
                    } else {
                        Event::default().id("2").event("exit").data(r#"{"exit":true}"#)
                    };
                    Sse::new(futures::stream::iter([Ok::<_, std::convert::Infallible>(ev)]))
                }
            }),
        )
        .route(
            "/v1/events",
            get(move || {
                let log = l5.clone();
                async move {
                    log.lock().unwrap().push("all-events".into());
                    Sse::new(futures::stream::iter([Ok::<_, std::convert::Infallible>(
                        Event::default().id("9").event("inquiry").data("{\"inquiry_id\":\"x\",\n\"screen\":\"multi\"}"),
                    )]))
                }
            }),
        );
    let _ = l;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(
        MtlsServer::new(listener, tls, AllowListHandle::new(allow), router)
            .serve(std::future::pending()),
    );
    Fx { port, log, dir }
}

#[tokio::test]
async fn lists_profiles_and_sessions_in_a_compact_form() {
    let f = start().await;
    assert_eq!(
        f.run(&["profiles"]).await.unwrap(),
        "claude\tclaude\tdefault\n"
    );
    assert_eq!(
        f.run(&["ls"]).await.unwrap(),
        "ses_aaaaaaaa\tidle\tclaude\tproj\tfix\nses_bbbbbbbb\tblocked\tclaude\tother\t\n"
    );
    let raw: Value = serde_json::from_str(&f.run(&["--json", "ls"]).await.unwrap()).unwrap();
    assert_eq!(raw["sessions"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn start_and_prompt_send_the_right_bodies_with_an_idempotency_key() {
    let f = start().await;
    assert_eq!(
        f.run(&["start", "claude", "proj/sub", "--name", "my task"])
            .await
            .unwrap(),
        "ses_cccccccc\n"
    );
    f.run(&["prompt", "ses_cccccccc", "hello \"world\"\nline2"])
        .await
        .unwrap();
    let log = f.log();
    assert!(log[0].starts_with("POST /v1/sessions {"), "{log:?}");
    let body: Value = serde_json::from_str(
        log[0]
            .split(" key=")
            .next()
            .unwrap()
            .trim_start_matches("POST /v1/sessions "),
    )
    .unwrap();
    assert_eq!(
        body,
        json!({"profile":"claude","workspace":"proj/sub","name":"my task"})
    );
    assert!(log[0].contains("key=ctl-"), "{log:?}");
    assert!(
        log[1].contains(r#"{"text":"hello \"world\"\nline2"}"#) && log[1].ends_with("key=true"),
        "{log:?}"
    );
    // 同じコマンドでも、キーは毎回新しい（別の操作として扱う）
    f.run(&["start", "claude", "proj"]).await.unwrap();
    let keys: Vec<_> = f
        .log()
        .iter()
        .filter(|l| l.starts_with("POST /v1/sessions"))
        .map(|l| l.split("key=").nth(1).unwrap().to_string())
        .collect();
    assert_ne!(keys[0], keys[1]);
}

#[tokio::test]
async fn screen_prints_the_text_and_inquiries_list_the_open_ones() {
    let f = start().await;
    assert_eq!(
        f.run(&["screen", "ses_aaaaaaaa"]).await.unwrap(),
        "line1\nline2\n"
    );
    let out = f.run(&["inquiries", "ses_aaaaaaaa"]).await.unwrap();
    assert!(out.contains("== inq_00000002 (open)\nAllow edit?"), "{out}");
}

#[tokio::test]
async fn answer_latest_picks_the_newest_open_inquiry() {
    let f = start().await;
    f.run(&["answer", "ses_aaaaaaaa", "latest", "1", "enter"])
        .await
        .unwrap();
    assert_eq!(
        f.log().last().unwrap(),
        r#"POST ses_aaaaaaaa inquiry inq_00000002 {"keys":["1","enter"]}"#
    );
    f.run(&["answer", "ses_aaaaaaaa", "inq_00000001", "4"])
        .await
        .unwrap();
    assert!(f.log().last().unwrap().contains("inq_00000001"));
}

#[tokio::test]
async fn server_errors_become_readable_errors_with_the_code() {
    let f = start().await;
    let e = f
        .run(&["answer", "ses_aaaaaaaa", "inq_stale000", "1"])
        .await
        .unwrap_err();
    assert!(
        matches!(&e, CtlError::Api { status: 409, code, .. } if code == "inquiry_stale"),
        "{e:?}"
    );
    assert_eq!(e.to_string(), "HTTP 409 inquiry_stale: nope");
    let e = f.run(&["keys", "ses_aaaaaaaa", "2"]).await.unwrap_err();
    assert!(
        matches!(&e, CtlError::Api { status: 403, code, .. } if code == "keys_not_allowed"),
        "{e:?}"
    );
}

#[tokio::test]
async fn bad_arguments_are_usage_errors_and_nothing_is_sent() {
    let f = start().await;
    for args in [
        &["bogus"][..],
        &["show"],
        &["show", "../etc/passwd"],
        &["show", "ses_UPPER"],
        &["answer", "ses_aaaaaaaa", "latest"],
        &["keys", "ses_aaaaaaaa"],
        &["start", "claude"],
        &["start", "claude", "w", "--bogus", "x"],
    ] {
        let e = f.run(args).await.unwrap_err();
        assert!(matches!(e, CtlError::Usage(_)), "{args:?}: {e:?}");
    }
    assert!(f.log().is_empty(), "{:?}", f.log());
}

#[tokio::test]
async fn events_follow_one_session_reconnect_with_last_event_id_and_stop_at_exit() {
    let f = start().await;
    let out = f.run(&["events", "ses_aaaaaaaa"]).await.unwrap();
    assert_eq!(
        out,
        "status\t{\"status\":\"working\"}\nexit\t{\"exit\":true}\n"
    );
    assert_eq!(f.log(), ["events last=None", "events last=Some(\"1\")"]);
    // --no-reconnect: 1 回で終わる
    let f = start().await;
    let out = f
        .run(&["events", "ses_aaaaaaaa", "--no-reconnect"])
        .await
        .unwrap();
    assert_eq!(out, "status\t{\"status\":\"working\"}\n");
    assert_eq!(f.log().len(), 1);
}

#[tokio::test]
async fn all_events_print_multiline_data_on_one_line_and_json_mode_wraps_each_event() {
    let f = start().await;
    let out = f.run(&["events", "--no-reconnect"]).await.unwrap();
    assert_eq!(
        out,
        "inquiry\t{\"inquiry_id\":\"x\", \"screen\":\"multi\"}\n"
    );
    let out = f
        .run(&["--json", "events", "--no-reconnect"])
        .await
        .unwrap();
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(
        (v["id"].as_str(), v["event"].as_str()),
        (Some("9"), Some("inquiry"))
    );
}

#[tokio::test]
async fn a_client_without_an_allowed_certificate_cannot_connect() {
    let f = start().await;
    // 別の CA が発行した証明書
    let rogue = make_ca("rogue");
    let d = device(&rogue, "phone");
    write(f.dir.path(), "client.crt", &d.cert.pem());
    write(f.dir.path(), "client.key", &d.key.serialize_pem());
    let e = f.run(&["ls"]).await.unwrap_err();
    assert!(matches!(e, CtlError::Failed(_)), "{e:?}");
    assert!(f.log().is_empty());
}

#[tokio::test]
async fn the_server_certificate_must_come_from_the_given_ca() {
    let f = start().await;
    let other = make_ca("other");
    write(f.dir.path(), "server-ca.crt", &other.cert.pem());
    let e = f.run(&["ls"]).await.unwrap_err();
    assert!(e.to_string().contains("TLS"), "{e}");
}

#[tokio::test]
async fn plain_http_urls_and_missing_options_are_refused() {
    let mut out = Vec::new();
    let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let e = ctl::run(
        &a(&[
            "--url",
            "http://x:1",
            "--ca",
            "a",
            "--cert",
            "b",
            "--key",
            "c",
            "ls",
        ]),
        &mut out,
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("must be https"), "{e}");
    let e = ctl::run(&a(&["ls"]), &mut out).await.unwrap_err();
    assert!(e.to_string().contains("--url"), "{e}");
}

#[tokio::test]
async fn answer_with_an_option_sends_option_id_and_mixing_is_a_usage_error() {
    let f = start().await;
    f.run(&["answer", "ses_aaaaaaaa", "latest", "--option", "allow"])
        .await
        .unwrap();
    assert_eq!(
        f.log().last().unwrap(),
        r#"POST ses_aaaaaaaa inquiry inq_00000002 {"option_id":"allow"}"#
    );
    let n = f.log().len();
    for args in [
        &["answer", "ses_aaaaaaaa", "latest", "--option"][..],
        &["answer", "ses_aaaaaaaa", "latest", "1", "--option", "allow"],
        &["answer", "ses_aaaaaaaa", "latest", "--bogus", "x"],
    ] {
        let e = f.run(args).await.unwrap_err();
        assert!(matches!(e, CtlError::Usage(_)), "{args:?}: {e:?}");
    }
    assert_eq!(f.log().len(), n, "nothing more was sent");
}
