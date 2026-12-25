//! エージェントを bubblewrap（`bwrap`）で包む（設計 5.5、#12）。
//!
//! エージェントは herdr と同じユーザーで動くので、そのままでは herdr のソケットに接続でき、
//! プロファイルの制限を回避して任意のコマンドを起動できる。そこで、pane に入力する
//! `exec <agent> ...` を `exec bwrap ... -- <agent> ...` に置き換え、次のものを見えなくする。
//!
//! - `hide` のディレクトリ（herdr・ACP ホストのソケット、toboe の設定とデータ）
//! - ホーム（`home`）。必要な認証情報だけを `share` で戻す
//! - ワークスペースのルート。**起動するワークスペースだけ**を、bind mount で戻す
//!
//! ここは、引数を作るだけの純粋な関数。

use std::path::{Path, PathBuf};

use crate::config::Sandbox;

/// 解決できなかった。**どのパスかは、含めない**（ログに出るので。`docs/development.md`）。
#[derive(Debug, thiserror::Error)]
#[error("the sandbox path for {what} could not be resolved ({kind})")]
pub struct SandboxError {
    pub what: &'static str,
    pub kind: std::io::ErrorKind,
}

/// 設定のパスを、実在する正規のパスにする。ないものは `Ok(None)`（飛ばす）。
/// シンボリックリンクは、解決先にする（`bwrap` は、リンクの上に mount できない）。
/// 「ない」以外のエラー（権限、リンクの輪など）は、`Err`。
fn resolve(p: &Path) -> Result<Option<PathBuf>, std::io::ErrorKind> {
    match std::fs::canonicalize(p) {
        Ok(r) => Ok(Some(r)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.kind()),
    }
}

/// 隠すディレクトリ。ディレクトリでないものは飛ばす。**解決できなければ、`Err`（fail-closed）**：
/// 隠せていないまま、エージェントを起動してはいけない。
fn resolve_hide(p: &Path, what: &'static str) -> Result<Option<PathBuf>, SandboxError> {
    let r = resolve(p).map_err(|kind| SandboxError { what, kind })?;
    Ok(r.filter(|r| r.is_dir()))
}

/// 必須のパス。ないものも、解決できないものも、失敗（起動しない）。
fn resolve_required(p: &Path, what: &'static str) -> Result<PathBuf, SandboxError> {
    match resolve(p) {
        Ok(Some(r)) => Ok(r),
        Ok(None) => Err(SandboxError {
            what,
            kind: std::io::ErrorKind::NotFound,
        }),
        Err(kind) => Err(SandboxError { what, kind }),
    }
}

/// 戻すもの・ルート。解決できなければ、警告を出して飛ばす（見えなくなる側の失敗なので、安全）。
fn resolve_lenient(p: &Path, what: &'static str, dirs_only: bool) -> Option<PathBuf> {
    match resolve(p) {
        Ok(r) => r.filter(|r| !dirs_only || r.is_dir()),
        Err(kind) => {
            tracing::warn!(
                what,
                ?kind,
                "a sandbox path could not be resolved; skipping it"
            );
            None
        }
    }
}

/// ユーザーのランタイムディレクトリ（`$XDG_RUNTIME_DIR`、なければ `/run/user/<実効 uid>`）。
/// セッションバス（systemd のユーザーマネージャを操作できる）や gpg-agent などのソケットがあるので、
/// 設定によらず、常に隠す。`--ro-bind / /` は、ソケットへの接続を防がない。
pub fn runtime_dir(env: Option<&str>, euid: u32) -> PathBuf {
    match env {
        Some(d) if Path::new(d).is_absolute() => PathBuf::from(d),
        _ => PathBuf::from(format!("/run/user/{euid}")),
    }
}

fn current_runtime_dir() -> PathBuf {
    let euid = rustix::process::geteuid().as_raw();
    runtime_dir(std::env::var("XDG_RUNTIME_DIR").ok().as_deref(), euid)
}

/// 実際のホームディレクトリ（`getpwuid` の値。環境変数 `HOME` は信用しない）。
pub fn real_home() -> Option<PathBuf> {
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStringExt;
    let uid = rustix::process::geteuid().as_raw();
    let mut buf = vec![0u8; 4096];
    loop {
        // SAFETY: `getpwuid_r` に、有効なバッファと出力先を渡す。結果は、バッファが生きている間にだけ読み、
        // `pw_dir`（NUL 終端）を、すぐに所有する値へコピーする。
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut out: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr().cast(), buf.len(), &mut out)
        };
        if rc == libc::ERANGE && buf.len() < 1 << 20 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || out.is_null() || pwd.pw_dir.is_null() {
            return None;
        }
        let dir = unsafe { CStr::from_ptr(pwd.pw_dir) }.to_bytes().to_vec();
        if dir.is_empty() {
            return None;
        }
        return Some(PathBuf::from(std::ffi::OsString::from_vec(dir)));
    }
}

