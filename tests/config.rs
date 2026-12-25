use toboe::config::{Config, ConfigError};

const EXAMPLE: &str = include_str!("../config.example.toml");

/// 検証に通る最小の設定。
const MINIMAL: &str = r#"
[server]
listen = "100.64.0.10:8443"
tls_cert = "/etc/toboe/server.crt"
tls_key = "/etc/toboe/server.key"
client_ca = "/etc/toboe/ca.crt"

[[clients]]
name = "laptop"
spki_sha256 = "00000000000000000000000000000000000000000000000000000000000000aa"

[sandbox]
[runtime.herdr]
socket = "/run/toboe-herdr/herdr.sock"

[profiles.claude]
agent = "claude"
workspace_roots = ["/var/lib/toboe-agent/src"]
"#;

/// `MINIMAL` の一部を置き換える。置き換え元が見つからなければテストを失敗させる。
fn with(from: &str, to: &str) -> String {
    assert!(MINIMAL.contains(from), "test bug: {from:?} not in MINIMAL");
    MINIMAL.replacen(from, to, 1)
}

#[test]
fn stop_grace_has_a_default_and_a_range() {
    let ok = format!("{MINIMAL}stop_grace_secs = 30\n");
    assert_eq!(
        Config::parse(&ok).unwrap().profiles["claude"].stop_grace_secs,
        30
    );
    assert_eq!(
        Config::parse(MINIMAL).unwrap().profiles["claude"].stop_grace_secs,
        10
    );
    for bad in ["0", "301"] {
        assert_rejected(
            &format!("{MINIMAL}stop_grace_secs = {bad}\n"),
            "stop_grace_secs",
        );
    }
}

#[test]
fn rate_and_sse_limits_have_defaults_and_ranges() {
    let c = Config::parse(MINIMAL).unwrap();
    assert_eq!(
        (
            c.limits.rate_per_minute,
            c.limits.rate_burst,
            c.limits.max_sse_per_client
        ),
        (300, 60, 4)
    );
    for (key, bad) in [
        ("rate_per_minute", "0"),
        ("rate_per_minute", "100001"),
        ("rate_burst", "0"),
        ("rate_burst", "10001"),
        ("max_sse_per_client", "0"),
        ("max_sse_per_client", "65"),
    ] {
        assert_rejected(&format!("{MINIMAL}[limits]\n{key} = {bad}\n"), key);
    }
}

#[test]
fn profile_session_limit_has_a_range() {
    let ok = format!("{MINIMAL}max_sessions = 3\n");
    assert_eq!(
        Config::parse(&ok).unwrap().profiles["claude"].max_sessions,
        Some(3)
    );
    assert_eq!(
        Config::parse(MINIMAL).unwrap().profiles["claude"].max_sessions,
        None
    );
    for bad in ["0", "1025"] {
        assert_rejected(&format!("{MINIMAL}max_sessions = {bad}\n"), "max_sessions");
    }
}

#[test]
fn forward_ports_default_to_none_and_are_validated() {
    let ports = |t: &str| {
        Config::parse(t).unwrap().profiles["claude"]
            .forward_ports
            .clone()
    };
    assert!(ports(MINIMAL).is_empty());
    assert_eq!(
        ports(&format!("{MINIMAL}forward_ports = [54329, 54330]\n")),
        [54329, 54330]
    );
    for (bad, needle) in [
        ("[0]", "privileged"),
        ("[80]", "privileged"),
        ("[3128]", "inside the sandbox"),
        ("[2375]", "Docker"),
        ("[2376]", "Docker"),
        ("[5432, 5432]", "twice"),
        ("[8443]", "toboe itself"),
    ] {
        assert_rejected(&format!("{MINIMAL}forward_ports = {bad}\n"), needle);
    }
    let many = |n: u16| {
        let list: Vec<String> = (0..n).map(|i| (20000 + i).to_string()).collect();
        format!("{MINIMAL}forward_ports = [{}]\n", list.join(","))
    };
    assert_eq!(ports(&many(16)).len(), 16);
    assert_rejected(&many(17), "at most 16");
    // ポート番号でないもの
    for bad in ["[65536]", "[-1]", "[\"5432\"]", "5432"] {
        assert!(Config::parse(&format!("{MINIMAL}forward_ports = {bad}\n")).is_err());
    }
}

