use std::os::unix::fs::PermissionsExt;

use toboe::store::{Store, StoreError, StoredSession, StoredState};

fn session(id: &str, state: StoredState) -> StoredSession {
    StoredSession {
        id: id.into(),
        name: Some("名前 with 'quotes' and \"dq\"".into()),
        profile: "claude".into(),
        workspace: "proj/sub".into(),
        created_by: "phone".into(),
        created_at: "2026-12-16T05:15:00Z".into(),
        state,
        stop_failed: false,
    }
}

#[test]
fn rows_round_trip_and_survive_reopening_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.db");
    {
        let s = Store::open(&path).unwrap();
        s.insert(&session("ses_aaaaaaaa", StoredState::Starting))
            .unwrap();
        s.set_state("ses_aaaaaaaa", StoredState::Stopping, true)
            .unwrap();
        s.insert(&session("ses_bbbbbbbb", StoredState::Active))
            .unwrap();
        s.delete("ses_bbbbbbbb").unwrap();
    }
    let s = Store::open(&path).unwrap();
    let all = s.load_all().unwrap();
    assert_eq!(all.len(), 1);
    let mut want = session("ses_aaaaaaaa", StoredState::Stopping);
    want.stop_failed = true;
    assert_eq!(all[0], want);
    assert!(s.exists("ses_aaaaaaaa").unwrap());
    assert!(!s.exists("ses_bbbbbbbb").unwrap());
}

#[test]
fn a_duplicate_id_is_an_error() {
    let s = Store::open_in_memory().unwrap();
    s.insert(&session("ses_aaaaaaaa", StoredState::Starting))
        .unwrap();
    assert!(
        s.insert(&session("ses_aaaaaaaa", StoredState::Starting))
            .is_err()
    );
}

/// 記録の内容に、SQL として解釈される文字があっても、そのまま保存される。
#[test]
fn values_are_never_interpreted_as_sql() {
    let s = Store::open_in_memory().unwrap();
    let mut x = session("ses_aaaaaaaa", StoredState::Active);
    x.name = Some("x'); DROP TABLE sessions; --".into());
    s.insert(&x).unwrap();
    assert_eq!(s.load_all().unwrap(), vec![x]);
}

#[test]
fn the_database_files_are_private() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.db");
    let s = Store::open(&path).unwrap();
    s.insert(&session("ses_aaaaaaaa", StoredState::Active))
        .unwrap();
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&path), 0o600);
    // WAL の付属ファイルも、同じ
    for ext in ["db-wal", "db-shm"] {
        let p = dir.path().join(format!("t.{ext}"));
        if p.exists() {
            assert_eq!(mode(&p), 0o600, "{ext}");
        }
    }
    // すでに緩い権限で作られていたファイルは、絞り直す
    drop(s);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    Store::open(&path).unwrap();
    assert_eq!(mode(&path), 0o600);
}

#[test]
fn a_database_from_a_newer_toboe_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.db");
    drop(Store::open(&path).unwrap());
    rusqlite::Connection::open(&path)
        .unwrap()
        .pragma_update(None, "user_version", 99)
        .unwrap();
    assert!(matches!(
        Store::open(&path),
        Err(StoreError::NewerSchema(99))
    ));
}

#[test]
fn rows_with_an_unknown_state_are_skipped_not_fatal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.db");
    let s = Store::open(&path).unwrap();
    s.insert(&session("ses_aaaaaaaa", StoredState::Active))
        .unwrap();
    // CHECK 制約があるので、通常は書けない。制約を外した別の版が書いた行を、読めること
    let c = rusqlite::Connection::open(&path).unwrap();
    c.execute_batch(
        "PRAGMA ignore_check_constraints = ON;
         INSERT INTO sessions VALUES ('ses_cccccccc', NULL, 'p', 'w', 'u', '2026-01-01T00:00:00Z', 'weird', 0, NULL, NULL);",
    )
    .unwrap();
    let all = s.load_all().unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].id, "ses_aaaaaaaa");
}

