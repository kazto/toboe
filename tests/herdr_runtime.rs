//! 本物の herdr に対する統合テスト。`herdr` が PATH にないときは、飛ばす（CI にはない）。
//!
//! herdr は、テストごとに、専用の HOME とソケットで起動する。利用者の herdr には触れない。
//! 偽のエージェント `claude` は、引数と標準入力をファイルに記録するシェルスクリプト。

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream as StdUnix;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use futures::StreamExt;
use toboe::runtime::herdr::{HerdrRuntime, SUPPORTED_PROTOCOL};
use toboe::runtime::{
    AgentSpec, Answer, Inquiry, Key, Runtime, RuntimeError, RuntimeEvent, RuntimeHandle, SessionId,
    Status, StopMode, StopOutcome,
};

fn herdr_available() -> bool {
    Command::new("herdr")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

struct Herdr {
    dir: tempfile::TempDir,
    child: Child,
}

impl Herdr {
    async fn start() -> Self {
        // /tmp の外に作る（サンドボックスのテストで、/tmp を空にするため）。ソケットのパスが長くなりすぎない場所
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/it");
        std::fs::create_dir_all(&base).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("h")
            .tempdir_in(base)
            .unwrap();
        let p = dir.path();
        for d in ["bin", "work", "home/.config/herdr"] {
            std::fs::create_dir_all(p.join(d)).unwrap();
        }
        // 偽の claude：起動引数と環境変数を args.log に、標準入力の行を in.log に記録する
        let script = format!(
            "#!/bin/bash\nprintf '%s\\n' \"$@\" > {w}/args.log\necho \"TOBOE_TEST=$TOBOE_TEST\" > {w}/env.log\n\
             pwd > {w}/pwd.log\nwhile IFS= read -r l; do echo \"$l\" >> {w}/in.log; done\n",
            w = p.join("work").display()
        );
        let bin = p.join("bin/claude");
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let child = Command::new("herdr")
            .arg("server")
            .env_clear()
            .env("HOME", p.join("home"))
            .env("XDG_CONFIG_HOME", p.join("home/.config"))
            .env("PATH", format!("{}:/usr/bin:/bin", p.join("bin").display()))
            .env("TERM", "xterm-256color")
            .env("SHELL", "/bin/bash")
            .env("LANG", "C.UTF-8")
            .env("HERDR_SOCKET_PATH", p.join("h.sock"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let h = Self { dir, child };
        for _ in 0..100 {
            if h.socket().exists() {
                tokio::time::sleep(Duration::from_millis(300)).await;
                return h;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("herdr did not start");
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("h.sock")
    }

    fn work(&self) -> PathBuf {
        self.dir.path().join("work")
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.work().join(name)).unwrap_or_default()
    }

    fn spec(&self, id: &SessionId, args: &[&str]) -> AgentSpec {
        AgentSpec {
            forward_ports: vec![],
            session_id: id.clone(),
            agent: "claude".into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            cwd: self.work(),
            env: BTreeMap::from([("TOBOE_TEST".to_string(), "yes".to_string())]),
            backend: Default::default(),
            roots: vec![],
        }
    }
}

impl Drop for Herdr {
    fn drop(&mut self) {
        if let Ok(mut s) = StdUnix::connect(self.socket()) {
            let _ = s.write_all(b"{\"id\":\"s\",\"method\":\"server.stop\",\"params\":{}}\n");
        }
        std::thread::sleep(Duration::from_millis(300));
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn eventually<F, Fut>(what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..100 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for: {what}");
}

fn key(s: &str) -> Key {
    Key::parse(s).unwrap()
}

#[tokio::test]
async fn full_session_lifecycle_against_a_real_herdr() {
    if !herdr_available() {
        eprintln!("herdr is not installed: skipping");
        return;
    }
    let h = Herdr::start().await;
    let rt = HerdrRuntime::connect(h.socket()).await.unwrap();
    assert!(!rt.version().is_empty() && rt.version() != "unknown");
    let mut events = rt.events();

    // --- 起動：引数は、シェルに解釈されずに、そのまま届く ---
    let id = SessionId::generate();
    let nasty = [
        "--permission-mode",
        "default",
        "it's $(touch PWNED) `x`; a b",
    ];
    let handle = rt.start(&h.spec(&id, &nasty)).await.unwrap();
    assert_eq!(handle.session_id, id);
    eventually("args.log", || async {
        h.read("args.log").lines().count() >= 3
    })
    .await;
    assert_eq!(
        h.read("args.log").lines().collect::<Vec<_>>(),
        nasty,
        "arguments must arrive verbatim"
    );
    assert!(!h.work().join("PWNED").exists(), "command injection!");
    assert_eq!(
        h.read("env.log").trim(),
        "TOBOE_TEST=yes",
        "env from the spec"
    );
    assert_eq!(
        std::fs::canonicalize(h.read("pwd.log").trim()).unwrap(),
        std::fs::canonicalize(h.work()).unwrap(),
        "cwd from the spec"
    );

    // --- 同じ ID は、二重に起動できない ---
    assert!(matches!(
        rt.start(&h.spec(&id, &[])).await,
        Err(RuntimeError::AlreadyExists)
    ));

    // --- 一覧：label から引ける。エージェントが検知されている ---
    let list = rt.list().await.unwrap();
    let me = list.iter().find(|a| a.session_id == id).expect("listed");
    assert_eq!(me.agent.as_deref(), Some("claude"));
    assert_ne!(me.status, Status::Starting);
    assert_eq!(list.iter().filter(|a| a.session_id == id).count(), 1);

    // --- キー入力と、画面 ---
    rt.send_keys(&handle, &[key("x"), key("y"), key("enter")])
        .await
        .unwrap();
    eventually("in.log", || async { h.read("in.log").trim() == "xy" }).await;
    assert!(matches!(
        rt.send_keys(&handle, &[key("no-such-key-name")]).await,
        Err(RuntimeError::InvalidKey(_))
    ));
    let snap = rt.snapshot(&handle).await.unwrap();
    assert_eq!(snap.hash, toboe::runtime::herdr::visible_hash(&snap.text));

    // --- 指示：エージェントの入力に、1 行として届く ---
    rt.prompt(&handle, "hello agent").await.unwrap();
    eventually("prompt", || async {
        h.read("in.log").lines().any(|l| l == "hello agent")
    })
    .await;

    // --- 回答：画面が変わっていたら、キーを送らない ---
    let stale = Inquiry {
        id: "inq_1".into(),
        screen_hash: [0; 32],
    };
    let before = h.read("in.log");
    assert!(matches!(
        rt.answer(&handle, &stale, &Answer::Keys(vec![key("z"), key("enter")]))
            .await,
        Err(RuntimeError::InquiryStale)
    ));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        h.read("in.log"),
        before,
        "a stale answer must not reach the agent"
    );
    // 画面が同じなら、送る
    let snap = rt.snapshot(&handle).await.unwrap();
    let fresh = Inquiry {
        id: "inq_2".into(),
        screen_hash: snap.hash,
    };
    rt.answer(&handle, &fresh, &Answer::Keys(vec![key("z"), key("enter")]))
        .await
        .unwrap();
    eventually("answer", || async {
        h.read("in.log").lines().any(|l| l == "z")
    })
    .await;
    assert!(matches!(
        rt.answer(&handle, &fresh, &Answer::OptionId("o".into()))
            .await,
        Err(RuntimeError::Unsupported(_))
    ));

    // --- 正常終了：ctrl+c を 2 回送ると、エージェントが終わり、pane がなくなる ---
    let id2 = SessionId::generate();
    let h2 = rt.start(&h.spec(&id2, &[])).await.unwrap();
    let keys = vec![key("ctrl+c"), key("ctrl+c")];
    assert_eq!(
        rt.stop(&h2, &StopMode::Graceful { keys }, Duration::from_secs(5))
            .await
            .unwrap(),
        StopOutcome::Gone
    );
    assert!(rt.list().await.unwrap().iter().all(|a| a.session_id != id2));

    // --- 終了：pane を閉じる。イベントが届き、一覧から消える ---
    assert_eq!(
        rt.stop(&handle, &StopMode::Force, Duration::from_secs(5))
            .await
            .unwrap(),
        StopOutcome::Gone
    );
    // pane が閉じたことが、イベントで分かる。購読の接続が張られる前に作られた pane は、閉じても
    // どのセッションか分からないので、取り直し（`Resync`）になる。`Exited` への変換は、単体テストで確認している
    let mut saw_exit = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < deadline && !saw_exit {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), events.next()).await
        {
            saw_exit =
                ev == RuntimeEvent::Exited {
                    session_id: id.clone(),
                } || ev == RuntimeEvent::Resync;
        }
    }
    assert!(saw_exit, "an Exited or Resync event for the closed pane");
    assert!(rt.list().await.unwrap().iter().all(|a| a.session_id != id));

    // --- いなくなったセッション ---
    assert_eq!(
        rt.stop(&handle, &StopMode::Force, Duration::from_secs(1))
            .await
            .unwrap(),
        StopOutcome::Gone
    );
    assert!(matches!(
        rt.prompt(&handle, "hi").await,
        Err(RuntimeError::NotFound)
    ));
    assert!(matches!(
        rt.snapshot(&handle).await,
        Err(RuntimeError::NotFound)
    ));
    assert!(matches!(
        rt.send_keys(&handle, &[key("a")]).await,
        Err(RuntimeError::NotFound)
    ));
}

#[tokio::test]
async fn an_agent_that_never_appears_fails_and_leaves_no_pane() {
    if !herdr_available() {
        return;
    }
    let h = Herdr::start().await;
    let rt = HerdrRuntime::connect_with(h.socket(), Duration::from_secs(3))
        .await
        .unwrap();
    // PATH にない名前：exec が失敗して、シェルに戻るか、pane が閉じる
    let id = SessionId::generate();
    let mut spec = h.spec(&id, &[]);
    spec.agent = "no-such-agent-xyz".into();
    let err = rt.start(&spec).await.unwrap_err();
    assert!(matches!(err, RuntimeError::StartFailed(_)), "{err}");
    assert!(
        rt.list().await.unwrap().iter().all(|a| a.session_id != id),
        "a failed start must not leave a pane behind"
    );
}

/// `exec` が失敗したとき（`bwrap` が PATH にない、など）、pane は素のシェルに戻らず、すぐ閉じる。
/// 戻ると、`/keys` やプロンプトが、サンドボックスの外のシェルに入力される。
#[tokio::test]
async fn a_failed_exec_closes_the_pane_instead_of_leaving_a_shell() {
    if !herdr_available() {
        return;
    }
    let h = Herdr::start().await;
    // 検出の待ち時間を長くする：閉じたことで失敗した（時間切れではない）ことを、見分けるため
    let rt = HerdrRuntime::connect_with(h.socket(), Duration::from_secs(30))
        .await
        .unwrap();
    // サンドボックスと同じ形：実行ファイルが PATH にない `bwrap`（herdr の PATH から外す）
    let id = SessionId::generate();
    let mut spec = h.spec(&id, &[]);
    spec.agent = "bwrap-not-installed".into();
    spec.args = vec![
        "--ro-bind".into(),
        "/".into(),
        "/".into(),
        "--".into(),
        "claude".into(),
    ];
    let started = std::time::Instant::now();
    let err = rt.start(&spec).await.unwrap_err();
    assert!(
        matches!(&err, RuntimeError::StartFailed(m) if m.contains("the pane closed")),
        "{err}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "failed by the pane closing, not by the timeout: {:?}",
        started.elapsed()
    );
    assert!(rt.list().await.unwrap().iter().all(|a| a.session_id != id));
}

#[tokio::test]
async fn refuses_an_unsupported_protocol_and_reports_an_unavailable_socket() {
    // 存在しないソケット
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(
        HerdrRuntime::connect(dir.path().join("none.sock")).await,
        Err(RuntimeError::Unavailable(_))
    ));
    // protocol が違う herdr
    let sock = dir.path().join("fake.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        loop {
            let Ok((s, _)) = listener.accept().await else {
                return;
            };
            let (r, mut w) = s.into_split();
            let mut l = String::new();
            let _ = BufReader::new(r).read_line(&mut l).await;
            let _ = w
                .write_all(b"{\"id\":\"toboe\",\"result\":{\"type\":\"pong\",\"version\":\"9.9.9\",\"protocol\":99}}\n")
                .await;
        }
    });
    match HerdrRuntime::connect(&sock).await {
        Err(RuntimeError::UnsupportedProtocol {
            found: 99,
            expected,
        }) => {
            assert_eq!(expected, SUPPORTED_PROTOCOL)
        }
        Err(e) => panic!("wrong error: {e}"),
        Ok(_) => panic!("must refuse an unsupported protocol"),
    }
    let _: &Path = dir.path();
    let _: Option<RuntimeHandle> = None;
}

