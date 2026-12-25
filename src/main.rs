use std::path::PathBuf;
use std::process::ExitCode;

use toboe::config::Config;

const USAGE: &str = "\
usage: toboe --config <path> [--check-config]
       toboe cert <issue|fingerprint|revoke|export> ...
       toboe config <share|mise-tools> ...          (edits the config; used by install.sh)
       toboe acp-host --socket <path> --allow <adapter> ...   (runs ACP adapters; see docs/design.md 7)
       toboe net-bridge --listen 127.0.0.1:<port> --socket <path>   (inside the sandbox; see #43)
       toboe ctl [options] <command> ...            (the client; run `toboe ctl` for help)

  --config <path>   path of the config file (TOML)
  --check-config    validate the config and exit
  -h, --help        show this help
  -V, --version     show the version
";

struct Args {
    config: PathBuf,
    check_only: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut config = None;
    let mut check_only = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => {
                let path = args.next().ok_or("--config needs a path")?;
                config = Some(PathBuf::from(path));
            }
            "--check-config" => check_only = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("toboe {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    let config = config.ok_or("--config is required")?;
    Ok(Args { config, check_only })
}

const ACP_HOST_USAGE: &str = "\
usage: toboe acp-host --config <path> --socket <path> --allow <adapter> [--allow <adapter>]... [--mode <octal>]

  --config <path>   toboe's config file. Only [sandbox] is checked; the adapters always run inside bwrap

  --socket <path>   Unix socket to listen on (an existing socket file is replaced)
  --allow <path>    absolute path of an adapter that may be started (required, repeatable)
  --mode <octal>    permissions of the socket (default 660)
";

const NET_BRIDGE_USAGE: &str = "\
usage: toboe net-bridge --listen 127.0.0.1:<port> --socket <path> [--forward <port>]... [-- <command> [args]...]

  --listen <addr>   loopback address to listen on (inside the sandbox)
  --socket <path>   Unix socket of toboe's CONNECT proxy
  --forward <port>  also listen on <port> (127.0.0.1 and ::1) and relay to <port>.sock next to --socket (repeatable)
  -- <command>      start the command after listening, and exit when it exits (with its status)
";

/// `toboe net-bridge`: サンドボックスの中で `127.0.0.1:<port>` を待ち受け、toboe のプロキシの Unix ソケットへ中継する（#43）。
async fn net_bridge(args: &[String]) -> Result<u8, String> {
    let (mut listen, mut socket) = (None, None);
    let mut command: Vec<String> = Vec::new();
    let mut forward: Vec<u16> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().ok_or(format!("{a} needs a value"));
        match a.as_str() {
            "--listen" => {
                let addr: std::net::SocketAddr = value()?
                    .parse()
                    .map_err(|_| "--listen must be <ip>:<port>")?;
                // 中継は、サンドボックスの中のループバックだけで待つ（外には出さない）
                if !addr.ip().is_loopback() {
                    return Err("--listen must be a loopback address".into());
                }
                listen = Some(addr);
            }
            "--socket" => socket = Some(PathBuf::from(value()?)),
            "--forward" => forward.push(
                value()?
                    .parse()
                    .map_err(|_| "--forward must be a port number")?,
            ),
            "--" => {
                command = it.by_ref().cloned().collect();
                break;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    let listen = listen.ok_or("--listen is required")?;
    let socket = socket.ok_or("--socket is required")?;
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .map_err(|e| format!("cannot listen on {listen}: {e}"))?;
    // 許可したポート（#69）：プロキシのソケットの隣にある、ポートごとのソケットへ中継する。このプロセスが終わるまで続く
    // `localhost` は `::1` を先に返すので、`[::1]` でも待ち受ける（IPv6 が使えなければ、`127.0.0.1` だけ）
    for port in forward {
        let path = socket.with_file_name(toboe::runtime::net_session::forward_socket_name(port));
        for ip in [
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        ] {
            let addr = std::net::SocketAddr::new(ip, port);
            let l = match tokio::net::TcpListener::bind(addr).await {
                Ok(l) => l,
                Err(e) if ip.is_ipv6() && no_ipv6(&e) => continue,
                Err(e) => return Err(format!("cannot listen on {addr}: {e}")),
            };
            tokio::spawn(toboe::runtime::net_proxy::serve_bridge(
                l,
                path.clone(),
                toboe::runtime::net_proxy::BridgeConfig::forward(),
                std::future::pending(),
            ));
        }
    }
    // コマンドを付けたときは、エージェントの端末（pane）に出るので、ログは出さない
    if !command.is_empty() {
        return net_bridge_with_command(listener, socket, command).await;
    }
    toboe::logging::init();
    tracing::info!(port = listen.port(), "net bridge listening");
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| e.to_string())?;
    toboe::runtime::net_proxy::serve_bridge(
        listener,
        socket,
        toboe::runtime::net_proxy::BridgeConfig::default(),
        async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        },
    )
    .await;
    Ok(0)
}

/// IPv6 が使えない環境での、`[::1]` の bind の失敗か。
fn no_ipv6(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::AddrNotAvailable || e.raw_os_error() == Some(libc::EAFNOSUPPORT)
}

/// 待ち受けを始めてから、コマンド（エージェント）を起動する。コマンドが終わったら、終わる（その終了コードで）。
/// `SIGTERM`・`SIGHUP` は、コマンドへ渡す（`SIGINT` は、端末が、コマンドにも直接送る）。
async fn net_bridge_with_command(
    listener: tokio::net::TcpListener,
    socket: PathBuf,
    command: Vec<String>,
) -> Result<u8, String> {
    use std::os::unix::process::ExitStatusExt;
    use tokio::signal::unix::{SignalKind, signal};
    let sig = |k| signal(k).map_err(|e| e.to_string());
    let (mut term, mut hup, mut int) = (
        sig(SignalKind::terminate())?,
        sig(SignalKind::hangup())?,
        sig(SignalKind::interrupt())?,
    );
    let mut child = tokio::process::Command::new(&command[0])
        .args(&command[1..])
        .spawn()
        .map_err(|e| format!("cannot start the command: {e}"))?;
    let pid = child.id().and_then(|p| i32::try_from(p).ok());
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let bridge = tokio::spawn(toboe::runtime::net_proxy::serve_bridge(
        listener,
        socket,
        toboe::runtime::net_proxy::BridgeConfig::default(),
        async move {
            let _ = stopped.await;
        },
    ));
    let forward = |s: i32| {
        if let Some(pid) = pid {
            // SAFETY: `kill` は、プロセス ID とシグナル番号を渡すだけ（メモリには触れない）
            unsafe { libc::kill(pid, s) };
        }
    };
    let status = loop {
        tokio::select! {
            s = child.wait() => break s.map_err(|e| e.to_string())?,
            _ = term.recv() => forward(libc::SIGTERM),
            _ = hup.recv() => forward(libc::SIGHUP),
            _ = int.recv() => {}
        }
    };
    let _ = stop.send(());
    let _ = bridge.await;
    Ok(match (status.code(), status.signal()) {
        (Some(c), _) => c as u8,
        (None, Some(s)) => 128u8.saturating_add(s as u8),
        _ => 1,
    })
}

/// `toboe acp-host`: ACP のアダプタを持つ常駐プロセス（設計 7 章）。
async fn acp_host(args: &[String]) -> Result<(), String> {
    let (mut socket, mut allow, mut mode, mut config) = (None, Vec::new(), 0o660u32, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().ok_or(format!("{a} needs a value"));
        match a.as_str() {
            "--socket" => {
                let p = PathBuf::from(value()?);
                // 親のディレクトリを隠すので、相対パスでは、親が決まらない（`--allow` と同じ）
                if !p.is_absolute() {
                    return Err("--socket needs an absolute path".into());
                }
                socket = Some(p);
            }
            "--config" => config = Some(PathBuf::from(value()?)),
            "--allow" => {
                let p = PathBuf::from(value()?);
                if !p.is_absolute() {
                    return Err("--allow needs an absolute path".into());
                }
                allow.push(p);
            }
            "--mode" => {
                mode = u32::from_str_radix(value()?, 8).map_err(|_| "--mode must be octal")?;
                if mode & !0o770 != 0 {
                    return Err("--mode must not give anything to others".into());
                }
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    let socket = socket.ok_or("--socket is required")?;
    // セッションごとのプロキシのソケットは、ホストのソケットのディレクトリの下（隠れている）に置く。
    // パスが Unix ソケットの上限を超えるなら、セッションの起動のたびに失敗するので、ここで止める
    let net_base = socket
        .parent()
        .unwrap_or(std::path::Path::new("/"))
        .join("net");
    toboe::runtime::net_session::check_socket_path_len(&net_base)
        .map_err(|e| format!("refusing to start: {e}; use a shorter --socket path"))?;
    if allow.is_empty() {
        return Err("at least one --allow is required".into());
    }
    let config_path = config.ok_or("--config is required")?;
    let text = std::fs::read_to_string(&config_path)
        .map_err(|e| format!("cannot read {}: {e}", config_path.display()))?;
    let config = toboe::config::Config::parse_for_acp_host(&text, &config_path)
        .map_err(|e| format!("{}: {e}", config_path.display()))?;
    // 隠せない・包めない環境では、起動しない
    toboe::runtime::sandbox::self_test()
        .map_err(|e| format!("refusing to start: the sandbox does not work here: {e}"))?;
    let auto = toboe::runtime::sandbox::auto_hidden_for_acp_host(&config, &socket);
    let sandbox = config.sandbox.ok_or("the [sandbox] section is required")?;
    toboe::logging::init();
    let listener = toboe::acp::host::bind(&socket, mode)
        .map_err(|e| format!("cannot listen on {}: {e}", socket.display()))?;
    tracing::info!(socket = %socket.display(), adapters = allow.len(), "acp host listening");
    // 前の実行のプロキシの残りは、消す
    toboe::runtime::net_session::remove_stale(&net_base, &Default::default());
    let host = toboe::acp::host::Host::new(toboe::acp::host::HostConfig {
        allow,
        sandbox,
        auto,
        net_base,
        net_exe: std::env::current_exe()
            .map_err(|e| format!("cannot find the toboe executable: {e}"))?,
    });
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| e.to_string())?;
    host.serve(listener, async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    })
    .await;
    let _ = std::fs::remove_file(&socket);
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    // `toboe cert ...`: 証明書の発行と許可リストの編集（サーバは起動しない）
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.first().map(String::as_str) == Some("ctl") {
        if argv.len() == 1 || matches!(argv[1].as_str(), "-h" | "--help") {
            print!("{}", toboe::ctl::CTL_USAGE);
            return ExitCode::SUCCESS;
        }
        return match toboe::ctl::run(&argv[1..], &mut std::io::stdout()).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("toboe: {e}");
                if matches!(e, toboe::ctl::CtlError::Usage(_)) {
                    eprintln!("(toboe ctl --help shows the usage)");
                }
                ExitCode::FAILURE
            }
        };
    }
    if argv.first().map(String::as_str) == Some("net-bridge") {
        return match net_bridge(&argv[1..]).await {
            Ok(code) => ExitCode::from(code),
            Err(e) => {
                eprintln!("toboe net-bridge: {e}\n\n{NET_BRIDGE_USAGE}");
                ExitCode::FAILURE
            }
        };
    }
    if argv.first().map(String::as_str) == Some("acp-host") {
        return match acp_host(&argv[1..]).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("toboe acp-host: {e}\n\n{ACP_HOST_USAGE}");
                ExitCode::FAILURE
            }
        };
    }
    if argv.first().map(String::as_str) == Some("cert") {
        return match toboe::certs::run(&argv[1..], &mut std::io::stdout()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("toboe: {e}");
                if matches!(e, toboe::certs::CertError::Invalid(_)) {
                    eprintln!("\n{}", toboe::certs::CERT_USAGE);
                }
                ExitCode::FAILURE
            }
        };
    }

    if argv.first().map(String::as_str) == Some("config") {
        return match toboe::config_edit::run(&argv[1..], &mut std::io::stdout()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("toboe: {e}\n\n{}", toboe::config_edit::CONFIG_USAGE);
                ExitCode::FAILURE
            }
        };
    }

    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("toboe: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    toboe::logging::init();

    let config = match Config::load(&args.config) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("{e}");
            return ExitCode::FAILURE;
        }
    };

    if args.check_only {
        // 権限の確認も行う（`ExecStartPre=` で、起動の前に分かる）。`TOBOE_PERMS_STRICT=0` なら、警告だけ
        // root（euid 0）で動かしたときは、「自分の所有」の検査がすべて外れるため、飛ばす
        let problems = match toboe::perms::check_for_check_config(&config, &args.config) {
            toboe::perms::CheckConfigPerms::Checked(problems) => problems,
            toboe::perms::CheckConfigPerms::SkippedAsRoot => {
                eprintln!("toboe: skipping the permission check (running as root)");
                Vec::new()
            }
        };
        for p in &problems {
            eprintln!("toboe: {p}");
        }
        if !problems.is_empty() && toboe::perms::strict() {
            eprintln!("toboe: refusing to start: file permissions are too loose");
            return ExitCode::FAILURE;
        }
        // エージェントを包めるか（`ExecStartPre=` で、起動の前に分かる）
        if let Err(e) = toboe::runtime::sandbox::self_test() {
            eprintln!("toboe: refusing to start: the sandbox does not work here: {e}");
            return ExitCode::FAILURE;
        }
        // 起動のときと同じ、起動の前の検査（中継の実行ファイル、プロキシのソケットのパスの長さ）
        if let Err(e) = toboe::server::preflight(&config) {
            eprintln!("toboe: {e}");
            return ExitCode::FAILURE;
        }
        // コマンドラインツールとしての出力
        println!(
            "ok: {} clients, {} profiles",
            config.clients.len(),
            config.profiles.len()
        );
        return ExitCode::SUCCESS;
    }

    match toboe::server::run(config, args.config).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            ExitCode::FAILURE
        }
    }
}
