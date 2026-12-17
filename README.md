# toboe

リモートマシン上で動く AI コーディングエージェント（Claude Code、Codex など）を、HTTP 経由で操作するためのゲートウェイです。

- 状態: **開発中**（mTLS で待ち受け、セッションの起動・一覧・指示・画面・キー入力・停止、イベント配信（SSE）、問い合わせへの回答、監査ログ、端末ごとの権限、証明書の発行（`toboe cert`）、コマンドラインのクライアント（`toboe ctl`）、ACP で動くエージェント（`toboe acp-host`。偽のアダプタでの検証のみ、設計 7 章）ができます。エージェントのサンドボックス化（`[sandbox]`、bubblewrap）は、herdr のエージェントだけです。ACP のアダプタは未対応です）
- 設計: [docs/design.md](docs/design.md)
- herdr の調査メモ: [docs/herdr-api-notes.md](docs/herdr-api-notes.md)
- デプロイ手順（ユーザー分離と権限）: [docs/deployment.md](docs/deployment.md)
- 開発手順（ビルド、テスト、ログの方針）: [docs/development.md](docs/development.md)

## セキュリティ上の注意

**`[sandbox]` を設定しない限り、エージェントは herdr のソケットに接続できます。** 設定すると、herdr のエージェントは bubblewrap で包まれ、ソケット・toboe のファイル・ホームが見えなくなります（ACP のアダプタは、まだ包まれません。[#12](https://github.com/kazto/toboe/issues/12)）。

toboe は herdr（`toboe-agent` ユーザー）にエージェントを動かさせ、`toboe` ユーザーのプロセスとして認証・認可・監査を行います。ユーザーを分けることで、toboe の設定・鍵・監査ログはエージェントから守られます。しかしエージェントは herdr と同じユーザーで動くため、herdr のソケットに直接つなぐと、プロファイルによる起動の制限を回避して任意のコマンドを実行できます。

`[sandbox]` を設定するまで（ACP は、対応するまで）、信頼できないエージェントや、信頼できない入力を扱わせる用途には使わないでください。詳しくは [docs/deployment.md](docs/deployment.md) を参照してください。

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
