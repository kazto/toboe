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
use std::time::Duration;

use serde::Serialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::runtime::{
    Key, Runtime, RuntimeAgent, RuntimeError, RuntimeHandle, SessionId, Status, StopMode,
    StopOutcome,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Local {
    /// 起動の要求中。
    Starting,
    Active,
    /// 停止中。`exited` と確認できるまで、この状態のまま。
    Stopping,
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
    /// 停止の手順が動いている。
    stop_in_flight: bool,
    /// 停止の手順が、終了を確認できずに終わった。
    stop_failed: bool,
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
    /// 停止したのに、終了を確認できなかった。もう一度 `DELETE` できる。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_error: Option<&'static str>,
}

pub struct NewSession {
    pub name: Option<String>,
    pub profile: String,
    pub workspace: String,
    pub created_by: String,
    /// このプロファイルで、同時に動かせる数。
    pub profile_max: Option<usize>,
}

pub struct Sessions {
    runtime: Arc<dyn Runtime>,
    max_sessions: usize,
    inner: Mutex<HashMap<SessionId, Record>>,
}

/// `begin_stop` の結果。
#[derive(Debug, PartialEq, Eq)]
pub enum StopStart {
    NotFound,
    /// すでに終了している。
    Exited,
    /// 起動の途中。
    Starting,
    /// 手順を始めた。呼び出し側が `run_stop` を動かす。
    Started,
    /// 手順がすでに動いている。
    InFlight,
}

/// 上限に達している。
#[derive(Debug, PartialEq, Eq)]
pub enum Full {
    /// 全体の上限（`limits.max_sessions`）。
    Global,
    /// プロファイルごとの上限。
    Profile,
}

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
            return Err(Full::Global);
        }
        if let Some(max) = new.profile_max {
            let same = map
                .values()
                .filter(|r| r.local != Local::Exited && r.profile == new.profile)
                .count();
            if same >= max {
                return Err(Full::Profile);
            }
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
                stop_in_flight: false,
                stop_failed: false,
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

    /// 停止を始める。`stopping` にして、手順が動いていることを記録する（設計 6.5 の 1）。
    pub fn begin_stop(&self, id: &SessionId) -> StopStart {
        let mut map = self.inner.lock().expect("not poisoned");
        let Some(rec) = map.get_mut(id) else {
            return StopStart::NotFound;
        };
        match rec.local {
            Local::Exited => StopStart::Exited,
            // 手順が動いているなら、もう一つは始めない（`DELETE` を繰り返しても、同じ結果になる）
            Local::Stopping if rec.stop_in_flight => StopStart::InFlight,
            Local::Starting => StopStart::Starting,
            Local::Active | Local::Stopping => {
                rec.local = Local::Stopping;
                rec.stop_in_flight = true;
                rec.stop_failed = false;
                StopStart::Started
            }
        }
    }

    /// 停止の手順（設計 6.5 の 2〜5）。`begin_stop` が `Started` を返したときだけ呼ぶ。
    ///
    /// 1. 正常終了を求めるキーを送り、`grace` の間、pane がなくなるのを待つ
    /// 2. なくならなければ、pane を閉じて、`confirm` の間待つ
    /// 3. なくなったと**確認できたら**`exited` にする。確認できなければ、`stopping` のまま残す
    pub async fn run_stop(
        &self,
        id: &SessionId,
        keys: Vec<Key>,
        grace: Duration,
        confirm: Duration,
    ) {
        let handle = RuntimeHandle::new(id.clone());
        let graceful = self
            .runtime
            .stop(&handle, &StopMode::Graceful { keys }, grace)
            .await;
        let gone = match graceful {
            Ok(StopOutcome::Gone) => true,
            other => {
                if let Err(e) = other {
                    tracing::warn!(session = %id, error = %e, "graceful stop failed; closing the pane");
                }
                matches!(
                    self.runtime.stop(&handle, &StopMode::Force, confirm).await,
                    Ok(StopOutcome::Gone)
                )
            }
        };
        let mut map = self.inner.lock().expect("not poisoned");
        if let Some(rec) = map.get_mut(id) {
            rec.stop_in_flight = false;
            if gone {
                rec.local = Local::Exited;
                tracing::info!(session = %id, "session stopped");
            } else {
                // `exited` とは記録しない
                rec.stop_failed = true;
                tracing::error!(session = %id, "could not confirm that the session ended; it stays in `stopping`");
            }
        }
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
        // 停止の手順が動いている間は、手順が決める。終わっても確認できなかったあとで、pane が
        // なくなっていたら、そこで初めて終了と分かる
        (Local::Stopping, found) => {
            if !rec.stop_in_flight && found.is_none() {
                rec.local = Local::Exited;
                Status::Exited
            } else {
                Status::Stopping
            }
        }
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
        stop_error: (rec.local == Local::Stopping && rec.stop_failed)
            .then_some("could not confirm that the session ended"),
    }
}
