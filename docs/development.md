# 開発手順

## ビルドとテスト

Rust の最新の stable が必要（edition 2024）。[mise](https://mise.jdx.dev/) を使う場合：

```sh
mise install rust@stable
mise exec rust@stable -- cargo test
```

CI（`.github/workflows/ci.yml`）と同じ検査は、次の 3 つ。push の前に通すこと。

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

`deploy/bin/` のシェルスクリプトは、CI で ShellCheck にかける。

## 設定ファイルの確認

```sh
cargo run -- --config config.example.toml --check-config
```

`config.example.toml` は設計 9章の例で、テスト（`tests/config.rs`）が検証に通ることを確認している。設定の項目を変えたら、例とテストも直す。

設定の検証（`src/config.rs`）の方針：

- 未知のキーは拒否する。セキュリティに関わる設定の綴り間違いを、黙って無視しないため
- パスは絶対パスだけ。`~` と `..` は拒否する
- `agent` と `permission_mode` は `exec <agent> ...` としてシェルに入力されるため、`[A-Za-z0-9_-]` の 1〜32 文字に限る（シェルの注入を設定の段階で防ぐ）
- `0.0.0.0` / `::` への bind は、`allow_unspecified_listen = true` がない限り拒否する
- 許可する端末（`[[clients]]`）とプロファイルは、1 件以上が必要
- 誤りは最初の 1 件で止めず、まとめて報告する

## ログの方針

詳細は `src/logging.rs` の冒頭のコメントにある（設計 5.4、N3）。要点：

- `tracing` で標準エラー出力に書く（systemd の journal が受け取る）。レベルは `TOBOE_LOG`（既定 `info`）、`TOBOE_LOG_TIME=1` で時刻を付ける
- **書いてよいもの**：端末名、操作、セッション ID、結果、エラーの種類、長さや件数
- **書いてはいけないもの**：秘密鍵・トークン・認証情報、プロンプトや回答の本文、画面の内容、URL のクエリ文字列、内部のパスやコマンドライン。`debug` / `trace` でも同じ
- 秘密を持つ型は `logging::Redacted` で包む。`Debug` / `Display` が値を出さない
- `println!` / `eprintln!` は、コマンドラインツールとしての出力にだけ使う（実行時のログは `tracing`）

## mTLS のテスト

`tests/mtls.rs` は、`rcgen` で CA と端末の証明書をその場で作り、本物の TLS 接続で確かめる。

- 認証の拒否は、**HTTP に届く前のハンドシェイクで**起きることを、ネットワークを使わないハンドシェイク（`server_side_handshake`）で確かめる。接続後の二重の防御（許可リストにない端末は閉じる）があるため、HTTP の結果だけを見ると、ハンドシェイクでの拒否が壊れても気づけない（変異テストで確認した）
- 許可リストから外すと、開いている接続も切れること（SSE の代わりに、開いたままの接続で確認）
- `tests/sighup.rs` は、SIGHUP をプロセス全体に送るため、他のテストに影響しないよう、別のファイル（別プロセス）に 1 つだけ置く

テストが本当に意味のあるものか疑うときは、実装を壊して（例：許可リストの照合を外す）、テストが落ちることを確かめる。

