# toboe

リモートマシン上で動く AI コーディングエージェント（Claude Code、Codex など）を、HTTP 経由で操作するためのゲートウェイです。

- 状態: **開発中**（mTLS で待ち受け、セッションの起動・一覧・指示・画面・キー入力ができます。停止、イベント配信、問い合わせへの回答は未実装です）
- 設計: [docs/design.md](docs/design.md)
- herdr の調査メモ: [docs/herdr-api-notes.md](docs/herdr-api-notes.md)
- デプロイ手順（ユーザー分離と権限）: [docs/deployment.md](docs/deployment.md)
- 開発手順（ビルド、テスト、ログの方針）: [docs/development.md](docs/development.md)

## セキュリティ上の注意

**エージェントのサンドボックス化（[#12](https://github.com/kazto/toboe/issues/12)）ができるまで、エージェントは herdr のソケットに接続できます。**

toboe は herdr（`toboe-agent` ユーザー）にエージェントを動かさせ、`toboe` ユーザーのプロセスとして認証・認可・監査を行います。ユーザーを分けることで、toboe の設定・鍵・監査ログはエージェントから守られます。しかしエージェントは herdr と同じユーザーで動くため、herdr のソケットに直接つなぐと、プロファイルによる起動の制限を回避して任意のコマンドを実行できます。

サンドボックスができるまで、信頼できないエージェントや、信頼できない入力を扱わせる用途には使わないでください。詳しくは [docs/deployment.md](docs/deployment.md) を参照してください。

## ライセンス

[MIT](LICENSE-MIT) または [Apache-2.0](LICENSE-APACHE) のどちらかを選んで使えます。

特に明記しない限り、このリポジトリに提出された変更は、追加の条件なしに、上の二つのライセンスで提供されたものとみなします。
