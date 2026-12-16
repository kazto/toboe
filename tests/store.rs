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
         INSERT INTO sessions VALUES ('ses_cccccccc', NULL, 'p', 'w', 'u', '2026-01-01T00:00:00Z', 'weird', 0);",
    )
    .unwrap();
    let all = s.load_all().unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].id, "ses_aaaaaaaa");
}
