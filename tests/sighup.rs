//! SIGHUP で許可リストを読み直すテスト。
//!
//! シグナルはプロセス全体に届くので、他のテストに影響しないよう、このファイル（別プロセス）に
//! テストを 1 つだけ置く。

use std::time::{Duration, Instant};

use toboe::auth::{AllowList, SharedAllowList};
use toboe::config::Spki;
use toboe::reload::reload_on_sighup;
use toboe::tls::AllowListHandle;

fn config(clients: &[(&str, &str)]) -> String {
    let mut text = String::from(
        "[server]\nlisten = \"100.64.0.10:8443\"\ntls_cert = \"/etc/toboe/server.crt\"\n\
         tls_key = \"/etc/toboe/server.key\"\nclient_ca = \"/etc/toboe/ca.crt\"\n\
         [runtime.herdr]\nsocket = \"/run/toboe-herdr/herdr.sock\"\n\
         [profiles.claude]\nagent = \"claude\"\nworkspace_roots = [\"/srv/src\"]\n",
    );
    for (name, spki) in clients {
        text.push_str(&format!(
            "[[clients]]\nname = {name:?}\nspki_sha256 = \"{spki}\"\n"
        ));
    }
    text
}

fn spki(n: u8) -> (String, Spki) {
    let hex = format!("{:0>64}", format!("{n:x}"));
    let parsed = hex.parse().unwrap();
    (hex, parsed)
}

fn hup() {
    let status = std::process::Command::new("kill")
        .args(["-HUP", &std::process::id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

async fn wait_until(mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    cond()
}

#[tokio::test]
async fn sighup_reloads_the_allow_list_and_a_bad_file_keeps_the_old_one() {
    let (hex_a, a) = spki(0xa);
    let (hex_b, b) = spki(0xb);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, config(&[("laptop", &hex_a)])).unwrap();

    let initial = toboe::config::Config::load(&path).unwrap();
    let allow = SharedAllowList::new(AllowList::from_clients(&initial.clients));
    let handle = AllowListHandle::new(allow.clone());
    // ハンドラの登録は非同期なので、登録できたことを確かめてから SIGHUP を送る
    let task = tokio::spawn(reload_on_sighup(handle, path.clone()));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(allow.load().contains(&a) && !allow.load().contains(&b));

    // laptop を外して phone を足し、SIGHUP を送る
    std::fs::write(&path, config(&[("phone", &hex_b)])).unwrap();
    hup();
    assert!(
        wait_until(|| allow.load().contains(&b) && !allow.load().contains(&a)).await,
        "the allow list was not reloaded by SIGHUP"
    );

    // 不正な設定（端末が 0 件）では、今のリストを変えない
    std::fs::write(&path, config(&[])).unwrap();
    hup();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        allow.load().contains(&b),
        "a bad config must keep the current list"
    );

    task.abort();
}
