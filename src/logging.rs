//! ログ出力の方針（設計 5.4、N3）。
//!
//! ログは `tracing` で、構造化したフィールドとして標準エラー出力に書く（systemd の journal が
//! 受け取る）。タイムスタンプは journal が付けるので、`TOBOE_LOG_TIME=1` のときだけ付ける。
//!
//! # 書いてよいもの
//!
//! 時刻、端末名（`[[clients]] name`）、操作、セッション ID、結果、エラーの種類。
//!
//! # 書いてはいけないもの
//!
//! - 秘密鍵、トークン、エージェントの認証情報
//! - プロンプトや回答の本文（監査ログの `audit.log_payloads` が有効な場合だけ、**監査ログに**
//!   記録する。通常のログには書かない）
//! - 画面のスナップショットや `output` の内容（端末に表示された秘密情報が含まれうる）
//! - リクエストの URL のクエリ文字列、`Authorization` などのヘッダ（認証はクライアント証明書
//!   だけで、そもそも持たない）
//! - エラーメッセージの中の内部パスやコマンドライン（クライアントに返すエラーも同様。設計 8.7）
//!
//! `debug` / `trace` でも同じ。ログレベルを上げても、上の内容は出さない。
//!
//! # 守り方
//!
//! - 秘密を持つ型は、[`Redacted`] で包む。`Debug` / `Display` が値を出さない
//! - `println!` / `eprintln!` を実行時のログに使わない（`tracing` を使う）。コマンドライン
//!   ツールとしての出力（`--check-config` の結果など）は例外
//! - 値ではなく、**長さや種類**を記録する（例：`prompt_bytes = 120`）

use std::fmt;

use tracing_subscriber::EnvFilter;

/// `Debug` / `Display` で値を出さないラッパー。ログに出うる型のフィールドを包む。
#[derive(Clone, PartialEq, Eq)]
pub struct Redacted<T>(pub T);

impl<T> fmt::Debug for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl<T> fmt::Display for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

/// ログを初期化する。レベルは環境変数 `TOBOE_LOG`（`tracing` のフィルタ形式）で指定し、
/// 既定は `info`。
pub fn init() {
    let filter = EnvFilter::try_from_env("TOBOE_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(std::io::stderr);
    if std::env::var_os("TOBOE_LOG_TIME").is_some() {
        builder.init();
    } else {
        builder.without_time().init();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_never_shows_the_value() {
        let secret = Redacted("hunter2".to_string());
        assert_eq!(format!("{secret:?}"), "[redacted]");
        assert_eq!(format!("{secret}"), "[redacted]");
        assert!(!format!("{:#?}", Some(&secret)).contains("hunter2"));
    }
}
