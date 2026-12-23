//! エージェント向けのスキル（`skills/toboe`）。`wait.sh` を、筋書きどおりに答える偽の `toboe` で動かす。

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

/// `show` は `states` を順に返す（最後のものを繰り返す）。`fail` は、エラー。
/// `inquiries` は、`empty_inquiries` 回だけ空で、そのあと 1 件を返す。
fn wait(states: &[&str], empty_inquiries: u32, limit: &str) -> (i32, String, String) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("states"), states.join("\n") + "\n").unwrap();
    let fake = dir.path().join("toboe");
    std::fs::write(
        &fake,
        format!(
            r#"#!/usr/bin/env bash
cd "{}" || exit 9
case "$2" in
  show)
    s=$(head -n 1 states)
    [ "$(wc -l < states)" -gt 1 ] && sed -i 1d states
    [ "$s" = fail ] && {{ echo "toboe: cannot connect" >&2; exit 1; }}
    printf '{{\n  "name": "status",\n  "status": "%s"\n}}\n' "$s" ;;
  inquiries)
    echo x >> asked
    [ "$(wc -l < asked)" -gt {empty_inquiries} ] && echo "== inq_00000000 (open)" ;;
esac
exit 0
"#,
            dir.path().display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").unwrap()
    );
    let out = Command::new("bash")
        .arg(Path::new(ROOT).join("skills/toboe/scripts/wait.sh"))
        .args(["ses_00000000", limit])
        .env("PATH", path)
        .env("TOBOE_WAIT_INTERVAL", "0.01")
        .output()
        .unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8(out.stdout).unwrap().trim().to_string(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

#[test]
fn an_idle_status_right_after_the_prompt_is_not_taken_as_done() {
    let (code, out, _) = wait(&["idle", "idle", "working", "blocked"], 0, "20");
    assert_eq!((code, out.as_str()), (10, "blocked"));
    let (code, out, _) = wait(&["starting", "working", "idle"], 0, "20");
    assert_eq!((code, out.as_str()), (0, "idle"));
}

#[test]
fn blocked_is_reported_only_when_there_is_something_to_answer() {
    // 答えた直後は、問い合わせが無いまま `blocked` が残り、そのあと動き出す
    let (code, out, _) = wait(&["blocked", "blocked", "working", "idle"], 99, "20");
    assert_eq!((code, out.as_str()), (0, "idle"));
    let (code, out, _) = wait(&["blocked"], 2, "20");
    assert_eq!((code, out.as_str()), (10, "blocked"));
}

#[test]
fn ends_on_exit_timeout_and_repeated_errors() {
    let (code, out, _) = wait(&["working", "exited"], 0, "20");
    assert_eq!((code, out.as_str()), (11, "exited"));
    let (code, out, _) = wait(&["working"], 0, "0");
    assert_eq!((code, out.as_str()), (12, "timeout working"));
    // 一時的な失敗は、乗り越える
    let (code, _, _) = wait(&["fail", "fail", "idle"], 0, "20");
    assert_eq!(code, 0);
    let (code, _, err) = wait(&["fail"], 0, "20");
    assert_eq!(code, 1);
    assert!(err.contains("cannot connect"), "{err}");
    assert_eq!(wait(&["idle"], 0, "soon").0, 1);
}

#[test]
fn the_skill_only_mentions_commands_that_exist() {
    let text = std::fs::read_to_string(Path::new(ROOT).join("skills/toboe/SKILL.md")).unwrap();
    assert!(text.starts_with("---\nname: toboe\ndescription: "));
    let mut seen = 0;
    for rest in text.split("toboe ctl ").skip(1) {
        let rest = rest.strip_prefix("--json ").unwrap_or(rest);
        let word: String = rest
            .chars()
            .take_while(|c| c.is_ascii_lowercase())
            .collect();
        if word.is_empty() {
            continue; // 文中の `toboe ctl` や `--help`
        }
        assert!(
            toboe::ctl::CTL_USAGE.contains(&format!("\n  {word} "))
                || toboe::ctl::CTL_USAGE.contains(&format!("\n  {word}\n")),
            "unknown command: {word}"
        );
        seen += 1;
    }
    assert!(seen >= 8, "{seen}");
}
