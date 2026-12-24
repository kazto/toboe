//! エージェントに GitHub を使わせる設定の編集（`toboe config share-github`）。`install.sh --setup-github` が使う。
//!
//! コメントと書式を残して、次を足す。もう書いてあるものは、そのまま。
//!
//! - `[sandbox].share_ro` に、専用のディレクトリ
//! - すべてのプロファイルの `env` に、`GH_CONFIG_DIR` と `GIT_CONFIG_GLOBAL`
//!   （`share_ro` は全体に効くので、プロファイルを絞っても、トークンは隠せない）
//! - ディレクトリに `bin/gh` があれば、`env` の `PATH` の先頭に `bin`

use std::io::Write;
use std::path::Path;

use toml_edit::{Array, DocumentMut, InlineTable, Item, Value, value};

use crate::certs::{CertError, checked, invalid, read, replace_file};

pub const CONFIG_USAGE: &str = "\
usage:
  toboe config share-github --config <path> --dir <dir>
      let the agents use the GitHub settings in <dir> (made by install.sh --setup-github):
      adds <dir> to sandbox.share_ro, and the variables for gh and git to every profile
";

pub struct Edited {
    pub text: String,
    /// `env` に `PATH` がないので、`gh` の場所を足せなかったプロファイル。
    pub without_path: Vec<String>,
}

/// 設定に、`dir` の GitHub の設定を足す。別の値がもう書いてあれば、断る（利用者の設定を変えない）。
pub fn share_github(text: &str, dir: &str, with_bin: bool) -> Result<Edited, CertError> {
    let mut doc: DocumentMut = text.parse().map_err(|e| invalid(format!("config: {e}")))?;
    let share = doc
        .get_mut("sandbox")
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| invalid("config has no [sandbox]"))?
        .entry("share_ro")
        .or_insert(value(Array::new()))
        .as_array_mut()
        .ok_or_else(|| invalid("config: sandbox.share_ro is not an array"))?;
    if !share.iter().any(|v| v.as_str() == Some(dir)) {
        share.push(dir);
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
        for (key, file) in [("GH_CONFIG_DIR", "gh"), ("GIT_CONFIG_GLOBAL", "gitconfig")] {
            let want = format!("{dir}/{file}");
            match table.get(key) {
                None => {
                    table.insert(key, value(want));
                    changed = true;
                }
                Some(v) if v.as_str() == Some(&want) => {}
                Some(_) => {
                    return Err(invalid(format!(
                        "config: profiles.{name}.env.{key} is already set to something else"
                    )));
                }
            }
        }
        if with_bin {
            let bin = format!("{dir}/bin");
            match table.get("PATH").and_then(Item::as_str) {
                None => without_path.push(name.to_string()),
                Some(path) if path.split(':').any(|p| p == bin) => {}
                Some(path) => {
                    let path = format!("{bin}:{path}");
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

pub fn run(args: &[String], out: &mut dyn Write) -> Result<(), CertError> {
    let (mut config, mut dir) = (None, None);
    let mut it = args.iter();
    if it.next().map(String::as_str) != Some("share-github") {
        return Err(invalid("expected: config share-github"));
    }
    while let Some(a) = it.next() {
        let slot = match a.as_str() {
            "--config" => &mut config,
            "--dir" => &mut dir,
            other => return Err(invalid(format!("unknown argument: {other}"))),
        };
        *slot = Some(
            it.next()
                .ok_or_else(|| invalid(format!("{a} needs a value")))?,
        );
    }
    let config = Path::new(config.ok_or_else(|| invalid("--config is required"))?);
    let dir = dir.ok_or_else(|| invalid("--dir is required"))?;
    let text = read(config)?;
    let edited = share_github(&text, dir, Path::new(dir).join("bin/gh").is_file())?;
    if edited.text != text {
        replace_file(config, &edited.text)?;
    }
    for name in edited.without_path {
        writeln!(
            out,
            "profiles.{name}: env has no PATH, so gh is not on it; add {dir}/bin to PATH"
        )
        .map_err(|e| invalid(e.to_string()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../config.example.toml");
    const DIR: &str = "/home/toboe/.local/share/toboe/agents/github";

    #[test]
    fn adds_the_settings_to_every_profile_and_keeps_the_rest() {
        let text = EXAMPLE.replace(
            "env = { CLAUDE",
            "env = { PATH = \"/opt/x:/usr/bin\", CLAUDE",
        );
        let e = share_github(&text, DIR, true).unwrap();
        let doc: DocumentMut = e.text.parse().unwrap();
        let shares = doc["sandbox"]["share_ro"].as_array().unwrap();
        assert_eq!(shares.iter().filter_map(Value::as_str).last(), Some(DIR));
        for p in ["claude", "codex"] {
            let env = &doc["profiles"][p]["env"];
            assert_eq!(env["GH_CONFIG_DIR"].as_str(), Some(&*format!("{DIR}/gh")));
            assert_eq!(
                env["GIT_CONFIG_GLOBAL"].as_str(),
                Some(&*format!("{DIR}/gitconfig"))
            );
        }
        let env = &doc["profiles"]["claude"]["env"];
        assert_eq!(
            env["PATH"].as_str(),
            Some(&*format!("{DIR}/bin:/opt/x:/usr/bin"))
        );
        assert!(env["CLAUDE_CONFIG_DIR"].is_str());
        assert_eq!(e.without_path, ["codex"]);
        // コメントは、すべて残る
        for line in text.lines().filter(|l| l.starts_with('#')) {
            assert!(e.text.contains(line), "{line}");
        }
        // もう一度：変わらない
        assert_eq!(share_github(&e.text, DIR, true).unwrap().text, e.text);
    }

    #[test]
    fn works_with_an_env_table_and_existing_shares() {
        let text = EXAMPLE
            .replace(
                "# share_ro = [\"/home/toboe/.local/share/mise/installs/claude\"]",
                "share_ro = [\"/opt/claude\"]",
            )
            .replace("env = { CLAUDE", "# env = { CLAUDE")
            + "\n[profiles.claude.env]\nPATH = \"/usr/bin\"\n";
        let e = share_github(&text, DIR, true).unwrap();
        let doc: DocumentMut = e.text.parse().unwrap();
        assert_eq!(doc["sandbox"]["share_ro"].as_array().unwrap().len(), 2);
        let env = &doc["profiles"]["claude"]["env"];
        assert_eq!(env["PATH"].as_str(), Some(&*format!("{DIR}/bin:/usr/bin")));
    }

    #[test]
    fn does_not_replace_other_settings() {
        let text = EXAMPLE.replace("env = { ", "env = { GH_CONFIG_DIR = \"/mine\", ");
        assert!(share_github(&text, DIR, false).is_err());
        // サンドボックスのない設定は、編集しない
        assert!(share_github("[profiles.x]\n", DIR, false).is_err());
    }
}
