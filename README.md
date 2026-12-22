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
- [証明書を用意する](#証明書を用意する)
- [設定する](#設定する)
- [起動する](#起動する)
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
| `openssl` | CA とサーバ証明書の作成 |

サンドボックスが使えるかは、次で確かめられます。何も出なければ使えます。

```sh
bwrap --ro-bind / / --unshare-net true
```

手元の端末には、`toboe` の実行ファイル（`toboe ctl` を使うため）と、端末用の証明書を置きます。端末からリモートマシンへは、Tailscale や WireGuard などの閉じたネットワークで届くようにしてください。

## インストール

リモートマシンの、リポジトリのルートで実行します。root は要りません。

```sh
cargo build --release
install -Dm755 target/release/toboe ~/.local/bin/toboe

mkdir -p -m 700 ~/.config/toboe
install -Dm644 deploy/systemd/toboe.service       ~/.config/systemd/user/toboe.service
install -Dm644 deploy/systemd/toboe-herdr.service ~/.config/systemd/user/toboe-herdr.service
systemctl --user daemon-reload
```

`toboe-herdr.service` は、herdr が `~/.local/bin/herdr` にある前提です。別の場所にあるときは、`systemctl --user edit toboe-herdr.service` で差し替えます。

```ini
[Service]
ExecStart=
ExecStart=/usr/bin/herdr server
```

## 証明書を用意する

CA、サーバの証明書、端末の証明書の 3 つを作ります。以下では、待ち受けるアドレスを `100.64.0.10` としています。自分の環境のものに置き換えてください。

**1. CA を作る**

```sh
umask 077
mkdir -p ~/toboe-ca && cd ~/toboe-ca
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out ca.key
openssl req -x509 -new -key ca.key -sha256 -days 3650 -subj "/CN=toboe CA" \
  -addext "basicConstraints=critical,CA:TRUE" \
  -addext "keyUsage=critical,keyCertSign,cRLSign" -out ca.crt
```

`ca.key` があれば、誰でも新しい端末の証明書を作れます。使い終えたら、サーバとは別の安全な場所に移してください。toboe の動作に要るのは `ca.crt` だけです。

**2. サーバの証明書を作る**（端末が接続に使うアドレスを `subjectAltName` に入れます）

```sh
cat > server.ext <<'EXT'
basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=serverAuth
subjectAltName=IP:100.64.0.10
EXT
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out server.key
openssl req -new -key server.key -subj "/CN=toboe" -out server.csr
openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial \
  -sha256 -days 365 -extfile server.ext -out server.crt
install -m 600 server.crt server.key ca.crt ~/.config/toboe/
```

**3. 端末の証明書を作る**

```sh
mkdir -p out
~/.local/bin/toboe cert issue my-laptop --ca-cert ca.crt --ca-key ca.key --out-dir ./out --days 365
```

`out/my-laptop.crt` と `out/my-laptop.key` ができ、設定に書く指紋（`spki_sha256`）が表示されます。この 2 つと `ca.crt` を、安全な方法で手元の端末へ渡します。

## 設定する

`~/.config/toboe/config.toml` を、権限 `0600` で作ります。`<user>`、`<uid>`（`id -u` の値）、アドレス、指紋を置き換えてください。パスは絶対パスだけで、`~` は使えません。

```toml
[server]
listen = "100.64.0.10:8443"
tls_cert = "/home/<user>/.config/toboe/server.crt"
tls_key = "/home/<user>/.config/toboe/server.key"
client_ca = "/home/<user>/.config/toboe/ca.crt"

# 接続を許す端末
[[clients]]
name = "my-laptop"
spki_sha256 = "<toboe cert issue が表示した 64 文字>"

[runtime.herdr]
socket = "/run/user/<uid>/toboe/herdr.sock"

# エージェントに見せるもの。ホームのほかの場所は見えない
[sandbox]
share = ["/home/<user>/.local/share/toboe/agents/claude"]
# share_ro = ["/home/<user>/.local/share/mise/installs/claude"]   # claude の本体がホームの中にあるとき

# 起動できるエージェント
[profiles.claude]
agent = "claude"
workspace_roots = ["/home/<user>/src"]
env = { CLAUDE_CONFIG_DIR = "/home/<user>/.local/share/toboe/agents/claude" }
permission_mode = "default"
```

すべての項目は [config.example.toml](config.example.toml) にあります。

エージェントの設定と認証は、普段の `~/.claude` とは分けて、専用の場所に置きます。最初に一度、使うワークスペースで起動して、ログインと、フォルダの信頼（`Yes, I trust this folder`）を済ませ、`/exit` で終わります。信頼の画面は `toboe ctl` の既定の設定では答えられないので、新しいワークスペースを使うたびに、先に済ませておいてください。

```sh
mkdir -p -m 700 ~/.local/share/toboe/agents/claude
cd ~/src/my-project
CLAUDE_CONFIG_DIR=~/.local/share/toboe/agents/claude claude
```

**`claude` の本体がホームの中にある場合**（mise など）は、サンドボックスから見えません。`share_ro` で本体のディレクトリを見せ、`env` に `PATH` を足します。shim ではなく、実体のある場所を書きます。

```toml
env = { CLAUDE_CONFIG_DIR = "/home/<user>/.local/share/toboe/agents/claude", PATH = "/home/<user>/.local/share/mise/installs/claude/latest:/usr/local/bin:/usr/bin:/bin" }
```

設定を検査します。`ok: 1 clients, 1 profiles` と出れば、書式と権限は正しい状態です。

```sh
chmod 600 ~/.config/toboe/config.toml
~/.local/bin/toboe --config ~/.config/toboe/config.toml --check-config
```

## 起動する

```sh
systemctl --user enable --now toboe-herdr.service toboe.service
loginctl enable-linger "$USER"     # ログアウト後と、マシンの再起動後も動かす
journalctl --user -u toboe.service -n 20
```

ログに `listening (mTLS required)` と `connected to herdr` が出れば、使えます。

## 使い方

手元の端末で、接続先と証明書を環境変数に入れます。

```sh
export TOBOE_URL=100.64.0.10:8443
export TOBOE_CA=~/toboe/ca.crt
export TOBOE_CERT=~/toboe/my-laptop.crt
export TOBOE_KEY=~/toboe/my-laptop.key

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

接続の設定は、`--url`、`--ca`、`--cert`、`--key` でも渡せます。`--json` を付けると、応答を JSON のまま出します。これらの共通オプションは、コマンドの前に書きます（例: `toboe ctl --json ls`）。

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

```sh
curl --cacert "$TOBOE_CA" --cert "$TOBOE_CERT" --key "$TOBOE_KEY" "https://$TOBOE_URL/v1/sessions"
```

リクエストと応答の形は、[設計](docs/design.md)の 8 章にあります。

## 端末を管理する

**追加する**: 証明書を作ると同時に、許可リストへ追記できます。

```sh
cd ~/toboe-ca
toboe cert issue my-phone --ca-cert ca.crt --ca-key ca.key --out-dir ./out \
  --config ~/.config/toboe/config.toml
systemctl --user reload toboe.service
```

**外す**: 端末をなくしたときも同じです。`reload` すると、開いている接続も切れます。

```sh
toboe cert revoke my-phone --config ~/.config/toboe/config.toml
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
- **toboe を更新するとき**: 実行ファイルを置き換えて、`systemctl --user restart toboe.service`。エージェントは動き続けます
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
- プロキシは内部のアドレスへの接続を拒みますが、外部のドメインは制限しません。ワークスペースと `share` の内容は、エージェントが外へ送れるものと考えてください
- インターネットには直接公開せず、閉じたネットワークのアドレスで待ち受けてください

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
