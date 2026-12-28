# デプロイ手順（systemd user unit）

設計 5.5 の 1 ユーザー構成を、root 権限なしの systemd user unit で実現する手順です。定義ファイルは `deploy/systemd/` にあります。

## 構成

`toboe`・`herdr`・`toboe acp-host`・エージェントをすべて同一の一般ユーザーで動かします（`sysusers.d`・`tmpfiles.d`・ソケット権限の付け替えは不要）。運用に root は不要です。ただし `bwrap`（`bubblewrap`）の導入とユーザー名前空間の有効化は、初回だけ root が要ることがあります。

| プロセス | 役割 | 持つもの |
|----------|------|----------|
| `toboe` | API サーバ（mTLS・認可・監査・状態） | `~/.config/toboe/`（設定、サーバ鍵、CA）、`~/.local/state/toboe/`（SQLite、監査ログ） |
| `herdr` | pane とセッションの管理（`UMask=0077`） | herdr の状態・ログ、`$XDG_RUNTIME_DIR/toboe/herdr.sock` |
| `toboe acp-host` | ACP アダプタのホスト | `$XDG_RUNTIME_DIR/toboe-acp/acp.sock` |
| エージェント（`bwrap` 内） | コーディング作業 | 起動されたワークスペースと、明示的に共有された認証情報のみ |

```text
~/.config/toboe             0700   設定・TLS 鍵・CA（秘密ファイルは 0600）
~/.local/state/toboe        0700   SQLite、監査ログ
$XDG_RUNTIME_DIR/toboe      0700   herdr のソケットのディレクトリ（herdr.sock は 0600）
$XDG_RUNTIME_DIR/toboe-acp  0700   ACP ホストのソケットのディレクトリ（acp.sock は 0600）
```

- herdr は `UMask=0077` で起動し、保存ファイル（`session.json`、スナップショット、ログ）は `0600`、ディレクトリは `0700` になる
- 画面の履歴の保存（`[experimental] pane_history = true`）は画面の秘密情報がディスクに残るため有効にしない。`toboe` が起動時に `herdr` の設定を確認し、`pane_history = true` や解析できない設定があれば起動を拒否する
- **サンドボックス（`[sandbox]`）は必須**: 1 ユーザー構成では `bwrap` が唯一の防御線なので、`[sandbox]` のない設定と、プロファイルの `sandbox = false` は、設定を読み込めない（外す方法はない）。また、起動時に `bwrap --ro-bind / / --unshare-net true` を実行し、失敗したら起動しない（`--check-config` でも分かる）。Ubuntu 24.04 などで失敗するときは、AppArmor による非特権ユーザー名前空間の制限（`kernel.apparmor_restrict_unprivileged_userns`、または `bwrap` 用のプロファイル）を見直す
- **自動で隠すもの**（`hide` に書かなくても、必ず隠れる）: 設定ファイル、TLS の鍵・証明書・`client_ca`（ファイルごと）、SQLite（`-wal` などを含む）と監査ログのディレクトリ、herdr と ACP のソケットのディレクトリ、`$XDG_RUNTIME_DIR`、既知の外部ソケット（`/run/docker.sock`・`/var/run/docker.sock`・`/run/podman/podman.sock`・`/run/tailscale/tailscaled.sock`・`/run/dbus/system_bus_socket`）。ディレクトリは空の tmpfs で、ファイル・ソケットは `/dev/null` を上に bind して隠す（ないものは飛ばす。解決できないものがあれば、エージェントを起動しない）。これらと、`share`・`share_ro`・`workspace_roots` が重なると、設定を読み込めない（設定ファイルをワークスペースの中に置かないこと）
  - **制限**: パス単位で隠す方式のため、隠したファイルへのハードリンクや、ホスト側の別の bind mount の先がワークスペースや `share` から見える場合は、その別パスから読めてしまう
