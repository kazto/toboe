//! 実行基盤の振り分け（#22）。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::{StreamExt, stream};
use toboe::runtime::router::RouterRuntime;
use toboe::runtime::{
    AgentSpec, Answer, Backend, Inquiry, Key, Runtime, RuntimeAgent, RuntimeError, RuntimeEvent,
    RuntimeHandle, SessionId, Snapshot, Status, StopMode, StopOutcome,
};

#[derive(Default)]
struct Stub {
    name: &'static str,
    agents: Mutex<Vec<SessionId>>,
    calls: Mutex<Vec<String>>,
    list_fails: Mutex<bool>,
    event: Mutex<Option<RuntimeEvent>>,
}

impl Stub {
    fn new(name: &'static str) -> Arc<Self> {
        Arc::new(Self {
            name,
            ..Self::default()
        })
    }
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    fn note(&self, what: &str) {
        self.calls.lock().unwrap().push(what.to_string());
    }
}

#[async_trait]
impl Runtime for Stub {
    async fn start(&self, spec: &AgentSpec) -> Result<RuntimeHandle, RuntimeError> {
        self.note("start");
        self.agents.lock().unwrap().push(spec.session_id.clone());
        Ok(RuntimeHandle::new(spec.session_id.clone()))
    }
    async fn list(&self) -> Result<Vec<RuntimeAgent>, RuntimeError> {
        if *self.list_fails.lock().unwrap() {
            return Err(RuntimeError::Unavailable(self.name.into()));
        }
        Ok(self
            .agents
            .lock()
            .unwrap()
            .iter()
            .map(|id| RuntimeAgent {
                session_id: id.clone(),
                status: Status::Idle,
                agent: Some(self.name.into()),
                restore_error: None,
            })
            .collect())
    }
    async fn prompt(&self, _: &RuntimeHandle, _: &str) -> Result<(), RuntimeError> {
        self.note("prompt");
        Ok(())
    }
    async fn answer(&self, _: &RuntimeHandle, _: &Inquiry, _: &Answer) -> Result<(), RuntimeError> {
        self.note("answer");
        Ok(())
    }
    async fn send_keys(&self, _: &RuntimeHandle, _: &[Key]) -> Result<(), RuntimeError> {
        self.note("keys");
        Ok(())
    }
    async fn snapshot(&self, _: &RuntimeHandle) -> Result<Snapshot, RuntimeError> {
        self.note("snapshot");
        Ok(Snapshot {
            text: self.name.into(),
            hash: [0; 32],
            options: vec![],
        })
    }
    async fn stop(
        &self,
        _: &RuntimeHandle,
        _: &StopMode,
        _: Duration,
    ) -> Result<StopOutcome, RuntimeError> {
        self.note("stop");
        Ok(StopOutcome::Gone)
    }
    fn events(&self) -> BoxStream<'static, RuntimeEvent> {
        match self.event.lock().unwrap().clone() {
            Some(e) => stream::iter([e]).boxed(),
            None => stream::pending().boxed(),
        }
    }
}

fn spec(id: &SessionId, backend: Backend) -> AgentSpec {
    AgentSpec {
        forward_ports: vec![],
        session_id: id.clone(),
        agent: "x".into(),
        args: vec![],
        cwd: "/tmp".into(),
        env: Default::default(),
        backend,
        roots: vec![],
    }
}

fn h(id: &SessionId) -> RuntimeHandle {
    RuntimeHandle::new(id.clone())
}

