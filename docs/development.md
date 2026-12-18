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

## 設定ファイルの確認

```sh
TOBOE_PERMS_STRICT=0 cargo run -- --config config.example.toml --check-config
```

（`config.example.toml` は、リポジトリのファイルなので `0644` で、toboe が拒む権限。ここでは `TOBOE_PERMS_STRICT=0` を付けて、警告だけにする。）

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

## PKCS#12 の書き出しのテスト

`tests/cert.rs` は、一時的な CA で `toboe cert issue` した証明書を `toboe cert export` し、`openssl pkcs12` で読み戻す。legacy と `--aes` の両方、違うパスワードでは読めないこと、ファイルが `0600` であること、パスワードと秘密鍵が出力に出ないことを見る。利用者の `~/.config/toboe` は使わない。

変異テストで確認した: 出力を `0644` にする、legacy と AES の切り替えを逆にする、鍵と証明書の対応の検査を外す、パスワードを出力に書く。どれも、対応するテストが落ちた。

## mTLS のテスト

`tests/mtls.rs` は、`rcgen` で CA と端末の証明書をその場で作り、本物の TLS 接続で確かめる。

- 認証の拒否は、**HTTP に届く前のハンドシェイクで**起きることを、ネットワークを使わないハンドシェイク（`server_side_handshake`）で確かめる。接続後の二重の防御（許可リストにない端末は閉じる）があるため、HTTP の結果だけを見ると、ハンドシェイクでの拒否が壊れても気づけない（変異テストで確認した）
- 許可リストから外すと、開いている接続も切れること（SSE の代わりに、開いたままの接続で確認）
- `tests/sighup.rs` は、SIGHUP をプロセス全体に送るため、他のテストに影響しないよう、別のファイル（別プロセス）に 1 つだけ置く

テストが本当に意味のあるものか疑うときは、実装を壊して（例：許可リストの照合を外す）、テストが落ちることを確かめる。

## ワークスペースの検証

`src/workspace.rs`（設計 5.3）。クライアントが指定するのは、プロファイルの `workspace_roots` 配下の**相対パス**だけ。

- 文字列の段階で、空・絶対パス・`..`・NUL を拒否する。そのうえで、`canonicalize`（シンボリックリンクを解決）した結果が、ルートの**配下か**を、パスの要素ごとに判定する（文字列の前方一致だと、`/srv/src2` を `/srv/src` の配下と取り違える）。この 2 つは独立した防御で、片方を外しても、もう片方が止める（変異テストで確認した）
- ルート自身は、ワークスペースにできない
- クライアントには、「ルートの外」と「存在しない」を同じエラー（`workspace_not_found`）で返す。ルートの外に何があるかを漏らさないため
- 判定してから使うまでの間に、パスを差し替えられる問題（TOCTOU）は、この関数では防げない。サンドボックスが bind mount で固定する（#12）

## 実行基盤（Runtime）のテスト

`src/runtime/`。`Runtime` trait（設計 4.1）と、herdr の実装（`herdr.rs`）、`exec` の行の組み立て（`shell.rs`）。

- `tests/herdr_runtime.rs` は、**本物の herdr** を、専用の HOME とソケットで起動して試す。利用者の herdr には触れない。`herdr` が PATH になければ飛ばす（CI にはないので、CI では動かない。手元で `cargo test --test herdr_runtime` を実行する）
- 偽のエージェント `claude` は、引数・環境変数・作業ディレクトリ・標準入力を記録するシェルスクリプト。実際の Claude Code は使わない（認証情報が要るため）。`blocked` の検出と、`agent.prompt` が `agent_blocked` を返す経路は、このテストでは試せない（`docs/herdr-api-notes.md` の 12.10 に、実機での確認結果がある）
- 変異テストで確認した: クォートの省略（コマンド注入）、古い回答の検査の省略、プロトコルの確認の省略、起動失敗時の pane の後始末、二重起動の許可、状態の対応表