- **ホーム**: 実際のホーム（`getpwuid` の値）は、書かなくても、必ず空の tmpfs で覆われる。`[sandbox].home` に別の値を書くと、設定を読み込めない
- **ネットワーク（#43）**: `bwrap --unshare-net` を常に付ける（外す方法はない）。エージェントからは、ホストの `127.0.0.1`・abstract な Unix ソケット・LAN・インターネットへ直接は出られず、`HTTPS_PROXY` などで指す、セッションごとのプロキシ（HTTP CONNECT。toboe の中で動き、ソケットは `sessions.db_path` の親の `net/` の下）だけが外への口になる。ドメインは制限しないが、内部のアドレスと 25 番ポートと平文の HTTP は拒否する。サンドボックスの中では `toboe net-bridge`（`toboe` の実行ファイルを読み取り専用で見せる）が `127.0.0.1:3128` で待ち受ける。`toboe` の実行ファイルは起動時に一度だけ解決して持つ。更新で同じパスに置き換えても（パスは変わらない）、新しいセッションは、そのパスの新しい実行ファイルを使う（起動したあとに `(deleted)` になっても、失敗しない）。`[sandbox].hide` や自動で隠すパス（状態のディレクトリなど）の下に置くと、中から実行できないので、起動時にエラーで止まる（`~/.local/bin` などに置く）。詳しくは設計 5.5
  - **サーバのポートを通す（#69）**: プロファイルの `forward_ports = [54329]` に書いた、ホストの `127.0.0.1` の TCP のポートだけは、中の同じ番号で使える（既定は空。最大 16）。通した先には、エージェントが、接続情報の権限で何でもできるので、使い捨ての開発用だけにする。1024 未満、3128、Docker の API（2375・2376）、toboe 自身の待ち受けは、設定の検査で断る。**ほかの危ないポートは、見分けられない**。変更は、toboe の再起動で反映する（SIGHUP では反映しない）。外したポートは、再起動のあと、動いているセッションからも使えなくなる（ACP は、起動したときの設定のまま）。足したポートは、新しいセッションから使う（動いているセッションからも、`/tmp/.toboe-net/<port>.sock` に直接つなげば届く）。ACP で使うときは、toboe の更新のあとに `toboe-acp-host.service` も再起動する（古い host では、起動を断る）
  - **fd**: 1 セッションの最悪は約 257（接続 128 × 2 ＋ 待ち受け）。`forward_ports` を使うと、さらに 256 ＋ ポートの数。`max_sessions` を掛けた数が `LimitNOFILE`（unit では 65536）を超えないようにする
  - **再起動**: toboe を再起動しても、動いている herdr のセッションのプロキシは、同じディレクトリで作り直される（セッションとディレクトリ名の対応は、DB に残してある。対応するセッションのないディレクトリだけ、起動時に消す）。ACP のプロキシは host が持つので、toboe の再起動に影響されない。`toboe-acp-host.service` を再起動すると、ACP のセッションは失われる（残りのディレクトリは、起動時に消す）
  - **既知の限界**: ルータの先の LAN のアドレスは拒否できない／`HTTPS_PROXY` を見ないツールは外へ出られない（SSH 経由の git は使えないので、HTTPS のリモートを使う。UDP・DNS・ICMP も使えない）／ドメインは制限しない（許可リストは今後）
