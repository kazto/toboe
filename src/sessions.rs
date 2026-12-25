//! セッションの登録簿（設計 6.2、6.3）。
//!
//! toboe が起動したセッションを覚える。状態は、問い合わせのたびに実行基盤から取り、ここで覚えて
//! いるのは、実行基盤が知らない情報（名前、プロファイル、作成した端末など）と、「終了した」などの
//! 事実だけ。`store` があれば、SQLite にも書く（設計 6.3）。起動の**前に**書くので、落ちても、
//! 「記録はあるが pane がない」（`lost`）になり、「pane はあるが誰のものか分からない」にはならない。
//!
//! 再起動したときは、保存した記録を `Restored` として読み込み、最初に実行基盤の一覧と突き合わせた
//! ときに、状態を決める（実行基盤がまだ答えないうちに、`lost` と決めつけない）。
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

use crate::events::EventHub;
use crate::inquiries::{ANSWER_GRACE, InquiryRec, InquiryStatus, InquiryView, KEEP_CLOSED};
use crate::runtime::net_session::NetSession;
use crate::runtime::{
    Key, Runtime, RuntimeAgent, RuntimeError, RuntimeHandle, SessionId, Status, StopMode,
    StopOutcome,
};
use crate::store::{Store, StoreError, StoredSession, StoredState};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Local {
    /// 起動の要求中。
    Starting,
    Active,
    /// 停止中。`exited` と確認できるまで、この状態のまま。
    Stopping,
    Exited,
    /// 実行基盤にも、pane が見つからない（または、エージェントが戻っていない）。
    Lost,
    /// 保存した記録から読み込んだだけで、実行基盤とまだ突き合わせていない。
    Restored(StoredState),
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
    store: Option<Arc<Store>>,
    hub: Arc<EventHub>,
    /// セッションごとの問い合わせ（メモリ上だけ）。
    inquiries: Mutex<HashMap<SessionId, Vec<InquiryRec>>>,
    /// セッションごとの、問い合わせの検出と回答を直列にするロック。
    locks: Mutex<HashMap<SessionId, Arc<tokio::sync::Mutex<()>>>>,
    /// セッションごとのネットワークのプロキシ（#43）。セッションが終わったら、捨てる（プロキシを止め、ソケットを消す）。
    nets: Mutex<HashMap<SessionId, NetSession>>,
}

/// `answer` の失敗。
#[derive(Debug)]
pub enum AnswerError {
    NotFound,
    /// `open` ではない（もう回答された、または `stale`）。
    NotOpen,
    /// 送る直前に、画面が変わっていた。
    Stale,
    /// 選択肢に、その ID がない。
    InvalidOption,
    /// 選択肢の種類（`kind`）が、プロファイルで許可されていない。
    OptionNotAllowed,
    Runtime(RuntimeError),
}

/// 回答の中身。
#[derive(Debug)]
pub enum Reply {
    /// キー入力（画面を読む実行基盤）。呼び出し側が、許可したキーかを確かめておく。
    Keys(Vec<Key>),
    /// 選択肢での回答（ACP）。`allowed_kinds` にない種類は、断る。
    Option {
        id: String,
        allowed_kinds: Vec<String>,
    },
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
    /// 記録を書けなかった。起動の前に書けなければ、起動しない。
    Storage,
}

impl Sessions {
    pub fn new(runtime: Arc<dyn Runtime>, max_sessions: usize) -> Self {
        Self {
            runtime,
            max_sessions,
            inner: Mutex::new(HashMap::new()),
            store: None,
            hub: Arc::new(EventHub::new(1000)),
            inquiries: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
            nets: Mutex::new(HashMap::new()),
        }
    }

    /// セッションごとのイベントの保持数（`limits.event_buffer`）。登録簿を共有する前に呼ぶ。
    pub fn with_event_buffer(mut self, cap: usize) -> Self {
        self.hub = Arc::new(EventHub::new(cap));
        self
    }

