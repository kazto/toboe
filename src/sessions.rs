//! セッションの登録簿（設計 6.2、6.3）。
//!
//! toboe が起動したセッションを、メモリ上で覚える（再起動をまたぐ永続化は #16）。状態は、問い合わせの
//! たびに実行基盤から取り、ここで覚えているのは、実行基盤が知らない情報（名前、プロファイル、
//! 作成した端末など）と、「終了した」という事実だけ。
//!
//! 終了の判定：覚えているセッションが、実行基盤の一覧から消えていたら `exited` にする。`exec` で
//! 起動しているので、エージェントが終わると pane も消える。`exited` になったセッションは、実行基盤に
//! 同じ `label` が現れても、`exited` のまま。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::runtime::{Runtime, RuntimeAgent, RuntimeError, SessionId, Status};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Local {
    /// 起動の要求中。
    Starting,
    Active,
    Exited,
}

#[derive(Clone, Debug)]
struct Record {
    name: Option<String>,
    profile: String,
    workspace: String,
    created_at: OffsetDateTime,
    created_by: String,
    local: Local,
}

/// API で返すセッション。
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct SessionView {
    pub id: String,
    pub name: Option<String>,
    pub profile: String,
    /// クライアントが指定した相対パス。サーバ内部の絶対パスは返さない。
    pub workspace: String,
    pub status: &'static str,
    pub created_at: String,
    pub created_by: String,
}

pub struct NewSession {
    pub name: Option<String>,
    pub profile: String,
    pub workspace: String,
    pub created_by: String,
}

pub struct Sessions {
    runtime: Arc<dyn Runtime>,
    max_sessions: usize,
    inner: Mutex<HashMap<SessionId, Record>>,
}

/// 上限に達している。
#[derive(Debug)]
pub struct Full;

impl Sessions {
    pub fn new(runtime: Arc<dyn Runtime>, max_sessions: usize) -> Self {
        Self {
            runtime,
            max_sessions,
            inner: Mutex::new(HashMap::new()),
        }
    }

    pub fn runtime(&self) -> &Arc<dyn Runtime> {
        &self.runtime
    }

    /// 起動の枠を確保する。終了していないセッションの数が、上限を超えないようにする。
    pub fn reserve(&self, new: NewSession) -> Result<SessionId, Full> {
        let mut map = self.inner.lock().expect("not poisoned");
        let live = map.values().filter(|r| r.local != Local::Exited).count();
        if live >= self.max_sessions {
            return Err(Full);
        }
        let id = SessionId::generate();
        map.insert(
            id.clone(),
            Record {
                name: new.name,
                profile: new.profile,
                workspace: new.workspace,
                created_at: OffsetDateTime::now_utc(),
                created_by: new.created_by,
                local: Local::Starting,
            },
        );
        Ok(id)
    }

    /// 起動に成功した。
    pub fn activate(&self, id: &SessionId) {
        if let Some(r) = self.inner.lock().expect("not poisoned").get_mut(id) {
            r.local = Local::Active;
        }
    }

    /// 起動に失敗した。枠を返す。
    pub fn release(&self, id: &SessionId) {
        self.inner.lock().expect("not poisoned").remove(id);
    }

    /// 一覧。新しい順。
    pub async fn list(&self) -> Result<Vec<SessionView>, RuntimeError> {
        let agents = self.runtime.list().await?;
        let mut map = self.inner.lock().expect("not poisoned");
        let mut views: Vec<(OffsetDateTime, SessionView)> = map
            .iter_mut()
            .map(|(id, rec)| (rec.created_at, view(id, rec, &agents)))
            .collect();
        views.sort_by_key(|v| std::cmp::Reverse(v.0));
        Ok(views.into_iter().map(|(_, v)| v).collect())
    }

    /// 1 件。toboe が起動していないセッションは、なかったことにする。
    pub async fn get(&self, id: &SessionId) -> Result<Option<SessionView>, RuntimeError> {
        if !self.inner.lock().expect("not poisoned").contains_key(id) {
            return Ok(None);
        }
        let agents = self.runtime.list().await?;
        let mut map = self.inner.lock().expect("not poisoned");
        Ok(map.get_mut(id).map(|rec| view(id, rec, &agents)))
    }
}

fn view(id: &SessionId, rec: &mut Record, agents: &[RuntimeAgent]) -> SessionView {
    let found = agents.iter().find(|a| &a.session_id == id);
    let status = match (rec.local, found) {
        (Local::Exited, _) => Status::Exited,
        (Local::Starting, found) => found.map_or(Status::Starting, |a| a.status),
        (Local::Active, Some(a)) => a.status,
        (Local::Active, None) => {
            // 実行基盤から消えた。エージェントが終わって、pane が閉じた
            rec.local = Local::Exited;
            Status::Exited
        }
    };
    SessionView {
        id: id.to_string(),
        name: rec.name.clone(),
        profile: rec.profile.clone(),
        workspace: rec.workspace.clone(),
        status: status.as_str(),
        created_at: rec
            .created_at
            .format(&Rfc3339)
            .expect("a timestamp formats as rfc3339"),
        created_by: rec.created_by.clone(),
    }
}