- **環境変数**: `bwrap --clearenv` で、`PATH`・`LANG`・`LC_*`・`HOME`（実際のホーム）・`TERM`（pane の端末のもの）と、プロファイルの `env`（値まで書く。秘密は書かない）・`env_pass`（名前だけ書き、値は toboe の環境から取る。入力する行にも画面にも出ない）だけを渡す。`SSH_AUTH_SOCK` や API トークンは、書かない限り渡らない
- **エージェント専用の設定ディレクトリ**: 運用者の `~/.claude` と `~/.claude.json` は渡さない（書き込み可能な `share` から、運用者側の設定に hook を仕込めてしまうため）。専用の場所（例：`~/.local/share/toboe/agents/claude`）を `share` にし、プロファイルの `env` に `CLAUDE_CONFIG_DIR` を書く。`CLAUDE_CONFIG_DIR` で、`.claude.json` の置き場所も、その中に切り替わる（確認済み）。初回に、その環境でログインする（`CLAUDE_CONFIG_DIR=... claude`）
- **GitHub の認証**: 運用者の `~/.config/gh`、`~/.gitconfig`、SSH 鍵は渡さない。`./install.sh --setup-github` が、専用の場所（`~/.local/share/toboe/agents/github`。`0700`）に次のものを作り、`toboe config share` で、`share_ro` と、すべてのプロファイルの `env`（`GH_CONFIG_DIR`、`GIT_CONFIG_GLOBAL`、`PATH`）に足して、toboe を再起動する。別の値がもう書いてあれば、変えずに止まる（使い方は [README](../README.md#エージェントから-github-を使う)）
  - `gh/hosts.yml`（`0600`）: エージェント専用のトークン。平文で置く（キーリングは、中から使えない）
  - `gitconfig`: 名前とメールアドレス、`git@github.com:` から HTTPS への読み替え、`gh` を使う認証ヘルパー。既にあれば上書きしない
  - `bin/gh`: `gh` の本体がホームの中にあるときだけ、その写し。`env` に `PATH` のないプロファイルには足せないので、注意を出す
  - `share_ro` はすべてのプロファイルに効くので、`env` を消しても、エージェントはトークンのファイルを読める。ドメインは制限していないので、漏れうる前提で、対象のリポジトリと権限を絞る
- **mise のツール**: `./install.sh --setup-mise` が、次のものを読み取り専用で見せる（使い方は [README](../README.md#mise-で入れたツールを使う)）
  - mise の `installs` と `shims`、mise の本体（ホームの中にあるとき）。`PATH` では、shim を、エージェント本体の場所の後、システムの場所の前に置く。版は shim が決めるので、`mise upgrade` のあとも、設定を変えなくてよい
  - Rust があれば、`~/.cargo/bin` と `~/.rustup`（mise の Rust の本体は、ここにある）。`~/.cargo` のほかのもの（`credentials.toml` など）は見せない
  - `~/.local/share/toboe/agents/mise/config.toml`: ツールの名前と版だけを写した、グローバルの設定（`MISE_GLOBAL_CONFIG_FILE`）。利用者の `~/.config/mise` は、`[env]` に秘密がありうるので見せない
- `$XDG_RUNTIME_DIR` や、`toboe` の設定・状態ディレクトリ・ソケットの親ディレクトリは、隠す（`$XDG_RUNTIME_DIR` は常に隠される。ほかは `hide` に書く）

## インストール

`./install.sh` が、以下をまとめて行う（使い方は [README](../README.md#インストール)）。もう一度実行すると、実行ファイルと unit だけを更新する。設定、CA、証明書は上書きしない。

- `claude` の本体がホームの中にあれば、入れ方（mise、npm、公式のインストーラ）に合わせて `share_ro` と `PATH` を決め、サンドボックスの中で起動できることを確かめる。公式のインストーラで `claude` を更新したら、`./install.sh` をもう一度実行する（版ごとのファイルを指すリンクを、作り直すため）
- herdr が `~/.local/bin` に無ければ、drop-in で場所を差し替える
- ACP のホストは入れない（下の「ACP のエージェント」）
- 端末を足すのは `./install.sh --add-client <名前>`、クライアントに入れるのは `./install.sh --client-only`。どちらも、使い方は README にある

## 手作業で入れる

### ファイルを置く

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

### 証明書を用意する

CA、サーバの証明書、端末の証明書の 3 つを作ります。以下では、待ち受けるアドレスを `100.64.0.10` としています。自分の環境のものに置き換えてください。

**1. CA を作る**

```sh
umask 077
mkdir -p ~/.config/toboe-ca && cd ~/.config/toboe-ca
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

### 設定する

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

すべての項目は [config.example.toml](../config.example.toml) にあります。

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

### 起動する

```sh
systemctl --user enable --now toboe-herdr.service toboe.service
loginctl enable-linger "$USER"     # ログアウト後と、マシンの再起動後も動かす
journalctl --user -u toboe.service -n 20
```

ログに `listening (mTLS required)` と `connected to herdr` が出れば、使えます。

- `toboe.service` は `toboe-herdr.service` を必要とする（`Requires=`）。herdr を再起動すると、toboe も再起動される
- `loginctl enable-linger "$USER"` により、ログアウト後やマシン再起動後も user unit が常駐する（標準の polkit 設定では一般ユーザーが自分自身に対して root なしで実行できる）

## ACP のエージェント（任意）

画面ではなくプロトコル（ACP）で動かすエージェント用（設計 7 章）。`toboe-acp-host.service` が `toboe acp-host` を動かし、アダプタ（エージェントの子プロセス）を持つ。**toboe を再起動しても、アダプタとセッションは生き続ける**（ホストを再起動すると失われる）。

1. `toboe-acp-host.service` の `--allow` に、使うアダプタの絶対パスを書く（`systemctl --user edit toboe-acp-host.service`）。ここにないものは、toboe の設定でも起動できない
2. 設定に `[runtime.acp] socket = "/run/user/<uid>/toboe-acp/acp.sock"` と、`backend = "acp"` のプロファイルを足す（`config.example.toml`）
3. **`acp_verified = true` は、そのアダプタで許可要求が実際に届くことを確かめてから書く。** Copilot CLI など、`--acp` で許可要求を送らずに自動承認するものがある。確かめずに使うと、承認なしで書き込まれる
4. `systemctl --user enable --now toboe-acp-host.service`

`toboe acp-host` は `--config`（toboe と同じ設定ファイル）が必須で、**アダプタを、必ず `bwrap` で包んで起動する**（herdr のエージェントと同じ `[sandbox]`・自動で隠すもの・環境変数の許可リスト・実際のホームの tmpfs・自己テスト。host では、`bwrap` に `--clearenv` を付ける代わりに、`bwrap` のプロセスの環境を空にして、許可した変数だけを入れて起動する）。`[sandbox]` の必須と `home` だけを検査し、設定全体の検証や SIGHUP での再読み込みはしない（設定を変えたら、ホストを再起動する。セッションは失われる）。**toboe を更新したら、`toboe-acp-host.service` も再起動すること（その間、ACP のセッションは失われる）。** ホストは動き続けるので、再起動しないと、古いホスト（包まずに起動する）が残る。toboe は、`session.start` の前にホストのプロトコル（`hello`、番号 2・`sandbox: true`）を確かめ、合わなければ起動しない。`--allow` は、アダプタの実行ファイルのパスに効く（包んだ中ではなく、起動前の確認）。アダプタが `$HOME` の下にある場合は、`[sandbox].share_ro` で戻すこと（戻さないと、ホームの tmpfs で見えなくなる）。プロファイルの `env`・`env_pass` は、toboe がホストへ渡し、ホストが `bwrap` のプロセスの環境として渡す（`bwrap` の引数に値は載らないので、`ps` や `/proc/<pid>/cmdline` に出ない。`TERM` は、端末がないので、設定しない）。ワークスペースは、herdr のエージェントと同じく、そのディレクトリだけを書き込める形で見える

ソケットは `$XDG_RUNTIME_DIR/toboe-acp/acp.sock`（`0600`）に作られる。ホストの出力は、メモリにだけ持つ（ディスクには書かない）。ほかの制限は、設計 7.5。

## Cloudflare Tunnel で接続する

クライアントが VPN に入れないとき（インターネット側の VM など）は、Cloudflare Tunnel で **TCP のまま**中継します。

```text
クライアント                                                  サーバ
toboe ctl ─▶ cloudflared access tcp ─▶ Cloudflare ─▶ cloudflared（tunnel） ─▶ toboe
             127.0.0.1:8443             （Access）                              127.0.0.1:8443
```

通常の HTTP(S) の公開ホスト名は使えません。TLS が Cloudflare で終端され、クライアント証明書が toboe に届かないためです（実測）。TCP で中継すれば、mTLS はクライアントと toboe のあいだで、そのまま成り立ちます。

この構成は、2026-12-28 に Linux の VM（cloudflared 2026.12.2）から確かめました（#72）。`ls`、`profiles`、`start`、`prompt`、`screen`、`answer`、`stop`、`events` が通ります。**`events` が切れたあとの再接続は、この経路ではまだ確かめていません。**

### サーバ

toboe は `127.0.0.1` で待ち受けます。サーバの証明書には、このアドレスが入ります。

```sh
./install.sh --listen 127.0.0.1
```

`listen` は 1 つだけなので、この構成にすると、VPN のアドレスからは直接つなげません。

**別のアドレスで導入済みのとき**は、`./install.sh` では証明書を作り直しません。次の順で変えます。

1. [サーバの証明書を作る](#証明書を用意する)の手順 2 を、`subjectAltName=IP:127.0.0.1` で実行し直す（`ca.key` が要ります）
2. `~/.config/toboe/config.toml` の `listen` を `"127.0.0.1:8443"` にして、`systemctl --user restart toboe.service`
3. 前に作った接続の文字列（`secret`）には、古いアドレスが入っています。`./install.sh --add-client <新しい名前>` で作り直し、古い端末は[外します](#端末の追加と失効)

### Cloudflare

1. 公開するホスト名を、Access のアプリケーションで保護します。ポリシーのアクションは **Service Auth** にして、サービストークンを許可します
2. トンネルの ingress を、TCP にします

   ```yaml
   ingress:
     - hostname: <ホスト名>
       service: tcp://127.0.0.1:8443
     - service: http_status:404
   ```

サービストークンは、トンネルに届くための鍵で、toboe の認証（クライアント証明書）の代わりではありません。両方が要ります。

### クライアント

接続の文字列（`TOBOE_CLIENT`）とサービストークンは、どちらも秘密です。環境のシークレット管理から環境変数に渡せないときは、暗号化して受け渡し、`0600` のファイルに置きます。このファイルは、平文で残ります。

受け口を動かします。**ポートは、サーバと同じ 8443 にします。** 接続の文字列には `127.0.0.1:8443` が入っているので、`--url` や `--server-name` の指定が要りません。

```sh
export TUNNEL_SERVICE_TOKEN_ID=...      # 引数で渡すと ps に出るので、環境変数で渡す
export TUNNEL_SERVICE_TOKEN_SECRET=...
cloudflared access tcp --hostname <ホスト名> --url 127.0.0.1:8443
```

別の端末かバックグラウンドで、つながることを確かめます。

```sh
export TOBOE_CLIENT="$(cat <接続の文字列のファイル>)"
toboe ctl profiles
```

`toboe` を入れるときの `./install.sh --client-only` は、`TOBOE_CLIENT` があると接続まで確かめるので、先に受け口を動かしておきます。

8443 が使えず別のポートにするときは、`toboe ctl --url 127.0.0.1:<ポート> ...`（または `TOBOE_URL`）で指定します。`--client-only` の接続の確認は `TOBOE_URL` を見ないので、失敗します。

### 運用

- 受け口は、VM の入れ替えや、起動したシェルの終了で止まります。`toboe ctl` がつながらないときは、まず受け口を確かめて、立て直します
- 接続のエラーが出ても、`start` や `prompt` がサーバに届いていることがあります。送り直す前に、`ls` や `screen` で確かめます

## 起動前の権限と設定の検査

権限が緩すぎる場合や危険な設定がある場合は、**`toboe` が起動を拒否する**（`src/perms.rs`、`toboe --check-config`）。

- 設定ファイル、TLS の秘密鍵、SQLite（と `-wal` / `-shm` / `-journal`）、監査ログのディレクトリ（配下も）、および **`herdr` / `ACP` のソケットとそのディレクトリ**が、自分自身の所有で group / other に権限がないこと（ソケットは `0600`、ディレクトリは `0700`）
- 祖先ディレクトリ（直接の親は `0700`、それより上は自分か root の所有で group / other に書き込み権限がないこと。スティッキービットのあるディレクトリは除く）
- 証明書と CA は group / other に書き込み権限がないこと
- シンボリックリンクを拒否すること（存在しないファイルは起動の途中で作られるため飛ばす）
- `herdr` の設定の `pane_history = true` と、解析できない設定を拒否すること

`TOBOE_PERMS_STRICT=0` を環境変数に指定すると、拒否せずに警告だけ出す（移行時のみ）。

## user unit のセキュリティ制限

`deploy/systemd/` の各 unit は、入れ子の `bwrap` と両立する制限を有効にしている（`systemd 262`・`bwrap 0.13.1` で実機確認済み）：

- `toboe.service`: `NoNewPrivileges=yes`、`PrivateTmp=yes`、`PrivateDevices=yes`、`ProtectSystem=strict`、`ProtectHome=read-only`、`ReadWritePaths=%h/.local/state/toboe -%t/toboe -%t/toboe-acp`、`ProtectKernelTunables=yes`、`ProtectKernelModules=yes`、`ProtectControlGroups=yes`、`PrivateUsers=yes`、`UMask=0077`（`ExecStartPre=+` で名前空間外から正確な所有者検査を行う）
- `toboe-herdr.service` / `toboe-acp-host.service`: `NoNewPrivileges=yes`、`PrivateTmp=yes`、`ProtectSystem=full`、`ProtectKernelModules=yes`、`ProtectControlGroups=yes`、`PrivateUsers=yes`、`UMask=0077`（エージェントが `$HOME` 配下のワークスペースに書き込めるよう、`ProtectSystem=strict` と `ProtectHome=` は付けない）
- **`RestrictSUIDSGID=yes` は使わない**：入れ子の `bwrap` と衝突し、`bwrap: Can't open source /: Function not implemented` で起動に失敗するため
- **`PrivateTmp=yes` と `/tmp` 配下の `ReadWritePaths=` は併用しない**：`PrivateTmp=yes` で `/tmp` が差し替えられた後に対象パスを参照できず `226/NAMESPACE` になるため、書き込み先は `~/.local/state/toboe` や `$XDG_RUNTIME_DIR` 配下に置く

## 端末の追加と失効

端末は、クライアント証明書の**公開鍵（SPKI）の SHA-256**で識別する。証明書全体ではなく公開鍵なので、同じ鍵で証明書を更新しても、設定を変えなくてよい。

### 証明書を発行する（`toboe cert`）

CA の証明書と鍵（暗号化していない PKCS#8 PEM）を用意して、端末ごとに発行する。**CA の鍵は、サーバとは別の安全な場所で扱うのが望ましい**（サーバが乗っ取られても、新しい端末を発行されないように）。

```sh
toboe cert issue kazto-phone --ca-cert ca.crt --ca-key ca.key --out-dir ./out --days 365
#   ./out/kazto-phone.crt（証明書）と ./out/kazto-phone.key（秘密鍵、0600）を作り、指紋と設定の書き方を表示する
toboe cert issue kazto-phone ... --config ~/.config/toboe/config.toml   # 許可リストにも追記する
systemctl --user reload toboe.service
```

- 秘密鍵は、端末に安全に運ぶ。運んだら、発行した場所の鍵は消す。既存のファイルは上書きしない
- 失効：`toboe cert revoke kazto-phone --config ~/.config/toboe/config.toml` のあと、`systemctl --user reload toboe.service`
- 証明書の期限が切れたら、同じ鍵で更新すれば、設定を変えなくてよい。`cert issue` は新しい鍵を作るので、鍵ごと入れ替えるときは、指紋も更新する
- スマートフォンへ入れるときは、`toboe cert export` で PKCS#12 にする。**実機では未確認**（#10）

```sh
toboe cert export kazto-phone --cert ./out/kazto-phone.crt --key ./out/kazto-phone.key \
  --ca-cert ca.crt --p12 ./out/kazto-phone.p12
# パスワードは端末で 2 回入力する。ファイルなら --password-file、パイプなら標準入力
# 既定は legacy（鍵は 3DES、証明書は RC2、MAC は SHA-1）。AES は --aes
```

公式の資料で確かめたこと（2026-12-18）:

- iOS は、構成プロファイル、Safari でのダウンロード、メールの添付で、パスワード付きの PKCS#12（`.p12` / `.pfx`、identity は 1 つ）を入れられる。[Certificates payload](https://support.apple.com/guide/deployment/certificates-payload-settings-dep91d2eb26/web)、[QA1745](https://developer.apple.com/library/archive/qa/qa1745/_index.html)、[Distribute certificates](https://support.apple.com/guide/deployment/distribute-certificates-depcdc9a6a3f/web)
- Apple の利用者向け資料は、PKCS#12 の暗号化方式（AES-256-CBC + PBKDF2 + HMAC-SHA256 か、3DES / RC2 + SHA-1 か）と、OS の版による違いを書いていない
- Apple が公開している [libsecurity_pkcs12](https://github.com/apple-oss-distributions/libsecurity_pkcs12) の復号は、PKCS#12 PBE のハッシュを SHA-1 に限り、受け付ける方式は SHA-1 付きの 3DES / RC2 / RC4。PBES2 は、この復号では PKCS#12 の方式として扱わない。この公開コードが、今の iOS の読み込みと同じかは、公開資料では確認できない
- Android の設定の「証明書をインストール」は、PKCS#12 を読み、キーストアのパスワードを求める。Pixel の手順は [証明書を追加、削除する](https://support.google.com/pixelphone/answer/2844832?hl=ja)。利用者向け資料は、暗号化方式と OS の版による違いを書いていない
- AOSP の証明書インストーラは `KeyStore.getInstance("PKCS12")` で読む。現行の AOSP の BouncyCastle `PKCS12KeyStoreSpi` は、PKCS#12 PBE（3DES / RC2）と PBES2 の両方を復号できる。書き出しの既定は 3DES と RC2。Android 7.0 以降、PKCS#12 の中の CA は、信頼する資格情報には入らない（[Android 7.0 の動作の変更](https://developer.android.com/about/versions/nougat/android-7.0-changes)）。CA は、`.crt` または `.cer` で別に入れる
- `toboe cert issue` の鍵は、rcgen の既定である ECDSA P-384（SHA-384）。Apple の [ACME ペイロード](https://support.apple.com/guide/deployment/automated-certificate-management-depb95c66a07/web) は、iOS の identity の鍵として P-384 を挙げている。証明書ペイロードの説明には「RSA 鍵の X.509 証明書」とあるが、identity の形式は `.p12` / `.pfx` とだけ書いてある。Android の [KeyChain](https://developer.android.com/reference/android/security/KeyChain) は、鍵の種類として `"EC"` を受け付ける。Safari や Chrome の mTLS で、この鍵が使えるかは、実機で確かめる

人が実機で試す手順（未実施）:

1. CA の証明書 `ca.crt` を、端末が toboe のサーバ証明書を信頼できるように入れる。iOS では、入れたあと [証明書信頼設定](https://support.apple.com/guide/deployment/intro-to-certificate-management-depb5eff8914/web) で信頼を有効にする。Android では、CA 証明書として入れる
2. `kazto-phone.p12` を端末へ渡す。iOS は、構成プロファイルの Certificates ペイロード（`com.apple.security.pkcs12`）か、ファイルを開いて identity を入れる。Android は、設定 → セキュリティ → 証明書をインストール → VPN とアプリのユーザー証明書
3. 先に既定の legacy を試し、入れられなければ `--aes` で作り直す
4. ブラウザで toboe に繋ぎ、クライアント証明書を選んで、HTTPS と SSE が動くかを見る（#10 の 1 つ目と 2 つ目）

### 指紋を求める

`toboe cert fingerprint kazto-phone.crt` で求められる。`openssl` でも計算できる（動作確認済み。値は一致する）。

```sh
openssl x509 -in laptop.crt -pubkey -noout \
  | openssl pkey -pubin -outform DER \
  | sha256sum | cut -d' ' -f1
```

### 追加

`~/.config/toboe/config.toml` に追記して、SIGHUP を送る（再起動は要らない）。

```toml
[[clients]]
name = "kazto-laptop"
spki_sha256 = "<上で求めた 64 文字>"
```

```sh
systemctl --user reload toboe.service   # SIGHUP を送る
```

許可リストにない端末が接続しようとすると、ログに `rejected a client certificate: not in the allow list spki=<指紋>` と出る。この指紋を、確認したうえで設定に追加してもよい。

### 失効

端末ごとの権限は、`role`（`viewer` / `responder` / `operator`。既定は `operator`）、`allow_keys`（生のキー入力。既定は**使えない**）、`profiles`（起動できるプロファイル）で決める。詳しくは `docs/design.md` の 5.3。権限を変えて reload すると、その端末の開いている接続は切断される。

端末をなくしたら、`[[clients]]` から外して、同じく `systemctl --user reload toboe.service` を送る。**開いている接続（SSE を含む）も切断される**。

- 設定が不正だと、再読み込みは**失敗し、今の許可リストが残る**（ログに `keeping the current allow list` と出る）。失効のつもりが反映されていないことに注意する。`toboe --config ~/.config/toboe/config.toml --check-config` で、先に確認できる
- 再読み込みされるのは許可リスト（`[[clients]]`）だけ。`listen` などの変更は、再起動が必要

## 起動時の bind

tailnet のアドレスは、`tailscaled` が起動するまで存在しない。bind に失敗したら、`server.bind_timeout_secs`（既定 60 秒）の間、1 秒ごとにリトライする。リトライするのは、待てば直りうる失敗（アドレスがまだない、ポートが使用中）だけ。権限の不足などは、すぐに失敗する。リトライ中も、SIGTERM ですぐに終了する。

## セッションの記録

セッションのメタデータ（名前、プロファイル、作成者、状態など。**本文や画面は含まない**）は、`sessions.db_path`（例：`~/.local/state/toboe/toboe.db`）の SQLite に保存する（ファイルは `0600`、ディレクトリは `0700`）。バックアップするなら、`toboe` を止めてから、`toboe.db`（と `-wal`、`-shm`）を一緒にコピーする。

toboe を再起動しても、herdr 側のエージェントは動き続け、API から見える。マシンを再起動すると、herdr はレイアウトと `label` を復元するが、エージェントのプロセスは戻らないので、そのセッションは `lost` になる。`DELETE /v1/sessions/{id}` で、残った pane を閉じて、片付けられる。

## 検証の範囲

- 検証済み：user unit の構文（`systemd-analyze --user verify`）、user unit の制限と入れ子 `bwrap` の両立（`systemd 262`・`bwrap 0.13.1`）、`systemctl --user` での `toboe` の起動・停止
- `toboe` のコマンドラインは `toboe --config <path> [--check-config]`。起動すると mTLS で待ち受け、セッションの API に応答する。herdr がまだ起動していなくても起動し、最初の API 呼び出しで接続を確認する