#[test]
fn db_path_must_be_absolute_and_has_a_default() {
    let c = Config::parse(MINIMAL).unwrap();
    let state_base = std::env::var("XDG_STATE_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(std::env::var("HOME").expect("HOME must be set in test env"))
                .join(".local/state")
        });
    assert_eq!(c.sessions.db_path, state_base.join("toboe/toboe.db"));
    assert_eq!(c.audit.dir, state_base.join("toboe/audit"));
    assert!(c.sessions.db_path.is_absolute());
    assert!(c.audit.dir.is_absolute());
    for bad in ["toboe.db", "~/toboe.db", "/var/lib/../toboe.db"] {
        assert_rejected(
            &format!("{MINIMAL}[sessions]\ndb_path = {bad:?}\n"),
            "sessions.db_path",
        );
    }
}

#[test]
fn answer_keys_default_to_the_safe_set_and_are_validated() {
    let c = Config::parse(MINIMAL).unwrap();
    assert_eq!(c.profiles["claude"].answer_keys, ["1", "4", "enter", "esc"]);
    // 権限を広げる選択肢（2、3）は、既定では含まれない
    assert!(
        !c.profiles["claude"]
            .answer_keys
            .iter()
            .any(|k| k == "2" || k == "3")
    );
    let ok = format!("{MINIMAL}answer_keys = [\"y\", \"ctrl+c\"]\n");
    assert_eq!(
        Config::parse(&ok).unwrap().profiles["claude"].answer_keys,
        ["y", "ctrl+c"]
    );
    for bad in ["[\"\"]", "[\"a\\nb\"]"] {
        assert_rejected(&format!("{MINIMAL}answer_keys = {bad}\n"), "answer_keys");
    }
}

fn problems(text: &str) -> Vec<String> {
    match Config::parse(text) {
        Err(ConfigError::Invalid(p)) => p,
        Err(e) => panic!("expected a validation error, got: {e}"),
        Ok(_) => panic!("expected a validation error, but the config was accepted"),
    }
}

fn assert_rejected(text: &str, needle: &str) {
    let p = problems(text);
    assert!(
        p.iter().any(|m| m.contains(needle)),
        "no problem mentions {needle:?}: {p:#?}"
    );
}

#[test]
fn example_config_is_valid() {
    let c = Config::parse(EXAMPLE).expect("config.example.toml must be valid");
    assert_eq!(c.clients.len(), 2);
    assert_eq!(c.profiles.len(), 2);
}

#[test]
fn minimal_config_is_valid_and_uses_defaults() {
    let c = Config::parse(MINIMAL).unwrap();
    assert_eq!(c.limits.max_sessions, 8);
    assert_eq!(c.limits.max_prompt_bytes, 262_144);
    assert_eq!(c.limits.event_buffer, 1000);
    assert!(!c.audit.log_payloads);
    assert_eq!(c.audit.retention_days, 365);
    assert_eq!(c.sessions.retention_days, 30);
    let p = &c.profiles["claude"];
    assert_eq!(p.permission_mode, "default");
    assert!(!p.allow_unsafe);
    assert_eq!(p.stop_keys, ["ctrl+c", "ctrl+c"]);
}

#[test]
fn rejects_tilde_paths() {
    assert_rejected(
        &with("/etc/toboe/server.key", "~/server.key"),
        "server.tls_key",
    );
    assert_rejected(
        &with("/var/lib/toboe-agent/src", "~/src"),
        "workspace_roots[0]",
    );
    assert_rejected(
        &with("/run/toboe-herdr/herdr.sock", "~/herdr.sock"),
        "uses '~'",
    );
}

#[test]
fn rejects_relative_and_parent_paths() {
    assert_rejected(&with("/etc/toboe/ca.crt", "ca.crt"), "not an absolute path");
    assert_rejected(&with("/etc/toboe/ca.crt", "/etc/toboe/../ca.crt"), "'..'");
    assert_rejected(&with("/etc/toboe/ca.crt", ""), "server.client_ca");
}

#[test]
fn rejects_filesystem_root_as_workspace_root() {
    assert_rejected(
        &with("\"/var/lib/toboe-agent/src\"", "\"/\""),
        "filesystem root",
    );
}