/// herdr より先に toboe が起動しても動ける。ソケットができたあとの最初の呼び出しで確認する。
#[tokio::test]
async fn a_lazy_runtime_waits_for_herdr_and_still_checks_the_protocol() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("late.sock");
    let rt = HerdrRuntime::lazy(&sock);
    assert!(matches!(rt.list().await, Err(RuntimeError::Unavailable(_))));
    // 対応しない protocol の herdr が現れたら、拒否する（何も送らない）
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        loop {
            let Ok((s, _)) = listener.accept().await else {
                return;
            };
            let (r, mut w) = s.into_split();
            let mut l = String::new();
            let _ = BufReader::new(r).read_line(&mut l).await;
            assert!(
                l.contains("\"ping\""),
                "nothing but ping before the check: {l}"
            );
            let _ = w
                .write_all(b"{\"id\":\"toboe\",\"result\":{\"type\":\"pong\",\"version\":\"9\",\"protocol\":99}}\n")
                .await;
        }
    });
    assert!(matches!(
        rt.list().await,
        Err(RuntimeError::UnsupportedProtocol { found: 99, .. })
    ));
}

/// サンドボックス（#12）：本物の herdr で、`bwrap` で包んだエージェントが、検出され、
/// 隠したものが見えず、ワークスペースにだけ書ける。
#[tokio::test]
async fn a_sandboxed_agent_is_detected_and_sees_only_its_workspace() {
    if !herdr_available() || Command::new("bwrap").arg("--version").output().is_err() {
        eprintln!("skipped: herdr or bwrap not found");
        return;
    }
    let h = Herdr::start().await;
    let p = h.dir.path();
    // bwrap が、この環境で使えるか（ユーザー名前空間）
    if !Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "true"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        eprintln!("skipped: bwrap cannot run here");
        return;
    }
    // 標準の構成：ルートは、エージェントのホーム（home）の配下
    let (hidden, ws_root, ws) = (
        p.join("hidden"),
        p.join("home/roots"),
        p.join("home/roots/proj"),
    );
    for d in [&hidden, &ws_root, &ws, &p.join("home/roots/other")] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(hidden.join("herdr.sock"), "x").unwrap();
    std::fs::write(p.join("home/token"), "secret").unwrap();
    std::fs::write(p.join("home/.keep"), "kept").unwrap();
    std::fs::write(p.join("home/roots/other/file"), "other").unwrap();
    std::fs::write(p.join("home/ro.txt"), "readonly").unwrap();
    // 偽の claude：見えるものを、ワークスペースに書く
    let script = "#!/bin/bash\n{ ls hidden_dir; echo --; cat HOMEDIR/token; echo --; cat HOMEDIR/.keep; echo --; ls ROOTS/other; echo --; echo w > ROOTS/proj/written; echo write-ok; echo --; echo w > BIN/denied && echo wrote-bin; echo --; cat HOMEDIR/ro.txt; echo x >> HOMEDIR/ro.txt && echo wrote-ro; echo ro-done; echo --; echo \"pass=$PASSME leak=${LEAK-unset} home=$HOME\"; } > out.log 2>&1\nwhile IFS= read -r l; do :; done\n"
        .replace("hidden_dir", hidden.to_str().unwrap())
        .replace("HOMEDIR", p.join("home").to_str().unwrap())
        .replace("ROOTS", ws_root.to_str().unwrap())
        .replace("BIN", p.join("bin").to_str().unwrap());
    let bin = p.join("bin/claude");
    std::fs::write(&bin, script).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let cfg = toboe::config::Sandbox {
        hide: vec![hidden.clone()],
        home: Some(p.join("home")),
        share: vec![p.join("home/.keep")],
        share_ro: vec![p.join("home/ro.txt")],
    };
    let none = BTreeMap::new();
    let pass = vec!["PASSME".to_string()];
    std::fs::create_dir_all(p.join("net")).unwrap();
    let ctx = toboe::runtime::sandbox::Ctx {
        auto: Default::default(),
        net: toboe::runtime::sandbox::NetAttach {
            forward_ports: vec![],
            dir: p.join("net"),
            exe: std::path::PathBuf::from(env!("CARGO_BIN_EXE_toboe")),
        },
        runtime_dir: p.join("no-runtime"),
        home: p.join("home"),
        server_env: vec![
            (
                "PATH".into(),
                format!("{}:/usr/bin:/bin", p.join("bin").display()),
            ),
            ("PASSME".into(), "s3cret-value".into()),
            ("LEAK".into(), "leaked".into()),
        ],
    };
    let w = toboe::runtime::sandbox::wrap_with(
        &cfg,
        &ws,
        std::slice::from_ref(&ws_root),
        "claude",
        &[],
        &toboe::runtime::sandbox::EnvSpec {
            explicit: &none,
            pass: &pass,
        },
        &ctx,
    )
    .unwrap();
    assert!(
        !w.args.iter().any(|a| a.contains("s3cret-value")),
        "the value never appears in the typed line"
    );
    let (cmd, args) = (w.command, w.args);
    // herdr の pane の環境：`PASSME`（渡す）と、`LEAK`（渡さない）
    let mut pane_env = w.env;
    pane_env.insert("LEAK".into(), "leaked".into());
    let rt = HerdrRuntime::connect(h.socket()).await.unwrap();
    let id = SessionId::generate();
    let spec = AgentSpec {
        forward_ports: vec![],
        session_id: id.clone(),
        agent: cmd,
        args,
        cwd: ws.clone(),
        env: pane_env,
        backend: Default::default(),
        roots: vec![],
    };
    rt.start(&spec)
        .await
        .expect("the sandboxed agent is detected");
    let out = ws.join("out.log");
    eventually("the agent wrote its report", || async {
        std::fs::read_to_string(&out).is_ok_and(|s| s.contains("write-ok") && s.contains("home="))
    })
    .await;
    let report = std::fs::read_to_string(&out).unwrap();
    let parts: Vec<&str> = report.split("--\n").collect();
    assert_eq!(parts[0].trim(), "", "hidden dir is empty: {report}");
    assert!(
        parts[1].contains("No such file"),
        "home is hidden: {report}"
    );
    assert_eq!(parts[2].trim(), "kept", "shared file is visible: {report}");
    assert!(
        parts[3].contains("No such file"),
        "other roots are hidden: {report}"
    );
    assert!(parts[4].contains("write-ok"));
    assert!(
        parts[5].contains("denied") && !report.contains("wrote-bin"),
        "{report}"
    );
    assert!(
        parts[6].starts_with("readonly")
            && parts[6].contains("Read-only")
            && !report.contains("wrote-ro"),
        "share_ro is read-only: {report}"
    );
    // 環境変数：許可したものと、`pass` だけ。ほかは、引き継がない
    assert_eq!(
        parts[7].trim(),
        format!(
            "pass=s3cret-value leak=unset home={}",
            p.join("home").display()
        ),
        "{report}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("home/ro.txt")).unwrap(),
        "readonly"
    );
    assert!(
        ws.join("written").exists(),
        "the workspace is writable from inside"
    );
    assert!(hidden.join("herdr.sock").exists(), "outside is untouched");
    let _ = rt
        .stop(
            &RuntimeHandle::new(id),
            &StopMode::Force,
            Duration::from_secs(5),
        )
        .await;
}
