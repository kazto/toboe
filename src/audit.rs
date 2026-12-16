//! 監査ログ（設計 5.4）。
//!
//! 操作ごとに「時刻、端末名、操作、対象セッション、結果」を、1 行 1 件の JSON（JSON Lines）で、
//! 日ごとのファイル（`audit-YYYY-MM-DD.jsonl`、UTC）に追記する。
//!
//! - ディレクトリは `0700`、ファイルは `0600` で作る。toboe のユーザーだけが読み書きでき、
//!   エージェント（別ユーザー）からは見えない（5.5）
//! - プロンプトや回答の本文（`payload`）は、`audit.log_payloads = true` のときだけ書く
//! - 画面の内容、秘密鍵、認証情報は、そもそもここに渡さない
//! - 保持期間（`audit.retention_days`）を過ぎた日のファイルは、起動時と日が変わったときに消す
//! - 書けなかった場合は、ログに残して続ける（操作はすでに行われている）

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::Serialize;
use serde_json::Value;
use time::format_description::FormatItem;
use time::macros::format_description;
use time::{Date, Duration, OffsetDateTime};

const DATE_FORMAT: &[FormatItem<'static>] = format_description!("[year]-[month]-[day]");
const PREFIX: &str = "audit-";
const SUFFIX: &str = ".jsonl";

/// 1 件の記録。
#[derive(Debug, Serialize, PartialEq)]
pub struct Entry<'a> {
    pub time: String,
    /// 許可リストの端末名。
    pub client: &'a str,
    pub op: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<&'a str>,
    /// HTTP のステータス。
    pub status: u16,
    /// `ok`（2xx）、`denied`（401、403、429）、`error`（それ以外）。
    pub result: &'static str,
    /// 本文を含まない補足（プロファイル名など）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<&'a Value>,
    /// プロンプトや回答の本文。`log_payloads` のときだけ入る。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<&'a Value>,
}

/// 結果の分類。
pub fn result_of(status: u16) -> &'static str {
    match status {
        200..=299 => "ok",
        401 | 403 | 429 => "denied",
        _ => "error",
    }
}

#[derive(Debug, thiserror::Error)]
#[error("cannot set up the audit log at {path}: {source}")]
pub struct AuditError {
    path: String,
    source: std::io::Error,
}

impl AuditError {
    fn new(path: &Path, source: std::io::Error) -> Self {
        Self {
            path: path.display().to_string(),
            source,
        }
    }
}

