use std::path::PathBuf;
use std::process::ExitCode;

use toboe::config::Config;

const USAGE: &str = "\
usage: toboe --config <path> [--check-config]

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

fn main() -> ExitCode {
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
        // コマンドラインツールとしての出力
        println!(
            "ok: {} clients, {} profiles",
            config.clients.len(),
            config.profiles.len()
        );
        return ExitCode::SUCCESS;
    }

    tracing::info!(
        clients = config.clients.len(),
        profiles = config.profiles.len(),
        "config loaded"
    );
    // TODO: サーバの起動は #2（mTLS）、#3（bind）、#7（API）で実装する
    tracing::error!("the server is not implemented yet");
    ExitCode::FAILURE
}