/// 設定の書き漏れで露出しないよう、`hide` に書かなくても、自動で隠すもの（設計 5.5）。
/// 要素は `(何か, パス)`。何か、は、メッセージ用（パスは含めない）。
#[derive(Debug, Default, Clone)]
pub struct AutoHidden {
    /// 空の tmpfs で覆うディレクトリ。
    pub dirs: Vec<(&'static str, PathBuf)>,
    /// ファイルごと隠すもの（`/dev/null` を、上に bind する）。ソケットも、ここ。
    pub files: Vec<(&'static str, PathBuf)>,
}

/// ホームの外にある、既知の外部ソケット。つながると、サンドボックスの外で、何かができてしまう
/// （Docker・podman は root 相当、tailscaled は tailnet の操作、システムバスは polkit 経由の操作）。
/// `AutoHidden` で、既知の外部ソケットに付ける名前。
pub const EXTERNAL_SOCKET: &str = "a well-known external socket";

pub const EXTERNAL_SOCKETS: [&str; 5] = [
    "/run/docker.sock",
    "/var/run/docker.sock",
    "/run/podman/podman.sock",
    "/run/tailscale/tailscaled.sock",
    "/run/dbus/system_bus_socket",
];

/// 設定から、自動で隠すものを集める。
///
/// - ファイルごと：設定ファイル、TLS の鍵・証明書、`client_ca`（親ディレクトリに頼らない）
/// - ディレクトリ：SQLite（`-wal` / `-shm` / `-journal` を含む）の親、監査ログ、herdr と ACP のソケットの親、`$XDG_RUNTIME_DIR`
/// - ファイルとして：既知の外部ソケット
///
/// 制限：パス単位で隠す（`--tmpfs` / `--ro-bind /dev/null`）ため、隠したファイルへのハードリンクや、
/// ホスト側の別の bind mount の先がワークスペースや `share` から見える場合は、その別パスから読めてしまう。
pub fn auto_hidden(cfg: &crate::config::Config) -> AutoHidden {
    let mut a = AutoHidden::default();
    if let Some(p) = &cfg.path {
        a.files.push(("config file", p.clone()));
    }
    a.files.push(("server.tls_key", cfg.server.tls_key.clone()));
    a.files
        .push(("server.tls_cert", cfg.server.tls_cert.clone()));
    a.files
        .push(("server.client_ca", cfg.server.client_ca.clone()));
    if let Some(d) = cfg.sessions.db_path.parent() {
        a.dirs.push(("sessions.db_path directory", d.to_path_buf()));
    }
    a.dirs.push(("audit.dir", cfg.audit.dir.clone()));
    if let Some(d) = cfg.runtime.herdr.socket.parent() {
        a.dirs
            .push(("runtime.herdr.socket directory", d.to_path_buf()));
    }
    if let Some(d) = cfg.runtime.acp.as_ref().and_then(|x| x.socket.parent()) {
        a.dirs
            .push(("runtime.acp.socket directory", d.to_path_buf()));
    }
    a.dirs.push(("runtime_dir", current_runtime_dir()));
    for s in EXTERNAL_SOCKETS {
        a.files
            .push(("a well-known external socket", PathBuf::from(s)));
    }
    a
}

/// `toboe acp-host` 用：`auto_hidden` に、このホスト自身のソケットのディレクトリを足す
/// （設定の `runtime.acp` と、`--socket` が違っていても、隠れるように）。
pub fn auto_hidden_for_acp_host(cfg: &crate::config::Config, socket: &Path) -> AutoHidden {
    let mut a = auto_hidden(cfg);
    if let Some(d) = socket.parent() {
        a.dirs.push(("acp host socket directory", d.to_path_buf()));
    }
    a
}

/// 起動のときの、サーバ側の状況。テストで差し替えられるよう、分けてある。
pub struct Ctx {
    pub runtime_dir: PathBuf,
    /// 実際のホーム。常に、空の tmpfs で覆う。
    pub home: PathBuf,
    /// サーバ（toboe）の環境変数。エージェントに渡すものの、値の取得元。
    pub server_env: Vec<(String, String)>,
    /// 自動で隠すもの（設定から）。
    pub auto: AutoHidden,
    /// ネットワーク（プロキシのソケットと、中継を動かす `toboe`）。エージェントは、必ず、ネットワークの名前空間を分ける（#43）。
    pub net: NetAttach,
}

/// サンドボックスの中の、プロキシのソケットのディレクトリ（`/tmp` は、`--tmpfs`）。
pub const NET_DIR_IN: &str = "/tmp/.toboe-net";
/// サンドボックスの中の、プロキシのソケット。
pub const NET_SOCKET_IN: &str = "/tmp/.toboe-net/proxy.sock";
/// サンドボックスの中の、中継が待ち受けるポート（ネットワークの名前空間は、サンドボックスごとなので、固定でよい）。
pub const NET_PORT: u16 = 3128;

/// サンドボックスへつなぐ、ネットワークの口。
#[derive(Debug, Clone)]
pub struct NetAttach {
    /// プロキシのソケット（`proxy.sock`）を置いたディレクトリ（ホスト側）。`NET_DIR_IN` に、読み取り専用で bind する。
    pub dir: PathBuf,
    /// 中継（`toboe net-bridge`）を動かす `toboe` の実行ファイル。中から実行できるよう、同じパスに、読み取り専用で bind する。
    pub exe: PathBuf,
    /// 許可したホストのポート（#69）。中継が、中の `127.0.0.1` の同じ番号で待ち受ける。
    pub forward_ports: Vec<u16>,
}

static TOBOE_EXE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// 動いている `toboe` の実行ファイルのパスを、**一度だけ**解決して持つ（起動時に呼ぶ）。
/// 起動したあとに、パッケージの更新などで、ファイルが置き換えられても（`/proc/self/exe` が `(deleted)` になる）、
/// 同じパスの新しい実行ファイルを使う。
pub fn toboe_exe() -> Result<&'static Path, SandboxError> {
    once_path(&TOBOE_EXE, std::env::current_exe)
}

/// `cell` が空のときだけ、`resolve` を呼ぶ（呼ぶのは、一度だけ）。
fn once_path(
    cell: &std::sync::OnceLock<PathBuf>,
    resolve: impl FnOnce() -> std::io::Result<PathBuf>,
) -> Result<&Path, SandboxError> {
    if let Some(p) = cell.get() {
        return Ok(p);
    }
    let p = resolve().map_err(|e| SandboxError {
        what: "toboe executable",
        kind: e.kind(),
    })?;
    Ok(cell.get_or_init(|| p))
}

impl NetAttach {
    /// 動いている `toboe` 自身を、中継に使う（実行ファイルは、起動時に解決したもの）。
    pub fn current(dir: &Path, forward_ports: &[u16]) -> Result<Self, SandboxError> {
        Ok(Self {
            dir: dir.to_path_buf(),
            exe: toboe_exe()?.to_path_buf(),
            forward_ports: forward_ports.to_vec(),
        })
    }
}

/// 起動時の検査：中継を動かす `toboe` の実行ファイルが、エージェントから隠す範囲の下にない。
/// 下にあると、サンドボックスの中から実行できず、すべてのセッションが起動に失敗する。
pub fn check_toboe_exe(cfg: &Sandbox, auto: &AutoHidden) -> Result<(), String> {
    let exe = toboe_exe().map_err(|e| e.to_string())?;
    let exe = std::fs::canonicalize(exe).map_err(|e| {
        format!(
            "the toboe executable ({}) cannot be found; restart toboe from an installed binary",
            e.kind()
        )
    })?;
    let ctx = Ctx::current(
        auto.clone(),
        NetAttach {
            dir: PathBuf::new(),
            exe: exe.clone(),
            forward_ports: vec![],
        },
    )
    .map_err(|e| e.to_string())?;
    let (hide, hide_files) = hidden_paths(cfg, &ctx).map_err(|e| e.to_string())?;
    if hide.iter().chain(&hide_files).any(|h| exe.starts_with(h)) {
        return Err(format!(
            "the toboe executable ({}) is under a path hidden from the agent ([sandbox].hide or an automatic one); \
             the sandbox could not run it. Install toboe somewhere else (for example ~/.local/bin)",
            exe.display()
        ));
    }
    Ok(())
}

impl Ctx {
    pub fn current(auto: AutoHidden, net: NetAttach) -> Result<Self, SandboxError> {
        Ok(Self {
            auto,
            net,
            runtime_dir: current_runtime_dir(),
            home: real_home().ok_or(SandboxError {
                what: "home",
                kind: std::io::ErrorKind::NotFound,
            })?,
            server_env: std::env::vars().collect(),
        })
    }
}

/// エージェントに渡す環境変数の、プロファイルでの指定。
pub struct EnvSpec<'a> {
    /// 値まで書いた変数（パスなど。秘密は書かない）。
    pub explicit: &'a std::collections::BTreeMap<String, String>,
    /// サーバの環境から、値を取る変数の名前。値は、画面に出ないよう、pane の環境経由で渡す。
    pub pass: &'a [String],
}

/// herdr の pane に入力する起動の指定（`wrap` の結果）。
///
/// `wrap_host` の結果（[`HostLaunch`]）とは、型が違う：どちらの起動の仕方も、もう一方の結果には使えない（コンパイルできない）。
pub struct PaneLaunch {
    /// 起動するコマンド（PATH から探す `bwrap`）。
    pub command: String,
    pub args: Vec<String>,
    /// pane の環境に足す変数（`pass` の値）。`args` の中から、`$NAME` で参照される。
    pub env: std::collections::BTreeMap<String, String>,
}

/// `Debug` は、変数の値（API トークンなど）を出さない（名前だけ）。
impl std::fmt::Debug for PaneLaunch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaneLaunch")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// `toboe acp-host` が起動する `bwrap` の指定（`wrap_host` の結果）。
///
/// **フィールドは、非公開**：`bwrap` を、環境を引き継いだまま（サーバの API トークンなどが、エージェントへ漏れる形で）
/// 起動できないように、起動は [`HostLaunch::command`] だけにする。
pub struct HostLaunch {
    command: String,
    args: Vec<String>,
    /// `bwrap` のプロセス自身の環境にする変数。値を `bwrap` の引数（`/proc/<pid>/cmdline`、`ps` で、見える）に載せないため。
    process_env: std::collections::BTreeMap<String, String>,
}

/// `Debug` は、変数の値を出さない（名前だけ）。
impl std::fmt::Debug for HostLaunch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostLaunch")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &self.process_env.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl HostLaunch {
    /// `bwrap` を起動する `Command`。**環境を空にしてから、許可した変数だけを入れる**。
    /// 呼び出し側が環境の扱いを忘れても、サーバの環境（API トークンなど）が、エージェントへ漏れない形にするため、
    /// `bwrap` の起動は、これを通す。
    pub fn command(&self) -> std::process::Command {
        let mut c = std::process::Command::new(&self.command);
        c.args(&self.args).env_clear().envs(&self.process_env);
        c
    }
}

/// `wrap_mode` の結果（公開しない。`PaneLaunch` か `HostLaunch` に、仕立てる）。
struct Built {
    args: Vec<String>,
    pane_env: std::collections::BTreeMap<String, String>,
    process_env: std::collections::BTreeMap<String, String>,
}

/// 環境変数の渡し方。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnvMode {
    /// herdr の pane：`--clearenv` と `--setenv`。`TERM` は pane の端末の参照。値は、pane の環境から。
    Pane,
    /// `toboe acp-host`：`bwrap` のプロセスの環境で渡す（`--clearenv` は付けない。引数に値を載せない）。端末はない。
    Process,
}

/// 環境変数の許可リスト。`bwrap --clearenv` のあとに、これだけを `--setenv` する。
/// 返すのは、`(名前, 値)`。値が `env_ref` なら、pane の環境の参照。
///
/// - 常に：`HOME`（実際のホーム）、`PATH`、`LANG`、`LC_*`（サーバの環境から）、`TERM`（pane の端末のもの）
/// - プロファイルの `env`（値つき）と `pass`（名前だけ。サーバの環境から値を取る）
fn allowed_env(
    ctx: &Ctx,
    env: &EnvSpec,
    term: bool,
) -> (
    Vec<(String, String)>,
    std::collections::BTreeMap<String, String>,
) {
    use crate::runtime::shell::env_ref;
    let clean = |v: &str| !v.chars().any(char::is_control);
    let mut out: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    let mut pane = std::collections::BTreeMap::new();
    out.insert("HOME".into(), ctx.home.to_string_lossy().into_owned());
    // 端末の種類は、pane（herdr が作る端末）のもの。サーバ（systemd）の環境には、ない
    if term {
        out.insert("TERM".into(), env_ref("TERM"));
    }
    for (k, v) in &ctx.server_env {
        let wanted = k == "PATH" || k == "LANG" || (k.starts_with("LC_") && k.len() > 3);
        let plain = k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if wanted && plain && clean(v) {
            out.insert(k.clone(), v.clone());
        }
    }
    // 外への通信は、プロキシ経由だけ（直接つなぐ道は、ネットワークの名前空間で塞いでいる）。中継は、`NET_PORT` で待つ
    let proxy = format!("http://127.0.0.1:{NET_PORT}");
    for k in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
        out.insert(k.into(), proxy.clone());
    }
    for k in ["NO_PROXY", "no_proxy"] {
        out.insert(k.into(), "localhost,127.0.0.1,::1".into());
    }
    for (k, v) in env.explicit {
        out.insert(k.clone(), v.clone());
    }
    for name in env.pass {
        if let Some((_, v)) = ctx.server_env.iter().find(|(k, _)| k == name)
            && clean(v)
        {
            out.insert(name.clone(), env_ref(name));
            pane.insert(name.clone(), v.clone());
        }
    }
    (out.into_iter().collect(), pane)
}

