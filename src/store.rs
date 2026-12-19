//! セッションのメタデータの保存（SQLite、設計 6.3）。
//!
//! 保存するのは、実行基盤が知らない情報（名前、プロファイル、ワークスペース、作成者、作成日時）と、
//! 状態の記録だけ。実行基盤側の識別子は保存しない。pane の `label` にセッション ID を書いてあり、
//! それで引き当てる（`pane_id` は場所に基づく ID で再利用されうるため）。
//!
//! 起動する**前に**書く。toboe や herdr が途中で落ちたとき、「記録はあるが pane がない」は
//! `lost` と分かるが、「pane はあるが記録がない」は、誰のものか分からないため。
//!
//! 本文（プロンプトや画面）は保存しない。

use std::path::Path;
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension, params};
use time::OffsetDateTime;

/// 保存する状態。実行基盤から得られるもの（`working` など）は保存しない。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoredState {
    Starting,
    Active,
    Stopping,
    Exited,
    Lost,
}

impl StoredState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Active => "active",
            Self::Stopping => "stopping",
            Self::Exited => "exited",
            Self::Lost => "lost",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "starting" => Self::Starting,
            "active" => Self::Active,
            "stopping" => Self::Stopping,
            "exited" => Self::Exited,
            "lost" => Self::Lost,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredSession {
    pub id: String,
    pub name: Option<String>,
    pub profile: String,
    pub workspace: String,
    pub created_by: String,
    /// RFC 3339。
    pub created_at: String,
    pub state: StoredState,
    pub stop_failed: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("cannot prepare the database file: {0}")]
    Io(#[from] std::io::Error),
    #[error("the database was written by a newer toboe (schema {0})")]
    NewerSchema(i64),
}

const SCHEMA_VERSION: i64 = 3;

pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    /// ファイルを開く（なければ作る）。親ディレクトリがなければ 0700 で作り、
    /// ファイルは所有者だけが読み書きできる（0600）。
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        // 先に、権限を絞って作る。SQLite が既定の権限で作ってしまわないように
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Self::init(Connection::open(path)?)
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self, StoreError> {
        // 電源断でも、書いた記録が残るように、同期を省かない
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(StoreError::NewerSchema(version));
        }
        // 移行は、1 つのトランザクションで行う。途中で止まっても、`user_version` と中身が食い違って、
        // 次の起動が失敗する（`duplicate column`）ことがないように
        let tx = conn.unchecked_transaction()?;
        if version < 1 {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS sessions (
                    id          TEXT PRIMARY KEY,
                    name        TEXT,
                    profile     TEXT NOT NULL,
                    workspace   TEXT NOT NULL,
                    created_by  TEXT NOT NULL,
                    created_at  TEXT NOT NULL,
                    state       TEXT NOT NULL
                        CHECK (state IN ('starting','active','stopping','exited','lost')),
                    stop_failed INTEGER NOT NULL DEFAULT 0
                ) STRICT;",
            )?;
            tx.pragma_update(None, "user_version", 1)?;
        }
        if version < 2 {
            // 終了した時刻。保持期間（`sessions.retention_days`）の起点になる。
            // 前の版で終了していたものは、移行した時刻から数える
            tx.execute_batch("ALTER TABLE sessions ADD COLUMN ended_at TEXT;")?;
            tx.execute(
                "UPDATE sessions SET ended_at = ?1 WHERE state = 'exited'",
                params![rfc3339(OffsetDateTime::now_utc())],
            )?;
            tx.pragma_update(None, "user_version", 2)?;
        }
        if version < 3 {
            // セッションごとのプロキシのソケットのディレクトリ名（#43）。toboe を再起動したあと、
            // 生きているセッションのプロキシを、同じディレクトリに作り直すための対応
            tx.execute_batch("ALTER TABLE sessions ADD COLUMN net_dir TEXT;")?;
            tx.pragma_update(None, "user_version", 3)?;
        }
        tx.commit()?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn insert(&self, s: &StoredSession) -> Result<(), StoreError> {
        self.conn.lock().expect("not poisoned").execute(
            "INSERT INTO sessions (id, name, profile, workspace, created_by, created_at, state, stop_failed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                s.id, s.name, s.profile, s.workspace, s.created_by, s.created_at,
                s.state.as_str(), s.stop_failed
            ],
        )?;
        Ok(())
    }

    pub fn set_state(
        &self,
        id: &str,
        state: StoredState,
        stop_failed: bool,
    ) -> Result<(), StoreError> {
        self.conn.lock().expect("not poisoned").execute(
            "UPDATE sessions SET state = ?2, stop_failed = ?3,
                 ended_at = CASE WHEN ?2 = 'exited' THEN COALESCE(ended_at, ?4) ELSE NULL END
             WHERE id = ?1",
            params![
                id,
                state.as_str(),
                stop_failed,
                rfc3339(OffsetDateTime::now_utc())
            ],
        )?;
        Ok(())
    }

    /// 終了してから `before` より前のものを消し、消した ID を返す（設計 6.6）。
    /// `lost`（行方不明）は、回復しうるので、消さない。
    pub fn purge_exited(&self, before: OffsetDateTime) -> Result<Vec<String>, StoreError> {
        let conn = self.conn.lock().expect("not poisoned");
        let cutoff = rfc3339(before);
        let mut stmt = conn.prepare(
            "DELETE FROM sessions WHERE state = 'exited' AND ended_at IS NOT NULL AND ended_at < ?1
             RETURNING id",
        )?;
        let ids = stmt
            .query_map(params![cutoff], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ids)
    }

    /// セッションのプロキシのソケットのディレクトリ名を記録する。
    pub fn set_net_dir(&self, id: &str, name: &str) -> Result<(), StoreError> {
        self.conn.lock().expect("not poisoned").execute(
            "UPDATE sessions SET net_dir = ?2 WHERE id = ?1",
            params![id, name],
        )?;
        Ok(())
    }

    /// 終わっていないセッションの、プロキシのディレクトリ名（セッション ID、名前）。
    /// `lost`（終端の状態）は、プロキシが要らないので含めない。
    pub fn live_net_dirs(&self) -> Result<Vec<(String, String)>, StoreError> {
        let conn = self.conn.lock().expect("not poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, net_dir FROM sessions WHERE net_dir IS NOT NULL AND state NOT IN ('exited', 'lost')",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn delete(&self, id: &str) -> Result<(), StoreError> {
        self.conn
            .lock()
            .expect("not poisoned")
            .execute("DELETE FROM sessions WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn get(&self, id: &str) -> Result<Option<StoredSession>, StoreError> {
        Ok(self.load_all()?.into_iter().find(|s| s.id == id))
    }

    /// すべて。読めない行（状態が不明など）は、飛ばして警告する。
    pub fn load_all(&self) -> Result<Vec<StoredSession>, StoreError> {
        let conn = self.conn.lock().expect("not poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, name, profile, workspace, created_by, created_at, state, stop_failed
             FROM sessions ORDER BY created_at, id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                StoredSession {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    profile: r.get(2)?,
                    workspace: r.get(3)?,
                    created_by: r.get(4)?,
                    created_at: r.get(5)?,
                    state: StoredState::Active,
                    stop_failed: r.get(7)?,
                },
                r.get::<_, String>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (mut s, state) = row?;
            match StoredState::parse(&state) {
                Some(st) => {
                    s.state = st;
                    out.push(s);
                }
                None => tracing::warn!(session = %s.id, "skipping a session with an unknown state"),
            }
        }
        Ok(out)
    }

    /// 動作確認用：1 行があるか。
    pub fn exists(&self, id: &str) -> Result<bool, StoreError> {
        Ok(self
            .conn
            .lock()
            .expect("not poisoned")
            .query_row("SELECT 1 FROM sessions WHERE id = ?1", params![id], |_| {
                Ok(())
            })
            .optional()?
            .is_some())
    }
}

/// 秒までの RFC 3339（UTC）。文字列の大小が、時刻の前後と一致する。
fn rfc3339(t: OffsetDateTime) -> String {
    t.replace_nanosecond(0)
        .expect("zero is a valid nanosecond")
        .to_offset(time::UtcOffset::UTC)
        .format(&time::format_description::well_known::Rfc3339)
        .expect("a timestamp formats as rfc3339")
}