#[test]
fn rejects_wildcard_listen_unless_allowed() {
    for addr in ["0.0.0.0:8443", "[::]:8443"] {
        assert_rejected(&with("100.64.0.10:8443", addr), "binds every interface");
        let allowed = with(
            "listen = \"100.64.0.10:8443\"",
            &format!("listen = \"{addr}\"\nallow_unspecified_listen = true"),
        );
        Config::parse(&allowed).expect("explicitly allowed wildcard bind");
    }
    assert_rejected(&with("100.64.0.10:8443", "100.64.0.10:0"), "port");
}

#[test]
fn requires_clients_and_profiles() {
    let no_clients = MINIMAL.replace(
        "[[clients]]\nname = \"laptop\"\nspki_sha256 = \"00000000000000000000000000000000000000000000000000000000000000aa\"\n",
        "",
    );
    assert_rejected(&no_clients, "at least one [[clients]]");
    let no_profiles = MINIMAL.split("[profiles.claude]").next().unwrap();
    assert_rejected(no_profiles, "at least one [profiles.");
}

#[test]
fn rejects_bad_fingerprints() {
    for bad in ["abc", &"g".repeat(64), &"0".repeat(63), &"0".repeat(65)] {
        let text = with(
            "00000000000000000000000000000000000000000000000000000000000000aa",
            bad,
        );
        assert!(
            matches!(Config::parse(&text), Err(ConfigError::Parse(_))),
            "{bad:?} must fail to parse"
        );
    }
}

#[test]
fn accepts_sha256_prefix_and_uppercase() {
    let hex = "00000000000000000000000000000000000000000000000000000000000000AA";
    let text = with(
        "00000000000000000000000000000000000000000000000000000000000000aa",
        &format!("sha256:{hex}"),
    );
    let c = Config::parse(&text).unwrap();
    assert!(c.clients[0].spki_sha256.to_string().ends_with("aa"));
}

#[test]
fn rejects_duplicate_clients() {
    let dup_name = format!(
        "{MINIMAL}\n[[clients]]\nname = \"laptop\"\nspki_sha256 = \"{}\"\n",
        "1".repeat(64)
    );
    assert_rejected(&dup_name, "duplicate name");
    let dup_key = format!(
        "{MINIMAL}\n[[clients]]\nname = \"phone\"\nspki_sha256 = \"{}aa\"\n",
        "0".repeat(62)
    );
    assert_rejected(&dup_key, "duplicate fingerprint");
}

#[test]
fn rejects_unsafe_names() {
    for bad in ["", "a b", "a/b", "a\"b", "evil;rm"] {
        assert_rejected(
            &with("name = \"laptop\"", &format!("name = {bad:?}")),
            "clients[0].name",
        );
    }
}

/// `agent` と `permission_mode` はシェルに入力するコマンドラインの一部になる。
#[test]
fn rejects_shell_metacharacters_in_command_fields() {
    for bad in [
        "claude; rm -rf ~",
        "claude && id",
        "$(id)",
        "a b",
        "`id`",
        "a\nb",
        "a'b",
        "",
    ] {
        assert_rejected(
            &with("agent = \"claude\"", &format!("agent = {bad:?}")),
            ".agent",
        );
        let mode = format!("agent = \"claude\"\npermission_mode = {bad:?}\nallow_unsafe = true");
        assert_rejected(&with("agent = \"claude\"", &mode), ".permission_mode");
    }
}

#[test]
fn unsafe_permission_modes_need_allow_unsafe() {
    for mode in ["auto", "bypassPermissions", "acceptEdits"] {
        let text = with(
            "agent = \"claude\"",
            &format!("agent = \"claude\"\npermission_mode = \"{mode}\""),
        );
        assert_rejected(&text, "allow_unsafe");
        let allowed = with(
            "agent = \"claude\"",
            &format!("agent = \"claude\"\npermission_mode = \"{mode}\"\nallow_unsafe = true"),
        );
        Config::parse(&allowed).unwrap_or_else(|e| panic!("{mode} with allow_unsafe: {e}"));
    }
    let plan = with(
        "agent = \"claude\"",
        "agent = \"claude\"\npermission_mode = \"plan\"",
    );
    Config::parse(&plan).unwrap();
}

