//! 実行基盤の抽象化（設計 4.1）。
//!
//! gateway はエージェントのプロセスを持たず、実行基盤（初期実装は herdr）に任せる。別の実行基盤
//! （ACP など）を足しても API が変わらないよう、状態やイベントは、ここで定義した toboe 独自の型で
//! 表す。実行基盤固有の値（herdr の `agent_status` や `pane_id`）は、この層の外に出さない。

pub mod herdr;
pub mod net_proxy;
pub mod net_session;
pub mod router;
pub mod sandbox;
pub mod shell;

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;

/// セッション ID（`ses_` で始まる）。実行基盤の pane の `label` に書き込み、再起動後の
/// 結び付けに使う（設計 6.3）。実行基盤の識別子（`pane_id` など）は、永続的な識別子にしない。
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionId(String);

impl SessionId {
    const PREFIX: &'static str = "ses_";

    /// 新しい ID を作る（時刻順に並ぶ UUID v7 の 16 進）。
    pub fn generate() -> Self {
        Self(format!("{}{}", Self::PREFIX, uuid::Uuid::now_v7().simple()))
    }

    /// 文字列から作る。`ses_` で始まり、あとは英小文字と数字の 8〜64 文字。
    pub fn parse(s: &str) -> Option<Self> {
        let rest = s.strip_prefix(Self::PREFIX)?;
        let ok = (8..=64).contains(&rest.len())
            && rest
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
        ok.then(|| Self(s.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// キー入力。実行基盤の表記をそのまま使う（herdr なら `enter`、`ctrl+c`、`y` など）。
/// 一覧は公開されていないため、形だけを検証し、未対応のキーは実行基盤が拒否する。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Key(String);

impl Key {
    pub fn parse(s: &str) -> Option<Self> {
        let ok = !s.is_empty() && s.chars().count() <= 32 && !s.chars().any(char::is_control);
        ok.then(|| Self(s.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// どの実行基盤で動かすか（プロファイルの `backend`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Backend {
    /// herdr の pane（端末の画面を読む）。
    #[default]
    Herdr,
    /// ACP のアダプタ（`toboe acp-host` が子として持つ。設計 7 章）。
    Acp,
}

/// エージェントを起動する指定。サーバ側のプロファイルから作る（クライアントの入力は混ぜない）。
#[derive(Clone, Debug)]
pub struct AgentSpec {
    pub session_id: SessionId,
    /// 起動するエージェント（`claude` など）。`[A-Za-z0-9_-]` のみ。
    pub agent: String,
    /// 起動引数（プロファイルから決める）。
    pub args: Vec<String>,
    /// 作業ディレクトリ（検証済みのワークスペース）。
    pub cwd: PathBuf,
    /// 環境変数（プロファイルから決める）。
    pub env: BTreeMap<String, String>,
    /// 実行基盤。`Acp` のときは、`agent` が実行ファイル（絶対パス）、`args` がその引数。
    pub backend: Backend,
    /// プロファイルの `workspace_roots`。`Acp` のホストが、アダプタを `bwrap` で包むときに使う（ほかのルートを見せない）。
    pub roots: Vec<PathBuf>,
    /// 許可したホストのポート（#69）。`Acp` のホストが、転送を用意するときに使う。
    pub forward_ports: Vec<u16>,
}

/// 起動したセッションを指す。実行基盤の識別子は持たず、セッション ID で引く。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeHandle {
    pub session_id: SessionId,
}

impl RuntimeHandle {
    pub fn new(session_id: SessionId) -> Self {
        Self { session_id }
    }
}

/// セッションの状態（設計 6.2）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Status {
    /// 起動要求を送り、エージェントの検知を待っている。
    Starting,
    Working,
    /// 指示を待っている（herdr の `idle` と `done`）。
    Idle,
    /// 問い合わせへの回答を待っている。
    Blocked,
    Unknown,
    /// 終了処理中（toboe が停止を始めた）。
    Stopping,
    /// プロセスも pane もない。
    Exited,
    /// 記録はあるが、実行基盤に見つからない。
    Lost,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Working => "working",
            Self::Idle => "idle",
            Self::Blocked => "blocked",
            Self::Unknown => "unknown",
            Self::Stopping => "stopping",
            Self::Exited => "exited",
            Self::Lost => "lost",
        }
    }
}

/// 実行基盤が把握しているセッション（起動時の突き合わせ用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeAgent {
    pub session_id: SessionId,
    pub status: Status,
    /// 検知されているエージェント。`None` なら、エージェントが動いていない（シェルに戻った、
    /// 再開に失敗した、など）。
    pub agent: Option<String>,
    /// 復元に失敗した場合の理由。
    pub restore_error: Option<String>,
}

/// 画面のスナップショット。`hash` は、問い合わせへの回答の直前に、画面が変わっていないかを
/// 確かめるのに使う（設計 6.4）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub text: String,
    pub hash: [u8; 32],
    /// 構造化された選択肢（ACP の許可要求）。画面を読む実行基盤では、空。
    pub options: Vec<ChoiceOption>,
}

/// 問い合わせの選択肢（ACP の `options`）。回答は `option_id` で行う。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ChoiceOption {
    pub id: String,
    pub name: String,
    /// `allow_once`、`allow_always`、`reject_once`、`reject_always`。
    pub kind: String,
}