#[test]
fn only_exited_rows_older_than_the_cutoff_are_purged() {
    let s = Store::open_in_memory().unwrap();
    for (id, st) in [
        ("ses_exited01", StoredState::Starting),
        ("ses_exited02", StoredState::Starting),
        ("ses_lost0001", StoredState::Starting),
        ("ses_active01", StoredState::Starting),
    ] {
        s.insert(&session(id, st)).unwrap();
    }
    s.set_state("ses_exited01", StoredState::Exited, false)
        .unwrap();
    s.set_state("ses_exited02", StoredState::Exited, false)
        .unwrap();
    s.set_state("ses_lost0001", StoredState::Lost, false)
        .unwrap();
    s.set_state("ses_active01", StoredState::Active, false)
        .unwrap();
    let now = time::OffsetDateTime::now_utc();
    // 期限の前は、何も消えない
    assert!(
        s.purge_exited(now - time::Duration::days(1))
            .unwrap()
            .is_empty()
    );
    let mut gone = s.purge_exited(now + time::Duration::days(1)).unwrap();
    gone.sort();
    assert_eq!(gone, ["ses_exited01", "ses_exited02"]);
    assert!(s.exists("ses_lost0001").unwrap() && s.exists("ses_active01").unwrap());
}

/// 終了した時刻は、最初に終了になったときの時刻のまま。再び保存しても、延びない。
/// 終了から戻った（`lost` など）ら、起点は消える。
#[test]
fn the_exit_time_is_set_once_and_cleared_when_the_session_is_not_exited() {
    let s = Store::open_in_memory().unwrap();
    s.insert(&session("ses_aaaaaaaa", StoredState::Active))
        .unwrap();
    s.set_state("ses_aaaaaaaa", StoredState::Exited, false)
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let first_cutoff = time::OffsetDateTime::now_utc() - time::Duration::milliseconds(1000);
    s.set_state("ses_aaaaaaaa", StoredState::Exited, false)
        .unwrap(); // 保存し直し
    assert_eq!(
        s.purge_exited(first_cutoff).unwrap(),
        ["ses_aaaaaaaa"],
        "the first exit time is kept"
    );

    s.insert(&session("ses_bbbbbbbb", StoredState::Active))
        .unwrap();
    s.set_state("ses_bbbbbbbb", StoredState::Exited, false)
        .unwrap();
    s.set_state("ses_bbbbbbbb", StoredState::Lost, false)
        .unwrap();
    let far = time::OffsetDateTime::now_utc() + time::Duration::days(400);
    assert!(
        s.purge_exited(far).unwrap().is_empty(),
        "lost is never purged"
    );
    // 戻ったあとに、もう一度終了したら、そこから数え直す
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let cutoff = time::OffsetDateTime::now_utc() - time::Duration::milliseconds(1000);
    s.set_state("ses_bbbbbbbb", StoredState::Exited, false)
        .unwrap();
    assert!(
        s.purge_exited(cutoff).unwrap().is_empty(),
        "the clock restarted"
    );
}

/// 前の版（スキーマ 1）のファイルを開くと、移行される。終了済みのものは、移行した時刻から数える。
#[test]
fn a_version_1_database_is_migrated_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v1.db");
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY, name TEXT, profile TEXT NOT NULL, workspace TEXT NOT NULL,
                created_by TEXT NOT NULL, created_at TEXT NOT NULL,
                state TEXT NOT NULL CHECK (state IN ('starting','active','stopping','exited','lost')),
                stop_failed INTEGER NOT NULL DEFAULT 0) STRICT;
             INSERT INTO sessions VALUES ('ses_oldexit1', NULL, 'claude', 'w', 'phone', '2025-01-01T00:00:00Z', 'exited', 0);
             INSERT INTO sessions VALUES ('ses_oldlive1', NULL, 'claude', 'w', 'phone', '2025-01-01T00:00:00Z', 'active', 0);
             PRAGMA user_version = 1;",
        )
        .unwrap();
    }
    let s = Store::open(&path).unwrap();
    assert_eq!(s.load_all().unwrap().len(), 2, "nothing was lost");
    let now = time::OffsetDateTime::now_utc();
    assert!(
        s.purge_exited(now - time::Duration::days(1))
            .unwrap()
            .is_empty(),
        "counted from the migration"
    );
    assert_eq!(
        s.purge_exited(now + time::Duration::days(1)).unwrap(),
        ["ses_oldexit1"]
    );
    drop(s);
    Store::open(&path).unwrap(); // 二度目は、移行しない
}