#[test]
fn bind_timeout_has_a_default_and_a_range() {
    assert_eq!(Config::parse(MINIMAL).unwrap().server.bind_timeout_secs, 60);
    let text = MINIMAL.replacen(
        "client_ca = \"/etc/toboe/ca.crt\"",
        "client_ca = \"/etc/toboe/ca.crt\"\nbind_timeout_secs = 0",
        1,
    );
    assert_eq!(Config::parse(&text).unwrap().server.bind_timeout_secs, 0);
    let text = text.replace("bind_timeout_secs = 0", "bind_timeout_secs = 100000");
    assert_rejected(&text, "server.bind_timeout_secs");
}

#[test]
fn rejects_out_of_range_limits() {
    for (k, v) in [
        ("max_sessions", "0"),
        ("max_sessions", "100000"),
        ("max_prompt_bytes", "0"),
        ("event_buffer", "0"),
    ] {
        let text = format!("{MINIMAL}\n[limits]\n{k} = {v}\n");
        assert_rejected(&text, &format!("limits.{k}"));
    }
    assert_rejected(
        &format!("{MINIMAL}\n[audit]\nretention_days = 0\n"),
        "audit.retention_days",
    );
}

#[test]
fn rejects_bad_stop_keys() {
    assert_rejected(
        &with("agent = \"claude\"", "agent = \"claude\"\nstop_keys = []"),
        "stop_keys",
    );
    assert_rejected(
        &with(
            "agent = \"claude\"",
            "agent = \"claude\"\nstop_keys = [\"\"]",
        ),
        "stop_keys[0]",
    );
}

/// 綴り間違いを黙って無視しない。
#[test]
fn rejects_unknown_keys() {
    for text in [
        with("[runtime.herdr]", "[surprise]\nx = 1\n\n[runtime.herdr]"),
        with(
            "client_ca = \"/etc/toboe/ca.crt\"",
            "client_ca = \"/etc/toboe/ca.crt\"\nallow_unspecfied_listen = true",
        ),
        with(
            "agent = \"claude\"",
            "agent = \"claude\"\nallow_unsafee = true",
        ),
        format!("{MINIMAL}\n[audit]\nlog_payload = true\n"),
    ] {
        assert!(
            matches!(Config::parse(&text), Err(ConfigError::Parse(_))),
            "unknown key must be rejected:\n{text}"
        );
    }
}

#[test]
fn reports_all_problems_at_once() {
    let text = with("/etc/toboe/server.key", "~/k")
        .replace("/etc/toboe/ca.crt", "ca.crt")
        .replace("agent = \"claude\"", "agent = \"x y\"");
    let p = problems(&text);
    assert!(p.len() >= 3, "{p:#?}");
}

#[test]
fn missing_file_is_a_read_error() {
    let err = Config::load(std::path::Path::new("/nonexistent/toboe.toml")).unwrap_err();
    assert!(matches!(err, ConfigError::Read { .. }), "{err}");
    assert!(err.to_string().contains("/nonexistent/toboe.toml"));
}

#[test]
fn client_permissions_default_to_operator_without_raw_keys() {
    use toboe::config::Role;
    let c = Config::parse(MINIMAL).unwrap();
    assert_eq!(c.clients[0].role, Role::Operator);
    assert!(!c.clients[0].allow_keys, "raw keys are off by default");
    assert!(c.clients[0].profiles.is_none());
}

#[test]
fn client_permissions_are_parsed_and_validated() {
    use toboe::config::Role;
    let with = |extra: &str| MINIMAL.replacen("[[clients]]", &format!("[[clients]]\n{extra}"), 1);
    let c = Config::parse(&with("role = \"viewer\"")).unwrap();
    assert_eq!(c.clients[0].role, Role::Viewer);
    let c = Config::parse(&with(
        "role = \"operator\"\nallow_keys = true\nprofiles = [\"claude\"]",
    ))
    .unwrap();
    assert!(c.clients[0].allow_keys);
    assert_eq!(
        c.clients[0].profiles.as_deref(),
        Some(&["claude".to_string()][..])
    );
    let e = Config::parse(&with("role = \"admin\""))
        .unwrap_err()
        .to_string();
    assert!(e.contains("unknown variant `admin`"), "{e}");
    assert_rejected(&with("profiles = [\"nope\"]"), "unknown profile");
    assert_rejected(
        &with("role = \"responder\"\nprofiles = [\"claude\"]"),
        "only an operator",
    );
}