/// 問い合わせ。回答の直前に、画面が `screen_hash` のままかを確かめる。
#[derive(Clone, Debug)]
pub struct Inquiry {
    pub id: String,
    pub screen_hash: [u8; 32],
}

#[derive(Clone, Debug)]
pub enum Answer {
    Keys(Vec<Key>),
    /// 選択肢 ID での回答（ACP 用。herdr は未対応）。
    OptionId(String),
}

#[derive(Clone, Debug)]
pub enum StopMode {
    /// エージェントに、正常終了を求めるキーを送る。
    Graceful { keys: Vec<Key> },
    /// pane を閉じる。
    Force,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopOutcome {
    /// 指定の時間内に、pane がなくなった。
    Gone,
    /// 指定の時間内に、なくならなかった。
    StillPresent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeEvent {
    /// セッションの状態が変わった（新しく見つかった場合も含む）。
    Status {
        session_id: SessionId,
        status: Status,
        agent: Option<String>,
    },
    /// セッションの pane がなくなった。
    Exited { session_id: SessionId },
    /// 取りこぼしがあったかもしれない。購読者は `list()` で状態を取り直すこと。
    Resync,
}

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("the runtime is unavailable: {0}")]
    Unavailable(String),
    #[error("unsupported runtime protocol {found} (expected {expected})")]
    UnsupportedProtocol { found: u32, expected: u32 },
    #[error("unexpected response from the runtime: {0}")]
    Protocol(String),
    #[error("session not found")]
    NotFound,
    #[error("session already exists")]
    AlreadyExists,
    #[error("the agent did not start: {0}")]
    StartFailed(String),
    #[error("invalid key: {0}")]
    InvalidKey(String),
    #[error("the agent is waiting for an answer")]
    AgentBlocked,
    #[error("the screen changed since the inquiry was created")]
    InquiryStale,
    #[error("not supported by this runtime: {0}")]
    Unsupported(&'static str),
    #[error("runtime error {code}: {message}")]
    Runtime { code: String, message: String },
}

#[async_trait]
pub trait Runtime: Send + Sync {
    /// エージェントを起動する。エージェントが検知されるまで待つ。
    async fn start(&self, spec: &AgentSpec) -> Result<RuntimeHandle, RuntimeError>;

    /// 実行基盤が把握しているセッションの一覧（起動時の突き合わせ用）。
    async fn list(&self) -> Result<Vec<RuntimeAgent>, RuntimeError>;

    /// プロンプトを送る。
    async fn prompt(&self, h: &RuntimeHandle, text: &str) -> Result<(), RuntimeError>;

    /// 問い合わせに回答する。画面が `inquiry` の作成時から変わっていれば、送らずに
    /// [`RuntimeError::InquiryStale`] を返す。
    async fn answer(
        &self,
        h: &RuntimeHandle,
        inquiry: &Inquiry,
        answer: &Answer,
    ) -> Result<(), RuntimeError>;

    /// 生のキー入力を送る。
    async fn send_keys(&self, h: &RuntimeHandle, keys: &[Key]) -> Result<(), RuntimeError>;

    /// 現在の画面。
    async fn snapshot(&self, h: &RuntimeHandle) -> Result<Snapshot, RuntimeError>;

    /// 終了を試み、最大 `wait` の間、pane がなくなるのを待つ。
    async fn stop(
        &self,
        h: &RuntimeHandle,
        mode: &StopMode,
        wait: Duration,
    ) -> Result<StopOutcome, RuntimeError>;

    /// セッションの状態の変化。購読するたびに、新しいストリームを返す。
    fn events(&self) -> BoxStream<'static, RuntimeEvent>;
}
