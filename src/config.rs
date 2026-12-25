//! 設定ファイル（TOML）の読み込みと検証。設計 9章。
//!
//! 方針:
//! - 未知のキーは拒否する（`deny_unknown_fields`）。セキュリティに関わる設定の綴り間違いを、
//!   黙って無視しないため。
//! - パスはすべて絶対パスだけを受け付ける。`~`（どのユーザーのホームか紛らわしい）と、
//!   `..` を含むパスは拒否する。
//! - 起動コマンドの一部になる値（`agent`、`permission_mode`）は、安全な文字だけに限る。
//!   `exec <agent> ...` としてシェルに入力されるため、シェルの注入を設定の段階で防ぐ。
//! - 検証の誤りは、最初の 1 件で止めずに、まとめて報告する。

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Deserializer};

/// 許可要求を省略しない権限モード。これ以外は `allow_unsafe = true` が必要。
const SAFE_PERMISSION_MODES: &[&str] = &["default", "plan"];

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("cannot parse config: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("invalid config:\n{}", format_problems(.0))]
    Invalid(Vec<String>),
}

fn format_problems(problems: &[String]) -> String {
    problems
        .iter()
        .map(|p| format!("  - {p}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: Server,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub clients: Vec<Client>,
    pub runtime: Runtime,
    /// 読み込んだ設定ファイルのパス（`load` が入れる。エージェントから隠すため）。
    #[serde(skip)]
    pub path: Option<PathBuf>,
    /// エージェントを包むサンドボックス。**必須**（1 ユーザー構成では、唯一の防御線。設計 5.5）。
    #[serde(default)]
    pub sandbox: Option<Sandbox>,
    #[serde(default)]
    pub audit: Audit,
    #[serde(default)]
    pub sessions: Sessions,
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
}

/// エージェントを `bwrap` で包むときの設定（`src/runtime/sandbox.rs`）。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sandbox {
    /// 見えなくするディレクトリ（herdr のソケット、toboe の設定とデータなど）。
    #[serde(default)]
    pub hide: Vec<PathBuf>,
    /// ホーム。**常に、実際のホーム（`getpwuid`）を、空の tmpfs で覆う**。省略すると、それを使う。
    /// 書くなら、実際のホームと同じでなければならない（違うと、本物のホームが見える）。
    #[serde(default)]
    pub home: Option<PathBuf>,
    /// 覆ったあとに、書き込める形で戻すもの（`~/.claude` などの認証情報）。ないものは、飛ばす。
    #[serde(default)]
    pub share: Vec<PathBuf>,
    /// 読み取り専用で戻すもの。
    #[serde(default)]
    pub share_ro: Vec<PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    /// bind するアドレス（tailnet のアドレスなど）。
    pub listen: SocketAddr,
    /// `0.0.0.0` / `::` への bind を許す。既定は拒否（設計 5.1）。
    #[serde(default)]
    pub allow_unspecified_listen: bool,
    /// bind に失敗したときに、リトライを続ける秒数（起動時に tailnet のアドレスがまだない場合に備える）。
    /// 0 ならリトライしない。
    #[serde(default = "default_bind_timeout_secs")]
    pub bind_timeout_secs: u32,
    pub tls_cert: PathBuf,
    pub tls_key: PathBuf,
    pub client_ca: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    pub max_sessions: u32,
    pub max_prompt_bytes: u64,
    /// セッションごとに保持するイベント数。
    pub event_buffer: u32,
    /// 端末ごとのレート制限：1 分あたりのリクエスト数。
    pub rate_per_minute: u32,
    /// 端末ごとのレート制限：一度に通せるリクエスト数。
    pub rate_burst: u32,
    /// 端末ごとの SSE の同時接続数。
    pub max_sse_per_client: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_sessions: 8,
            max_prompt_bytes: 256 * 1024,
            event_buffer: 1000,
            rate_per_minute: 300,
            rate_burst: 60,
            max_sse_per_client: 4,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Client {
    /// 監査ログの「誰が」に使う端末名。証明書の CN は使わない（設計 5.2）。
    pub name: String,
    /// クライアント証明書の公開鍵（SPKI）の SHA-256。
    pub spki_sha256: Spki,
    /// できる操作の範囲。省略すると `operator`。
    #[serde(default)]
    pub role: Role,
    /// 生のキー入力（`POST /v1/sessions/{id}/keys`）を許すか。ロールとは独立した権限（設計 5.3）。
    /// 問い合わせの回答で送れるキーの制限（`answer_keys`）を、迂回できてしまうので、既定では許さない。
    #[serde(default)]
    pub allow_keys: bool,
    /// 起動できるプロファイル。省略すると、すべて。
    #[serde(default)]
    pub profiles: Option<Vec<String>>,
}

/// 端末のロール。上のものは、下のものの操作もできる。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// 読み取りだけ（一覧、画面、イベント、問い合わせの一覧）。
    Viewer,
    /// 読み取りと、問い合わせへの回答。
    Responder,
    /// 加えて、セッションの作成・停止・プロンプトの送信。
    #[default]
    Operator,
}

/// SPKI の SHA-256（32 バイト）。`sha256:` の接頭辞つきでも書ける。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Spki(pub [u8; 32]);

impl fmt::Debug for Spki {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Spki({self})")
    }
}