const ACP_PROFILE: &str = r#"
[runtime.acp]
socket = "/run/toboe-acp/acp.sock"
[profiles.gemini]
agent = "gemini"
backend = "acp"
acp_command = ["/usr/bin/gemini", "--acp"]
acp_verified = true
workspace_roots = ["/srv/src"]
"#;

#[test]
fn an_acp_profile_needs_a_command_a_host_and_the_verified_flag() {
    use toboe::config::ProfileBackend;
    let ok = format!("{MINIMAL}{ACP_PROFILE}");
    let c = Config::parse(&ok).unwrap();
    assert_eq!(c.profiles["gemini"].backend, ProfileBackend::Acp);
    assert_eq!(c.profiles["claude"].backend, ProfileBackend::Herdr);
    // 許可する選択肢の既定は、権限を広げないもの
    assert_eq!(
        c.profiles["gemini"].answer_kinds,
        ["allow_once", "reject_once"]
    );
    assert_rejected(
        &ok.replace("acp_verified = true", "acp_verified = false"),
        "acp_verified",
    );
    assert_rejected(&ok.replace("acp_verified = true\n", ""), "acp_verified");
    assert_rejected(
        &ok.replace("[runtime.acp]\nsocket = \"/run/toboe-acp/acp.sock\"\n", ""),
        "[runtime.acp]",
    );
    assert_rejected(
        &ok.replace("\"/usr/bin/gemini\"", "\"gemini\""),
        "absolute path",
    );
    assert_rejected(
        &ok.replace("acp_command = [\"/usr/bin/gemini\", \"--acp\"]\n", ""),
        "acp_command",
    );
    // herdr のプロファイルに、acp_command は書けない
    assert_rejected(
        &format!("{MINIMAL}acp_command = [\"/bin/x\"]\n"),
        "only for backend",
    );
}

#[test]
fn answer_kinds_are_validated() {
    let ok = format!("{MINIMAL}answer_kinds = [\"allow_once\", \"allow_always\"]\n");
    assert_eq!(
        Config::parse(&ok).unwrap().profiles["claude"]
            .answer_kinds
            .len(),
        2
    );
    assert_rejected(
        &format!("{MINIMAL}answer_kinds = [\"allow\"]\n"),
        "answer_kinds",
    );
}

#[test]
fn sandbox_paths_are_validated() {
    let ok = MINIMAL.replace(
        "[sandbox]\n",
        "[sandbox]\nhide = [\"/run/toboe-herdr\"]\nshare = [\"/var/lib/toboe-agent/.claude\"]\n",
    );
    let c = Config::parse(&ok).unwrap();
    assert!(c.sandbox.is_some() && c.profiles["claude"].sandbox);
    assert_rejected(
        &ok.replace("\"/run/toboe-herdr\"", "\"run\""),
        "sandbox.hide",
    );
    assert_rejected(
        &ok.replace("\"/run/toboe-herdr\"", "\"/\""),
        "filesystem root",
    );
    assert_rejected(
        &ok.replace("/var/lib/toboe-agent/.claude", "/run/toboe-herdr/x"),
        "overlaps sandbox.hide",
    );
    assert_rejected(
        &ok.replace(
            "hide = [\"/run/toboe-herdr\"]",
            "hide = [\"/var/lib/toboe-agent/src\"]",
        ),
        "overlaps sandbox.hide",
    );
    // 隠すものが、ルートの中にある（逆向き）
    assert_rejected(
        &ok.replace(
            "hide = [\"/run/toboe-herdr\"]",
            "hide = [\"/var/lib/toboe-agent/src/secret\"]",
        ),
        "overlaps sandbox.hide",
    );
}

#[test]
fn the_sandbox_is_required_and_cannot_be_turned_off() {
    let no_sandbox = MINIMAL.replace("[sandbox]\n", "");
    assert!(!no_sandbox.contains("[sandbox]"));
    assert_rejected(&no_sandbox, "[sandbox] section is required");
    // プロファイルで外せない
    assert_rejected(
        &format!("{MINIMAL}sandbox = false\n"),
        "sandbox: false is not allowed",
    );
    assert!(Config::parse(&format!("{MINIMAL}sandbox = true\n")).is_ok());
}