/// 設定から、`bwrap` に渡す引数を作る。**パスは、ここで解決する**：存在しないものは飛ばし、
/// シンボリックリンクは解決先を使う（`workspace_roots` の扱いと同じ）。
///
/// 存在しない `hide` は飛ばすので、あとからできたディレクトリは、見えてしまう（`docs/deployment.md`）。
#[allow(clippy::too_many_arguments)] // 起動の仕方を型で絞るため、必須の引数を省略可能にしない（net も必須）
pub fn wrap(
    cfg: &Sandbox,
    workspace: &Path,
    roots: &[PathBuf],
    agent: &str,
    args: &[String],
    env: &EnvSpec,
    auto: AutoHidden,
    net: NetAttach,
) -> Result<PaneLaunch, SandboxError> {
    wrap_with(
        cfg,
        workspace,
        roots,
        agent,
        args,
        env,
        &Ctx::current(auto, net)?,
    )
}

/// `wrap`。サーバ側の状況を、引数で渡す（テスト用）。
pub fn wrap_with(
    cfg: &Sandbox,
    workspace: &Path,
    roots: &[PathBuf],
    agent: &str,
    args: &[String],
    env: &EnvSpec,
    ctx: &Ctx,
) -> Result<PaneLaunch, SandboxError> {
    let b = wrap_mode(cfg, workspace, roots, agent, args, env, ctx, EnvMode::Pane)?;
    Ok(PaneLaunch {
        command: "bwrap".into(),
        args: b.args,
        env: b.pane_env,
    })
}

/// `toboe acp-host` 用の `wrap`。環境変数は、`bwrap` の引数ではなく、`HostLaunch`（起動は `HostLaunch::command`。`bwrap` のプロセスの環境になる）で返す。
/// 値（`env_pass` の API トークンなど）が、`/proc/<pid>/cmdline` や `ps` に出ないようにするため。端末はないので、`TERM` は設定しない。
#[allow(clippy::too_many_arguments)] // 起動の仕方を型で絞るため、必須の引数を省略可能にしない（net も必須）
pub fn wrap_host(
    cfg: &Sandbox,
    workspace: &Path,
    roots: &[PathBuf],
    agent: &str,
    args: &[String],
    env: &std::collections::BTreeMap<String, String>,
    auto: AutoHidden,
    net: NetAttach,
) -> Result<HostLaunch, SandboxError> {
    wrap_host_with(
        cfg,
        workspace,
        roots,
        agent,
        args,
        env,
        &Ctx::current(auto, net)?,
    )
}

/// `wrap_host`。サーバ側の状況を、引数で渡す（テスト用）。
pub fn wrap_host_with(
    cfg: &Sandbox,
    workspace: &Path,
    roots: &[PathBuf],
    agent: &str,
    args: &[String],
    env: &std::collections::BTreeMap<String, String>,
    ctx: &Ctx,
) -> Result<HostLaunch, SandboxError> {
    let spec = EnvSpec {
        explicit: env,
        pass: &[],
    };
    let b = wrap_mode(
        cfg,
        workspace,
        roots,
        agent,
        args,
        &spec,
        ctx,
        EnvMode::Process,
    )?;
    Ok(HostLaunch {
        command: "bwrap".into(),
        args: b.args,
        process_env: b.process_env,
    })
}

#[allow(clippy::too_many_arguments)]
fn wrap_mode(
    cfg: &Sandbox,
    workspace: &Path,
    roots: &[PathBuf],
    agent: &str,
    args: &[String],
    env: &EnvSpec,
    ctx: &Ctx,
    mode: EnvMode,
) -> Result<Built, SandboxError> {
    let (hide, hide_files) = hidden_paths(cfg, ctx)?;
    // ホームは、設定ではなく、実際のものを、常に覆う（解決できなければ失敗）
    let home = resolve_hide(&ctx.home, "home")?;
    // 以下、`hide_files` を使う
    wrap_resolved(
        cfg, workspace, roots, agent, args, env, ctx, mode, hide, hide_files, home,
    )
}

/// 隠すディレクトリと、ファイルごと隠すもの（解決ずみ）。**どれも、解決できなければ失敗**（隠せないまま起動しない）。
fn hidden_paths(cfg: &Sandbox, ctx: &Ctx) -> Result<(Vec<PathBuf>, Vec<PathBuf>), SandboxError> {
    let mut hide = Vec::new();
    // 設定の `hide` と、常に隠すランタイムディレクトリ。どちらも、解決できなければ失敗
    for h in cfg
        .hide
        .iter()
        .map(|h| (h, "hide"))
        .chain([(&ctx.runtime_dir, "runtime_dir")])
    {
        if let Some(r) = resolve_hide(h.0, h.1)? {
            hide.push(r);
        }
    }
    // 自動で隠すもの。**どれも、解決できなければ失敗**（隠せないまま起動しない）。ないものは、飛ばす
    let mut hide_files: Vec<PathBuf> = Vec::new();
    for (what, d) in &ctx.auto.dirs {
        if let Some(r) = resolve_hide(d, what)? {
            hide.push(r);
        }
    }
    for (what, f) in &ctx.auto.files {
        let found = match resolve(f) {
            Ok(r) => r,
            // 他人の（root の）ディレクトリの奥にある外部ソケット：自分も入れないので、エージェントも、つなげない
            Err(std::io::ErrorKind::PermissionDenied) if *what == EXTERNAL_SOCKET => None,
            Err(kind) => return Err(SandboxError { what, kind }),
        };
        match found {
            Some(r) if !r.is_dir() => hide_files.push(r),
            _ => {}
        }
    }
    hide.sort();
    hide.dedup();
    hide_files.sort();
    hide_files.dedup();
    // 隠すディレクトリの中にあるファイルは、すでに隠れている（空の tmpfs の中に、mount 先がない）
    hide_files.retain(|f| !hide.iter().any(|d| f.starts_with(d)));
    Ok((hide, hide_files))
}

#[allow(clippy::too_many_arguments)]
fn wrap_resolved(
    cfg: &Sandbox,
    workspace: &Path,
    roots: &[PathBuf],
    agent: &str,
    args: &[String],
    env: &EnvSpec,
    ctx: &Ctx,
    mode: EnvMode,
    hide: Vec<PathBuf>,
    hide_files: Vec<PathBuf>,
    home: Option<PathBuf>,
) -> Result<Built, SandboxError> {
    let (allowed, pane_env) = allowed_env(ctx, env, mode == EnvMode::Pane);
    let (setenv, process_env) = match mode {
        EnvMode::Pane => (allowed, Default::default()),
        EnvMode::Process => (Vec::new(), allowed.into_iter().collect()),
    };
    let resolved = Resolved {
        hide,
        home,
        roots: roots
            .iter()
            .filter_map(|r| resolve_lenient(r, "workspace_roots", true))
            .collect(),
        share: cfg
            .share
            .iter()
            .filter_map(|s| resolve_lenient(s, "share", false))
            .collect(),
        share_ro: cfg
            .share_ro
            .iter()
            .filter_map(|s| resolve_lenient(s, "share_ro", false))
            .collect(),
        // 呼び出し側で解決ずみ。念のため、もう一度（なければ、そのまま）
        workspace: resolve_lenient(workspace, "workspace", false)
            .unwrap_or_else(|| workspace.to_path_buf()),
        net_dir: resolve_required(&ctx.net.dir, "net proxy socket directory")?,
        net_exe: resolve_required(&ctx.net.exe, "toboe executable")?,
        forward_ports: ctx.net.forward_ports.clone(),
        // `--unshare-pid` だけでは、外側の `bwrap` が終わっても、内側の `bwrap` とアダプタの子孫が残る。
        // host（ACP）の起動だけが、`bwrap` か、その親（host）が終わると、サンドボックスを止める。
        // pane の起動には付けない（herdr のエージェントの親は、pane のシェル）
        die_with_parent: mode == EnvMode::Process,
        env: setenv,
        clearenv: mode == EnvMode::Pane,
        hide_files,
    };
    // 隠すものの上に、ワークスペースや共有を戻せない（隠すものは、最後に mount する）。黙って隠れるより、失敗にする
    // 中継を動かす `toboe` の実行ファイルも、同じ（隠す範囲の下にあると、中から実行できない）
    let kept = std::iter::once(&resolved.workspace)
        .chain(std::iter::once(&resolved.net_exe))
        .chain(&resolved.share)
        .chain(&resolved.share_ro);
    for k in kept {
        if resolved
            .hide
            .iter()
            .chain(&resolved.hide_files)
            .any(|h| k.starts_with(h) || h.starts_with(k))
        {
            return Err(SandboxError {
                what: "overlap of a hidden path with the workspace or a share",
                kind: std::io::ErrorKind::InvalidInput,
            });
        }
    }
    Ok(Built {
        args: bwrap_args(&resolved, agent, args),
        pane_env,
        process_env,
    })
}