/// 移行は、1 つのトランザクション。途中で失敗したら、列も `user_version` も、元のまま。
#[test]
fn a_failed_migration_leaves_the_file_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v1.db");
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY, name TEXT, profile TEXT NOT NULL, workspace TEXT NOT NULL,
                created_by TEXT NOT NULL, created_at TEXT NOT NULL,
                state TEXT NOT NULL CHECK (state IN ('starting','active','stopping','exited','lost')),
                stop_failed INTEGER NOT NULL DEFAULT 0) STRICT;
             INSERT INTO sessions VALUES ('ses_oldexit1', NULL, 'claude', 'w', 'phone', '2025-01-01T00:00:00Z', 'exited', 0);
             CREATE TRIGGER block BEFORE UPDATE ON sessions BEGIN SELECT RAISE(ABORT, 'blocked'); END;
             PRAGMA user_version = 1;",
        )
        .unwrap();
    }
    assert!(Store::open(&path).is_err());
    let c = rusqlite::Connection::open(&path).unwrap();
    let version: i64 = c
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, 1);
    let has_column: bool = c
        .prepare("SELECT 1 FROM pragma_table_info('sessions') WHERE name = 'ended_at'")
        .unwrap()
        .exists([])
        .unwrap();
    assert!(!has_column, "the ALTER was rolled back");
    // 原因を取り除けば、次の起動で移行できる（`duplicate column` で詰まらない）
    c.execute_batch("DROP TRIGGER block;").unwrap();
    drop(c);
    Store::open(&path).unwrap();
}

#[test]
fn creates_missing_parent_directories_with_mode_0700() {
    use std::os::unix::fs::PermissionsExt;

    let d = tempfile::tempdir().unwrap();
    let ancestor = d.path().join("state");
    let parent = ancestor.join("toboe");
    let db = parent.join("toboe.db");

    Store::open(&db).unwrap();
    assert!(db.exists());
    assert_eq!(
        std::fs::metadata(&ancestor).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&db).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn an_existing_parent_directory_keeps_its_mode() {
    use std::os::unix::fs::PermissionsExt;

    let d = tempfile::tempdir().unwrap();
    let parent = d.path().join("shared");
    std::fs::create_dir(&parent).unwrap();
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o750)).unwrap();
    Store::open(&parent.join("toboe.db")).unwrap();
    assert_eq!(
        std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
        0o750
    );
}

#[test]
fn the_proxy_directory_of_a_session_is_recorded_and_only_live_ones_are_listed() {
    let s = Store::open_in_memory().unwrap();
    s.insert(&session("ses_aaaaaaaa", StoredState::Active))
        .unwrap();
    s.insert(&session("ses_bbbbbbbb", StoredState::Active))
        .unwrap();
    s.insert(&session("ses_cccccccc", StoredState::Active))
        .unwrap();
    s.insert(&session("ses_dddddddd", StoredState::Active))
        .unwrap();
    s.set_net_dir("ses_aaaaaaaa", "dir-a").unwrap();
    s.set_net_dir("ses_bbbbbbbb", "dir-b").unwrap();
    s.set_net_dir("ses_dddddddd", "dir-d").unwrap();
    s.set_state("ses_bbbbbbbb", StoredState::Exited, false)
        .unwrap();
    s.set_state("ses_dddddddd", StoredState::Lost, false)
        .unwrap();
    // 記録のないもの（前の版が作ったもの）と、終わったもの・見失ったもの（終端）は、載らない
    assert_eq!(
        s.live_net_dirs().unwrap(),
        [("ses_aaaaaaaa".to_string(), "dir-a".to_string())]
    );
}

#[test]
fn a_version_2_database_is_migrated_without_a_proxy_directory() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v2.db");
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY, name TEXT, profile TEXT NOT NULL, workspace TEXT NOT NULL,
                created_by TEXT NOT NULL, created_at TEXT NOT NULL,
                state TEXT NOT NULL CHECK (state IN ('starting','active','stopping','exited','lost')),
                stop_failed INTEGER NOT NULL DEFAULT 0, ended_at TEXT) STRICT;
             INSERT INTO sessions VALUES ('ses_old00001', NULL, 'claude', 'w', 'phone', '2025-01-01T00:00:00Z', 'active', 0, NULL);
             PRAGMA user_version = 2;",
        )
        .unwrap();
    }
    let s = Store::open(&path).unwrap();
    assert_eq!(s.load_all().unwrap().len(), 1);
    assert!(s.live_net_dirs().unwrap().is_empty());
    s.set_net_dir("ses_old00001", "d").unwrap();
    assert_eq!(s.live_net_dirs().unwrap().len(), 1);
}
