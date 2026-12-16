//! ACP（Agent Client Protocol）の実行基盤（設計 7 章）。
//!
//! - [`host`]: `toboe acp-host`。ACP のアダプタを子プロセスとして持ち、ACP のクライアントとして話す常駐
//!   プロセス。toboe が再起動しても、アダプタとセッションの状態（保留中の許可要求を含む）が残る
//! - [`client`]: toboe 側の `AcpRuntime`。ホストの Unix ソケット（NDJSON）を呼ぶだけの薄い層

pub mod client;
pub mod host;

/// 問い合わせの選択肢の `kind`（ACP の仕様）。
pub const OPTION_KINDS: [&str; 4] = ["allow_once", "allow_always", "reject_once", "reject_always"];
