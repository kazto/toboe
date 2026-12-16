//! ACP のホスト（`toboe acp-host`）と `AcpRuntime`（#22）。偽のアダプタ（python3）を、本物のホストで動かす。
//! python3 がなければ、飛ばす。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use toboe::acp::client::AcpRuntime;
use toboe::acp::host::{Host, HostConfig, bind};
use toboe::runtime::herdr::screen_hash;
use toboe::runtime::{
    AgentSpec, Answer, Backend, Inquiry, Key, Runtime, RuntimeError, RuntimeEvent, RuntimeHandle,
    SessionId, Status, StopMode, StopOutcome,
};

struct Fx {
    dir: tempfile::TempDir,
    socket: PathBuf,
    adapter: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fx {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn have_python() -> bool {
    std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok()
}

async fn fx() -> Option<Fx> {
    if !have_python() {
        eprintln!("skipped: python3 not found");
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("acp.sock");
    let adapter = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_acp_agent.py");
    let host = Host::new(HostConfig {
        allow: vec![adapter.clone()],
    });
    let listener = bind(&socket, 0o660).unwrap();
    let task = tokio::spawn(host.serve(listener, std::future::pending()));
    Some(Fx {
        dir,
        socket,
        adapter,
        task,
    })
}

impl Fx {
    fn log(&self) -> PathBuf {
        self.dir.path().join("agent.log")
    }
    fn log_text(&self) -> String {
        std::fs::read_to_string(self.log()).unwrap_or_default()
    }
    fn spec(&self, id: &SessionId, mode: &[&str]) -> AgentSpec {
        let mut args = vec![self.log().to_str().unwrap().to_string()];
        args.extend(mode.iter().map(|s| s.to_string()));
        AgentSpec {
            session_id: id.clone(),
            agent: self.adapter.to_str().unwrap().into(),
            args,
            cwd: self.dir.path().to_path_buf(),
            env: Default::default(),
            backend: Backend::Acp,
        }
    }
    fn rt(&self) -> Arc<AcpRuntime> {
        AcpRuntime::new(&self.socket)
    }
}

async fn status_of(rt: &dyn Runtime, id: &SessionId) -> Option<Status> {
    rt.list()
        .await
        .unwrap()
        .into_iter()
        .find(|a| a.session_id == *id)
        .map(|a| a.status)
}

async fn until_status(rt: &dyn Runtime, id: &SessionId, want: Status) {
    for _ in 0..100 {
        if status_of(rt, id).await == Some(want) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("never became {want:?}; is {:?}", status_of(rt, id).await);
}

fn handle(id: &SessionId) -> RuntimeHandle {
    RuntimeHandle::new(id.clone())
}

fn inquiry(hash: [u8; 32]) -> Inquiry {
    Inquiry {
        id: "inq_x".into(),
        screen_hash: hash,
    }
}

#[tokio::test]
async fn a_plain_prompt_is_answered_and_the_output_is_kept() {
    let Some(f) = fx().await else { return };
    let rt = f.rt();
    let id = SessionId::generate();
    rt.start(&f.spec(&id, &[])).await.unwrap();
    let a = rt.list().await.unwrap();
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].status, Status::Idle);
    assert_eq!(a[0].agent.as_deref(), Some("fake_acp_agent.py"));

    rt.prompt(&handle(&id), "hello").await.unwrap();
    until_status(&*rt, &id, Status::Idle).await;
    let s = rt.snapshot(&handle(&id)).await.unwrap();
    assert!(
        s.text.contains("> hello") && s.text.contains("echo: hello"),
        "{}",
        s.text
    );
    assert!(s.text.contains("[end: end_turn]"));
    assert!(s.options.is_empty());
}

#[tokio::test]
async fn a_permission_request_blocks_and_is_answered_by_option_id() {
    let Some(f) = fx().await else { return };
    let rt = f.rt();
    let id = SessionId::generate();
    rt.start(&f.spec(&id, &[])).await.unwrap();
    rt.prompt(&handle(&id), "perm one").await.unwrap();
    until_status(&*rt, &id, Status::Blocked).await;

    let s = rt.snapshot(&handle(&id)).await.unwrap();
    assert!(
        s.text.contains("Write perm one") && s.text.contains("(edit)"),
        "{}",
        s.text
    );
    assert!(s.text.contains("a.txt"), "the tool input is shown");
    let ids: Vec<_> = s
        .options
        .iter()
        .map(|o| (o.id.as_str(), o.kind.as_str()))
        .collect();
    assert_eq!(
        ids,
        [
            ("allow", "allow_once"),
            ("always", "allow_always"),
            ("deny", "reject_once")
        ]
    );
    // 画面の内容から、ハッシュが決まる
    assert_eq!(s.hash, screen_hash(&s.text));

    rt.answer(
        &handle(&id),
        &inquiry(s.hash),
        &Answer::OptionId("allow".into()),
    )
    .await
    .unwrap();
    until_status(&*rt, &id, Status::Idle).await;
    assert!(
        f.log_text()
            .contains(r#"outcome:{"optionId": "allow", "outcome": "selected"}"#),
        "{}",
        f.log_text()
    );
    let after = rt.snapshot(&handle(&id)).await.unwrap();
    assert!(after.text.contains("outcome: allow"), "{}", after.text);
}

#[tokio::test]
async fn stale_unknown_and_unsupported_answers_change_nothing() {
    let Some(f) = fx().await else { return };
    let rt = f.rt();
    let id = SessionId::generate();
    rt.start(&f.spec(&id, &[])).await.unwrap();
    // 許可要求がないときは、古い問い合わせ
    let e = rt
        .answer(
            &handle(&id),
            &inquiry([0; 32]),
            &Answer::OptionId("allow".into()),
        )
        .await
        .unwrap_err();
    assert!(matches!(e, RuntimeError::InquiryStale), "{e:?}");

    rt.prompt(&handle(&id), "perm x").await.unwrap();
    until_status(&*rt, &id, Status::Blocked).await;
    let s = rt.snapshot(&handle(&id)).await.unwrap();
    // 画面（許可要求）が違う
    let e = rt
        .answer(
            &handle(&id),
            &inquiry([1; 32]),
            &Answer::OptionId("allow".into()),
        )
        .await
        .unwrap_err();
    assert!(matches!(e, RuntimeError::InquiryStale), "{e:?}");
    // 選択肢にない ID
    let e = rt
        .answer(
            &handle(&id),
            &inquiry(s.hash),
            &Answer::OptionId("nope".into()),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&e, RuntimeError::Runtime { code, .. } if code == "invalid_option"),
        "{e:?}"
    );
    // キーでは、答えられない
    let e = rt
        .answer(
            &handle(&id),
            &inquiry(s.hash),
            &Answer::Keys(vec![Key::parse("1").unwrap()]),
        )
        .await
        .unwrap_err();
    assert!(matches!(e, RuntimeError::Unsupported(_)), "{e:?}");
    let e = rt
        .send_keys(&handle(&id), &[Key::parse("enter").unwrap()])
        .await
        .unwrap_err();
    assert!(matches!(e, RuntimeError::Unsupported(_)), "{e:?}");
    // 保留中のまま、アダプタには何も届いていない
    assert_eq!(status_of(&*rt, &id).await, Some(Status::Blocked));
    assert!(!f.log_text().contains("outcome:"), "{}", f.log_text());
    // 許可要求が保留中のあいだは、指示を送れない
    let e = rt.prompt(&handle(&id), "more").await.unwrap_err();
    assert!(matches!(e, RuntimeError::AgentBlocked), "{e:?}");
    assert!(!f.log_text().contains("prompt:more"));
}

#[tokio::test]
async fn a_graceful_stop_cancels_the_pending_request_and_ends_the_session() {
    let Some(f) = fx().await else { return };
    let rt = f.rt();
    let id = SessionId::generate();
    rt.start(&f.spec(&id, &[])).await.unwrap();
    let mut events = rt.events();
    rt.prompt(&handle(&id), "perm stop").await.unwrap();
    until_status(&*rt, &id, Status::Blocked).await;

    let out = rt
        .stop(
            &handle(&id),
            &StopMode::Graceful { keys: vec![] },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(out, StopOutcome::Gone);
    let log = f.log_text();
    assert!(
        log.contains(r#"outcome:{"outcome": "cancelled"}"#),
        "pending request is cancelled: {log}"
    );
    assert!(log.contains("cancel"), "{log}");
    assert!(rt.list().await.unwrap().is_empty());
    // 終了のイベントが届く
    let mut saw = false;
    for _ in 0..50 {
        match tokio::time::timeout(Duration::from_millis(200), events.next()).await {
            Ok(Some(RuntimeEvent::Exited { session_id })) if session_id == id => {
                saw = true;
                break;
            }
            Ok(Some(_)) => {}
            _ => {}
        }
    }
    assert!(saw, "an Exited event");
    // もう、いない
    let e = rt.snapshot(&handle(&id)).await.unwrap_err();
    assert!(matches!(e, RuntimeError::NotFound), "{e:?}");
}

#[tokio::test]
async fn a_stubborn_adapter_survives_a_graceful_stop_and_is_killed_by_force() {
    let Some(f) = fx().await else { return };
    let rt = f.rt();
    let id = SessionId::generate();
    rt.start(&f.spec(&id, &["stubborn"])).await.unwrap();
    let out = rt
        .stop(
            &handle(&id),
            &StopMode::Graceful { keys: vec![] },
            Duration::from_millis(600),
        )
        .await
        .unwrap();
    assert_eq!(out, StopOutcome::StillPresent);
    assert!(f.log_text().contains("stdin closed, staying alive"));
    let out = rt
        .stop(&handle(&id), &StopMode::Force, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(out, StopOutcome::Gone);
    assert!(rt.list().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_adapter_that_exits_by_itself_disappears() {
    let Some(f) = fx().await else { return };
    let rt = f.rt();
    let id = SessionId::generate();
    rt.start(&f.spec(&id, &[])).await.unwrap();
    rt.prompt(&handle(&id), "exit").await.unwrap();
    for _ in 0..100 {
        if rt.list().await.unwrap().is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the exited adapter is still listed");
}

#[tokio::test]
async fn only_allowed_commands_start_and_start_failures_leave_nothing() {
    let Some(f) = fx().await else { return };
    let rt = f.rt();
    let id = SessionId::generate();
    // 許可していない実行ファイル
    let mut spec = f.spec(&id, &[]);
    spec.agent = "/bin/sh".into();
    let marker = f.dir.path().join("should-not-exist");
    spec.args = vec!["-c".into(), format!("touch {}", marker.display())];
    let e = rt.start(&spec).await.unwrap_err();
    assert!(matches!(e, RuntimeError::StartFailed(_)), "{e:?}");
    assert!(!marker.exists(), "the command was not run");
    // 認証が要るなど、session/new が失敗する
    let e = rt.start(&f.spec(&id, &["noauth"])).await.unwrap_err();
    assert!(matches!(e, RuntimeError::StartFailed(_)), "{e:?}");
    assert!(
        rt.list().await.unwrap().is_empty(),
        "nothing is left behind"
    );
    // 作業ディレクトリがない
    let mut spec = f.spec(&id, &[]);
    spec.cwd = f.dir.path().join("missing");
    assert!(rt.start(&spec).await.is_err());
    // 同じ ID を 2 回
    rt.start(&f.spec(&id, &[])).await.unwrap();
    let e = rt.start(&f.spec(&id, &[])).await.unwrap_err();
    assert!(matches!(e, RuntimeError::AlreadyExists), "{e:?}");
    assert_eq!(rt.list().await.unwrap().len(), 1);
}

/// toboe が再起動しても、ホストとアダプタの状態（保留中の許可要求）が残る。
#[tokio::test]
async fn the_state_survives_a_toboe_restart() {
    let Some(f) = fx().await else { return };
    let id = SessionId::generate();
    let hash = {
        let rt = f.rt();
        rt.start(&f.spec(&id, &[])).await.unwrap();
        rt.prompt(&handle(&id), "perm persist").await.unwrap();
        until_status(&*rt, &id, Status::Blocked).await;
        rt.snapshot(&handle(&id)).await.unwrap().hash
    }; // 最初の `AcpRuntime` を捨てる（toboe の停止）

    let rt = f.rt(); // 新しい toboe
    assert_eq!(status_of(&*rt, &id).await, Some(Status::Blocked));
    let s = rt.snapshot(&handle(&id)).await.unwrap();
    assert_eq!(s.hash, hash, "the same inquiry");
    rt.answer(
        &handle(&id),
        &inquiry(s.hash),
        &Answer::OptionId("deny".into()),
    )
    .await
    .unwrap();
    until_status(&*rt, &id, Status::Idle).await;
    assert!(f.log_text().contains(r#""optionId": "deny""#));
}

#[tokio::test]
async fn an_unreachable_host_is_reported_as_unavailable_without_the_path() {
    let dir = tempfile::tempdir().unwrap();
    let rt = AcpRuntime::new(dir.path().join("none.sock"));
    let e = rt.list().await.unwrap_err();
    assert!(matches!(e, RuntimeError::Unavailable(_)), "{e:?}");
}

/// 同じ内容の許可要求が続いても、別の問い合わせとして区別できる（JSON-RPC の ID が、画面に入る）。
#[tokio::test]
async fn two_identical_requests_in_a_row_have_different_hashes() {
    let Some(f) = fx().await else { return };
    let rt = f.rt();
    let id = SessionId::generate();
    rt.start(&f.spec(&id, &[])).await.unwrap();
    rt.prompt(&handle(&id), "perm same").await.unwrap();
    until_status(&*rt, &id, Status::Blocked).await;
    let first = rt.snapshot(&handle(&id)).await.unwrap();
    rt.answer(
        &handle(&id),
        &inquiry(first.hash),
        &Answer::OptionId("allow".into()),
    )
    .await
    .unwrap();
    until_status(&*rt, &id, Status::Idle).await;
    rt.prompt(&handle(&id), "perm same").await.unwrap();
    until_status(&*rt, &id, Status::Blocked).await;
    let second = rt.snapshot(&handle(&id)).await.unwrap();
    assert_ne!(first.hash, second.hash);
    // 前の問い合わせへの回答は、今の許可要求には届かない
    let e = rt
        .answer(
            &handle(&id),
            &inquiry(first.hash),
            &Answer::OptionId("allow".into()),
        )
        .await
        .unwrap_err();
    assert!(matches!(e, RuntimeError::InquiryStale), "{e:?}");
}