#[test]
fn the_sandbox_home_must_be_the_real_home() {
    let home = toboe::runtime::sandbox::real_home().unwrap();
    let with_home =
        |h: &str| MINIMAL.replace("[sandbox]\n", &format!("[sandbox]\nhome = \"{h}\"\n"));
    assert!(Config::parse(&with_home(home.to_str().unwrap())).is_ok());
    assert!(
        Config::parse(MINIMAL).is_ok(),
        "omitted: the real home is used"
    );
    assert_rejected(
        &with_home("/definitely/not/the/home"),
        "real home directory",
    );
}

#[test]
fn profile_environment_variables_are_validated() {
    let ok = format!(
        "{MINIMAL}env = {{ CLAUDE_CONFIG_DIR = \"/data/claude\" }}\nenv_pass = [\"ANTHROPIC_API_KEY\"]\n"
    );
    let c = Config::parse(&ok).unwrap();
    assert_eq!(
        c.profiles["claude"].env["CLAUDE_CONFIG_DIR"],
        "/data/claude"
    );
    assert_eq!(c.profiles["claude"].env_pass, ["ANTHROPIC_API_KEY"]);
    for (bad, what) in [
        ("env = { HOME = \"/x\" }\n", "HOME is fixed"),
        ("env = { \"A B\" = \"x\" }\n", "not a valid variable name"),
        ("env = { A = \"x\\ny\" }\n", "control characters"),
        ("env_pass = [\"1X\"]\n", "not a valid variable name"),
        ("env_pass = [\"HOME\"]\n", "already set"),
        ("env = { A = \"x\" }\nenv_pass = [\"A\"]\n", "already set"),
    ] {
        assert_rejected(&format!("{MINIMAL}{bad}"), what);
    }
}

const FULL: &str = r#"
[server]
listen = "100.64.0.10:8443"
tls_cert = "/etc/toboe/server.crt"
tls_key = "/etc/toboe/server.key"
client_ca = "/etc/toboe/ca.crt"
[[clients]]
name = "laptop"
spki_sha256 = "00000000000000000000000000000000000000000000000000000000000000aa"
[sandbox]
[runtime.herdr]
socket = "/run/user/1000/toboe/herdr.sock"
[runtime.acp]
socket = "/run/user/1000/toboe-acp/acp.sock"
[sessions]
db_path = "/var/lib/toboe/toboe.db"
[audit]
dir = "/var/lib/toboe/audit"
[profiles.claude]
agent = "claude"
workspace_roots = ["/srv/src"]
"#;

#[test]
fn what_is_hidden_automatically_comes_from_the_config() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, FULL).unwrap();
    let c = Config::load(&path).unwrap();
    let a = toboe::runtime::sandbox::auto_hidden(&c);
    let rt = toboe::runtime::sandbox::runtime_dir(
        std::env::var("XDG_RUNTIME_DIR").ok().as_deref(),
        // euid
        {
            let out = std::process::Command::new("id").arg("-u").output().unwrap();
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse::<u32>()
                .unwrap()
        },
    );
    let dirs: Vec<_> = a.dirs.iter().map(|(_, p)| p.to_str().unwrap()).collect();
    assert_eq!(
        dirs,
        [
            "/var/lib/toboe",
            "/var/lib/toboe/audit",
            "/run/user/1000/toboe",
            "/run/user/1000/toboe-acp",
            rt.to_str().unwrap(),
        ]
    );
    let files: Vec<_> = a.files.iter().map(|(_, p)| p.to_str().unwrap()).collect();
    for f in [
        path.to_str().unwrap(),
        "/etc/toboe/server.key",
        "/etc/toboe/server.crt",
        "/etc/toboe/ca.crt",
        "/run/docker.sock",
        "/var/run/docker.sock",
        "/run/podman/podman.sock",
        "/run/tailscale/tailscaled.sock",
        "/run/dbus/system_bus_socket",
    ] {
        assert!(files.contains(&f), "{f} is hidden: {files:?}");
    }
    // ACP を使わなければ、そのソケットの親は、ない
    let no_acp = FULL.replace(
        "[runtime.acp]\nsocket = \"/run/user/1000/toboe-acp/acp.sock\"\n",
        "",
    );
    let c = Config::parse(&no_acp).unwrap();
    assert_eq!(toboe::runtime::sandbox::auto_hidden(&c).dirs.len(), 4);
}