/// 解決ずみのパスと、環境変数。
pub struct Resolved {
    pub hide: Vec<PathBuf>,
    pub home: Option<PathBuf>,
    pub roots: Vec<PathBuf>,
    pub share: Vec<PathBuf>,
    pub share_ro: Vec<PathBuf>,
    /// ファイルごと隠すもの（`/dev/null` を上に bind する）。
    pub hide_files: Vec<PathBuf>,
    /// プロキシのソケットのディレクトリ（ホスト側。解決ずみ）。
    pub net_dir: PathBuf,
    /// 中継を動かす `toboe`（解決ずみ）。
    pub net_exe: PathBuf,
    /// 中継が、プロキシのほかに待ち受けるポート（#69）。
    pub forward_ports: Vec<u16>,
    /// `--die-with-parent` を付けるか（ACP の host の起動）。
    pub die_with_parent: bool,
    pub workspace: PathBuf,
    /// `--setenv` する変数（`--clearenv` のあと）。
    pub env: Vec<(String, String)>,
    /// `--clearenv` を付けるか（付けないときは、`bwrap` のプロセスの環境が、そのままエージェントに渡る）。
    pub clearenv: bool,
}

/// 起動時の自己テスト：`bwrap` が、この環境で動くか。動かなければ、エージェントを包めないので、
/// toboe を起動しない。Ubuntu 24.04 などは、AppArmor が、非特権のユーザー名前空間を制限している。
pub fn self_test() -> Result<(), String> {
    self_test_with("bwrap")
}

fn self_test_with(program: &str) -> Result<(), String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(program)
        .args(["--ro-bind", "/", "/", "--unshare-net", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            format!(
                "cannot run bwrap ({}); install bubblewrap (the sandbox is required)",
                e.kind()
            )
        })?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("bwrap did not finish within 10 seconds".into());
            }
            Err(e) => return Err(format!("cannot wait for bwrap ({})", e.kind())),
        }
    };
    if status.success() {
        return Ok(());
    }
    let mut msg = String::new();
    if let Some(mut e) = child.stderr.take() {
        use std::io::Read;
        let _ = e.by_ref().take(2000).read_to_string(&mut msg);
    }
    Err(format!(
        "`bwrap --ro-bind / / --unshare-net true` failed ({status}): {}. Unprivileged user namespaces may be \
         restricted (on Ubuntu 24.04: kernel.apparmor_restrict_unprivileged_userns, or an AppArmor \
         profile for bwrap)",
        msg.trim()
    ))
}