impl fmt::Display for Spki {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

impl std::str::FromStr for Spki {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let hex = s.strip_prefix("sha256:").unwrap_or(s);
        if hex.len() != 64 || !hex.is_ascii() {
            return Err("must be 64 hex characters (SHA-256 of the SPKI)".into());
        }
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)
                .map_err(|_| "must contain only hex characters".to_string())?;
        }
        Ok(Spki(out))
    }
}

impl<'de> Deserialize<'de> for Spki {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Runtime {
    pub herdr: Herdr,
    /// ACP のホスト（`toboe acp-host`）。`backend = "acp"` のプロファイルがあるときだけ要る。
    #[serde(default)]
    pub acp: Option<AcpHost>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpHost {
    pub socket: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Herdr {
    pub socket: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Audit {
    /// プロンプトや回答の本文を監査ログに記録する。既定は記録しない（設計 5.4）。
    pub log_payloads: bool,
    pub retention_days: u32,
    /// 監査ログのディレクトリ。日ごとのファイルを置く。既定は `$XDG_STATE_HOME/toboe/audit`（未設定時は `~/.local/state/toboe/audit`）。
    pub dir: PathBuf,
}

impl Default for Audit {
    fn default() -> Self {
        Self {
            log_payloads: false,
            retention_days: 365,
            dir: default_state_path("audit"),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Sessions {
    pub retention_days: u32,
    /// セッションのメタデータを保存する SQLite のファイル。既定は `$XDG_STATE_HOME/toboe/toboe.db`（未設定時は `~/.local/state/toboe/toboe.db`）。
    pub db_path: PathBuf,
}

impl Default for Sessions {
    fn default() -> Self {
        Self {
            retention_days: 30,
            db_path: default_state_path("toboe.db"),
        }
    }
}

fn default_state_path(name: &str) -> PathBuf {
    let xdg = std::env::var("XDG_STATE_HOME").ok();
    let home = std::env::var("HOME").ok();
    state_home_from(xdg.as_deref(), home.as_deref())
        .map(|base| base.join("toboe").join(name))
        .unwrap_or_default()
}

fn state_home_from(xdg_state_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = xdg_state_home.filter(|s| !s.is_empty() && Path::new(s).is_absolute()) {
        return Some(PathBuf::from(p));
    }
    home.filter(|s| !s.is_empty() && Path::new(s).is_absolute())
        .map(|h| PathBuf::from(h).join(".local/state"))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    /// 起動するエージェント（`claude`、`codex` など）。
    pub agent: String,
    pub workspace_roots: Vec<PathBuf>,
    /// 起動引数で明示する権限モード。
    #[serde(default = "default_permission_mode")]
    pub permission_mode: String,
    /// 許可要求を省略する権限モードを許す。
    #[serde(default)]
    pub allow_unsafe: bool,
    /// 正常終了を求めるときに送るキー。
    #[serde(default = "default_stop_keys")]
    pub stop_keys: Vec<String>,
    /// 正常終了を求めてから、pane を閉じるまで待つ秒数。
    #[serde(default = "default_stop_grace_secs")]
    pub stop_grace_secs: u32,
    /// 問い合わせへの回答で送れるキー。ここにないキーは `403 key_not_allowed`。
    /// 権限を永続的に広げる選択肢（claude の「今後は許可」など）を、送れなくするため（設計 6.4）。
    #[serde(default = "default_answer_keys")]
    pub answer_keys: Vec<String>,
    /// 実行基盤。既定は `herdr`。`acp` は、ACP のアダプタを `toboe acp-host` で動かす（設計 7 章）。
    #[serde(default)]
    pub backend: ProfileBackend,
    /// `backend = "acp"` のとき、起動するアダプタ（絶対パスの実行ファイルと、その引数）。
    /// ホストの `--allow` に、同じ実行ファイルが要る。
    #[serde(default)]
    pub acp_command: Vec<String>,
    /// アダプタが `session/request_permission` を送ることを、確かめた（`true` が必要）。
    /// 送らずに自動承認するアダプタがある（設計 7.1）ので、確かめずには使えない。
    #[serde(default)]
    pub acp_verified: bool,
    /// ACP の問い合わせで、回答に使える選択肢の種類。`allow_always` は権限を永続的に広げる。
    #[serde(default = "default_answer_kinds")]
    pub answer_kinds: Vec<String>,
    /// 包まない、という指定は、**受け付けない**（`false` は、設定の検査で拒否する）。逃げ道は作らない。
    #[serde(default = "default_true")]
    pub sandbox: bool,
    /// エージェントに渡す環境変数（名前と値）。`bwrap --clearenv` のあと、これと許可リストだけが渡る。
    /// 値が秘密のもの（API トークン）は、ここに書かず、`env_pass` を使う。
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// エージェントに渡す環境変数の名前。値は、toboe の環境から取る（設定にも、ログにも、画面にも、出ない）。
    #[serde(default)]
    pub env_pass: Vec<String>,
    /// サンドボックスの中から使える、ホストの `127.0.0.1` のポート（#69。開発用の DB など）。
    /// 省略すると、何も通さない。通した先のサービスには、エージェントが、その接続情報の権限で何でもできる。
    #[serde(default)]
    pub forward_ports: Vec<u16>,
    /// このプロファイルで同時に動かせるセッション数。省略すると、全体の上限だけ。
    #[serde(default)]
    pub max_sessions: Option<u32>,
}

/// 1 つのプロファイルで転送できるポートの数。
const MAX_FORWARD_PORTS: usize = 16;

/// 転送するポート（`forward_ports`）の検査。`toboe acp-host` も、受け取った値を、これで検査する。
pub fn check_forward_ports(ports: &[u16]) -> Result<(), String> {
    if ports.len() > MAX_FORWARD_PORTS {
        return Err(format!("at most {MAX_FORWARD_PORTS} ports"));
    }
    let mut seen = HashSet::new();
    for &port in ports {
        if port < 1024 {
            return Err(format!("{port} is a privileged port (use 1024-65535)"));
        }
        if port == crate::runtime::sandbox::NET_PORT {
            return Err(format!("{port} is used by toboe inside the sandbox"));
        }
        // docker.sock を隠しているのと同じ。届けば、ホストの権限を渡すことになる
        if matches!(port, 2375 | 2376) {
            return Err(format!(
                "{port} is the Docker API, which gives full access to the host"
            ));
        }
        if !seen.insert(port) {
            return Err(format!("{port} is listed twice"));
        }
    }
    Ok(())
}

fn default_true() -> bool {
    true
}

fn default_bind_timeout_secs() -> u32 {
    60
}

fn default_permission_mode() -> String {
    "default".into()
}

fn default_answer_kinds() -> Vec<String> {
    ["allow_once", "reject_once"].map(String::from).to_vec()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProfileBackend {
    #[default]
    Herdr,
    Acp,
}

fn default_answer_keys() -> Vec<String> {
    ["1", "4", "enter", "esc"].map(String::from).to_vec()
}

fn default_stop_grace_secs() -> u32 {
    10
}

fn default_stop_keys() -> Vec<String> {
    vec!["ctrl+c".into(), "ctrl+c".into()]
}

impl Config {
    /// ファイルから読み込み、検証する。
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let mut config = Self::parse(&text)?;
        // 設定ファイル自身も、エージェントから隠す。パスが分かってから、重なりを検査する
        config.path = Some(std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()));
        let problems = config.hidden_overlap_problems();
        if problems.is_empty() {
            Ok(config)
        } else {
            Err(ConfigError::Invalid(problems))
        }
    }

    /// 自動で隠すもの（`hide` に書かなくても、隠れる）と、`share`・`share_ro`・`workspace_roots` が、重なっていないか。
    /// 重なると、隠したものの上にワークスペースなどを戻せない（隠すものは、最後に mount する）ので、拒否する。
    pub fn hidden_overlap_problems(&self) -> Vec<String> {
        let mut p = Vec::new();
        let Some(sb) = &self.sandbox else {
            return p;
        };
        let auto = crate::runtime::sandbox::auto_hidden(self);
        // 手書きの `hide` との重なりは、別に検査している（`validate`）
        let hidden: Vec<(String, &PathBuf)> = auto
            .dirs
            .iter()
            .map(|(w, d)| (format!("automatic hide ({w})"), d))
            .chain(
                auto.files
                    .iter()
                    .map(|(w, f)| (format!("automatic hide ({w})"), f)),
            )
            .collect();
        for (what, h) in &hidden {
            if h.as_path() == Path::new("/") {
                p.push(format!("{what}: {} is the filesystem root", h.display()));
            }
        }
        let kept = sb
            .share
            .iter()
            .map(|s| ("sandbox.share".to_string(), s))
            .chain(
                sb.share_ro
                    .iter()
                    .map(|s| ("sandbox.share_ro".to_string(), s)),
            )
            .chain(self.profiles.iter().flat_map(|(n, pr)| {
                pr.workspace_roots
                    .iter()
                    .map(move |r| (format!("profiles.{n}.workspace_roots"), r))
            }));
        for (field, k) in kept {
            if let Some((what, h)) = hidden
                .iter()
                .find(|(_, h)| k.starts_with(h) || h.starts_with(k))
            {
                p.push(format!(
                    "{field}: {} overlaps {what} ({})",
                    k.display(),
                    h.display()
                ));
            }
        }
        p
    }

    /// 文字列から読み込み、検証する。
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let config: Config = toml::from_str(text)?;
        let problems = config.validate();
        if problems.is_empty() {
            Ok(config)
        } else {
            Err(ConfigError::Invalid(problems))
        }
    }

    /// `[sandbox]` の、必須かどうかと、`home` が実際のホームかどうか。`toboe acp-host` も、これだけを検査する。
    pub fn sandbox_basics(&self) -> Vec<String> {
        let mut p = Vec::new();
        let real_home = crate::runtime::sandbox::real_home();
        if self.sandbox.is_none() {
            p.push(
                "sandbox: the [sandbox] section is required (the sandbox cannot be turned off)"
                    .into(),
            );
        }
        if real_home.is_none() {
            p.push("sandbox: cannot determine the home directory of the current user".into());
        }
        if let Some(sb) = &self.sandbox
            && let (Some(h), Some(real)) = (&sb.home, &real_home)
        {
            let same = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
                (Ok(x), Ok(y)) => x == y,
                _ => a == b,
            };
            if !same(h, real) {
                p.push(
                    "sandbox.home: must be the real home directory of the current user (it is covered with an empty tmpfs); omit it to use that"
                        .into(),
                );
            }
        }
        p
    }

    /// `toboe acp-host` 用：設定全体の検証はせず、`[sandbox]` の基本（必須・`home`）だけを検査する。
    /// 自動で隠すもの（TLS 鍵、DB など）を知るために、ほかの項目は、読むだけ（誤りは、見ない）。
    pub fn parse_for_acp_host(text: &str, path: &Path) -> Result<Self, ConfigError> {
        let mut config: Config = toml::from_str(text)?;
        let problems = config.sandbox_basics();
        if !problems.is_empty() {
            return Err(ConfigError::Invalid(problems));
        }
        config.path = Some(std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()));
        Ok(config)
    }

    /// 検証の誤りをすべて返す。空なら問題なし。
    pub fn validate(&self) -> Vec<String> {
        let mut p = Vec::new();

        // sandbox（必須）
        p.extend(self.sandbox_basics());
        if let Some(sb) = &self.sandbox {
            let all = sb
                .hide
                .iter()
                .map(|x| ("sandbox.hide", x))
                .chain(sb.home.iter().map(|x| ("sandbox.home", x)))
                .chain(sb.share.iter().map(|x| ("sandbox.share", x)))
                .chain(sb.share_ro.iter().map(|x| ("sandbox.share_ro", x)));
            for (field, path) in all {
                check_path(field, path, &mut p);
                if path == Path::new("/") {
                    p.push(format!("{field}: the filesystem root is not allowed"));
                }
            }
            // 隠す場所を、共有で戻してはいけない（ソケットが見えてしまう）
            for s in sb.share.iter().chain(&sb.share_ro) {
                if let Some(h) = sb
                    .hide
                    .iter()
                    .find(|h| s.starts_with(h) || h.starts_with(s))
                {
                    p.push(format!(
                        "sandbox.share: {} overlaps sandbox.hide ({})",
                        s.display(),
                        h.display()
                    ));
                }
            }
        }

        p.extend(self.hidden_overlap_problems());

        // server
        let s = &self.server;
        if s.listen.port() == 0 {
            p.push("server.listen: port must not be 0".into());
        }
        if s.listen.ip().is_unspecified() && !s.allow_unspecified_listen {
            p.push(format!(
                "server.listen: {} binds every interface; use a tailnet address, \
                 or set server.allow_unspecified_listen = true",
                s.listen.ip()
            ));
        }
        check_path("server.tls_cert", &s.tls_cert, &mut p);
        check_path("server.tls_key", &s.tls_key, &mut p);
        check_path("server.client_ca", &s.client_ca, &mut p);
        check_path("runtime.herdr.socket", &self.runtime.herdr.socket, &mut p);

        check_range(
            "server.bind_timeout_secs",
            u64::from(s.bind_timeout_secs),
            0,
            3600,
            &mut p,
        );

        // limits
        let l = &self.limits;
        check_range(
            "limits.max_sessions",
            u64::from(l.max_sessions),
            1,
            1024,
            &mut p,
        );
        check_range(
            "limits.max_prompt_bytes",
            l.max_prompt_bytes,
            1,
            16 * 1024 * 1024,
            &mut p,
        );
        check_range(
            "limits.event_buffer",
            u64::from(l.event_buffer),
            1,
            100_000,
            &mut p,
        );
        check_range(
            "limits.rate_per_minute",
            u64::from(l.rate_per_minute),
            1,
            100_000,
            &mut p,
        );
        check_range(
            "limits.rate_burst",
            u64::from(l.rate_burst),
            1,
            10_000,
            &mut p,
        );
        check_range(
            "limits.max_sse_per_client",
            u64::from(l.max_sse_per_client),
            1,
            64,
            &mut p,
        );
        check_range(
            "audit.retention_days",
            u64::from(self.audit.retention_days),
            1,
            36_500,
            &mut p,
        );
        check_path("audit.dir", &self.audit.dir, &mut p);
        check_path("sessions.db_path", &self.sessions.db_path, &mut p);
        check_range(
            "sessions.retention_days",
            u64::from(self.sessions.retention_days),
            1,
            36_500,
            &mut p,
        );

        // clients: 許可リストが空だと、誰も接続できない
        if self.clients.is_empty() {
            p.push("clients: at least one [[clients]] entry is required".into());
        }
        let mut names = HashSet::new();
        let mut spkis = HashSet::new();
        for (i, c) in self.clients.iter().enumerate() {
            let at = format!("clients[{i}]");
            if !is_ident(&c.name, 64, |ch| {
                ch.is_ascii_alphanumeric() || "._-".contains(ch)
            }) {
                p.push(format!(
                    "{at}.name: must be 1-64 characters of [A-Za-z0-9._-]"
                ));
            } else if !names.insert(c.name.as_str()) {
                p.push(format!("{at}.name: duplicate name {:?}", c.name));
            }
            if let Some(list) = &c.profiles {
                if c.role < Role::Operator {
                    p.push(format!(
                        "{at}.profiles: only an operator starts sessions (client {:?} is a {:?})",
                        c.name, c.role
                    ));
                }
                for name in list {
                    if !self.profiles.contains_key(name) {
                        p.push(format!("{at}.profiles: unknown profile {name:?}"));
                    }
                }
            }
            if !spkis.insert(c.spki_sha256) {
                p.push(format!(
                    "{at}.spki_sha256: duplicate fingerprint (client {:?})",
                    c.name
                ));
            }
        }

        // profiles
        if self.profiles.is_empty() {
            p.push("profiles: at least one [profiles.<name>] entry is required".into());
        }
        for (name, prof) in &self.profiles {
            let at = format!("profiles.{name}");
            if !is_ident(name, 32, is_word_char) {
                p.push(format!(
                    "{at}: profile name must be 1-32 characters of [A-Za-z0-9_-]"
                ));
            }
            // agent と permission_mode は `exec <agent> --permission-mode <mode>` に埋め込まれる
            if !is_ident(&prof.agent, 32, is_word_char) {
                p.push(format!(
                    "{at}.agent: must be 1-32 characters of [A-Za-z0-9_-]"
                ));
            }
            if !is_ident(&prof.permission_mode, 32, is_word_char) {
                p.push(format!(
                    "{at}.permission_mode: must be 1-32 characters of [A-Za-z0-9_-]"
                ));
            } else if !SAFE_PERMISSION_MODES.contains(&prof.permission_mode.as_str())
                && !prof.allow_unsafe
            {
                p.push(format!(
                    "{at}.permission_mode: {:?} may skip permission prompts; \
                     set allow_unsafe = true to allow it (safe modes: {})",
                    prof.permission_mode,
                    SAFE_PERMISSION_MODES.join(", ")
                ));
            }
            if prof.workspace_roots.is_empty() {
                p.push(format!(
                    "{at}.workspace_roots: at least one root is required"
                ));
            }
            for (i, root) in prof.workspace_roots.iter().enumerate() {
                let field = format!("{at}.workspace_roots[{i}]");
                check_path(&field, root, &mut p);
                if root == Path::new("/") {
                    p.push(format!("{field}: the filesystem root is not allowed"));
                }
            }
            if let Some(m) = prof.max_sessions
                && !(1..=1024).contains(&m)
            {
                p.push(format!("{at}.max_sessions: must be between 1 and 1024"));
            }
            if !(1..=300).contains(&prof.stop_grace_secs) {
                p.push(format!("{at}.stop_grace_secs: must be between 1 and 300"));
            }
            if !prof.sandbox {
                p.push(format!(
                    "{at}.sandbox: false is not allowed (the sandbox is required)"
                ));
            }
            for (name, value) in &prof.env {
                check_env_name(&format!("{at}.env"), name, &mut p);
                if name == "HOME" {
                    p.push(format!(
                        "{at}.env: HOME is fixed to the real home directory"
                    ));
                }
                if value.chars().any(char::is_control) || value.len() > 4096 {
                    p.push(format!(
                        "{at}.env.{name}: the value must be at most 4096 characters, without control characters"
                    ));
                }
            }
            for name in &prof.env_pass {
                check_env_name(&format!("{at}.env_pass"), name, &mut p);
                if name == "HOME" || prof.env.contains_key(name) {
                    p.push(format!(
                        "{at}.env_pass: {name} is already set (HOME, or in env)"
                    ));
                }
            }
            if let Err(e) = check_forward_ports(&prof.forward_ports) {
                p.push(format!("{at}.forward_ports: {e}"));
            } else if prof.forward_ports.contains(&self.server.listen.port()) {
                p.push(format!(
                    "{at}.forward_ports: {} is the port toboe itself listens on (server.listen)",
                    self.server.listen.port()
                ));
            }
            // サンドボックスが隠す場所に、ワークスペースは置けない（置くと、エージェントが使えない）
            if let Some(sb) = &self.sandbox {
                for (i, root) in prof.workspace_roots.iter().enumerate() {
                    // どちらの向きも拒否する（隠すものが、ルートの中にあると、ワークスペースの中が隠れる）
                    if let Some(h) = sb
                        .hide
                        .iter()
                        .find(|h| root.starts_with(h) || h.starts_with(root))
                    {
                        p.push(format!(
                            "{at}.workspace_roots[{i}]: overlaps sandbox.hide ({})",
                            h.display()
                        ));
                    }
                }
            }
            for k in &prof.answer_kinds {
                if !crate::acp::OPTION_KINDS.contains(&k.as_str()) {
                    p.push(format!("{at}.answer_kinds: unknown kind {k:?}"));
                }
            }
            if prof.backend == ProfileBackend::Acp {
                if prof.acp_command.is_empty() || !prof.acp_command[0].starts_with('/') {
                    p.push(format!(
                        "{at}.acp_command: the first element must be an absolute path of the adapter"
                    ));
                }
                if self.runtime.acp.is_none() {
                    p.push(format!(
                        "{at}: backend = \"acp\" needs [runtime.acp] socket = ..."
                    ));
                }
                if !prof.acp_verified {
                    p.push(format!(
                        "{at}.acp_verified: set to true after checking that the adapter sends session/request_permission (some adapters approve tool calls without asking; see docs/design.md 7.1)"
                    ));
                }
            } else if !prof.acp_command.is_empty() {
                p.push(format!("{at}.acp_command: only for backend = \"acp\""));
            }
            for (i, key) in prof.answer_keys.iter().enumerate() {
                if key.is_empty() || key.len() > 32 || key.chars().any(char::is_control) {
                    p.push(format!(
                        "{at}.answer_keys[{i}]: must be 1-32 printable characters"
                    ));
                }
            }
            if prof.stop_keys.is_empty() {
                p.push(format!("{at}.stop_keys: must not be empty"));
            }
            for (i, key) in prof.stop_keys.iter().enumerate() {
                if key.is_empty() || key.len() > 32 || key.chars().any(char::is_control) {
                    p.push(format!(
                        "{at}.stop_keys[{i}]: must be 1-32 printable characters"
                    ));
                }
            }
        }

        p
    }
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// 端末名として使える文字列か（`[[clients]]` の `name`）。
pub fn valid_client_name(s: &str) -> bool {
    is_ident(s, 64, |ch| ch.is_ascii_alphanumeric() || "._-".contains(ch))
}

fn is_ident(s: &str, max: usize, ok: impl Fn(char) -> bool) -> bool {
    !s.is_empty() && s.len() <= max && s.chars().all(ok)
}

fn check_range(field: &str, v: u64, min: u64, max: u64, p: &mut Vec<String>) {
    if v < min || v > max {
        p.push(format!("{field}: {v} is out of range ({min}..={max})"));
    }
}

/// 絶対パスだけを受け付ける。`~` と `..` は拒否する。
fn check_env_name(field: &str, name: &str, p: &mut Vec<String>) {
    let ok = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !ok {
        p.push(format!("{field}: {name:?} is not a valid variable name"));
    }
}

fn check_path(field: &str, path: &Path, p: &mut Vec<String>) {
    let Some(s) = path.to_str() else {
        p.push(format!("{field}: path must be valid UTF-8"));
        return;
    };
    if s.is_empty() {
        p.push(format!("{field}: path must not be empty"));
    } else if s.starts_with('~') {
        p.push(format!("{field}: {s:?} uses '~'; write an absolute path"));
    } else if !path.is_absolute() {
        p.push(format!("{field}: {s:?} is not an absolute path"));
    } else if s.contains('\0') {
        p.push(format!("{field}: path must not contain NUL"));
    } else if path.components().any(|c| c == Component::ParentDir) {
        p.push(format!("{field}: {s:?} must not contain '..'"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_home_prefers_xdg_state_home_then_falls_back_to_home() {
        assert_eq!(
            state_home_from(Some("/var/tmp/state"), Some("/home/u")),
            Some(PathBuf::from("/var/tmp/state"))
        );
        assert_eq!(
            state_home_from(Some(""), Some("/home/u")),
            Some(PathBuf::from("/home/u/.local/state"))
        );
        assert_eq!(
            state_home_from(None, Some("/home/u")),
            Some(PathBuf::from("/home/u/.local/state"))
        );
        assert_eq!(state_home_from(None, Some("")), None);
        assert_eq!(state_home_from(None, None), None);
        // 相対パスの XDG_STATE_HOME は無視して HOME にフォールバックする
        assert_eq!(
            state_home_from(Some("relative/state"), Some("/home/u")),
            Some(PathBuf::from("/home/u/.local/state"))
        );
        // HOME も絶対パスでなければ None
        assert_eq!(
            state_home_from(Some("relative/state"), Some("relative/home")),
            None
        );
        assert_eq!(state_home_from(None, Some("relative/home")), None);
    }
}
