# toboe

リモートマシンで動く AI コーディングエージェント（Claude Code、Codex など）を、手元の端末から HTTPS で操作するためのゲートウェイです。セッションの起動、指示、画面の確認、許可の問い合わせへの回答、停止ができます。

**状態: 開発中**（0.1.0）。設定や API は変わることがあります。

```text
手元の端末                        リモートマシン（すべて同じ一般ユーザー）
toboe ctl ──HTTPS（mTLS）──▶ toboe ──▶ herdr ──▶ bwrap ──▶ claude など
```

- **端末の認証**: クライアント証明書（mTLS）と許可リストで確かめます。端末ごとに権限を分けられます
- **エージェントの隔離**: 必ず `bwrap` のサンドボックスで動かします。見えるのは、起動したワークスペースと、設定で共有したものだけです。外への通信は、セッションごとのプロキシだけを通ります
- **セッションの維持**: 手元の接続が切れても、toboe を再起動しても、エージェントは動き続けます

## 目次

- [必要なもの](#必要なもの)
- [インストール](#インストール)
- [使い方](#使い方)
- [端末を管理する](#端末を管理する)
- [運用](#運用)
- [困ったとき](#困ったとき)
- [セキュリティ上の注意](#セキュリティ上の注意)
- [ドキュメント](#ドキュメント)

## 必要なもの

リモートマシン（Linux）:

| もの | 用途 |
|------|------|
| systemd の user unit | 常駐 |
| [herdr](https://herdr.dev/) | エージェントの端末の管理。protocol 22 が必要（0.9.5 で確認） |
| `bwrap`（bubblewrap） | サンドボックス。非特権のユーザー名前空間も必要 |
| エージェントの CLI（`claude` など） | 作業の本体 |
| Rust の最新の stable | ビルド |
| `openssl` | 証明書の作成 |

サンドボックスが使えるかは、次で確かめられます。何も出なければ使えます。

```sh
bwrap --ro-bind / / --unshare-net true
```

手元の端末（Linux）に要るのは、ビルドのための Rust だけです。サーバと同じ `toboe` の実行ファイルを、`toboe ctl` として使います。端末からリモートマシンへは、Tailscale や WireGuard などの閉じたネットワーク、または [Cloudflare Tunnel](docs/deployment.md#cloudflare-tunnel-で接続する) で届くようにしてください。

## インストール

### サーバ（リモートマシン）

普段のユーザーのまま実行します。

```sh
git clone https://github.com/kazto/toboe.git
cd toboe
./install.sh
```

聞かれるのは、待ち受けるアドレス（Tailscale があれば自動）と、エージェントに作業させるフォルダの親（既定は `~/src`）です。ビルド、証明書と設定の作成、systemd への登録、起動、接続の確認まで行います。

最後に、[GitHub](#エージェントから-github-を使う) と [mise のツール](#mise-で入れたツールを使う)をエージェントから使えるようにするかを尋ねます（既定は No）。必要なもの（`gh` と `git`、または mise で入れたツール）が無いときと、設定済みのときは尋ねません。

そのあと、**Claude にログインして、作業するフォルダを信頼**します。普段の `~/.claude` とは別の、専用の設定を使います。信頼の画面には `toboe ctl` から答えられないので、新しいフォルダを使うたびに、先に済ませます。

```sh
cd ~/src/my-project
CLAUDE_CONFIG_DIR=~/.local/share/toboe/agents/claude claude
```

値を引数で渡せば、アドレスとフォルダは聞かれません。端末から実行しなければ、何も聞かれません。すべてのオプションは `./install.sh --help` で見られます。

```sh
./install.sh --listen 100.64.0.10 --workspace-root ~/src
```

### クライアント（手元の端末や、クラウドの VM）

接続に要るものは、1 つの文字列にまとまっています。サーバの `~/.config/toboe-ca/clients/<端末名>/secret` です（サーバを入れたときに、`laptop` という名前の端末が登録されます）。

1. その中身（1 行）を、クライアントの環境変数 `TOBOE_CLIENT` に設定します。シークレットを登録できる環境なら、そこに入れます
2. クライアントで、`toboe` を入れて、つながることを確かめます

   ```sh
   git clone https://github.com/kazto/toboe.git
   cd toboe
   ./install.sh --client-only
   ```

**この文字列は、秘密鍵そのものです。** 暗号化はしていません。チャットやログ、リポジトリに書かないでください。漏れたら、[端末を外して](#端末を管理する)ください。端末ごとに別のものを作っておくと、1 つだけを外せます。

クライアントからサーバの待ち受けアドレスへ、直接届く必要があります。`toboe ctl` は、HTTP プロキシを通れません。VPN に入れないクライアント（インターネット側の VM など）は、[Cloudflare Tunnel で接続](docs/deployment.md#cloudflare-tunnel-で接続する)できます。

サーバに `ssh` でつながる端末なら、文字列の代わりに、ファイルを取ってくることもできます。このときは、使う前に `. ~/toboe-client/env` を実行します。

```sh
./install.sh --client-only --from <user>@<サーバ>
```

### エージェントから GitHub を使う

エージェントからは、ホームの中の `gh`、git の設定、SSH 鍵が見えません。SSH の通信も外に出られません。GitHub を使わせるときは、専用のトークンを用意して、サーバで次を実行します（`gh` が要ります）。

1. [fine-grained personal access token](https://github.com/settings/personal-access-tokens/new) を作ります。対象は使わせるリポジトリだけ、権限は Contents、Pull requests、Issues を Read and write、Actions を Read-only にします
2. `./install.sh --setup-github` を実行し、トークンを入力します（画面には出ません）。toboe を更新し、`~/.config/toboe/config.toml` に必要な項目を足して（前のものは `config.toml.bak.<日時>` に残ります）、再起動するところまで行います

そのあとに起動したセッションから使えます。動いているセッションは止まりませんが、反映もされません。

`gh` と、`git` の fetch や push が使えるようになります。リモートが `git@github.com:` のままでも、中では HTTPS に読み替えます。

**エージェントは、このトークンを読めます。** 普段の `gh` のトークンは渡さないでください。上の権限があれば `main` にも直接 push できるので、防ぎたいリポジトリでは、GitHub の側でブランチを保護してください。

トークンの期限が切れたとき、`gh` を更新したとき、プロファイルを足したときは、もう一度 `./install.sh --setup-github` を実行します。使うのをやめるときは、GitHub でトークンを取り消し、`config.toml` の `share_ro` と `env` から、`agents/github` を指すものを消します。

### mise で入れたツールを使う

ホームの中は見えないので、[mise](https://mise.jdx.dev/) で入れた `node`、`cargo` なども、そのままではエージェントから使えません。サーバで次を実行すると、読み取り専用で見えるようになります。設定への追記と再起動まで行い、そのあとに起動したセッションから使えます。

```sh
./install.sh --setup-mise
```

- プロジェクトの `mise.toml` や `.tool-versions` で指定した版も使えます。`[env]` などを含む `mise.toml` は、エージェントが中で `mise trust` を実行するまで使えません
- **エージェントは、新しいツールや版を入れられません。** 先にサーバで `mise install` を実行します。`mise use -g` で足したときは、もう一度 `./install.sh --setup-mise` を実行します
- プロジェクトの中での `npm install` や `cargo build` はできますが、ダウンロードのキャッシュはセッションごとに消えます
- mise の `[env]` に書いた環境変数は、渡りません

### サーバの DB に接続する

サンドボックスからは、サーバの `127.0.0.1` で動くサービスにも接続できません。テスト用の DB などを使わせるときは、`config.toml` のプロファイルに、そのポートを書きます。

```toml
[profiles.claude]
forward_ports = [54329]   # サーバの 127.0.0.1:54329 だけを通す
```

`systemctl --user restart toboe.service` のあとに起動したセッションから、同じ `127.0.0.1:54329` で接続できます。DB は、先にサーバで起動しておいてください（エージェントは Docker を使えません）。

- **通した DB では、エージェントは、その接続情報の権限で何でもできます。** 消えてもよい開発用のものだけを書いてください。Docker の API や管理画面のように、サーバを操作できるものは書かないでください
- 同じプロファイルのすべてのワークスペースから届きます。複数のセッションで同じ DB を使うなら、DB 名を分けてください
- 使えるのは TCP だけです。1024 番より小さいポートは書けません

### 更新

**更新するとき**は、`git pull` のあと、サーバでは `./install.sh`、クライアントでは `./install.sh --client-only` を、もう一度実行します。設定と証明書はそのままで、動いているエージェントも止まりません。

設定は `~/.config/toboe/config.toml` にあります。項目の説明は [config.example.toml](config.example.toml) を、手作業で入れる方法は[デプロイ手順](docs/deployment.md#手作業で入れる)を見てください。

## 使い方

環境変数 `TOBOE_CLIENT` を設定した端末で実行します。

```sh
toboe ctl profiles     # 起動できるプロファイルが出れば、つながっている
```

### 基本の流れ

```sh
# 1. 起動する。ワークスペースは workspace_roots からの相対パス。セッション ID が表示される
ID=$(toboe ctl start claude my-project --name fix-tests)

# 2. 指示を送る
toboe ctl prompt "$ID" "失敗しているテストを直して"

# 3. 様子を見る
toboe ctl screen "$ID"     # 今の画面
toboe ctl events "$ID"     # 出来事を流し続ける（Ctrl+C で抜ける。セッションは続く）

# 4. 許可を求められたら（blocked）、内容を確かめて答える
toboe ctl inquiries "$ID"
toboe ctl answer "$ID" latest 1

# 5. 終わったら止める
toboe ctl stop "$ID"
```

長い指示は、標準入力から送れます。

```sh
toboe ctl prompt "$ID" - < instructions.md
```

### 許可の問い合わせに答える

`answer` で送るのは、画面に出ている選択肢の番号やキーです。Claude Code では、多くの場合 `1` が「今回だけ許可」、`4` が「拒否」です。番号の意味は画面によって変わるので、必ず `inquiries` で確かめてから答えてください。

既定で送れるのは `1`、`4`、`enter`、`esc` だけです。`2` と `3` は、許可を今後も広げる選択肢であることが多いため、送れません。変えるときは、プロファイルの `answer_keys` に書きます。

ACP のセッションでは、キーではなく `inquiries` に出る選択肢の ID で答えます。

```sh
toboe ctl answer "$ID" latest --option "選択肢の ID"
```

### コマンドの一覧

| コマンド | すること |
|----------|----------|
| `profiles` | 起動できるプロファイルの一覧 |
| `ls` | セッションの一覧（ID、状態、プロファイル、ワークスペース、名前） |
| `start <profile> <workspace> [--name <name>]` | セッションを起動する |
| `show <id>` | セッションの詳細 |
| `prompt <id> <text \| ->` | 指示を送る（`-` は標準入力） |
| `screen <id>` | 今の画面 |
| `inquiries <id>` | 回答待ちの問い合わせ |
| `answer <id> <inquiry-id \| latest> <key>...` | 問い合わせに答える |
| `keys <id> <key>...` | キーをそのまま送る（端末に `allow_keys = true` が必要） |
| `stop <id>` | セッションを止める |
| `events [<id>]` | 出来事を流し続ける。ID を省くと全セッション |

接続の設定は、`--url`、`--ca`、`--cert`、`--key`（または `TOBOE_URL`、`TOBOE_CA`、`TOBOE_CERT`、`TOBOE_KEY`）でも渡せます。`TOBOE_CLIENT` より優先されます。`--json` を付けると、応答を JSON のまま出します。これらの共通オプションは、コマンドの前に書きます（例: `toboe ctl --json ls`）。

### セッションの状態

| 状態 | 意味 |
|------|------|
| `starting` | 起動中 |
| `working` | 作業中 |
| `idle` | 指示を待っている |
| `blocked` | 問い合わせへの回答を待っている |
| `unknown` | 状態が分からない |
| `stopping` | 終了の処理中 |
| `exited` | 終了した |
| `lost` | 記録はあるが、エージェントが動いていない（マシンの再起動のあとなど） |

`stopping`、`exited`、`lost` のセッションには、指示や回答を送れません。

### AI エージェントから使う

手元や VM の AI エージェントに `toboe ctl` の使い方を教えるスキルが、[skills/toboe](skills/toboe/SKILL.md) にあります。起動、指示、完了待ち、許可の問い合わせの判断、エラーへの対処をまとめたものです。フォルダごと、エージェントがスキルを読む場所に置きます。Claude Code なら次のとおりです。

```sh
mkdir -p ~/.claude/skills
cp -r skills/toboe ~/.claude/skills/
```

スキルの仕組みがないエージェントには、`SKILL.md` を読むように指示します。エージェントに渡す端末は、専用のものを[足して](#端末を管理する)おくと、記録を見分けられ、その端末だけを外せます。

### HTTP で直接呼ぶ

`toboe ctl` は、次の API を呼んでいます。

| メソッドとパス | 対応するコマンド |
|----------------|------------------|
| `GET /v1/profiles` | `profiles` |
| `GET /v1/sessions`、`POST /v1/sessions` | `ls`、`start` |
| `GET /v1/sessions/{id}`、`DELETE /v1/sessions/{id}` | `show`、`stop` |
| `POST /v1/sessions/{id}/prompts` | `prompt` |
| `GET /v1/sessions/{id}/screen` | `screen` |
| `POST /v1/sessions/{id}/keys` | `keys` |
| `GET /v1/sessions/{id}/inquiries`、`POST /v1/sessions/{id}/inquiries/{iid}` | `inquiries`、`answer` |
| `GET /v1/events`、`GET /v1/sessions/{id}/events` | `events`（SSE） |

`curl` では、証明書をファイルで渡します（サーバの `clients/<端末名>/` にあります）。

```sh
curl --cacert "$TOBOE_CA" --cert "$TOBOE_CERT" --key "$TOBOE_KEY" "https://$TOBOE_URL/v1/sessions"
```

リクエストと応答の形は、[設計](docs/design.md)の 8 章にあります。

## 端末を管理する

**追加する**: サーバで実行します。証明書を作り、許可リストに足し、反映して、つながることまで確かめます。

```sh
./install.sh --add-client my-desktop
```

できた `~/.config/toboe-ca/clients/my-desktop/secret` を、[クライアント](#クライアント手元の端末やクラウドの-vm)の手順で渡します。

**外す**: 端末をなくしたときも同じです。`reload` すると、開いている接続も切れます。

```sh
toboe cert revoke my-desktop --config ~/.config/toboe/config.toml
systemctl --user reload toboe.service
```

設定に誤りがあると、`reload` は失敗し、**前の許可リストが残ります**。外したあとは、`--check-config` とログを確かめてください。

**権限を分ける**: `[[clients]]` の項目で決めます。

| 項目 | 意味 |
|------|------|
| `role = "viewer"` | 見るだけ |
| `role = "responder"` | 見ることと、問い合わせへの回答 |
| `role = "operator"` | さらに、起動、停止、指示（既定） |
| `allow_keys = true` | `keys` を使える（既定は使えない）。`answer_keys` の制限を迂回できるので、必要な端末だけに |
| `profiles = ["claude"]` | 起動できるプロファイルを絞る |

スマートフォン向けには、`toboe cert export` で PKCS#12（`.p12`）を作れます。実機では、まだ確かめていません。

## 運用

- **設定を変えたとき**: `[[clients]]` だけなら `systemctl --user reload toboe.service`、ほかの項目は `systemctl --user restart toboe.service`
- **toboe を更新するとき**: `git pull` して `./install.sh`。エージェントは動き続けます
- **herdr を再起動するとき**: エージェントも終わり、toboe も一緒に再起動します
- **マシンを再起動したとき**: 会話は続きません。セッションは `lost` になるので、`toboe ctl stop <id>` で片付けて、`toboe ctl start` で作り直します。作業中のファイルは残ります
- **ログ**: `journalctl --user -u toboe.service`。指示や画面の内容は書きません
- **監査ログ**: `~/.local/state/toboe/audit/audit-YYYY-MM-DD.jsonl`。どの端末が何をしたかを記録します
- **ACP のエージェント**: 端末の画面ではなく、プロトコルで動かすこともできます（`toboe acp-host`）。[デプロイ手順](docs/deployment.md)を見てください

## 困ったとき

| 症状 | 原因と対処 |
|------|------------|
| `the sandbox does not work here` | `bwrap` が動いていない。[必要なもの](#必要なもの)のコマンドで確かめる。Ubuntu 24.04 などでは、AppArmor の制限が原因のことがある |
| `file permissions are too loose` | 設定と鍵を `0600`、ディレクトリを `0700` にする |
| `TLS setup failed: cannot read ...` | 設定の証明書のパスに、ファイルが無い |
| `cannot bind yet; retrying` | `listen` のアドレスが、まだマシンに無い。VPN が上がれば直る。直らなければアドレスを確かめる |
| `is-active` が `activating` のまま | 起動の失敗を繰り返している。`journalctl --user -u toboe.service` でエラーを見る |
| `toboe ctl` が `request failed: ...` で終わる | `--cert` に `server.crt` を渡していないか確かめる。端末の証明書が要る。サーバのログに `not in the allow list` があれば、指紋を許可リストに足す |
| `start` が、エージェントを検出できずに失敗する | サンドボックスの中から `claude` が見えているか確かめる（`share_ro` と `PATH`） |

## セキュリティ上の注意

- toboe、herdr、エージェントは同じユーザーで動きます。**隔離を担うのは `bwrap` だけ**で、外すことはできません
- toboe の設定、鍵、記録、ソケットは、自動でエージェントから隠れます。`share` には、エージェントに読み書きさせてよいものだけを書いてください。普段の `~/.claude` は渡さないでください
- プロキシは内部のアドレスへの接続を拒みます（例外は、`forward_ports` に書いたポートだけです）。ただし、外部のドメインは制限しません。ワークスペースと `share` の内容は、エージェントが外へ送れるものと考えてください
- `~/.config/toboe-ca/ca.key` があれば、誰でも、新しい端末の証明書を作れます。端末を足し終えたら、別の安全な場所へ移してください。toboe の動作には要りません
- インターネットには直接公開せず、閉じたネットワークのアドレスで待ち受けてください。Cloudflare Tunnel を使うときは `127.0.0.1` で待ち受け、Access で保護します

詳しくは[デプロイ手順](docs/deployment.md)と[設計](docs/design.md)の 5 章にあります。

## ドキュメント

- [デプロイ手順](docs/deployment.md): 構成、systemd、証明書、権限の検査、ACP
- [設計](docs/design.md): 仕組み、API、決めたことと、その理由
- [開発手順](docs/development.md): ビルド、テスト、ログの方針
- [実機での確認](docs/verification.md)
- [herdr の調査メモ](docs/herdr-api-notes.md)

## ライセンス

[MIT](LICENSE-MIT) または [Apache-2.0](LICENSE-APACHE) のどちらかを選んで使えます。

特に明記しない限り、このリポジトリに提出された変更は、追加の条件なしに、上の二つのライセンスで提供されたものとみなします。