/// `bwrap` の引数の全部（`--` のあとに、エージェントと引数が続く）。
///
/// 並びが意味を持つ：あとの mount が、前の mount の上に重なる。
/// 全体を読み取り専用 → home → ルート → 共有 → ワークスペース → **隠す**。
/// 隠すものを最後にするのは、ワークスペースの中にある（リンクの解決で、そうなりうる）ものも、
/// ワークスペースの bind に上書きされず、隠れたままにするため。
pub fn bwrap_args(r: &Resolved, agent: &str, args: &[String]) -> Vec<String> {
    let p = |p: &Path| p.to_string_lossy().into_owned();
    let mut a: Vec<String> = Vec::new();
    let mut push = |parts: &[&str]| a.extend(parts.iter().map(|s| s.to_string()));

    push(&["--ro-bind", "/", "/"]);
    push(&["--dev", "/dev"]);
    push(&["--proc", "/proc"]);
    push(&["--tmpfs", "/tmp"]);
    // ほかのプロセス（herdr、toboe）が見えない・触れない
    push(&["--unshare-pid", "--unshare-ipc"]);
    if r.die_with_parent {
        push(&["--die-with-parent"]);
    }
    // ネットワークの名前空間を分ける（常に。逃げ道はない）。abstract ソケット、ホストの localhost、LAN、tailnet に、届かない。
    // 外へは、プロキシ（Unix ソケット）経由だけ
    push(&["--unshare-net"]);
    // 環境変数は、許可したものだけ（`SSH_AUTH_SOCK` や、API トークンを、引き継がない）
    if r.clearenv {
        push(&["--clearenv"]);
    }
    for (k, v) in &r.env {
        push(&["--setenv", k, v]);
    }

    if let Some(home) = &r.home {
        push(&["--tmpfs", &p(home)]);
    }
    for root in &r.roots {
        push(&["--tmpfs", &p(root)]);
    }
    for s in &r.share {
        push(&["--bind", &p(s), &p(s)]);
    }
    for s in &r.share_ro {
        push(&["--ro-bind", &p(s), &p(s)]);
    }
    // 中継（`toboe net-bridge`）を動かす `toboe` と、プロキシのソケット。ホームの tmpfs のあとに bind する（ホームの下に
    // あっても、見える）。**隠すものの下には、置けない**（隠すものは最後に mount するので、あとから隠れる。`toboe` の実行ファイルが
    // 隠す範囲の下にあれば、`wrap` が失敗にする）。ソケットのディレクトリは、別のパス（`NET_DIR_IN`）に bind するので、
    // 隠すものの下にあるホスト側のディレクトリでも、見える。ソケットへの connect は、読み取り専用でもできる
    push(&["--ro-bind", &p(&r.net_exe), &p(&r.net_exe)]);
    push(&["--ro-bind", &p(&r.net_dir), NET_DIR_IN]);
    // 起動するワークスペースだけを、書き込める形で戻す。bind mount なので、判定のあとに
    // パスを差し替えられても、エージェントには、ここで bind したものが見える（設計 5.3）
    push(&["--bind", &p(&r.workspace), &p(&r.workspace)]);
    for h in &r.hide {
        push(&["--tmpfs", &p(h)]);
    }
    for f in &r.hide_files {
        push(&["--ro-bind", "/dev/null", &p(f)]);
    }
    push(&["--chdir", &p(&r.workspace)]);
    // 中継を先に待ち受けさせてから、エージェントを起動する。エージェントが終われば、中継も終わる
    let port = NET_PORT.to_string();
    push(&[
        "--",
        &p(&r.net_exe),
        "net-bridge",
        "--listen",
        &format!("127.0.0.1:{port}"),
        "--socket",
        NET_SOCKET_IN,
    ]);
    for port in &r.forward_ports {
        push(&["--forward", &port.to_string()]);
    }
    push(&["--", agent]);
    a.extend(args.iter().cloned());
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pos(a: &[String], seq: &[&str]) -> usize {
        a.windows(seq.len())
            .position(|w| w.iter().zip(seq).all(|(x, y)| x == y))
            .unwrap_or_else(|| panic!("{seq:?} not in {a:?}"))
    }

    /// テスト用：サーバ側の状況を、固定して、`wrap_with` を呼ぶ（環境変数なし。ホームは、`cfg.home` か、ないパス）。
    fn tw(
        c: &Sandbox,
        ws: &Path,
        roots: &[PathBuf],
        agent: &str,
        args: &[String],
        run: &Path,
    ) -> Result<(String, Vec<String>), SandboxError> {
        let ctx = Ctx {
            net: test_net(),
            runtime_dir: run.to_path_buf(),
            home: c.home.clone().unwrap_or_else(|| run.join("no-home")),
            server_env: vec![],
            auto: AutoHidden::default(),
        };
        let none = std::collections::BTreeMap::new();
        let env = EnvSpec {
            explicit: &none,
            pass: &[],
        };
        wrap_with(c, ws, roots, agent, args, &env, &ctx).map(|w| (w.command, w.args))
    }

    /// テスト用のネットワークの口：偽の中継（`--` のあとを実行するだけ）と、存在するディレクトリ。
    fn test_net() -> NetAttach {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        NetAttach {
            exe: fixtures.join("fake_net_bridge.sh"),
            forward_ports: vec![],
            dir: fixtures,
        }
    }

    fn bwrap_usable() -> bool {
        std::process::Command::new("bwrap")
            .args(["--ro-bind", "/", "/", "true"])
            .status()
            .is_ok_and(|s| s.success())
    }

    fn has(a: &[String], seq: &[&str]) -> bool {
        a.windows(seq.len())
            .any(|w| w.iter().zip(seq).all(|(x, y)| x == y))
    }

    #[test]
    fn mounts_are_ordered_and_the_command_comes_last() {
        let r = Resolved {
            net_dir: PathBuf::from("/run/net"),
            net_exe: PathBuf::from("/usr/bin/toboe"),
            forward_ports: vec![54329, 54330],
            die_with_parent: false,
            hide: vec!["/run/toboe-herdr".into()],
            home: Some("/var/lib/toboe-agent".into()),
            roots: vec!["/var/lib/toboe-agent/src".into()],
            share: vec!["/var/lib/toboe-agent/.claude".into()],
            share_ro: vec!["/etc/ssl/x".into()],
            workspace: "/var/lib/toboe-agent/src/proj".into(),
            env: vec![("A".into(), "1".into())],
            clearenv: true,
            hide_files: vec![],
        };
        let a = bwrap_args(&r, "claude", &["--x".into(), "a b".into()]);
        assert_eq!(&a[..3], ["--ro-bind", "/", "/"]);
        let home = pos(&a, &["--tmpfs", "/var/lib/toboe-agent"]);
        let root = pos(&a, &["--tmpfs", "/var/lib/toboe-agent/src"]);
        let share = pos(
            &a,
            &[
                "--bind",
                "/var/lib/toboe-agent/.claude",
                "/var/lib/toboe-agent/.claude",
            ],
        );
        let ro = pos(&a, &["--ro-bind", "/etc/ssl/x", "/etc/ssl/x"]);
        let ws = pos(
            &a,
            &[
                "--bind",
                "/var/lib/toboe-agent/src/proj",
                "/var/lib/toboe-agent/src/proj",
            ],
        );
        let hide = pos(&a, &["--tmpfs", "/run/toboe-herdr"]);
        // あとの mount が、前の mount の上に重なる。隠すものは、最後
        assert!(home < root && root < share && share < ws && ro > root && ws < hide);
        assert!(pos(&a, &["--chdir", "/var/lib/toboe-agent/src/proj"]) > hide);
        assert!(has(&a, &["--unshare-pid"]));
        // pane は、herdr の子のままにする。host だけが `--die-with-parent` を足す
        assert!(!a.iter().any(|x| x == "--die-with-parent"));
        // 許可したポートは、中継の引数（エージェントのコマンドより前）
        assert_eq!(
            &a[a.len() - 8..],
            [
                "--forward",
                "54329",
                "--forward",
                "54330",
                "--",
                "claude",
                "--x",
                "a b"
            ]
        );
    }

    #[test]
    fn missing_paths_are_skipped_and_links_are_resolved() {
        let d = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        let real = base.join("real");
        let (hidden, root, ws) = (
            base.join("hidden"),
            base.join("rootdir"),
            base.join("rootdir/proj"),
        );
        for x in [&real, &hidden, &ws] {
            std::fs::create_dir_all(x).unwrap();
        }
        std::fs::write(base.join("cred"), "c").unwrap();
        // リンク：hide と root と home が、リンクで指定される
        let (hide_link, root_link, home_link) = (
            base.join("hide-link"),
            base.join("root-link"),
            base.join("home-link"),
        );
        std::os::unix::fs::symlink(&hidden, &hide_link).unwrap();
        std::os::unix::fs::symlink(&root, &root_link).unwrap();
        std::os::unix::fs::symlink(&real, &home_link).unwrap();
        let cfg = Sandbox {
            hide: vec![hide_link, base.join("no-such-hide"), base.join("cred")],
            home: Some(home_link),
            share: vec![base.join("cred"), base.join("no-such-share")],
            share_ro: vec![base.join("no-such-ro")],
        };
        let roots = vec![root_link, base.join("no-such-root")];
        let (cmd, a) = tw(
            &cfg,
            &ws,
            &roots,
            "claude",
            &[],
            &base.join("no-such-runtime"),
        )
        .unwrap();
        assert_eq!(cmd, "bwrap");
        let s = |x: &Path| x.to_string_lossy().into_owned();
        // リンクは、解決先
        assert!(has(&a, &["--tmpfs", &s(&hidden)]), "{a:?}");
        assert!(has(&a, &["--tmpfs", &s(&real)]), "{a:?}");
        assert!(has(&a, &["--tmpfs", &s(&root)]), "{a:?}");
        // `HOME` の値（解決しない、実際のホームの名前）は、除く
        let hm = a.iter().position(|x| x == "HOME").unwrap();
        assert!(
            !a.iter()
                .enumerate()
                .any(|(i, x)| i != hm + 1 && x.contains("link")),
            "{a:?}"
        );
        // ないものと、ディレクトリでない hide は、飛ばす
        assert!(!a.iter().any(|x| x.contains("no-such")), "{a:?}");
        assert!(
            !has(&a, &["--tmpfs", &s(&base.join("cred"))]),
            "a file is not hidden: {a:?}"
        );
        // 実在する共有は、そのまま
        assert!(has(
            &a,
            &["--bind", &s(&base.join("cred")), &s(&base.join("cred"))]
        ));
        // `--tmpfs` は、/tmp と、実在する 3 つだけ
        assert_eq!(a.iter().filter(|x| *x == "--tmpfs").count(), 4, "{a:?}");
    }

    /// 実際の `bwrap` で、ないパスとリンクを含む設定が、起動に失敗しない。
    #[test]
    fn real_bwrap_starts_with_missing_paths_and_symlinks() {
        let usable = std::process::Command::new("bwrap")
            .args(["--ro-bind", "/", "/", "true"])
            .status()
            .is_ok_and(|s| s.success());
        if !usable {
            eprintln!("skipped: bwrap cannot run here");
            return;
        }
        let d = tempfile::Builder::new()
            .prefix("sb")
            .tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/target"))
            .unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        std::fs::create_dir_all(base.join("real/proj")).unwrap();
        std::fs::create_dir_all(base.join("hidden")).unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("root-link")).unwrap();
        std::os::unix::fs::symlink(base.join("hidden"), base.join("hide-link")).unwrap();
        let cfg = Sandbox {
            hide: vec![base.join("hide-link"), base.join("no-such-hide")],
            home: Some(base.join("no-such-home")),
            share: vec![base.join("no-such-share")],
            share_ro: vec![],
        };
        let roots = vec![base.join("root-link"), base.join("no-such-root")];
        let ws = base.join("real/proj");
        let (cmd, args) = tw(
            &cfg,
            &ws,
            &roots,
            "true",
            &[],
            &base.join("no-such-runtime"),
        )
        .unwrap();
        let out = std::process::Command::new(cmd).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn the_runtime_dir_comes_from_the_environment_or_the_uid() {
        assert_eq!(
            runtime_dir(Some("/run/user/42"), 7),
            PathBuf::from("/run/user/42")
        );
        assert_eq!(runtime_dir(None, 1000), PathBuf::from("/run/user/1000"));
        // 相対パスや空は、信用しない
        assert_eq!(runtime_dir(Some("rel"), 5), PathBuf::from("/run/user/5"));
        assert_eq!(runtime_dir(Some(""), 5), PathBuf::from("/run/user/5"));
    }

    #[test]
    fn the_runtime_dir_is_always_hidden_last_even_without_config() {
        let d = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        let (run, ws) = (base.join("run"), base.join("ws"));
        std::fs::create_dir_all(&run).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        let c = Sandbox {
            hide: vec![],
            home: None,
            share: vec![],
            share_ro: vec![],
        };
        let (_, a) = tw(&c, &ws, &[], "claude", &[], &run).unwrap();
        let s = |x: &Path| x.to_string_lossy().into_owned();
        let hide = pos(&a, &["--tmpfs", &s(&run)]);
        let bind = pos(&a, &["--bind", &s(&ws), &s(&ws)]);
        assert!(hide > bind, "mounted last: {a:?}");
    }

    /// 実際の `bwrap` で、`--ro-bind /dev/null <file>` によりファイルが空に見え、
    /// Unix ソケットへの `connect()` が失敗することを確かめる。
    #[test]
    fn real_bwrap_hides_files_and_sockets_with_dev_null() {
        if !bwrap_usable() {
            eprintln!("skipped: bwrap cannot run here");
            return;
        }
        let d = tempfile::Builder::new()
            .prefix("sb")
            .tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/target"))
            .unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        let (outside, ws) = (base.join("outside"), base.join("ws"));
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        let secret = outside.join("secret.txt");
        std::fs::write(&secret, "top-secret").unwrap();
        let sock = outside.join("ext.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        assert!(std::os::unix::net::UnixStream::connect(&sock).is_ok());

        let c = Sandbox {
            hide: vec![],
            home: None,
            share: vec![],
            share_ro: vec![],
        };
        let none = std::collections::BTreeMap::new();
        let ctx = Ctx {
            net: test_net(),
            runtime_dir: base.join("no-runtime"),
            home: base.join("no-home"),
            server_env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            auto: AutoHidden {
                dirs: vec![],
                files: vec![("secret", secret.clone()), ("ext_sock", sock.clone())],
            },
        };
        let probe = format!(
            "test -e '{0}' && test ! -s '{0}' && python3 -c \"import errno,socket,sys\ns=socket.socket(socket.AF_UNIX)\ntry:\n s.connect(sys.argv[1])\n sys.exit(1)\nexcept OSError as e:\n sys.exit(0 if e.errno==errno.ECONNREFUSED else 1)\n\" '{1}'",
            secret.display(),
            sock.display()
        );
        let w = wrap_with(
            &c,
            &ws,
            &[],
            "bash",
            &["-c".into(), probe],
            &EnvSpec {
                explicit: &none,
                pass: &[],
            },
            &ctx,
        )
        .unwrap();
        let out = std::process::Command::new(&w.command)
            .args(&w.args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "hidden file or socket was still accessible: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// 実際の `bwrap` の中で、ランタイムディレクトリのソケットに、接続できない。
    #[test]
    fn real_bwrap_cannot_reach_a_socket_in_the_runtime_dir() {
        if !bwrap_usable() {
            eprintln!("skipped: bwrap cannot run here");
            return;
        }
        let d = tempfile::Builder::new()
            .prefix("sb")
            .tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/target"))
            .unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        let (run, ws) = (base.join("run"), base.join("ws"));
        std::fs::create_dir_all(&run).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        let sock = run.join("bus");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let c = Sandbox {
            hide: vec![],
            home: None,
            share: vec![],
            share_ro: vec![],
        };
        // 外からは、接続できる（テストの前提）
        assert!(std::os::unix::net::UnixStream::connect(&sock).is_ok());
        let probe = format!(
            "test ! -e {0} && ! python3 -c \"import socket;s=socket.socket(socket.AF_UNIX);s.connect('{0}')\" 2>/dev/null",
            sock.display()
        );
        let (cmd, args) = tw(&c, &ws, &[], "bash", &["-c".into(), probe], &run).unwrap();
        let out = std::process::Command::new(cmd).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "the socket was reachable: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // 隠さなければ、見える（このテストが、意味を持つことの確認）
        let (cmd, args) = tw(
            &c,
            &ws,
            &[],
            "test",
            &["-e".into(), sock.display().to_string()],
            &base.join("elsewhere"),
        )
        .unwrap();
        let out = std::process::Command::new(cmd).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "without hiding, the socket is visible"
        );
    }

    /// 本物のセッションバスにも、接続できない（`busctl` があるときだけ）。
    #[test]
    fn real_bwrap_cannot_reach_the_users_session_bus() {
        let bus = runtime_dir(
            std::env::var("XDG_RUNTIME_DIR").ok().as_deref(),
            rustix::process::geteuid().as_raw(),
        )
        .join("bus");
        if !bwrap_usable()
            || !bus.exists()
            || std::process::Command::new("busctl")
                .arg("--version")
                .output()
                .is_err()
        {
            eprintln!("skipped: no bwrap, session bus, or busctl");
            return;
        }
        let d = tempfile::Builder::new()
            .prefix("sb")
            .tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/target"))
            .unwrap();
        let ws = std::fs::canonicalize(d.path()).unwrap();
        let c = Sandbox {
            hide: vec![],
            home: None,
            share: vec![],
            share_ro: vec![],
        };
        let probe = [
            "--user",
            "--no-pager",
            "get-property",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "Version",
        ];
        let (cmd, args) = tw(
            &c,
            &ws,
            &[],
            "busctl",
            &probe.map(String::from),
            &current_runtime_dir(),
        )
        .unwrap();
        let out = std::process::Command::new(cmd).args(args).output().unwrap();
        assert!(
            !out.status.success(),
            "the session bus must not be reachable: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    #[test]
    fn unresolvable_hide_and_home_fail_closed_but_share_and_roots_are_skipped() {
        let d = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        // リンクの輪：canonicalize が、NotFound 以外（ELOOP）で失敗する
        let (a, b) = (base.join("loop-a"), base.join("loop-b"));
        std::os::unix::fs::symlink(&b, &a).unwrap();
        std::os::unix::fs::symlink(&a, &b).unwrap();
        let none = base.join("none");
        let run = |hide: Vec<PathBuf>,
                   home: Option<PathBuf>,
                   share: Vec<PathBuf>,
                   roots: Vec<PathBuf>| {
            let c = Sandbox {
                hide,
                home,
                share,
                share_ro: vec![],
            };
            tw(&c, &ws, &roots, "claude", &[], &none)
        };
        let e = run(vec![a.clone()], None, vec![], vec![]).unwrap_err();
        assert_eq!(e.what, "hide");
        assert_ne!(e.kind, std::io::ErrorKind::NotFound);
        assert!(
            !e.to_string().contains("loop-a"),
            "no path in the message: {e}"
        );
        assert_eq!(
            run(vec![], Some(a.clone()), vec![], vec![])
                .unwrap_err()
                .what,
            "home"
        );
        // 共有と、ルートは、飛ばす（見えなくなる側の失敗）
        let (_, args) = run(vec![], None, vec![a.clone()], vec![b.clone()]).unwrap();
        assert!(!args.iter().any(|x| x.contains("loop-")), "{args:?}");
        // 「ない」は、これまでどおり、飛ばす
        assert!(run(vec![none.clone()], Some(none.clone()), vec![], vec![]).is_ok());
    }

    #[test]
    fn a_permission_error_is_not_treated_as_missing() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        let locked = base.join("locked");
        std::fs::create_dir_all(locked.join("inner")).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let denied = std::fs::metadata(locked.join("inner")).is_err();
        let c = Sandbox {
            hide: vec![locked.join("inner")],
            home: None,
            share: vec![],
            share_ro: vec![],
        };
        let r = tw(&c, &base, &[], "claude", &[], &base.join("none"));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        if !denied {
            eprintln!("skipped: running as root");
            return;
        }
        let e = r.unwrap_err();
        assert_eq!(e.kind, std::io::ErrorKind::PermissionDenied);
    }

    fn ctx(env: &[(&str, &str)]) -> Ctx {
        Ctx {
            net: test_net(),
            runtime_dir: "/nonexistent-runtime".into(),
            home: "/home/agent".into(),
            auto: AutoHidden::default(),
            server_env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    #[test]
    fn the_environment_is_cleared_and_only_the_allowlist_is_passed() {
        let server = ctx(&[
            ("PATH", "/usr/bin"),
            ("LANG", "ja_JP.UTF-8"),
            ("LC_ALL", "C"),
            ("LC_", "bare prefix is not LC_*"),
            ("SSH_AUTH_SOCK", "/run/user/1/ssh"),
            ("ANTHROPIC_API_KEY", "key"),
            ("HOME", "/somewhere/else"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/x"),
            ("LC_BAD", "a\nb"),
        ]);
        let none = std::collections::BTreeMap::new();
        let (env, pane) = allowed_env(
            &server,
            &EnvSpec {
                explicit: &none,
                pass: &[],
            },
            true,
        );
        let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            names,
            [
                "HOME",
                "HTTPS_PROXY",
                "HTTP_PROXY",
                "LANG",
                "LC_ALL",
                "NO_PROXY",
                "PATH",
                "TERM",
                "http_proxy",
                "https_proxy",
                "no_proxy"
            ]
        );
        let get = |n: &str| env.iter().find(|(k, _)| k == n).unwrap().1.clone();
        assert_eq!(
            get("HOME"),
            "/home/agent",
            "the real home, not $HOME of the server env"
        );
        assert_eq!(
            get("TERM"),
            crate::runtime::shell::env_ref("TERM"),
            "the pane's terminal"
        );
        assert!(pane.is_empty());
    }

    #[test]
    fn profile_variables_override_and_passed_ones_are_referenced_not_inlined() {
        let server = ctx(&[
            ("PATH", "/usr/bin"),
            ("API_TOKEN", "s3cret"),
            ("OTHER", "x"),
        ]);
        let explicit = std::collections::BTreeMap::from([
            ("CLAUDE_CONFIG_DIR".to_string(), "/data/claude".to_string()),
            ("PATH".to_string(), "/custom".to_string()),
        ]);
        let pass = vec!["API_TOKEN".to_string(), "NOT_SET".to_string()];
        let (env, pane) = allowed_env(
            &server,
            &EnvSpec {
                explicit: &explicit,
                pass: &pass,
            },
            true,
        );
        let get = |n: &str| env.iter().find(|(k, _)| k == n).map(|x| x.1.clone());
        assert_eq!(get("CLAUDE_CONFIG_DIR").as_deref(), Some("/data/claude"));
        assert_eq!(get("PATH").as_deref(), Some("/custom"));
        assert_eq!(get("OTHER"), None);
        assert_eq!(get("NOT_SET"), None, "unset names are skipped");
        // 値は、入力する行に出さない（pane の環境で渡し、`$API_TOKEN` で参照する）
        assert_eq!(
            get("API_TOKEN"),
            Some(crate::runtime::shell::env_ref("API_TOKEN"))
        );
        assert_eq!(pane.get("API_TOKEN").map(String::as_str), Some("s3cret"));
        assert!(!env.iter().any(|(_, v)| v.contains("s3cret")));
    }

    #[test]
    fn the_real_home_is_found_through_the_password_database() {
        let h = real_home().expect("this user has a home directory");
        assert!(h.is_absolute());
    }

    #[test]
    fn the_self_test_also_creates_a_network_namespace() {
        // `--unshare-net` を渡さない `bwrap` は、失敗扱い（ネットワークの名前空間を作れない環境では、起動しない）
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake-bwrap");
        std::fs::write(
            &fake,
            "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = --unshare-net ] && exit 0; done\necho 'no unshare-net' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        assert!(self_test_with(fake.to_str().unwrap()).is_ok());
        let e = self_test_with("false").unwrap_err();
        assert!(e.contains("--unshare-net"), "{e}");
    }

    #[test]
    fn the_self_test_reports_a_missing_or_failing_bwrap() {
        assert!(self_test_with("true").is_ok());
        let e = self_test_with("false").unwrap_err();
        assert!(e.contains("failed") && e.contains("user namespaces"), "{e}");
        let e = self_test_with("bwrap-does-not-exist-xyz").unwrap_err();
        assert!(
            e.contains("cannot run bwrap") && e.contains("install bubblewrap"),
            "{e}"
        );
    }

    #[test]
    fn the_real_self_test_passes_where_bwrap_works() {
        if bwrap_usable() {
            assert_eq!(self_test(), Ok(()));
        } else {
            assert!(self_test().is_err());
        }
    }

    /// 実際の `bwrap` で、環境変数が、許可したものだけになる。
    #[test]
    fn real_bwrap_passes_only_the_allowed_environment() {
        if !bwrap_usable() {
            eprintln!("skipped: bwrap cannot run here");
            return;
        }
        let d = tempfile::Builder::new()
            .prefix("sb")
            .tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/target"))
            .unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let c = Sandbox {
            hide: vec![],
            home: None,
            share: vec![],
            share_ro: vec![],
        };
        let server = Ctx {
            net: test_net(),
            auto: AutoHidden::default(),
            runtime_dir: base.join("none"),
            home: base.join("home-none"),
            server_env: vec![
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("SECRET_TOKEN".into(), "leak".into()),
            ],
        };
        let none = std::collections::BTreeMap::new();
        let w = wrap_with(
            &c,
            &ws,
            &[],
            "env",
            &[],
            &EnvSpec {
                explicit: &none,
                pass: &[],
            },
            &server,
        )
        .unwrap();
        let out = std::process::Command::new(&w.command)
            .args(&w.args)
            .env("SECRET_TOKEN", "leak")
            .env("SSH_AUTH_SOCK", "/x")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !text.contains("SECRET_TOKEN") && !text.contains("SSH_AUTH_SOCK"),
            "{text}"
        );
        assert!(
            text.contains("PATH=/usr/bin:/bin") && text.contains("HOME="),
            "{text}"
        );
    }

    /// 実際の `bwrap` で、自動で隠すファイル・ソケット・ディレクトリが、中から使えない。
    #[test]
    fn real_bwrap_hides_automatic_files_sockets_and_directories() {
        if !bwrap_usable() {
            eprintln!("skipped: bwrap cannot run here");
            return;
        }
        let d = tempfile::Builder::new()
            .prefix("sb")
            .tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/target"))
            .unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        let (dir, ws) = (base.join("state"), base.join("ws"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(dir.join("toboe.db"), "db").unwrap();
        let (key, sock, inside) = (
            base.join("server.key"),
            base.join("ext.sock"),
            dir.join("in.crt"),
        );
        std::fs::write(&key, "PRIVATE KEY").unwrap();
        std::fs::write(&inside, "cert").unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let c = Sandbox {
            hide: vec![],
            home: None,
            share: vec![],
            share_ro: vec![],
        };
        let ctx = Ctx {
            net: test_net(),
            runtime_dir: base.join("no-runtime"),
            home: base.join("no-home"),
            server_env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            auto: AutoHidden {
                dirs: vec![("state", dir.clone()), ("missing dir", base.join("nope"))],
                files: vec![
                    ("key", key.clone()),
                    ("socket", sock.clone()),
                    // 隠すディレクトリの中：mount 先がないので、飛ばす（すでに隠れている）
                    ("inside", inside.clone()),
                    ("missing file", base.join("nope.key")),
                ],
            },
        };
        let none = std::collections::BTreeMap::new();
        let script = format!(
            "test -z \"$(cat {key} 2>/dev/null)\" && ! grep -q PRIVATE {key} 2>/dev/null \
             && test -z \"$(ls -A {dir})\" \
             && ! python3 -c \"import socket;c=socket.socket(socket.AF_UNIX);c.connect('{sock}')\" 2>/dev/null",
            key = key.display(),
            dir = dir.display(),
            sock = sock.display()
        );
        let w = wrap_with(
            &c,
            &ws,
            &[],
            "bash",
            &["-c".into(), script],
            &EnvSpec {
                explicit: &none,
                pass: &[],
            },
            &ctx,
        )
        .unwrap();
        // 隠すディレクトリの中のファイルは、引数に出ない。実在するものだけが、出る
        assert!(has(
            &w.args,
            &["--ro-bind", "/dev/null", &key.to_string_lossy()]
        ));
        assert!(
            !w.args
                .iter()
                .any(|x| x.ends_with("in.crt") || x.contains("nope")),
            "{:?}",
            w.args
        );
        let out = std::process::Command::new(&w.command)
            .args(&w.args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "something was visible: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // 隠さなければ、見える（テストの前提）
        assert_eq!(std::fs::read_to_string(&key).unwrap(), "PRIVATE KEY");
        assert!(std::os::unix::net::UnixStream::connect(&sock).is_ok());
    }

    /// 他人のディレクトリの奥にある外部ソケット（権限がなく解決できない）は、飛ばす。自分のファイルは、飛ばさない。
    #[test]
    fn an_external_socket_behind_a_forbidden_directory_is_skipped_but_own_files_are_not() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        let locked = base.join("locked");
        std::fs::create_dir_all(locked.join("x")).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::metadata(locked.join("x")).is_ok() {
            // root では、権限が効かない
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
            return;
        }
        let none = std::collections::BTreeMap::new();
        let free = base.join("free");
        std::fs::create_dir_all(&free).unwrap();
        let go = |name: &'static str| {
            let ctx = Ctx {
                net: test_net(),
                runtime_dir: base.join("no-runtime"),
                home: base.join("no-home"),
                server_env: vec![],
                auto: AutoHidden {
                    dirs: vec![],
                    files: vec![(name, locked.join("x/s.sock"))],
                },
            };
            let c = Sandbox {
                hide: vec![],
                home: None,
                share: vec![],
                share_ro: vec![],
            };
            wrap_with(
                &c,
                &free,
                &[],
                "claude",
                &[],
                &EnvSpec {
                    explicit: &none,
                    pass: &[],
                },
                &ctx,
            )
        };
        let external = go(EXTERNAL_SOCKET);
        let own = go("server.tls_key");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(external.is_ok());
        assert_eq!(own.unwrap_err().kind, std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn the_host_mode_puts_no_value_on_the_command_line_and_no_terminal_in_the_environment() {
        let d = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        let ctx = Ctx {
            net: test_net(),
            runtime_dir: base.join("no-runtime"),
            home: base.join("no-home"),
            server_env: vec![("PATH".into(), "/usr/bin".into())],
            auto: AutoHidden::default(),
        };
        let c = Sandbox {
            hide: vec![],
            home: None,
            share: vec![],
            share_ro: vec![],
        };
        let env: std::collections::BTreeMap<String, String> = [
            ("API_TOKEN".to_string(), "s3cret-value".to_string()),
            ("A".to_string(), "--".to_string()),
        ]
        .into_iter()
        .collect();
        let w = wrap_host_with(&c, &base, &[], "agent", &["x".into()], &env, &ctx).unwrap();
        assert!(
            !w.args
                .iter()
                .any(|a| a.contains("s3cret-value") || a == "--setenv"),
            "{:?}",
            w.args
        );
        assert!(!w.args.contains(&"--clearenv".to_string()));
        assert!(w.args.contains(&"--die-with-parent".to_string()));
        // フラグは、`--unshare-pid` の近くにあり、アダプタや中継の引数には混ざらない
        let sep = w.args.iter().position(|a| a == "--").unwrap();
        let flag = w
            .args
            .iter()
            .position(|a| a == "--die-with-parent")
            .unwrap();
        assert_eq!(w.args[flag - 1], "--unshare-ipc");
        assert!(flag < sep);
        assert_eq!(
            w.args.iter().filter(|a| *a == "--die-with-parent").count(),
            1
        );
        assert_eq!(
            w.process_env.get("API_TOKEN").map(String::as_str),
            Some("s3cret-value")
        );
        assert_eq!(w.process_env.get("A").map(String::as_str), Some("--"));
        assert_eq!(
            w.process_env.get("HOME").map(String::as_str),
            Some(base.join("no-home").to_str().unwrap())
        );
        assert_eq!(
            w.process_env.get("PATH").map(String::as_str),
            Some("/usr/bin")
        );
        // 端末は、ない。参照の印（`\u{1}`）も、残らない
        assert!(!w.process_env.contains_key("TERM"));
        assert!(w.process_env.values().all(|v| !v.contains('\u{1}')));
        // herdr の pane のほうは、これまでどおり
        let none = std::collections::BTreeMap::new();
        let p = wrap_with(
            &c,
            &base,
            &[],
            "agent",
            &[],
            &EnvSpec {
                explicit: &none,
                pass: &[],
            },
            &ctx,
        )
        .unwrap();
        assert!(p.args.contains(&"--clearenv".to_string()));
    }

    /// `HostLaunch::command` は、呼び出し側が何もしなくても、環境を空にして、許可した変数だけを渡す。
    #[test]
    fn the_command_of_a_wrapped_agent_starts_with_only_the_allowed_environment() {
        let w = HostLaunch {
            command: "/usr/bin/env".into(),
            args: vec![],
            process_env: [("ONLY".to_string(), "1".to_string())]
                .into_iter()
                .collect(),
        };
        // このテストのプロセスには、`PATH` などがある（`CARGO_PKG_NAME` も）
        assert!(std::env::var_os("CARGO_PKG_NAME").is_some());
        let out = w.command().output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ONLY=1\n");
    }

    /// `Debug` は、値（API トークンなど）を出さない。
    #[test]
    fn debug_output_of_a_launch_never_shows_a_value() {
        let secret = "tok-very-secret";
        let m: std::collections::BTreeMap<String, String> =
            [("API_TOKEN".to_string(), secret.to_string())]
                .into_iter()
                .collect();
        let pane = PaneLaunch {
            command: "bwrap".into(),
            args: vec![],
            env: m.clone(),
        };
        let host = HostLaunch {
            command: "bwrap".into(),
            args: vec![],
            process_env: m,
        };
        for s in [format!("{pane:?}"), format!("{host:?}")] {
            assert!(s.contains("API_TOKEN") && !s.contains(secret), "{s}");
        }
    }

    #[test]
    fn automatic_hides_fail_closed_and_refuse_to_cover_the_workspace_or_a_share() {
        let d = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        let (dir, ws) = (base.join("state"), base.join("state/ws"));
        std::fs::create_dir_all(&ws).unwrap();
        let none = std::collections::BTreeMap::new();
        let go = |c: &Sandbox, ws: &Path, auto: AutoHidden| {
            let ctx = Ctx {
                net: test_net(),
                runtime_dir: base.join("no-runtime"),
                home: base.join("no-home"),
                server_env: vec![],
                auto,
            };
            wrap_with(
                c,
                ws,
                &[],
                "claude",
                &[],
                &EnvSpec {
                    explicit: &none,
                    pass: &[],
                },
                &ctx,
            )
        };
        let plain = Sandbox {
            hide: vec![],
            home: None,
            share: vec![],
            share_ro: vec![],
        };
        // 隠すディレクトリの中に、ワークスペースがある
        let e = go(
            &plain,
            &ws,
            AutoHidden {
                dirs: vec![("state", dir.clone())],
                files: vec![],
            },
        )
        .unwrap_err();
        assert_eq!(e.kind, std::io::ErrorKind::InvalidInput);
        // 共有が、隠すファイルと重なる
        let other = base.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("k"), "x").unwrap();
        let shared = Sandbox {
            hide: vec![],
            home: None,
            share: vec![other.clone()],
            share_ro: vec![],
        };
        let e = go(
            &shared,
            &other,
            AutoHidden {
                dirs: vec![],
                files: vec![("k", other.join("k"))],
            },
        )
        .unwrap_err();
        assert_eq!(e.kind, std::io::ErrorKind::InvalidInput);
        // リンクの輪（NotFound 以外）：解決できなければ、起動しない。名前はあるが、パスは、メッセージにない
        let (a, b) = (base.join("loop-a"), base.join("loop-b"));
        std::os::unix::fs::symlink(&b, &a).unwrap();
        std::os::unix::fs::symlink(&a, &b).unwrap();
        let free = base.join("free");
        std::fs::create_dir_all(&free).unwrap();
        let e = go(
            &plain,
            &free,
            AutoHidden {
                dirs: vec![],
                files: vec![("server.tls_key", a.clone())],
            },
        )
        .unwrap_err();
        assert_eq!(e.what, "server.tls_key");
        assert!(!e.to_string().contains("loop-a"), "{e}");
        let e = go(
            &plain,
            &free,
            AutoHidden {
                dirs: vec![("audit.dir", a)],
                files: vec![],
            },
        )
        .unwrap_err();
        assert_eq!(e.what, "audit.dir");
        // 重ならず、ないものだけなら、通る
        assert!(
            go(
                &plain,
                &free,
                AutoHidden {
                    dirs: vec![("x", base.join("none"))],
                    files: vec![("y", base.join("none.key"))]
                }
            )
            .is_ok()
        );
    }

    #[test]
    fn nothing_configured_hides_only_tmp() {
        let c = Sandbox {
            hide: vec![],
            home: None,
            share: vec![],
            share_ro: vec![],
        };
        let d = tempfile::tempdir().unwrap();
        let (_, a) = tw(
            &c,
            d.path(),
            &[],
            "codex",
            &[],
            &d.path().join("no-runtime"),
        )
        .unwrap();
        let tmpfs: Vec<_> = a
            .iter()
            .enumerate()
            .filter(|(_, x)| *x == "--tmpfs")
            .map(|(i, _)| &a[i + 1])
            .collect();
        assert_eq!(tmpfs, ["/tmp"]);
    }

    #[test]
    fn a_toboe_executable_under_a_hidden_path_is_refused_with_a_clear_error() {
        // 隠すものは最後に mount するので、実行ファイルが下にあると、中から実行できない。起動前に断る
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let base = std::fs::canonicalize(env!("CARGO_MANIFEST_DIR"))
            .unwrap()
            .join("target");
        let ws = tempfile::Builder::new()
            .prefix("exe")
            .tempdir_in(&base)
            .unwrap();
        let ws = std::fs::canonicalize(ws.path()).unwrap();
        let c = Sandbox {
            hide: vec![fixtures.clone()],
            home: None,
            share: vec![],
            share_ro: vec![],
        };
        let e = tw(&c, &ws, &[], "agent", &[], &ws.join("no-run")).unwrap_err();
        assert_eq!(
            e.what,
            "overlap of a hidden path with the workspace or a share"
        );
        // 隠さなければ、組める
        let c = Sandbox { hide: vec![], ..c };
        assert!(tw(&c, &ws, &[], "agent", &[], &ws.join("no-run")).is_ok());
    }

    #[test]
    fn the_startup_check_names_the_executable_under_a_hidden_path() {
        let exe = std::fs::canonicalize(toboe_exe().unwrap()).unwrap();
        let mut c = Sandbox {
            hide: vec![],
            home: None,
            share: vec![],
            share_ro: vec![],
        };
        assert!(check_toboe_exe(&c, &AutoHidden::default()).is_ok());
        c.hide = vec![exe.parent().unwrap().to_path_buf()];
        let msg = check_toboe_exe(&c, &AutoHidden::default()).unwrap_err();
        assert!(msg.contains("hidden from the agent"), "{msg}");
        assert!(msg.contains(&exe.display().to_string()), "{msg}");
        // 自動で隠すものの下でも、同じ
        let auto = AutoHidden {
            dirs: vec![("state", exe.parent().unwrap().to_path_buf())],
            files: vec![],
        };
        let c = Sandbox { hide: vec![], ..c };
        assert!(check_toboe_exe(&c, &auto).is_err());
    }

    #[test]
    fn the_toboe_executable_is_resolved_once() {
        // 起動時に一度だけ解決して持つ（あとで置き換えられて `(deleted)` になっても、同じパスを使う）
        let cell = std::sync::OnceLock::new();
        let first = once_path(&cell, || Ok(PathBuf::from("/usr/bin/toboe"))).unwrap();
        assert_eq!(first, Path::new("/usr/bin/toboe"));
        // 2 回目からは、解決しない（`(deleted)` になった実行ファイルを、読み直さない）
        let again = once_path(&cell, || panic!("resolved twice")).unwrap();
        assert_eq!(again, first);
        // 失敗は、覚えない
        let empty = std::sync::OnceLock::new();
        assert!(once_path(&empty, || Err(std::io::ErrorKind::NotFound.into())).is_err());
        assert!(empty.get().is_none());
        assert_eq!(
            NetAttach::current(Path::new("/x"), &[]).unwrap().exe,
            toboe_exe().unwrap()
        );
    }
}