    pub fn hub(&self) -> &Arc<EventHub> {
        &self.hub
    }

    /// 保存先つき。保存してある記録を読み込む（実行基盤との突き合わせは、最初の問い合わせで行う）。
    pub fn with_store(
        runtime: Arc<dyn Runtime>,
        max_sessions: usize,
        store: Arc<Store>,
    ) -> Result<Self, crate::store::StoreError> {
        let mut map = HashMap::new();
        for s in store.load_all()? {
            let (Some(id), Ok(created_at)) = (
                SessionId::parse(&s.id),
                OffsetDateTime::parse(&s.created_at, &Rfc3339),
            ) else {
                tracing::warn!(session = %s.id, "skipping a stored session that cannot be read");
                continue;
            };
            map.insert(
                id,
                Record {
                    name: s.name,
                    profile: s.profile,
                    workspace: s.workspace,
                    created_at,
                    created_by: s.created_by,
                    local: match s.state {
                        StoredState::Exited => Local::Exited,
                        StoredState::Lost => Local::Lost,
                        other => Local::Restored(other),
                    },
                    stop_in_flight: false,
                    stop_failed: s.stop_failed,
                },
            );
        }
        tracing::info!(sessions = map.len(), "restored sessions from the database");
        Ok(Self {
            runtime,
            max_sessions,
            inner: Mutex::new(map),
            store: Some(store),
            hub: Arc::new(EventHub::new(1000)),
            inquiries: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
            nets: Mutex::new(HashMap::new()),
        })
    }

    /// 終了してから `retention` を過ぎたセッションの記録を消す（設計 6.6）。消した数を返す。
    /// `now` は、テストで時刻を動かすため。
    pub fn purge_exited(&self, now: OffsetDateTime, retention: Duration) -> usize {
        let Some(store) = &self.store else {
            return 0;
        };
        let ids = match store.purge_exited(now - retention) {
            Ok(ids) => ids,
            Err(e) => {
                tracing::error!(error = %e, "cannot purge expired session records");
                return 0;
            }
        };
        let mut map = self.inner.lock().expect("not poisoned");
        for id in &ids {
            if let Some(sid) = SessionId::parse(id)
                && map
                    .get(&sid)
                    .is_some_and(|r| matches!(r.local, Local::Exited))
            {
                map.remove(&sid);
                // 問い合わせ、ロック、イベントのバッファ（閉じた印）も、忘れる
                self.inquiries.lock().expect("not poisoned").remove(&sid);
                self.locks.lock().expect("not poisoned").remove(&sid);
                self.end_net(&sid);
                self.hub.forget(&sid);
            }
        }
        if !ids.is_empty() {
            tracing::info!(count = ids.len(), "purged expired session records");
        }
        ids.len()
    }

