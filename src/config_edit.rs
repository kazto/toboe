//! 設定ファイルの編集（`toboe config ...`）。`install.sh` の `--setup-github` と `--setup-mise` が使う。

use std::io::{Read, Write};
use std::path::Path;

use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value, value};

use crate::certs::{CertError, checked, invalid, read, replace_file};

pub const CONFIG_USAGE: &str = "\
usage:
  toboe config share --config <path> [--ro <path>]... [--env <name>=<value>]... [--path <dir>]
      show more to the agents: adds the paths to sandbox.share_ro, and the variables to env of
      every profile; --path goes into PATH before the system directories. Comments are kept
  toboe config mise-tools
      read `mise ls --global --json` from standard input, and print a mise config
      with only the names and versions of the installed tools
";

#[derive(Default)]
pub struct Share {
    pub ro: Vec<String>,
    pub env: Vec<(String, String)>,
    pub path: Option<String>,
}

pub struct Edited {
    pub text: String,
    /// `env` に `PATH` がないので、`path` を足せなかったプロファイル。
    pub without_path: Vec<String>,
}

/// 設定に足す。もう書いてあるものは、そのまま。環境変数に別の値がもう書いてあれば、断る（利用者の設定を変えない）。
///
/// すべてのプロファイルに足す：`share_ro` は全体に効くので、プロファイルを絞っても、見えるものは減らない。
pub fn share(text: &str, add: &Share) -> Result<Edited, CertError> {
    let mut doc: DocumentMut = text.parse().map_err(|e| invalid(format!("config: {e}")))?;
    let ro = doc
        .get_mut("sandbox")
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| invalid("config has no [sandbox]"))?
        .entry("share_ro")
        .or_insert(value(Array::new()))
        .as_array_mut()
        .ok_or_else(|| invalid("config: sandbox.share_ro is not an array"))?;
    for p in &add.ro {
        if !ro.iter().any(|v| v.as_str() == Some(p)) {
            ro.push(p);
        }
    }

    let mut without_path = Vec::new();
    let profiles = doc
        .get_mut("profiles")
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| invalid("config has no [profiles]"))?;
    for (name, profile) in profiles.iter_mut() {
        let env = profile
            .as_table_like_mut()
            .ok_or_else(|| invalid(format!("config: profiles.{name} is not a table")))?
            .entry("env")
            .or_insert(value(InlineTable::new()));
        let table = env
            .as_table_like_mut()
            .ok_or_else(|| invalid(format!("config: profiles.{name}.env is not a table")))?;
        let mut changed = false;
        for (key, want) in &add.env {
            match table.get(key) {
                None => {
                    table.insert(key, value(want));
                    changed = true;
                }
                Some(v) if v.as_str() == Some(want) => {}
                Some(_) => {
                    return Err(invalid(format!(
                        "config: profiles.{name}.env.{key} is already set to something else"
                    )));
                }
            }
        }
        if let Some(dir) = &add.path {
            match table.get("PATH").and_then(Item::as_str) {
                None => without_path.push(name.to_string()),
                Some(path) if path.split(':').any(|p| p == dir) => {}
                Some(path) => {
                    let path = insert_path(path, dir);
                    table.insert("PATH", value(path));
                    changed = true;
                }
            }
        }
        if changed && let Some(t) = env.as_value_mut().and_then(Value::as_inline_table_mut) {
            t.fmt();
        }
    }
    Ok(Edited {
        text: checked(doc.to_string())?,
        without_path,
    })
}

/// システムの場所の前に入れる。その前にある、エージェント本体の場所は、先のまま。
fn insert_path(path: &str, dir: &str) -> String {
    let mut parts: Vec<&str> = path.split(':').collect();
    let at = parts
        .iter()
        .position(|p| ["/usr/", "/bin", "/sbin"].iter().any(|s| p.starts_with(s)))
        .unwrap_or(parts.len());
    parts.insert(at, dir);
    parts.join(":")
}

/// `mise ls --global --json` から、ツールの名前と版だけの設定を作る。
///
/// 利用者の mise の設定は、エージェントに見せない（`[env]` に秘密が書いてあることがある）。
/// 入っていないものは除く（中からは入れられないので、使うたびに失敗する）。
pub fn mise_tools(json: &str) -> Result<String, CertError> {
    let all: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(json).map_err(|e| invalid(format!("mise ls: {e}")))?;
    let mut tools = Table::new();
    for (name, versions) in &all {
        let versions: Array = versions
            .as_array()
            .into_iter()
            .flatten()
            .filter(|v| v["installed"] == true)
            .filter_map(|v| {
                v["requested_version"]
                    .as_str()
                    .or_else(|| v["version"].as_str())
            })
            .collect();
        if !versions.is_empty() {
            tools.insert(name, value(versions));
        }
    }
    let mut doc = DocumentMut::new();
    doc.insert("tools", Item::Table(tools));
    Ok(format!(
        "# install.sh --setup-mise が作った。実行のたびに書き直す\n{doc}"
    ))
}