#[tokio::test]
async fn sessions_go_to_the_backend_that_started_them() {
    let (herdr, acp) = (Stub::new("herdr"), Stub::new("acp"));
    let r = RouterRuntime::new(herdr.clone(), Some(acp.clone()));
    let (a, b) = (SessionId::generate(), SessionId::generate());
    r.start(&spec(&a, Backend::Herdr)).await.unwrap();
    r.start(&spec(&b, Backend::Acp)).await.unwrap();
    assert_eq!(herdr.calls(), ["start"]);
    assert_eq!(acp.calls(), ["start"]);

    assert_eq!(r.snapshot(&h(&a)).await.unwrap().text, "herdr");
    assert_eq!(r.snapshot(&h(&b)).await.unwrap().text, "acp");
    r.prompt(&h(&b), "x").await.unwrap();
    r.send_keys(&h(&b), &[]).await.unwrap();
    r.stop(&h(&b), &StopMode::Force, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(acp.calls(), ["start", "snapshot", "prompt", "keys", "stop"]);
    assert_eq!(herdr.calls(), ["start", "snapshot"]);
    // 一覧は、両方
    assert_eq!(r.list().await.unwrap().len(), 2);
}

#[tokio::test]
async fn after_a_restart_the_owner_is_found_from_the_acp_host_and_unknown_ids_go_to_herdr() {
    let (herdr, acp) = (Stub::new("herdr"), Stub::new("acp"));
    let (old_acp, old_herdr) = (SessionId::generate(), SessionId::generate());
    acp.agents.lock().unwrap().push(old_acp.clone());
    herdr.agents.lock().unwrap().push(old_herdr.clone());
    // 起動直後の（何も覚えていない）ルーター
    let r = RouterRuntime::new(herdr.clone(), Some(acp.clone()));
    assert_eq!(r.snapshot(&h(&old_acp)).await.unwrap().text, "acp");
    assert_eq!(r.snapshot(&h(&old_herdr)).await.unwrap().text, "herdr");
    assert_eq!(
        r.snapshot(&h(&SessionId::generate())).await.unwrap().text,
        "herdr"
    );
}

#[tokio::test]
async fn without_an_acp_host_the_acp_backend_is_unsupported_and_herdr_is_untouched() {
    let herdr = Stub::new("herdr");
    let r = RouterRuntime::new(herdr.clone(), None);
    let id = SessionId::generate();
    let e = r.start(&spec(&id, Backend::Acp)).await.unwrap_err();
    assert!(matches!(e, RuntimeError::Unsupported(_)), "{e:?}");
    assert!(herdr.calls().is_empty());
    r.start(&spec(&id, Backend::Herdr)).await.unwrap();
    assert_eq!(r.list().await.unwrap().len(), 1);
}

/// 片方が応答しないときは、一覧は失敗する（もう片方のセッションを「終了」と誤って扱わないため）。
#[tokio::test]
async fn an_unreachable_backend_fails_the_whole_list() {
    let (herdr, acp) = (Stub::new("herdr"), Stub::new("acp"));
    let r = RouterRuntime::new(herdr.clone(), Some(acp.clone()));
    r.start(&spec(&SessionId::generate(), Backend::Herdr))
        .await
        .unwrap();
    *acp.list_fails.lock().unwrap() = true;
    assert!(matches!(
        r.list().await.unwrap_err(),
        RuntimeError::Unavailable(_)
    ));
    *acp.list_fails.lock().unwrap() = false;
    *herdr.list_fails.lock().unwrap() = true;
    assert!(r.list().await.is_err());
}

#[tokio::test]
async fn events_from_both_backends_are_merged() {
    let (herdr, acp) = (Stub::new("herdr"), Stub::new("acp"));
    *herdr.event.lock().unwrap() = Some(RuntimeEvent::Resync);
    let gone = SessionId::generate();
    *acp.event.lock().unwrap() = Some(RuntimeEvent::Exited {
        session_id: gone.clone(),
    });
    let r = RouterRuntime::new(herdr, Some(acp));
    let mut got: Vec<RuntimeEvent> = r.events().take(2).collect().await;
    got.sort_by_key(|e| matches!(e, RuntimeEvent::Resync));
    assert_eq!(
        got,
        [
            RuntimeEvent::Exited { session_id: gone },
            RuntimeEvent::Resync
        ]
    );
}