    /// 起動時と、1 時間おきに、期限を過ぎた記録を消す。
    pub fn spawn_retention(self: &Arc<Self>, retention: Duration) -> tokio::task::JoinHandle<()> {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(3600));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await; // 最初の 1 回は、すぐ
                this.purge_exited(OffsetDateTime::now_utc(), retention);
            }
        })
    }

    /// 状態の変化を保存する。失敗は、ログに残して続ける（起動の前の記録だけは、失敗したら進まない）。
    fn save(&self, id: &SessionId, rec: &Record) {
        if let Some(store) = &self.store
            && let Err(e) = store.set_state(id.as_str(), stored_state(rec.local), rec.stop_failed)
        {
            tracing::error!(session = %id, error = %e, "cannot save the session state");
        }
    }

    pub fn runtime(&self) -> &Arc<dyn Runtime> {
        &self.runtime
    }

    /// 起動の枠を確保する。終了していないセッションの数が、上限を超えないようにする。
    pub fn reserve(&self, new: NewSession) -> Result<SessionId, Full> {
        let mut map = self.inner.lock().expect("not poisoned");
        let live = map.values().filter(|r| counts_toward_limit(r)).count();
        if live >= self.max_sessions {
            return Err(Full::Global);
        }
        if let Some(max) = new.profile_max {
            let same = map
                .values()
                .filter(|r| counts_toward_limit(r) && r.profile == new.profile)
                .count();
            if same >= max {
                return Err(Full::Profile);
            }
        }
        let id = SessionId::generate();
        let rec = Record {
            name: new.name,
            profile: new.profile,
            workspace: new.workspace,
            created_at: OffsetDateTime::now_utc(),
            created_by: new.created_by,
            local: Local::Starting,
            stop_in_flight: false,
            stop_failed: false,
        };
        // 起動の前に、記録を書く
        if let Some(store) = &self.store {
            let stored = StoredSession {
                id: id.to_string(),
                name: rec.name.clone(),
                profile: rec.profile.clone(),
                workspace: rec.workspace.clone(),
                created_by: rec.created_by.clone(),
                created_at: rec
                    .created_at
                    .format(&Rfc3339)
                    .expect("a timestamp formats as rfc3339"),
                state: StoredState::Starting,
                stop_failed: false,
            };
            if let Err(e) = store.insert(&stored) {
                tracing::error!(error = %e, "cannot record the session before starting it");
                return Err(Full::Storage);
            }
        }
        map.insert(id.clone(), rec);
        self.hub
            .announce_status(&id, Status::Starting.as_str(), false);
        Ok(id)
    }

    /// 状態の変化を、実行基盤のイベントと、一定間隔の確認で拾って、購読者に知らせる。
    /// 状態は、問い合わせのたびに更新されるが、誰も問い合わせなくても、SSE の接続には届ける。
    pub fn spawn_monitor(self: &Arc<Self>, interval: Duration) -> tokio::task::JoinHandle<()> {
        use futures::StreamExt;
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let mut events = this.runtime.events();
            let mut tick = tokio::time::interval(interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    ev = events.next() => {
                        if ev.is_none() {
                            // 実行基盤のイベントが止まった。確認だけで続ける
                            events = futures::stream::pending().boxed();
                        }
                    }
                    _ = tick.tick() => {}
                }
                // 取りこぼし（`Resync`）も、ここで状態を取り直して埋める
                if let Ok(views) = this.list().await {
                    // `blocked` の間は、画面を見て、問い合わせを作り、次の許可要求への移りを拾う
                    for v in views
                        .iter()
                        .filter(|v| v.status == Status::Blocked.as_str())
                    {
                        if let Some(id) = SessionId::parse(&v.id) {
                            let lock = this.lock_for(&id);
                            let _guard = lock.lock().await;
                            this.apply_inquiries(&id, true).await;
                        }
                    }
                }
            }
        })
    }

    /// セッションのプロキシを預ける（セッションが終わるまで、動かし続ける）。
    ///
    /// ディレクトリ名を記録できなければ、預けずに失敗する（プロキシは捨てられ、ディレクトリも消える）。
    /// 記録のないまま動かすと、次の toboe の起動で、そのディレクトリが消され、外へ出られなくなるため。
    /// 呼んだ側は、`release` して起動をやめる。
    pub fn attach_net(&self, id: &SessionId, net: NetSession) -> Result<(), StoreError> {
        // toboe を再起動したあと、同じディレクトリでプロキシを作り直せるよう、名前を記録する
        if let Some(store) = &self.store
            && let Err(e) = store.set_net_dir(id.as_str(), &net.name())
        {
            tracing::error!(session = %id, error = %e, "cannot record the network proxy directory");
            return Err(e);
        }
        self.nets
            .lock()
            .expect("not poisoned")
            .insert(id.clone(), net);
        Ok(())
    }

    /// 起動のとき：前の実行のプロキシのディレクトリを片付け、生きているセッションのプロキシを、同じディレクトリで作り直す
    /// （サンドボックスは、ディレクトリの inode を bind しているので、ディレクトリは消さない）。
    /// 対応するセッションがないディレクトリだけを消す。作り直せなかった数は、警告に出す。tokio のランタイムの中で呼ぶ。
    ///
    /// 転送するポート（#69）は、`forward_ports`（プロファイルの名前から引く）が返す、**今の設定**に従う。
    /// 設定から外したポートは、動いているセッションからも、使えなくなる。
    pub fn restore_nets(
        &self,
        base: &std::path::Path,
        forward_ports: impl Fn(&str) -> Vec<u16>,
    ) -> (usize, usize) {
        let live = match &self.store {
            Some(s) => s.live_net_dirs().unwrap_or_else(|e| {
                tracing::error!(error = %e, "cannot read the network proxy directories");
                Vec::new()
            }),
            None => Vec::new(),
        };
        let keep: std::collections::HashSet<String> = live.iter().map(|(_, n)| n.clone()).collect();
        let removed = crate::runtime::net_session::remove_stale(base, &keep);
        let mut resumed = 0;
        for (id, name) in live {
            let Some(sid) = SessionId::parse(&id) else {
                continue;
            };
            let profile = self
                .inner
                .lock()
                .expect("not poisoned")
                .get(&sid)
                .map(|r| r.profile.clone());
            let cfg = crate::runtime::net_proxy::ProxyConfig {
                forward_ports: profile.map(|p| forward_ports(&p)).unwrap_or_default(),
                ..Default::default()
            };
            match NetSession::resume(base, &name, cfg) {
                Ok(net) => {
                    self.nets.lock().expect("not poisoned").insert(sid, net);
                    resumed += 1;
                }
                Err(e) => tracing::warn!(
                    session = %id,
                    error = %e,
                    "cannot resume the network proxy of a session; it has no network"
                ),
            }
        }
        (resumed, removed)
    }

    /// セッションのプロキシを止めて、ソケットを消す。
    fn end_net(&self, id: &SessionId) {
        // `Drop` が、ファイルを消す。ロックの外で
        let net = self.nets.lock().expect("not poisoned").remove(id);
        drop(net);
    }

    /// 起動に成功した。
    pub fn activate(&self, id: &SessionId) {
        if let Some(r) = self.inner.lock().expect("not poisoned").get_mut(id) {
            r.local = Local::Active;
            self.save(id, r);
        }
    }

    /// 起動に失敗した。枠を返す。
    pub fn release(&self, id: &SessionId) {
        self.inner.lock().expect("not poisoned").remove(id);
        self.end_net(id);
        if let Some(store) = &self.store
            && let Err(e) = store.delete(id.as_str())
        {
            tracing::error!(session = %id, error = %e, "cannot remove the record of a failed start");
        }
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
            // 見失ったセッションも、止められる（残っている pane を閉じ、`exited` にして片付ける）
            Local::Active | Local::Stopping | Local::Lost | Local::Restored(_) => {
                rec.local = Local::Stopping;
                rec.stop_in_flight = true;
                rec.stop_failed = false;
                self.save(id, rec);
                self.hub
                    .announce_status(id, Status::Stopping.as_str(), false);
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
            self.save(id, rec);
            if gone {
                // 終了したセッションの問い合わせは、すぐに解放する（設計 6.6）。次に状態を取り直す
                // のを待たない
                self.close_open_inquiries(id);
                self.inquiries.lock().expect("not poisoned").remove(id);
                self.locks.lock().expect("not poisoned").remove(id);
                self.end_net(id);
                self.hub.announce_status(id, Status::Exited.as_str(), false);
            } else {
                self.hub
                    .announce_status(id, Status::Stopping.as_str(), true);
            }
        }
    }

    /// 一覧。新しい順。
    pub async fn list(&self) -> Result<Vec<SessionView>, RuntimeError> {
        let agents = self.runtime.list().await?;
        let mut map = self.inner.lock().expect("not poisoned");
        let mut views: Vec<(OffsetDateTime, SessionView)> = map
            .iter_mut()
            .map(|(id, rec)| (rec.created_at, self.refresh(id, rec, &agents)))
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
        Ok(map.get_mut(id).map(|rec| self.refresh(id, rec, &agents)))
    }

    fn lock_for(&self, id: &SessionId) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(
            self.locks
                .lock()
                .expect("not poisoned")
                .entry(id.clone())
                .or_default(),
        )
    }

    /// `open` の問い合わせを、すべて `stale` にして、知らせる。
    fn close_open_inquiries(&self, id: &SessionId) {
        let mut map = self.inquiries.lock().expect("not poisoned");
        if let Some(list) = map.get_mut(id) {
            for q in list.iter_mut().filter(|q| q.status == InquiryStatus::Open) {
                q.status = InquiryStatus::Stale;
                self.announce_closed(id, q);
            }
        }
    }

    fn announce_closed(&self, id: &SessionId, q: &InquiryRec) {
        self.hub.publish(
            id,
            "inquiry_closed",
            serde_json::json!({
                "session_id": id.as_str(),
                "inquiry_id": q.id,
                "status": q.status.as_str(),
            })
            .to_string(),
        );
    }

    /// 新しい問い合わせを作って、知らせる。古い終わったものは、捨てる。
    fn open_inquiry(
        &self,
        id: &SessionId,
        screen: String,
        hash: [u8; 32],
        options: Vec<crate::runtime::ChoiceOption>,
    ) {
        let rec = InquiryRec::new(screen, hash, options);
        let mut map = self.inquiries.lock().expect("not poisoned");
        let list = map.entry(id.clone()).or_default();
        self.hub.publish(
            id,
            "inquiry",
            serde_json::json!({
                "session_id": id.as_str(),
                "inquiry_id": rec.id,
                "screen": rec.screen,
                "screen_hash": crate::inquiries::hex(&rec.hash),
                "options": rec.options,
            })
            .to_string(),
        );
        list.push(rec);
        let closed = list
            .iter()
            .filter(|q| q.status != InquiryStatus::Open)
            .count();
        if closed > KEEP_CLOSED {
            let mut drop_n = closed - KEEP_CLOSED;
            list.retain(|q| {
                if q.status != InquiryStatus::Open && drop_n > 0 {
                    drop_n -= 1;
                    false
                } else {
                    true
                }
            });
        }
    }

    /// 問い合わせを、今の画面に合わせる。`blocked` でなければ、閉じる。セッションのロックを持って呼ぶ。
    ///
    /// - `open` がなければ、今の画面で作る
    /// - `open` があって、画面が変わっていれば、`stale` にして、新しく作る（次の許可要求に移った）
    async fn apply_inquiries(&self, id: &SessionId, blocked: bool) {
        if !blocked {
            self.close_open_inquiries(id);
            return;
        }
        let handle = RuntimeHandle::new(id.clone());
        // 取れなければ、次の機会に（作りも閉じもしない）
        let Ok(snap) = self.runtime.snapshot(&handle).await else {
            return;
        };
        let current = self
            .inquiries
            .lock()
            .expect("not poisoned")
            .get(id)
            .and_then(|l| {
                l.iter()
                    .find(|q| q.status == InquiryStatus::Open)
                    .map(|q| q.hash)
            });
        match current {
            Some(h) if h == snap.hash => {}
            Some(_) => {
                self.close_open_inquiries(id);
                self.open_inquiry(id, snap.text, snap.hash, snap.options);
            }
            None => {
                // 回答した直後は、同じ画面から作り直さない（エージェントが動き出すのを待つ）
                let just_answered = self
                    .inquiries
                    .lock()
                    .expect("not poisoned")
                    .get(id)
                    .is_some_and(|l| {
                        l.iter().any(|q| {
                            q.status == InquiryStatus::Answered
                                && q.hash == snap.hash
                                && q.answered_at.is_some_and(|t| t.elapsed() < ANSWER_GRACE)
                        })
                    });
                if !just_answered {
                    self.open_inquiry(id, snap.text, snap.hash, snap.options);
                }
            }
        }
    }

    /// 状態を最新にして、問い合わせを今の画面に合わせる。
    async fn sync_inquiries(&self, id: &SessionId) -> Result<(), RuntimeError> {
        let lock = self.lock_for(id);
        let _guard = lock.lock().await;
        self.sync_locked(id).await
    }

    async fn sync_locked(&self, id: &SessionId) -> Result<(), RuntimeError> {
        let Some(v) = self.get(id).await? else {
            return Ok(());
        };
        self.apply_inquiries(id, v.status == Status::Blocked.as_str())
            .await;
        Ok(())
    }

    /// 未回答（`open`）の問い合わせ。
    pub async fn open_inquiries(&self, id: &SessionId) -> Result<Vec<InquiryView>, RuntimeError> {
        self.sync_inquiries(id).await?;
        Ok(self
            .inquiries
            .lock()
            .expect("not poisoned")
            .get(id)
            .map(|l| {
                l.iter()
                    .filter(|q| q.status == InquiryStatus::Open)
                    .map(InquiryRec::view)
                    .collect()
            })
            .unwrap_or_default())
    }

    /// 問い合わせに回答する。`keys` が、プロファイルで許可したものかは、呼び出し側が確かめておく。
    pub async fn answer(
        &self,
        id: &SessionId,
        inquiry_id: &str,
        reply: Reply,
    ) -> Result<(), AnswerError> {
        let lock = self.lock_for(id);
        // 同じセッションへの回答は、1 つずつ。2 台から同時に答えても、送られるのは 1 つだけ
        let _guard = lock.lock().await;
        self.sync_locked(id).await.map_err(AnswerError::Runtime)?;

        let hash = {
            let mut map = self.inquiries.lock().expect("not poisoned");
            let q = map
                .get_mut(id)
                .and_then(|l| l.iter_mut().find(|q| q.id == inquiry_id))
                .ok_or(AnswerError::NotFound)?;
            if q.status != InquiryStatus::Open {
                return Err(AnswerError::NotOpen);
            }
            // 選択肢での回答は、状態を変える前に、ID と種類を確かめる
            if let Reply::Option {
                id: opt,
                allowed_kinds,
            } = &reply
            {
                let found = q
                    .options
                    .iter()
                    .find(|o| o.id == *opt)
                    .ok_or(AnswerError::InvalidOption)?;
                if !allowed_kinds.contains(&found.kind) {
                    return Err(AnswerError::OptionNotAllowed);
                }
            }
            // 先に `answered` にする（compare-and-set）。送るのは、そのあと
            q.status = InquiryStatus::Answered;
            q.answered_at = Some(std::time::Instant::now());
            q.hash
        };
        let answer = match reply {
            Reply::Keys(keys) => crate::runtime::Answer::Keys(keys),
            Reply::Option { id, .. } => crate::runtime::Answer::OptionId(id),
        };
        let inquiry = crate::runtime::Inquiry {
            id: inquiry_id.to_string(),
            screen_hash: hash,
        };
        let handle = RuntimeHandle::new(id.clone());
        let result = self.runtime.answer(&handle, &inquiry, &answer).await;
        let mut map = self.inquiries.lock().expect("not poisoned");
        let q = map
            .get_mut(id)
            .and_then(|l| l.iter_mut().find(|q| q.id == inquiry_id));
        match result {
            Ok(()) => {
                if let Some(q) = q {
                    self.announce_closed(id, q);
                }
                Ok(())
            }
            // 送る直前に、画面が変わっていた。キーは送っていない
            Err(RuntimeError::InquiryStale) => {
                if let Some(q) = q {
                    q.status = InquiryStatus::Stale;
                    self.announce_closed(id, q);
                }
                Err(AnswerError::Stale)
            }
            // 送れなかった。もう一度、回答できる
            Err(e) => {
                if let Some(q) = q {
                    q.status = InquiryStatus::Open;
                }
                Err(AnswerError::Runtime(e))
            }
        }
    }

    /// 実行基盤の一覧から状態を決め、記録が変わっていたら保存する。
    fn refresh(&self, id: &SessionId, rec: &mut Record, agents: &[RuntimeAgent]) -> SessionView {
        let before = (rec.local, rec.stop_failed);
        let v = view(id, rec, agents);
        if (rec.local, rec.stop_failed) != before {
            self.save(id, rec);
        }
        // `blocked` を抜けたら、問い合わせはすべて `stale`。状態の通知より先に出す
        if v.status != Status::Blocked.as_str() {
            self.close_open_inquiries(id);
        }
        if v.status == Status::Exited.as_str() {
            // 終了したセッションの問い合わせは、すぐに解放する（設計 6.6）
            self.inquiries.lock().expect("not poisoned").remove(id);
            self.locks.lock().expect("not poisoned").remove(id);
        }
        // 終わったセッション、見失ったセッション（pane がない）に、プロキシは要らない
        if v.status == Status::Exited.as_str() || v.status == Status::Lost.as_str() {
            self.end_net(id);
        }
        self.hub
            .announce_status(id, v.status, v.stop_error.is_some());
        v
    }
}

