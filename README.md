# toboe

リモートマシン上で動く AI コーディングエージェント（Claude Code、Codex など）を、HTTP 経由で操作するためのゲートウェイです。

- 状態: **開発中**（mTLS で待ち受け、セッションの起動・一覧・指示・画面・キー入力・停止、イベント配信（SSE）、問い合わせへの回答、監査ログ、端末ごとの権限、証明書の発行（`toboe cert`）、コマンドラインのクライアント（`toboe ctl`）、ACP で動くエージェント（`toboe acp-host`。偽のアダプタでの検証のみ、設計 7 章）、herdr エージェントの `bwrap` サンドボックス化（[#36](https://github.com/kazto/toboe/pull/36) で実装済み）ができます。`[sandbox]` の必須化と ACP アダプタの `bwrap` 対応は [#39](https://github.com/kazto/toboe/issues/39) で予定しています）
- 設計: [docs/design.md](docs/design.md)
- herdr の調査メモ: [docs/herdr-api-notes.md](docs/herdr-api-notes.md)
- デプロイ手順（systemd user unit）: [docs/deployment.md](docs/deployment.md)
- 開発手順（ビルド、テスト、ログの方針）: [docs/development.md](docs/development.md)

## セキュリティ上の注意

toboe・herdr・エージェントは同一の一般ユーザーで動作し、エージェントの隔離は `bwrap` サンドボックス（[#12](https://github.com/kazto/toboe/issues/12)・[#36](https://github.com/kazto/toboe/pull/36)）が担います。`[sandbox]` を設定しない限りエージェントは herdr のソケットに接続できるため、必ず `[sandbox]` を設定してください（`[sandbox]` の必須化と ACP アダプタへの適用は [#39](https://github.com/kazto/toboe/issues/39) で予定）。詳しくは [docs/deployment.md](docs/deployment.md) を参照してください。

## クライアント

`toboe ctl` が、API を呼ぶコマンドラインのクライアント（設計 10.5）。

```sh
export TOBOE_URL=host:8443 TOBOE_CA=server-ca.crt TOBOE_CERT=phone.crt TOBOE_KEY=phone.key
toboe ctl start claude my/project --name fix   # セッション ID を表示
toboe ctl prompt ses_... "テストを直して"
toboe ctl events ses_...                       # blocked になったら inquiry が流れる
toboe ctl answer ses_... latest 1              # 許可する
```

## ライセンス

[MIT](LICENSE-MIT) または [Apache-2.0](LICENSE-APACHE) のどちらかを選んで使えます。

特に明記しない限り、このリポジトリに提出された変更は、追加の条件なしに、上の二つのライセンスで提供されたものとみなします。