#[test]
fn what_is_hidden_automatically_must_not_overlap_shares_or_workspaces() {
    assert!(Config::parse(FULL).is_ok());
    let rt =
        toboe::runtime::sandbox::runtime_dir(std::env::var("XDG_RUNTIME_DIR").ok().as_deref(), {
            let out = std::process::Command::new("id").arg("-u").output().unwrap();
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse::<u32>()
                .unwrap()
        });
    let rt_sub = rt.join("sub").to_string_lossy().into_owned();
    let with = |from: &str, to: &str| FULL.replace(from, to);
    // ワークスペースのルートが、隠すディレクトリと同じ・中・外にある
    for root in [
        "/var/lib/toboe",
        "/var/lib/toboe/audit/x",
        "/var/lib",
        "/run/user/1000/toboe-acp",
        &rt_sub,
    ] {
        assert_rejected(
            &with("[\"/srv/src\"]", &format!("[\"{root}\"]")),
            "overlaps automatic hide",
        );
    }
    // 共有が、隠すディレクトリ・ファイルと重なる
    for share in [
        "/var/lib/toboe/agents",
        "/etc/toboe/server.key",
        "/etc/toboe",
        "/run/docker.sock",
        &rt_sub,
    ] {
        assert_rejected(
            &with(
                "[sandbox]\n",
                &format!("[sandbox]\nshare = [\"{share}\"]\n"),
            ),
            "overlaps automatic hide",
        );
        assert_rejected(
            &with(
                "[sandbox]\n",
                &format!("[sandbox]\nshare_ro = [\"{share}\"]\n"),
            ),
            "overlaps automatic hide",
        );
    }
    // 親が「/」になる設定
    assert_rejected(
        &with("/run/user/1000/toboe/herdr.sock", "/herdr.sock"),
        "filesystem root",
    );
}

#[test]
fn the_config_file_itself_is_hidden_so_it_cannot_sit_inside_a_workspace_or_share() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    std::fs::create_dir_all(&root).unwrap();
    let text = FULL.replace("[\"/srv/src\"]", &format!("[\"{}\"]", root.display()));
    // 設定ファイルが、ワークスペースの中にある
    let inside = root.join("config.toml");
    std::fs::write(&inside, &text).unwrap();
    let e = Config::load(&inside).unwrap_err().to_string();
    assert!(e.contains("overlaps automatic hide (config file)"), "{e}");
    // 外にあれば、通る
    let outside = dir.path().join("config.toml");
    std::fs::write(&outside, &text).unwrap();
    assert!(Config::load(&outside).is_ok());
}

#[test]
fn acp_host_checks_only_the_sandbox_section() {
    let p = std::path::Path::new("/etc/toboe/config.toml");
    // ほかの項目の誤り（空のプロファイル名など）は、見ない
    let broken = format!("{MINIMAL}\n[profiles.x]\nagent = \"\"\nworkspace_roots = []\n");
    assert!(Config::parse(&broken).is_err());
    let c = Config::parse_for_acp_host(&broken, p).unwrap();
    assert_eq!(c.path.as_deref(), Some(p));
    // `[sandbox]` がなければ、使えない
    let no_sandbox = MINIMAL.replace("[sandbox]\n", "");
    let e = Config::parse_for_acp_host(&no_sandbox, p)
        .unwrap_err()
        .to_string();
    assert!(e.contains("[sandbox] section is required"), "{e}");
    // `home` が、実際のホームでなければ、使えない
    let wrong = MINIMAL.replace("[sandbox]\n", "[sandbox]\nhome = \"/nonexistent-home\"\n");
    let e = Config::parse_for_acp_host(&wrong, p)
        .unwrap_err()
        .to_string();
    assert!(e.contains("real home"), "{e}");
}

#[test]
fn the_acp_host_also_hides_the_directory_of_its_own_socket() {
    let c = Config::parse(FULL).unwrap();
    let a = toboe::runtime::sandbox::auto_hidden_for_acp_host(
        &c,
        std::path::Path::new("/run/user/9/other/acp.sock"),
    );
    assert!(
        a.dirs
            .iter()
            .any(|(_, d)| d == std::path::Path::new("/run/user/9/other"))
    );
    // 設定から決まるものも、そのまま入る
    assert!(
        a.dirs
            .iter()
            .any(|(_, d)| d == std::path::Path::new("/var/lib/toboe"))
    );
}