/// 枠を占めるか。終了したものと、見失ったもの（pane がない）は、占めない。
fn counts_toward_limit(r: &Record) -> bool {
    !matches!(r.local, Local::Exited | Local::Lost)
}

fn stored_state(l: Local) -> StoredState {
    match l {
        Local::Starting => StoredState::Starting,
        Local::Active => StoredState::Active,
        Local::Stopping => StoredState::Stopping,
        Local::Exited => StoredState::Exited,
        Local::Lost => StoredState::Lost,
        // まだ突き合わせていない。前に保存した状態のままにする
        Local::Restored(prev) => prev,
    }
}

fn view(id: &SessionId, rec: &mut Record, agents: &[RuntimeAgent]) -> SessionView {
    let found = agents.iter().find(|a| &a.session_id == id);
    // pane はあるが、エージェントが動いていない。マシンの再起動で復元された pane（`label` は残るが、
    // プロセスは戻らない）か、復元に失敗した pane。`exec` で起動しているので、エージェントが
    // 終わった pane は閉じるため、通常はここに来ない
    let dead_pane = found.is_some_and(|a| a.agent.is_none() || a.restore_error.is_some());
    let status = match (rec.local, found) {
        (Local::Exited, _) => Status::Exited,
        (Local::Lost, _) => Status::Lost,
        (Local::Restored(prev), found) => match found {
            // 見つからない：toboe か herdr が止まっている間に、なくなった
            None => {
                rec.local = Local::Lost;
                Status::Lost
            }
            Some(_) if dead_pane => Status::Lost,
            Some(a) => {
                if prev == StoredState::Stopping {
                    // 停止の途中で toboe が止まった。手順は動いていないので、もう一度 `DELETE` できる
                    rec.local = Local::Stopping;
                    Status::Stopping
                } else {
                    rec.local = Local::Active;
                    a.status
                }
            }
        },
        (Local::Active, Some(_)) if dead_pane => Status::Lost,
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

impl Drop for Sessions {
    /// toboe の終了：生きているセッションのプロキシのディレクトリは、残す（次の起動で、同じディレクトリに作り直す）。
    fn drop(&mut self) {
        if let Ok(mut nets) = self.nets.lock() {
            for net in nets.values_mut() {
                net.persist();
            }
        }
    }
}
