//! 実行基盤の振り分け（プロファイルの `backend`）。
//!
//! セッションの持ち主（herdr か ACP か）は、起動のときに覚える。toboe が再起動したあとは、覚えていないので、
//! 最初の呼び出しで、ACP のホストの一覧を見て決める（なければ herdr）。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;

use super::{
    AgentSpec, Answer, Backend, Inquiry, Key, Runtime, RuntimeAgent, RuntimeError, RuntimeEvent,
    RuntimeHandle, SessionId, Snapshot, StopMode, StopOutcome,
};

pub struct RouterRuntime {
    herdr: Arc<dyn Runtime>,
    acp: Option<Arc<dyn Runtime>>,
    owner: Mutex<HashMap<SessionId, Backend>>,
}

impl RouterRuntime {
    pub fn new(herdr: Arc<dyn Runtime>, acp: Option<Arc<dyn Runtime>>) -> Arc<Self> {
        Arc::new(Self {
            herdr,
            acp,
            owner: Mutex::new(HashMap::new()),
        })
    }

    fn backend(&self, b: Backend) -> Result<&Arc<dyn Runtime>, RuntimeError> {
        match b {
            Backend::Herdr => Ok(&self.herdr),
            Backend::Acp => self.acp.as_ref().ok_or(RuntimeError::Unsupported(
                "the acp backend is not configured",
            )),
        }
    }

    /// セッションの実行基盤。覚えていなければ、ACP のホストに聞く。
    async fn pick(&self, id: &SessionId) -> Result<&Arc<dyn Runtime>, RuntimeError> {
        let known = self.owner.lock().expect("not poisoned").get(id).copied();
        if let Some(b) = known {
            return self.backend(b);
        }
        if let Some(acp) = &self.acp
            && acp.list().await?.iter().any(|a| a.session_id == *id)
        {
            self.owner
                .lock()
                .expect("not poisoned")
                .insert(id.clone(), Backend::Acp);
            return Ok(acp);
        }
        Ok(&self.herdr)
    }
}

#[async_trait]
impl Runtime for RouterRuntime {
    async fn start(&self, spec: &AgentSpec) -> Result<RuntimeHandle, RuntimeError> {
        let rt = self.backend(spec.backend)?;
        let h = rt.start(spec).await?;
        self.owner
            .lock()
            .expect("not poisoned")
            .insert(spec.session_id.clone(), spec.backend);
        Ok(h)
    }

    async fn list(&self) -> Result<Vec<RuntimeAgent>, RuntimeError> {
        let mut all = self.herdr.list().await?;
        if let Some(acp) = &self.acp {
            let theirs = acp.list().await?;
            let mut owner = self.owner.lock().expect("not poisoned");
            for a in &theirs {
                owner.insert(a.session_id.clone(), Backend::Acp);
            }
            all.extend(theirs);
        }
        Ok(all)
    }

    async fn prompt(&self, h: &RuntimeHandle, text: &str) -> Result<(), RuntimeError> {
        self.pick(&h.session_id).await?.prompt(h, text).await
    }

    async fn answer(
        &self,
        h: &RuntimeHandle,
        inquiry: &Inquiry,
        answer: &Answer,
    ) -> Result<(), RuntimeError> {
        self.pick(&h.session_id)
            .await?
            .answer(h, inquiry, answer)
            .await
    }

    async fn send_keys(&self, h: &RuntimeHandle, keys: &[Key]) -> Result<(), RuntimeError> {
        self.pick(&h.session_id).await?.send_keys(h, keys).await
    }

    async fn snapshot(&self, h: &RuntimeHandle) -> Result<Snapshot, RuntimeError> {
        self.pick(&h.session_id).await?.snapshot(h).await
    }

    async fn stop(
        &self,
        h: &RuntimeHandle,
        mode: &StopMode,
        wait: Duration,
    ) -> Result<StopOutcome, RuntimeError> {
        self.pick(&h.session_id).await?.stop(h, mode, wait).await
    }

    fn events(&self) -> BoxStream<'static, RuntimeEvent> {
        match &self.acp {
            Some(acp) => futures::stream::select(self.herdr.events(), acp.events()).boxed(),
            None => self.herdr.events(),
        }
    }
}