pub fn run(args: &[String], out: &mut dyn Write) -> Result<(), CertError> {
    let io = |e: std::io::Error| invalid(e.to_string());
    match args.first().map(String::as_str) {
        Some("share") => {}
        Some("mise-tools") if args.len() == 1 => {
            let mut json = String::new();
            std::io::stdin().read_to_string(&mut json).map_err(io)?;
            return write!(out, "{}", mise_tools(&json)?).map_err(io);
        }
        _ => return Err(invalid("expected: config share, or config mise-tools")),
    }
    let mut config = None;
    let mut add = Share::default();
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        let v = it
            .next()
            .ok_or_else(|| invalid(format!("{a} needs a value")))?;
        match a.as_str() {
            "--config" => config = Some(v),
            "--ro" => add.ro.push(v.clone()),
            "--path" => add.path = Some(v.clone()),
            "--env" => {
                let (k, v) = v
                    .split_once('=')
                    .ok_or_else(|| invalid("--env needs <name>=<value>"))?;
                add.env.push((k.into(), v.into()));
            }
            other => return Err(invalid(format!("unknown argument: {other}"))),
        }
    }
    let config = Path::new(config.ok_or_else(|| invalid("--config is required"))?);
    let text = read(config)?;
    let edited = share(&text, &add)?;
    if edited.text != text {
        replace_file(config, &edited.text)?;
    }
    for name in edited.without_path {
        let dir = add.path.as_deref().unwrap_or_default();
        writeln!(out, "profiles.{name}: env has no PATH; add {dir} to it").map_err(io)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../config.example.toml");

    fn add() -> Share {
        Share {
            ro: vec!["/opt/a".into(), "/opt/b".into()],
            env: vec![("X_DIR".into(), "/opt/a/x".into())],
            path: Some("/opt/a/bin".into()),
        }
    }

    #[test]
    fn adds_to_every_profile_and_keeps_the_rest() {
        let text = EXAMPLE.replace(
            "env = { CLAUDE",
            "env = { PATH = \"/opt/claude:/usr/local/bin:/usr/bin\", CLAUDE",
        );
        let e = share(&text, &add()).unwrap();
        let doc: DocumentMut = e.text.parse().unwrap();
        let ro = doc["sandbox"]["share_ro"].as_array().unwrap();
        assert_eq!(
            ro.iter().filter_map(Value::as_str).collect::<Vec<_>>(),
            ["/opt/a", "/opt/b"]
        );
        for p in ["claude", "codex"] {
            assert_eq!(
                doc["profiles"][p]["env"]["X_DIR"].as_str(),
                Some("/opt/a/x")
            );
        }
        let env = &doc["profiles"]["claude"]["env"];
        assert_eq!(
            env["PATH"].as_str(),
            Some("/opt/claude:/opt/a/bin:/usr/local/bin:/usr/bin")
        );
        assert!(env["CLAUDE_CONFIG_DIR"].is_str());
        assert_eq!(e.without_path, ["codex"]);
        // コメントは、すべて残る
        for line in text.lines().filter(|l| l.starts_with('#')) {
            assert!(e.text.contains(line), "{line}");
        }
        // もう一度：変わらない
        assert_eq!(share(&e.text, &add()).unwrap().text, e.text);
    }

    #[test]
    fn works_with_an_env_table_and_existing_shares() {
        let text = EXAMPLE
            .replace(
                "# share_ro = [\"/home/toboe/.local/share/mise/installs/claude\"]",
                "share_ro = [\"/opt/claude\"]",
            )
            .replace("env = { CLAUDE", "# env = { CLAUDE")
            + "\n[profiles.claude.env]\nPATH = \"/opt/claude\"\n";
        let e = share(&text, &add()).unwrap();
        let doc: DocumentMut = e.text.parse().unwrap();
        assert_eq!(doc["sandbox"]["share_ro"].as_array().unwrap().len(), 3);
        let env = &doc["profiles"]["claude"]["env"];
        assert_eq!(env["PATH"].as_str(), Some("/opt/claude:/opt/a/bin"));
    }

    #[test]
    fn does_not_replace_other_settings() {
        let text = EXAMPLE.replace("env = { ", "env = { X_DIR = \"/mine\", ");
        assert!(share(&text, &add()).is_err());
        // サンドボックスのない設定は、編集しない
        assert!(share("[profiles.x]\n", &add()).is_err());
    }

    #[test]
    fn the_mise_config_has_only_installed_tools() {
        let t = mise_tools(
            r#"{"node":[{"version":"26.1.0","requested_version":"latest","installed":true},
                        {"version":"24.0.0","requested_version":"24","installed":true}],
                "github:a/b":[{"version":"1.0","installed":true}],
                "gone":[{"version":"1.0","requested_version":"1","installed":false}]}"#,
        )
        .unwrap();
        let doc: DocumentMut = t.parse().unwrap();
        let tools = doc["tools"].as_table().unwrap();
        assert_eq!(tools.len(), 2, "{t}");
        assert_eq!(tools["node"].as_array().unwrap().len(), 2);
        assert_eq!(
            tools["github:a/b"]
                .as_array()
                .unwrap()
                .get(0)
                .unwrap()
                .as_str(),
            Some("1.0")
        );
        assert!(mise_tools("mise: error").is_err());
    }
}
