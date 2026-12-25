//! ACP のホスト（`toboe acp-host`）と `AcpRuntime`（#22）。偽のアダプタ（python3）を、本物のホストで動かす。
//! python3 がなければ、飛ばす。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use toboe::acp::client::AcpRuntime;
use toboe::acp::host::{Host, HostConfig, bind};
use toboe::config::Sandbox;
use toboe::runtime::herdr::screen_hash;
use toboe::runtime::sandbox::AutoHidden;
use toboe::runtime::{
    AgentSpec, Answer, Backend, Inquiry, Key, Runtime, RuntimeError, RuntimeEvent, RuntimeHandle,
    SessionId, Snapshot, Status, StopMode, StopOutcome,
};

struct Fx {
    dir: tempfile::TempDir,
    /// アダプタのワークスペース（書けるのは、ここだけ）。
    ws: PathBuf,
    socket: PathBuf,
    adapter: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fx {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// テストの作業ディレクトリ。`/tmp` は、サンドボックスの中で隠れるので、`target/` の下に作る。
fn base_dir() -> tempfile::TempDir {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/it");
    std::fs::create_dir_all(&root).unwrap();
    tempfile::Builder::new()
        .prefix("acp")
        .tempdir_in(root)
        .unwrap()
}

/// 偽のアダプタ（読み取り専用）と、ワークスペース（書き込める）だけを、ホームの上に戻す。
fn sandbox_for(ws: &Path) -> Sandbox {
    Sandbox {
        hide: vec![],
        home: None,
        share: vec![ws.to_path_buf()],
        share_ro: vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")],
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
    if toboe::runtime::sandbox::self_test().is_err() {
        eprintln!("skipped: bwrap does not work here");
        return None;
    }
    let dir = base_dir();
    let (run, ws) = (dir.path().join("run"), dir.path().join("ws"));
    std::fs::create_dir_all(&run).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    let socket = run.join("acp.sock");
    let adapter = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_acp_agent.py");
    let host = Host::new(HostConfig {
        allow: vec![adapter.clone()],
        sandbox: sandbox_for(&ws),
        auto: AutoHidden {
            dirs: vec![("acp host socket directory", run)],
            files: vec![],
        },
        net_base: dir.path().join("net"),
        net_exe: PathBuf::from(env!("CARGO_BIN_EXE_toboe")),
    });
    let listener = bind(&socket, 0o660).unwrap();
    let task = tokio::spawn(host.serve(listener, std::future::pending()));
    Some(Fx {
        dir,
        ws,
        socket,
        adapter,
        task,
    })
}

impl Fx {
    fn log(&self) -> PathBuf {
        self.ws.join("agent.log")
    }
    fn log_text(&self) -> String {
        std::fs::read_to_string(self.log()).unwrap_or_default()
    }
    fn spec(&self, id: &SessionId, mode: &[&str]) -> AgentSpec {
        let mut args = vec![self.log().to_str().unwrap().to_string()];
        args.extend(mode.iter().map(|s| s.to_string()));
        AgentSpec {
            forward_ports: vec![],
            session_id: id.clone(),
            agent: self.adapter.to_str().unwrap().into(),
            args,
            cwd: self.ws.clone(),
            env: Default::default(),
            backend: Backend::Acp,
            roots: vec![],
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

/// graceful な stop を始めたあとに届いた許可要求は、待ち行列に入れない（`blocked` にならず、画面も置き換わらない）。
/// 標準入力はもう閉じているので、アダプタに答えは届かない。host の状態の側で確かめる。
#[tokio::test]
async fn a_permission_request_after_a_graceful_stop_does_not_block_the_session() {
    let Some(f) = fx().await else { return };
    let rt = f.rt();
    let id = SessionId::generate();
    rt.start(&f.spec(&id, &["askoncancel"])).await.unwrap();
    let out = rt
        .stop(
            &handle(&id),
            &StopMode::Graceful { keys: vec![] },
            Duration::from_millis(600),
        )
        .await
        .unwrap();
    assert_eq!(out, StopOutcome::StillPresent);
    // host はアダプタの出力を順に処理するので、目印が画面に出たときには、許可要求の処理は終わっている。
    // 待ち行列に入っていれば、画面はその要求になり、目印は出ない
    until_screen(&*rt, &id, "after-ask").await;
    assert!(f.log_text().contains("ask:5000"), "{}", f.log_text());
    assert_ne!(status_of(&*rt, &id).await, Some(Status::Blocked));
    let out = rt
        .stop(&handle(&id), &StopMode::Force, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(out, StopOutcome::Gone);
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

fn request_id(text: &str) -> String {
    let start = text.find("(request ").expect("request id in the screen") + "(request ".len();
    let end = text[start..].find(')').expect("closing paren") + start;
    text[start..end].to_string()
}

async fn wait_log(f: &Fx, needle: &str) {
    for _ in 0..100 {
        if f.log_text().contains(needle) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("log never contained {needle:?}: {}", f.log_text());
}

async fn until_screen(rt: &dyn Runtime, id: &SessionId, needle: &str) -> Snapshot {
    for _ in 0..100 {
        let s = rt.snapshot(&handle(id)).await.unwrap();
        if s.text.contains(needle) {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("screen never contained {needle:?}");
}

/// 続けて来た許可要求は、来た順に問い合わせになり、回答は、その要求の JSON-RPC の ID に返る。
#[tokio::test]
async fn queued_permission_requests_are_answered_in_order() {
    let Some(f) = fx().await else { return };
    let rt = f.rt();
    let id = SessionId::generate();
    rt.start(&f.spec(&id, &[])).await.unwrap();
    rt.prompt(&handle(&id), "perms 2 order").await.unwrap();
    until_status(&*rt, &id, Status::Blocked).await;
    wait_log(&f, "ask:1001").await;

    let first = until_screen(&*rt, &id, "Write perms 2 order #1").await;
    let id1 = request_id(&first.text);
    rt.answer(
        &handle(&id),
        &inquiry(first.hash),
        &Answer::OptionId("allow".into()),
    )
    .await
    .unwrap();
    // まだ待ち行列が残るので、blocked のまま。次の要求が問い合わせになる
    let second = until_screen(&*rt, &id, "Write perms 2 order #2").await;
    assert_eq!(status_of(&*rt, &id).await, Some(Status::Blocked));
    assert_ne!(first.hash, second.hash);
    let id2 = request_id(&second.text);
    assert_ne!(id1, id2);
    // 前の問い合わせへの回答は、今の許可要求には届かない
    let e = rt
        .answer(
            &handle(&id),
            &inquiry(first.hash),
            &Answer::OptionId("deny".into()),
        )
        .await
        .unwrap_err();
    assert!(matches!(e, RuntimeError::InquiryStale), "{e:?}");
    rt.answer(
        &handle(&id),
        &inquiry(second.hash),
        &Answer::OptionId("deny".into()),
    )
    .await
    .unwrap();
    until_status(&*rt, &id, Status::Idle).await;
    let log = f.log_text();
    let allow =
        format!("rid:{id1}\noutcome:{{\"optionId\": \"allow\", \"outcome\": \"selected\"}}");
    let deny = format!("rid:{id2}\noutcome:{{\"optionId\": \"deny\", \"outcome\": \"selected\"}}");
    assert!(log.contains(&allow), "first answer went to {id1}: {log}");
    assert!(log.contains(&deny), "second answer went to {id2}: {log}");
    assert!(
        !log.contains(r#"outcome:{"outcome": "cancelled"}"#),
        "neither request was dropped: {log}"
    );
}

/// 待ち行列の上限を超えた要求だけ、cancelled になる。
#[tokio::test]
async fn permission_requests_over_the_queue_limit_are_cancelled() {
    let Some(f) = fx().await else { return };
    let rt = f.rt();
    let id = SessionId::generate();
    rt.start(&f.spec(&id, &[])).await.unwrap();
    rt.prompt(&handle(&id), "perms 17 cap").await.unwrap();
    until_status(&*rt, &id, Status::Blocked).await;
    wait_log(&f, "ask:1016").await;
    wait_log(&f, r#"outcome:{"outcome": "cancelled"}"#).await;
    let first = until_screen(&*rt, &id, "Write perms 17 cap #1").await;
    assert!(first.options.iter().any(|o| o.id == "allow"));
    for i in 1..=16 {
        let s = rt.snapshot(&handle(&id)).await.unwrap();
        assert!(
            s.text.contains(&format!("Write perms 17 cap #{i}")),
            "inquiry {i}: {}",
            s.text
        );
        rt.answer(
            &handle(&id),
            &inquiry(s.hash),
            &Answer::OptionId("allow".into()),
        )
        .await
        .unwrap();
    }
    until_status(&*rt, &id, Status::Idle).await;
    let log = f.log_text();
    assert_eq!(
        log.matches(r#"outcome:{"optionId": "allow", "outcome": "selected"}"#)
            .count(),
        16,
        "{log}"
    );
    assert_eq!(
        log.matches(r#"outcome:{"outcome": "cancelled"}"#).count(),
        1,
        "{log}"
    );
    assert!(
        log.contains("rid:1016\noutcome:{\"outcome\": \"cancelled\"}"),
        "{log}"
    );
}

/// graceful な stop は、待ち行列のすべての許可要求に cancelled で答える。
#[tokio::test]
async fn a_graceful_stop_cancels_every_queued_permission_request() {
    let Some(f) = fx().await else { return };
    let rt = f.rt();
    // 購読がつながる前に受け取り口を作る（つながったときの Resync から、取りこぼさない）
    let mut events = rt.events();
    let id = SessionId::generate();
    rt.start(&f.spec(&id, &[])).await.unwrap();
    rt.prompt(&handle(&id), "perms 3 stop").await.unwrap();
    // ホストは、要求を待ち行列に入れるたびに blocked を通知する。3 回数えれば、3 件とも入っている
    let mut blocked = 0;
    while blocked < 3 {
        match tokio::time::timeout(Duration::from_secs(5), events.next()).await {
            Ok(Some(RuntimeEvent::Status {
                session_id,
                status: Status::Blocked,
                ..
            })) if session_id == id => blocked += 1,
            Ok(Some(_)) => {}
            other => panic!("only {blocked} blocked events: {other:?}"),
        }
    }
    let first = until_screen(&*rt, &id, "Write perms 3 stop #1").await;
    assert!(first.options.iter().any(|o| o.id == "allow"));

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
    assert_eq!(
        log.matches(r#"outcome:{"outcome": "cancelled"}"#).count(),
        3,
        "{log}"
    );
    assert!(
        log.contains("rid:1000\noutcome:{\"outcome\": \"cancelled\"}"),
        "{log}"
    );
    assert!(
        log.contains("rid:1001\noutcome:{\"outcome\": \"cancelled\"}"),
        "{log}"
    );
    assert!(
        log.contains("rid:1002\noutcome:{\"outcome\": \"cancelled\"}"),
        "{log}"
    );
    assert!(log.contains("cancel"), "{log}");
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

/// アダプタは、`bwrap` の中で動く：隠したものが見えず、書けるのはワークスペースだけ。
#[tokio::test]
async fn the_adapter_runs_inside_bwrap_and_sees_only_its_workspace() {
    use std::os::unix::net::UnixListener;
    if toboe::runtime::sandbox::self_test().is_err() {
        eprintln!("skipped: bwrap does not work here");
        return;
    }
    let dir = base_dir();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let (run, ws, other, hrun) = (
        base.join("run"),
        base.join("ws"),
        base.join("other"),
        base.join("herdr"),
    );
    for d in [&run, &ws, &other, &hrun] {
        std::fs::create_dir_all(d).unwrap();
    }
    let config = base.join("config.toml");
    std::fs::write(&config, "SECRET-CONFIG").unwrap();
    let herdr = hrun.join("herdr.sock");
    let _l = UnixListener::bind(&herdr).unwrap();
    let socket = run.join("acp.sock");
    // ホームの外にあるワークスペースのルート：`roots` で渡すと、中が見えなくなる
    let rootdir = tempfile::Builder::new()
        .prefix("toboe-acp-root")
        .tempdir_in("/var/tmp")
        .unwrap();
    std::fs::write(rootdir.path().join("other-workspace"), "x").unwrap();
    let sh = Path::new("/bin/sh");
    let host = Host::new(HostConfig {
        allow: vec![sh.to_path_buf()],
        sandbox: sandbox_for(&ws),
        auto: AutoHidden {
            dirs: vec![
                ("acp host socket directory", run.clone()),
                ("herdr socket directory", hrun.clone()),
            ],
            files: vec![("config file", config.clone())],
        },
        net_base: dir.path().join("net"),
        net_exe: PathBuf::from(env!("CARGO_BIN_EXE_toboe")),
    });
    let task = tokio::spawn(host.serve(bind(&socket, 0o660).unwrap(), std::future::pending()));
    // `sh` は ACP を話さないので、起動そのものは失敗する。見たいのは、スクリプトの結果だけ
    let script = format!(
        r#"
r={ws}/result.txt
: > $r
echo "config=$(cat {config} 2>/dev/null)" >> $r
echo "herdr=$(ls -A {hrun} 2>/dev/null | wc -l)" >> $r
echo "other=$(ls -A {other} 2>/dev/null | wc -l)" >> $r
echo "run=$(ls -A {run} 2>/dev/null | wc -l)" >> $r
echo "root=$(ls -A {rootdir} 2>/dev/null | wc -l)" >> $r
if printf %s "$TERM" | grep -q "[^[:print:]]"; then echo term-ref=yes >> $r; else echo term-ref=no >> $r; fi
echo "xdg=$(ls -A ${{XDG_RUNTIME_DIR:-/nonexistent}} 2>/dev/null | wc -l)" >> $r
if touch {other}/x 2>/dev/null; then echo other-write=yes >> $r; else echo other-write=no >> $r; fi
if touch /usr/x 2>/dev/null; then echo usr-write=yes >> $r; else echo usr-write=no >> $r; fi
if touch {ws}/w 2>/dev/null; then echo ws-write=yes >> $r; else echo ws-write=no >> $r; fi
echo "env=$HOME|$FOO|${{CARGO_PKG_NAME-unset}}" >> $r
"#,
        ws = ws.display(),
        config = config.display(),
        hrun = hrun.display(),
        other = other.display(),
        run = run.display(),
        rootdir = rootdir.path().display(),
    );
    let mut env = std::collections::BTreeMap::new();
    env.insert("FOO".to_string(), "bar".to_string());
    let spec = AgentSpec {
        forward_ports: vec![],
        session_id: SessionId::generate(),
        agent: "/bin/sh".into(),
        args: vec!["-c".into(), script],
        cwd: ws.clone(),
        env,
        backend: Backend::Acp,
        roots: vec![ws.clone(), other.clone(), rootdir.path().to_path_buf()],
    };
    let _ = AcpRuntime::new(&socket).start(&spec).await;
    let mut out = String::new();
    for _ in 0..100 {
        out = std::fs::read_to_string(ws.join("result.txt")).unwrap_or_default();
        if out.contains("env=") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    task.abort();
    let home = toboe::runtime::sandbox::real_home().unwrap();
    for want in [
        "config=\n",
        "herdr=0\n",
        "other=0\n",
        "run=0\n",
        "root=0\n",
        "term-ref=no\n",
        "usr-write=no\n",
        "ws-write=yes\n",
    ] {
        assert!(out.contains(want), "{want:?} not in:\n{out}");
    }
    assert!(!out.contains("SECRET"), "{out}");
    assert!(
        out.contains(&format!("env={}|bar|unset\n", home.display())),
        "{out}"
    );
    // 隠したルートの中への書き込みは、空の tmpfs の中に行くだけで、本物には届かない
    assert!(!other.join("x").exists());
    // 実行基盤の外から見れば、隠したものは、ちゃんとある（テストの前提）
    assert_eq!(std::fs::read_to_string(&config).unwrap(), "SECRET-CONFIG");
    assert!(herdr.exists());
    if let Ok(x) = std::env::var("XDG_RUNTIME_DIR") {
        // 隠していなければ、中が見える（空なら、確かめられないので、飛ばす）
        let n = std::fs::read_dir(&x).map(|d| d.count()).unwrap_or(0);
        if n > 0 {
            assert!(out.contains("xdg=0\n"), "{out}");
        }
    }
}

#[tokio::test]
async fn an_adapter_that_cannot_be_hidden_for_is_not_started() {
    // 隠すものが、ワークスペースと重なる設定では、起動しない（黙って見えるままにしない）
    if toboe::runtime::sandbox::self_test().is_err() {
        eprintln!("skipped: bwrap does not work here");
        return;
    }
    let dir = base_dir();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let ws = base.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let socket = base.join("acp.sock");
    let host = Host::new(HostConfig {
        allow: vec![PathBuf::from("/bin/sh")],
        sandbox: sandbox_for(&ws),
        auto: AutoHidden {
            dirs: vec![("state", base.clone())],
            files: vec![],
        },
        net_base: dir.path().join("net"),
        net_exe: PathBuf::from(env!("CARGO_BIN_EXE_toboe")),
    });
    let task = tokio::spawn(host.serve(bind(&socket, 0o660).unwrap(), std::future::pending()));
    let spec = AgentSpec {
        forward_ports: vec![],
        session_id: SessionId::generate(),
        agent: "/bin/sh".into(),
        args: vec!["-c".into(), "touch ran".into()],
        cwd: ws.clone(),
        env: Default::default(),
        backend: Backend::Acp,
        roots: vec![],
    };
    let e = AcpRuntime::new(&socket).start(&spec).await.unwrap_err();
    assert!(matches!(e, RuntimeError::StartFailed(_)), "{e:?}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!ws.join("ran").exists());
    // サンドボックスを組めなかった起動は、プロキシを残さない（止めて、ソケットのディレクトリを消す）
    assert_eq!(entries(&dir.path().join("net")), 0);
    task.abort();
}

#[tokio::test]
async fn the_host_refuses_environment_variables_that_bwrap_must_not_get() {
    if toboe::runtime::sandbox::self_test().is_err() {
        eprintln!("skipped: bwrap does not work here");
        return;
    }
    let dir = base_dir();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let ws = base.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let socket = base.join("run.sock");
    let host = Host::new(HostConfig {
        allow: vec![PathBuf::from("/bin/sh")],
        sandbox: sandbox_for(&ws),
        auto: AutoHidden::default(),
        net_base: dir.path().join("net"),
        net_exe: PathBuf::from(env!("CARGO_BIN_EXE_toboe")),
    });
    let task = tokio::spawn(host.serve(bind(&socket, 0o660).unwrap(), std::future::pending()));
    for (k, v) in [
        ("HOME", "/x"),
        ("A-B", "1"),
        ("A", "line\nbreak"),
        ("A B", "1"),
    ] {
        let spec = AgentSpec {
            forward_ports: vec![],
            session_id: SessionId::generate(),
            agent: "/bin/sh".into(),
            args: vec!["-c".into(), format!("touch {}/ran", ws.display())],
            cwd: ws.clone(),
            env: [(k.to_string(), v.to_string())].into_iter().collect(),
            backend: Backend::Acp,
            roots: vec![],
        };
        let e = AcpRuntime::new(&socket).start(&spec).await.unwrap_err();
        assert!(format!("{e:?}").contains("not allowed"), "{k}: {e:?}");
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!ws.join("ran").exists());
    task.abort();
}

/// 1 行の要求を、ホストのソケットへ送って、1 行の返事を読む。
async fn raw_call(socket: &Path, method: &str, params: serde_json::Value) -> serde_json::Value {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let s = tokio::net::UnixStream::connect(socket).await.unwrap();
    let (r, mut w) = s.into_split();
    let line = serde_json::json!({"id": "1", "method": method, "params": params});
    w.write_all(format!("{line}\n").as_bytes()).await.unwrap();
    let mut lines = BufReader::new(r).lines();
    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap()
}

#[tokio::test]
async fn the_host_says_hello_with_protocol_2_and_refuses_requests_without_roots() {
    let Some(fx) = fx().await else { return };
    let hello = raw_call(&fx.socket, "hello", serde_json::json!({})).await;
    assert_eq!(
        hello["result"],
        serde_json::json!({"protocol": 2, "sandbox": true, "forward_ports": true})
    );
    let base = serde_json::json!({
        "session_id": "s-raw", "command": fx.adapter, "args": [], "cwd": fx.ws, "env": {}
    });
    let with = |k: &str, v: serde_json::Value| {
        let mut b = base.clone();
        b[k] = v;
        b
    };
    for (what, params) in [
        ("no roots", base.clone()),
        (
            "roots is not an array",
            with("roots", serde_json::json!("/srv")),
        ),
        (
            "roots has a non-string",
            with("roots", serde_json::json!(["/srv", 1])),
        ),
        (
            "env value is not a string",
            with("roots", serde_json::json!([])).tap_env(serde_json::json!({"A": 1})),
        ),
        // 転送するポート（#69）は、host でも検査する
        (
            "a privileged port",
            with_ports(&base, serde_json::json!([22])),
        ),
        (
            "the Docker API",
            with_ports(&base, serde_json::json!([2375])),
        ),
        ("not a port", with_ports(&base, serde_json::json!([70000]))),
        ("not an array", with_ports(&base, serde_json::json!("5432"))),
    ] {
        let r = raw_call(&fx.socket, "session.start", params).await;
        assert_eq!(r["error"]["code"], "bad_request", "{what}: {r}");
    }
    // 何も、起動していない
    assert!(fx.log_text().is_empty());
}

fn with_ports(base: &serde_json::Value, ports: serde_json::Value) -> serde_json::Value {
    let mut b = base.clone();
    b["roots"] = serde_json::json!([]);
    b["forward_ports"] = ports;
    b
}

/// 許可したポート（#69）は、ACP のアダプタからも使える。host が、転送を持つ。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_adapter_reaches_a_forwarded_port_of_the_host() {
    use tokio::io::AsyncWriteExt;
    if toboe::runtime::sandbox::self_test().is_err() || !have_python() {
        eprintln!("skipped: bwrap or python3 does not work here");
        return;
    }
    let dir = base_dir();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let ws = base.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let service = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = service.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = service.accept().await {
            let _ = s.write_all(b"from-host").await;
        }
    });
    let socket = base.join("acp.sock");
    let host = Host::new(HostConfig {
        allow: vec![PathBuf::from("/bin/sh")],
        sandbox: sandbox_for(&ws),
        auto: AutoHidden::default(),
        net_base: base.join("net"),
        net_exe: PathBuf::from(env!("CARGO_BIN_EXE_toboe")),
    });
    let task = tokio::spawn(host.serve(bind(&socket, 0o660).unwrap(), std::future::pending()));
    let py = format!(
        "import socket; print(socket.create_connection((\"127.0.0.1\", {port}), timeout=5).recv(64).decode())"
    );
    let spec = AgentSpec {
        forward_ports: vec![port],
        session_id: SessionId::generate(),
        agent: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            format!("python3 -c '{py}' > result.txt 2>&1; touch finished"),
        ],
        cwd: ws.clone(),
        env: Default::default(),
        backend: Backend::Acp,
        roots: vec![],
    };
    // `sh` は ACP を話さないので、起動そのものは失敗する。見たいのは、スクリプトの結果だけ
    let _ = AcpRuntime::new(&socket).start(&spec).await;
    for _ in 0..100 {
        if ws.join("finished").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    task.abort();
    assert_eq!(
        std::fs::read_to_string(ws.join("result.txt")).unwrap_or_default(),
        "from-host\n"
    );
}

trait TapEnv {
    fn tap_env(self, env: serde_json::Value) -> serde_json::Value;
}

impl TapEnv for serde_json::Value {
    fn tap_env(mut self, env: serde_json::Value) -> serde_json::Value {
        self["env"] = env;
        self
    }
}

/// 古い host（プロトコル 1。包まずに起動する）には、`session.start` を送らない。
#[tokio::test]
async fn a_start_is_refused_before_it_is_sent_to_a_host_that_does_not_match() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let ok = serde_json::json!({"id": "1", "result": {"protocol": 2, "sandbox": true}});
    for (reply, forward_ports, starts) in [
        (
            serde_json::json!({"id": "1", "result": {"protocol": 1}}),
            vec![],
            false,
        ),
        (
            serde_json::json!({"id": "1", "result": {"protocol": 3, "sandbox": true}}),
            vec![],
            false,
        ),
        (
            serde_json::json!({"id": "1", "result": {"protocol": 2, "sandbox": false}}),
            vec![],
            false,
        ),
        (
            serde_json::json!({"id": "1", "error": {"code": "unknown_method", "message": "x"}}),
            vec![],
            false,
        ),
        // `forward_ports`（#69）を知らない host：使うときだけ、断る
        (ok.clone(), vec![54329], false),
        (ok, vec![], true),
    ] {
        let dir = base_dir();
        let socket = dir.path().join("old.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let methods = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = methods.clone();
        let reply2 = reply.clone();
        let server = tokio::spawn(async move {
            loop {
                let (s, _) = listener.accept().await.unwrap();
                let (r, mut w) = s.into_split();
                let mut lines = BufReader::new(r).lines();
                if let Ok(Some(line)) = lines.next_line().await {
                    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                    seen.lock()
                        .unwrap()
                        .push(v["method"].as_str().unwrap().to_string());
                    let _ = w.write_all(format!("{reply2}\n").as_bytes()).await;
                }
            }
        });
        let spec = AgentSpec {
            forward_ports: forward_ports.clone(),
            session_id: SessionId::generate(),
            agent: "/bin/sh".into(),
            args: vec![],
            cwd: dir.path().to_path_buf(),
            env: Default::default(),
            backend: Backend::Acp,
            roots: vec![],
        };
        let r = AcpRuntime::new(&socket).start(&spec).await;
        if !starts {
            let e = r.unwrap_err();
            assert!(matches!(e, RuntimeError::StartFailed(_)), "{reply}: {e:?}");
            if !forward_ports.is_empty() {
                assert!(format!("{e:?}").contains("toboe-acp-host.service"), "{e:?}");
            }
        }
        assert_eq!(
            methods.lock().unwrap().iter().any(|m| m == "session.start"),
            starts,
            "{reply} {forward_ports:?}"
        );
        server.abort();
    }
}

/// 環境変数の値（API トークン）は、`bwrap` のコマンドラインに出ない。エージェントには、届く。
#[tokio::test]
async fn an_environment_value_never_appears_in_the_bwrap_command_line() {
    if toboe::runtime::sandbox::self_test().is_err() {
        eprintln!("skipped: bwrap does not work here");
        return;
    }
    let dir = base_dir();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let (ws, run) = (base.join("ws"), base.join("run"));
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&run).unwrap();
    let socket = run.join("acp.sock");
    let host = Host::new(HostConfig {
        allow: vec![PathBuf::from("/bin/sh")],
        sandbox: sandbox_for(&ws),
        auto: AutoHidden::default(),
        net_base: dir.path().join("net"),
        net_exe: PathBuf::from(env!("CARGO_BIN_EXE_toboe")),
    });
    let task = tokio::spawn(host.serve(bind(&socket, 0o660).unwrap(), std::future::pending()));
    let secret = "tok-0123456789-secret";
    let spec = AgentSpec {
        forward_ports: vec![],
        session_id: SessionId::generate(),
        agent: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            format!(
                "printf %s \"$API_TOKEN\" > {}/token.txt; sleep 4",
                ws.display()
            ),
        ],
        cwd: ws.clone(),
        env: [("API_TOKEN".to_string(), secret.to_string())]
            .into_iter()
            .collect(),
        backend: Backend::Acp,
        roots: vec![],
    };
    let rt = AcpRuntime::new(&socket);
    let start = tokio::spawn(async move { rt.start(&spec).await });
    // 動いている間に、`bwrap` のコマンドラインを調べる
    let marker = ws.to_string_lossy().into_owned();
    let mut found_bwrap = false;
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        for e in std::fs::read_dir("/proc").unwrap().flatten() {
            let Ok(cmd) = std::fs::read(e.path().join("cmdline")) else {
                continue;
            };
            let text = String::from_utf8_lossy(&cmd).into_owned();
            if text.contains(&marker) && text.contains("bwrap") {
                found_bwrap = true;
                assert!(
                    !text.contains(secret),
                    "the token is on a command line: {text:?}"
                );
            }
        }
        if found_bwrap && ws.join("token.txt").exists() {
            break;
        }
    }
    assert!(found_bwrap, "never saw the bwrap process");
    assert_eq!(
        std::fs::read_to_string(ws.join("token.txt")).unwrap(),
        secret
    );
    start.abort();
    task.abort();
}

fn heartbeat_moving(path: &Path) -> bool {
    let Ok(before) = std::fs::read_to_string(path) else {
        return false;
    };
    std::thread::sleep(Duration::from_millis(500));
    std::fs::read_to_string(path).is_ok_and(|after| after != before)
}

async fn wait_file(path: &Path) {
    for _ in 0..80 {
        if path.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{} did not appear", path.display());
}

/// テストが落ちても、偽アダプタの子孫を残さない。
struct KillByMarker(PathBuf);
impl Drop for KillByMarker {
    fn drop(&mut self) {
        let marker = self.0.to_string_lossy().into_owned();
        let Ok(out) = std::process::Command::new("ps")
            .args(["-u", &nix_uid(), "-o", "pid=,cmd="])
            .output()
        else {
            return;
        };
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if !line.contains(&marker) {
                continue;
            }
            if let Some(pid) = line.split_whitespace().next() {
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", pid])
                    .status();
            }
        }
    }
}

fn nix_uid() -> String {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .map(str::to_string)
        })
        .unwrap_or_else(|| "0".into())
}

struct DescFx {
    _dir: tempfile::TempDir,
    _guard: KillByMarker,
    ws: PathBuf,
    socket: PathBuf,
    adapter: PathBuf,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

async fn desc_fx() -> Option<DescFx> {
    if toboe::runtime::sandbox::self_test().is_err() {
        eprintln!("skipped: bwrap does not work here");
        return None;
    }
    let dir = base_dir();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let (run, ws) = (base.join("run"), base.join("ws"));
    std::fs::create_dir_all(&run).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    let socket = run.join("acp.sock");
    let adapter =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_acp_descendants.sh");
    let host = Host::new(HostConfig {
        allow: vec![adapter.clone()],
        sandbox: sandbox_for(&ws),
        auto: AutoHidden {
            dirs: vec![("acp host socket directory", run)],
            files: vec![],
        },
        net_base: base.join("net"),
        net_exe: PathBuf::from(env!("CARGO_BIN_EXE_toboe")),
    });
    let listener = bind(&socket, 0o600).unwrap();
    let (stop, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(host.serve(listener, async move {
        let _ = rx.await;
    }));
    Some(DescFx {
        _guard: KillByMarker(base),
        _dir: dir,
        ws,
        socket,
        adapter,
        stop: Some(stop),
        task,
    })
}

impl DescFx {
    fn spec(&self, id: &SessionId, stay: bool) -> AgentSpec {
        let mut args = vec![self.ws.to_str().unwrap().to_string()];
        if stay {
            args.push("stay".into());
        }
        AgentSpec {
            forward_ports: vec![],
            session_id: id.clone(),
            agent: self.adapter.to_str().unwrap().into(),
            args,
            cwd: self.ws.clone(),
            env: Default::default(),
            backend: Backend::Acp,
            roots: vec![],
        }
    }
}

async fn assert_descendants_running(ws: &Path) {
    wait_file(&ws.join("alive-bg")).await;
    wait_file(&ws.join("alive-setsid")).await;
    assert!(heartbeat_moving(&ws.join("alive-bg")));
    assert!(heartbeat_moving(&ws.join("alive-setsid")));
}

fn assert_descendants_gone(ws: &Path) {
    assert!(
        !heartbeat_moving(&ws.join("alive-bg")),
        "background descendant still running"
    );
    assert!(
        !heartbeat_moving(&ws.join("alive-setsid")),
        "setsid descendant still running"
    );
}

/// セッションを終えると、アダプタの子孫（setsid したものも含む）も終わる。
#[tokio::test]
async fn stopping_a_session_kills_adapter_descendants() {
    let Some(f) = desc_fx().await else { return };
    let rt = f.rt_like();
    let id = SessionId::generate();
    rt.start(&f.spec(&id, false)).await.unwrap();
    assert_descendants_running(&f.ws).await;
    let out = rt
        .stop(
            &handle(&id),
            &StopMode::Graceful { keys: vec![] },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(out, StopOutcome::Gone);
    assert_descendants_gone(&f.ws);

    let id = SessionId::generate();
    rt.start(&f.spec(&id, true)).await.unwrap();
    // 前の心拍ファイルが残っている。一度消して、新しい子孫を待つ
    let _ = std::fs::remove_file(f.ws.join("alive-bg"));
    let _ = std::fs::remove_file(f.ws.join("alive-setsid"));
    assert_descendants_running(&f.ws).await;
    let out = rt
        .stop(&handle(&id), &StopMode::Force, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(out, StopOutcome::Gone);
    assert_descendants_gone(&f.ws);
}

impl DescFx {
    fn rt_like(&self) -> Arc<AcpRuntime> {
        AcpRuntime::new(&self.socket)
    }
}

/// host が終わると、アダプタの子孫も終わる。
#[tokio::test]
async fn stopping_the_host_kills_adapter_descendants() {
    let Some(mut f) = desc_fx().await else { return };
    let rt = f.rt_like();
    let id = SessionId::generate();
    rt.start(&f.spec(&id, true)).await.unwrap();
    assert_descendants_running(&f.ws).await;
    let _ = f.stop.take().unwrap().send(());
    (&mut f.task).await.unwrap();
    assert_descendants_gone(&f.ws);
}

/// host を SIGKILL しても、アダプタの子孫は残らない。
#[tokio::test]
async fn killing_the_host_process_kills_adapter_descendants() {
    if toboe::runtime::sandbox::self_test().is_err() {
        eprintln!("skipped: bwrap does not work here");
        return;
    }
    let dir = base_dir();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let _guard = KillByMarker(base.clone());
    let (run, ws) = (base.join("run"), base.join("ws"));
    std::fs::create_dir_all(&run).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    let config = base.join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[server]\nlisten = \"127.0.0.1:9\"\ntls_cert = \"{d}/server.crt\"\n\
             tls_key = \"{d}/server.key\"\nclient_ca = \"{d}/ca.crt\"\n\
             [runtime.herdr]\nsocket = \"/run/toboe-herdr/herdr.sock\"\n\
             [sandbox]\nshare = [\"{ws}\"]\nshare_ro = [\"{fx}\"]\n",
            d = base.display(),
            ws = ws.display(),
            fx = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .display(),
        ),
    )
    .unwrap();
    let socket = run.join("acp.sock");
    let adapter =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_acp_descendants.sh");
    let mut host = std::process::Command::new(env!("CARGO_BIN_EXE_toboe"))
        .args([
            "acp-host",
            "--config",
            config.to_str().unwrap(),
            "--socket",
            socket.to_str().unwrap(),
            "--allow",
            adapter.to_str().unwrap(),
            "--mode",
            "600",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..80 {
        if socket.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(socket.exists(), "host socket");
    let rt = AcpRuntime::new(&socket);
    let id = SessionId::generate();
    rt.start(&AgentSpec {
        forward_ports: vec![],
        session_id: id,
        agent: adapter.to_str().unwrap().into(),
        args: vec![ws.to_str().unwrap().into(), "stay".into()],
        cwd: ws.clone(),
        env: Default::default(),
        backend: Backend::Acp,
        roots: vec![],
    })
    .await
    .unwrap();
    assert_descendants_running(&ws).await;
    host.kill().unwrap();
    let _ = host.wait();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_descendants_gone(&ws);
}

// ---- セッションごとのプロキシの寿命（#43）：host が持つ ----

fn entries(dir: &Path) -> usize {
    std::fs::read_dir(dir).map(|d| d.count()).unwrap_or(0)
}

async fn until_no_proxy(dir: &Path) {
    for _ in 0..100 {
        if entries(dir) == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the proxy directory was not removed");
}

#[tokio::test]
async fn the_hosts_proxy_lives_with_the_session_and_goes_when_it_stops() {
    let Some(f) = fx().await else { return };
    let net = f.dir.path().join("net");
    let rt = f.rt();
    let id = SessionId::generate();
    rt.start(&f.spec(&id, &[])).await.unwrap();
    // 動いている間：セッションごとに 1 つ。ソケットにつながる
    assert_eq!(entries(&net), 1);
    let session_dir = std::fs::read_dir(&net)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(
        tokio::net::UnixStream::connect(session_dir.join("proxy.sock"))
            .await
            .is_ok()
    );
    let out = rt
        .stop(
            &handle(&id),
            &StopMode::Graceful { keys: vec![] },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(out, StopOutcome::Gone);
    until_no_proxy(&net).await;
    assert!(
        tokio::net::UnixStream::connect(session_dir.join("proxy.sock"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn the_hosts_proxy_goes_when_the_adapter_exits_by_itself() {
    let Some(f) = fx().await else { return };
    let net = f.dir.path().join("net");
    let rt = f.rt();
    let id = SessionId::generate();
    rt.start(&f.spec(&id, &[])).await.unwrap();
    assert_eq!(entries(&net), 1);
    rt.prompt(&handle(&id), "exit").await.unwrap();
    until_no_proxy(&net).await;
}

#[tokio::test]
async fn a_second_start_with_the_same_id_leaves_no_extra_proxy() {
    let Some(f) = fx().await else { return };
    let net = f.dir.path().join("net");
    let rt = f.rt();
    let id = SessionId::generate();
    rt.start(&f.spec(&id, &[])).await.unwrap();
    assert!(rt.start(&f.spec(&id, &[])).await.is_err());
    tokio::time::sleep(Duration::from_millis(300)).await;
    // 失敗した 2 つ目のプロキシは、消える。1 つ目は、残る
    assert_eq!(entries(&net), 1);
}

#[tokio::test]
async fn the_hosts_proxy_goes_when_the_session_is_killed() {
    let Some(f) = fx().await else { return };
    let net = f.dir.path().join("net");
    let rt = f.rt();
    let id = SessionId::generate();
    rt.start(&f.spec(&id, &["stubborn"])).await.unwrap();
    assert_eq!(entries(&net), 1);
    let _ = rt
        .stop(&handle(&id), &StopMode::Force, Duration::from_secs(5))
        .await;
    until_no_proxy(&net).await;
}