/// シンボリックリンクでないことを確かめる。
fn reject_symlink(path: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => Err(std::io::Error::other("is a symbolic link")),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

struct Current {
    date: Date,
    file: File,
}

pub struct AuditLog {
    /// `None` なら、何も記録しない（テスト用）。
    dir: Option<PathBuf>,
    log_payloads: bool,
    retention_days: u32,
    current: Mutex<Option<Current>>,
}

impl AuditLog {
    /// 何も記録しない。
    pub fn disabled() -> Self {
        Self {
            dir: None,
            log_payloads: false,
            retention_days: 1,
            current: Mutex::new(None),
        }
    }

    /// ディレクトリを用意し、保持期間を過ぎたファイルを消す。書けなければ、起動しない。
    pub fn open(dir: &Path, log_payloads: bool, retention_days: u32) -> Result<Self, AuditError> {
        let setup = || -> std::io::Result<()> {
            reject_symlink(dir)?;
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
            // 先に作られていたディレクトリも、`0700` にする。自分のものでなければ、`chmod` が失敗する
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        };
        setup().map_err(|e| AuditError::new(dir, e))?;
        let log = Self {
            dir: Some(dir.to_path_buf()),
            log_payloads,
            retention_days,
            current: Mutex::new(None),
        };
        // 今日のファイルを作り、書けることを確かめる
        let now = OffsetDateTime::now_utc();
        let file = log
            .open_day(now.date())
            .map_err(|e| AuditError::new(&Self::path_for(dir, now.date()), e))?;
        *log.current.lock().expect("not poisoned") = Some(Current {
            date: now.date(),
            file,
        });
        log.prune(now.date());
        Ok(log)
    }

    pub fn log_payloads(&self) -> bool {
        self.log_payloads
    }

    fn path_for(dir: &Path, date: Date) -> PathBuf {
        let d = date.format(DATE_FORMAT).expect("a date formats");
        dir.join(format!("{PREFIX}{d}{SUFFIX}"))
    }

    fn open_day(&self, date: Date) -> std::io::Result<File> {
        let dir = self.dir.as_ref().expect("enabled");
        let path = Self::path_for(dir, date);
        reject_symlink(&path)?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)?;
        // 先に作られていたファイルも、`0600` にする
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        Ok(file)
    }

    /// 保持期間より古い日のファイルを消す。名前が決まった形でないファイルには触れない。
    fn prune(&self, today: Date) {
        let Some(dir) = &self.dir else { return };
        let cutoff = today - Duration::days(i64::from(self.retention_days));
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let name = e.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(day) = name
                .strip_prefix(PREFIX)
                .and_then(|n| n.strip_suffix(SUFFIX))
                .and_then(|d| Date::parse(d, DATE_FORMAT).ok())
            else {
                continue;
            };
            if day < cutoff
                && let Err(err) = fs::remove_file(e.path())
            {
                tracing::error!(error = %err, "cannot remove an expired audit log file");
            }
        }
    }

    /// 1 件記録する。`payload` は、`log_payloads` が無効なら捨てる。
    pub fn record(
        &self,
        client: &str,
        op: &str,
        session: Option<&str>,
        status: u16,
        detail: Option<&Value>,
        payload: Option<&Value>,
    ) {
        if self.dir.is_none() {
            return;
        }
        let now = OffsetDateTime::now_utc();
        let entry = Entry {
            time: now
                .format(&time::format_description::well_known::Rfc3339)
                .expect("a timestamp formats as rfc3339"),
            client,
            op,
            session,
            status,
            result: result_of(status),
            detail,
            payload: if self.log_payloads { payload } else { None },
        };
        let mut line = match serde_json::to_vec(&entry) {
            Ok(l) => l,
            Err(e) => {
                tracing::error!(error = %e, "cannot encode an audit entry");
                return;
            }
        };
        line.push(b'\n');

        let mut cur = self.current.lock().expect("not poisoned");
        let today = now.date();
        if cur.as_ref().is_none_or(|c| c.date != today) {
            match self.open_day(today) {
                Ok(file) => {
                    *cur = Some(Current { date: today, file });
                    self.prune(today);
                }
                Err(e) => {
                    tracing::error!(error = %e, "cannot open the audit log file");
                    return;
                }
            }
        }
        if let Some(c) = cur.as_mut()
            && let Err(e) = c.file.write_all(&line)
        {
            tracing::error!(error = %e, "cannot write the audit log");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    fn read_all(dir: &Path) -> Vec<Value> {
        let mut out = Vec::new();
        for e in fs::read_dir(dir).unwrap().flatten() {
            for l in fs::read_to_string(e.path()).unwrap().lines() {
                out.push(serde_json::from_str(l).unwrap());
            }
        }
        out
    }

    #[test]
    fn records_one_json_line_per_operation_with_private_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("audit");
        let log = AuditLog::open(&dir, false, 30).unwrap();
        log.record("phone", "session.create", Some("ses_x"), 201, None, None);
        log.record("phone", "session.stop", Some("ses_x"), 409, None, None);
        let rows = read_all(&dir);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["client"], "phone");
        assert_eq!(rows[0]["op"], "session.create");
        assert_eq!(rows[0]["session"], "ses_x");
        assert_eq!(rows[0]["result"], "ok");
        assert_eq!(rows[1]["result"], "error");
        assert!(rows[0]["time"].as_str().unwrap().ends_with('Z'));
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for e in fs::read_dir(&dir).unwrap().flatten() {
            assert_eq!(e.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn existing_directory_and_file_are_tightened_and_symlinks_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("audit");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let today = OffsetDateTime::now_utc().date();
        let file = AuditLog::path_for(&dir, today);
        fs::write(&file, "").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let log = AuditLog::open(&dir, false, 30).unwrap();
        log.record("c", "x", None, 200, None, None);
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(AuditLog::open(&link, false, 30).is_ok() == false);
        let dir2 = tmp.path().join("audit2");
        fs::create_dir(&dir2).unwrap();
        std::os::unix::fs::symlink("/dev/null", AuditLog::path_for(&dir2, today)).unwrap();
        let err = AuditLog::open(&dir2, false, 30).err().unwrap().to_string();
        assert!(err.contains("audit-"), "{err}");
    }

    #[test]
    fn payloads_are_dropped_unless_enabled() {
        let secret = json!({"text": "hunter2"});
        for (enabled, expect) in [(false, false), (true, true)] {
            let tmp = tempfile::tempdir().unwrap();
            let log = AuditLog::open(tmp.path(), enabled, 30).unwrap();
            log.record("c", "session.prompt", None, 202, None, Some(&secret));
            let raw: String = fs::read_dir(tmp.path())
                .unwrap()
                .flatten()
                .map(|e| fs::read_to_string(e.path()).unwrap())
                .collect();
            assert_eq!(raw.contains("hunter2"), expect);
        }
    }

    #[test]
    fn expired_files_are_removed_and_unrelated_files_are_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let today = OffsetDateTime::now_utc().date();
        let name = |d: Date| format!("audit-{}.jsonl", d.format(DATE_FORMAT).unwrap());
        let old = tmp.path().join(name(today - Duration::days(31)));
        let edge = tmp.path().join(name(today - Duration::days(30)));
        let other = tmp.path().join("notes.txt");
        for p in [&old, &edge, &other] {
            fs::write(p, "x").unwrap();
        }
        AuditLog::open(tmp.path(), false, 30).unwrap();
        assert!(!old.exists());
        assert!(edge.exists());
        assert!(other.exists());
    }

    #[test]
    fn results_are_classified() {
        assert_eq!(result_of(200), "ok");
        assert_eq!(result_of(403), "denied");
        assert_eq!(result_of(429), "denied");
        assert_eq!(result_of(404), "error");
        assert_eq!(result_of(503), "error");
    }

    #[test]
    fn disabled_log_does_nothing() {
        AuditLog::disabled().record("c", "x", None, 200, None, None);
    }
}
