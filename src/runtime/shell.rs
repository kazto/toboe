//! pane のシェルに入力する `exec` の行を作る。
//!
//! 起動は、pane のシェルに `exec <agent> <args>` を入力する方式（設計 5.5、6.1）。入力する文字列は
//! シェルに解釈されるので、**どの値も、シェルが特別扱いしない形にして**から渡す。エージェント名は
//! 設定の検証（`[A-Za-z0-9_-]{1,32}`）で安全だが、ここでも独立に確かめる（二重の防御）。

/// 作れなかった理由。
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ExecLineError {
    #[error("the agent name is not a plain word")]
    BadAgent,
    #[error("an argument contains a control character")]
    BadArgument,
}

/// 値を、シェルが 1 語として扱うようにシングルクォートで囲む。`'` は `'\''` にする。
pub fn quote(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for c in arg.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// `exec claude '--permission-mode' 'default' || exit 1` のような行を作る（改行は含まない）。
///
/// **`|| exit 1` が要る**：`exec` が失敗（コマンドがない、など）したとき、対話シェルは終了せず、
/// プロンプトに戻る。そのまま `/keys` やプロンプトを送ると、**サンドボックスの外のシェル**への入力になる。
/// 失敗したら、シェルごと終わり、pane を閉じる（fail-closed）。
pub fn exec_line(agent: &str, args: &[String]) -> Result<String, ExecLineError> {
    let plain = !agent.is_empty()
        && agent.len() <= 32
        && agent
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !plain || agent.starts_with('-') {
        return Err(ExecLineError::BadAgent);
    }
    let mut line = format!("exec {agent}");
    for a in args {
        // 改行は、その場でコマンドを区切ってしまう。端末の制御文字も、入力を壊す
        if a.chars().any(char::is_control) {
            return Err(ExecLineError::BadArgument);
        }
        line.push(' ');
        line.push_str(&quote(a));
    }
    line.push_str(" || exit 1");
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn builds_a_plain_line() {
        assert_eq!(
            exec_line("claude", &s(&["--permission-mode", "default"])).unwrap(),
            "exec claude '--permission-mode' 'default' || exit 1"
        );
        assert_eq!(exec_line("codex", &[]).unwrap(), "exec codex || exit 1");
    }

    #[test]
    fn quoting_neutralizes_shell_metacharacters() {
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(
            quote("$(rm -rf ~); `x` && y | z > f"),
            "'$(rm -rf ~); `x` && y | z > f'"
        );
        assert_eq!(quote(""), "''");
    }

    #[test]
    fn rejects_bad_agents_and_control_characters() {
        for bad in [
            "",
            "a b",
            "a;b",
            "$(x)",
            "a/b",
            "-rf",
            "a\nb",
            &"x".repeat(33),
        ] {
            assert_eq!(exec_line(bad, &[]), Err(ExecLineError::BadAgent), "{bad:?}");
        }
        for bad in ["a\nb", "a\rb", "a\x1bb", "a\0b", "\t"] {
            assert_eq!(
                exec_line("claude", &s(&[bad])),
                Err(ExecLineError::BadArgument),
                "{bad:?}"
            );
        }
    }
}
