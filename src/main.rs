use std::path::PathBuf;
use std::process::ExitCode;

use toboe::config::Config;

const USAGE: &str = "\
usage: toboe --config <path> [--check-config]
       toboe cert <issue|fingerprint|revoke> ...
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
        // 設定ファイルの所有者以外（root の `sudo` など）で動かしたときは、飛ばす
        let problems = if toboe::perms::runs_as_owner_of(&args.config) {
            toboe::perms::check(&config, &args.config)
        } else {
            eprintln!(
                "toboe: skipping the permission check (not running as the owner of the config file)"
            );
            Vec::new()
        };
        for p in &problems {
            eprintln!("toboe: {p}");
        }
        if !problems.is_empty() && toboe::perms::strict() {
            eprintln!("toboe: refusing to start: file permissions are too loose");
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
