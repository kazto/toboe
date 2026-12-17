# デプロイ手順（ユーザー分離と権限）

設計 5.5 の構成を、systemd で実現する手順です。定義ファイルは `deploy/` にあります。

## 構成

| ユーザー | 動かすもの | 持つもの |
|----------|------------|----------|
| `toboe` | toboe（gateway） | `/etc/toboe`（設定、サーバ鍵、CA）、`/var/lib/toboe`（SQLite、監査ログ） |
| `toboe-agent` | herdr サーバ、エージェント | `/var/lib/toboe-agent`（ホーム、`src/` にワークスペース、エージェントの認証情報） |

```
/etc/toboe                  toboe:toboe              0700   設定・鍵（中のファイルは 0600）
/var/lib/toboe              toboe:toboe              0700   SQLite、監査ログ
/var/lib/toboe-agent        toboe-agent:toboe-agent  0700   ワークスペースは src/ 以下
/run/toboe-herdr            toboe-agent:toboe        0750   herdr のソケットのディレクトリ
/run/toboe-herdr/herdr.sock toboe-agent:toboe        0660   toboe グループだけが接続できる
```

- herdr のソケットは、`toboe-agent` のホーム（`0700`）の外の `/run/toboe-herdr/` に置く。ホームの中に置くと、`toboe` が通れない
- herdr はソケットを `0600` で作り、起動のたびに作り直す。`toboe-herdr-socket-perms` が、起動のたびにグループを `toboe`、権限を `0660` にする
- herdr は `UMask=0077` で起動する。保存ファイル（`session.json`、スナップショット、ログ）が `0600`、ディレクトリが `0700` になる
- 画面の履歴の保存（`[experimental] pane_history = true`）は、画面の秘密情報がディスクに残るので、有効にしない。起動前の検査で拒否する

## インストール

root で実行する。

```sh
install -Dm644 deploy/sysusers.d/toboe.conf        /usr/lib/sysusers.d/toboe.conf
install -Dm644 deploy/tmpfiles.d/toboe.conf        /usr/lib/tmpfiles.d/toboe.conf
install -Dm644 deploy/systemd/toboe.service        /usr/lib/systemd/system/toboe.service
install -Dm644 deploy/systemd/toboe-herdr.service  /usr/lib/systemd/system/toboe-herdr.service
install -Dm644 deploy/systemd/toboe-acp-host.service /usr/lib/systemd/system/toboe-acp-host.service   # ACP を使うときだけ
install -Dm755 deploy/bin/toboe-check-perms        /usr/lib/toboe/toboe-check-perms
install -Dm755 deploy/bin/toboe-herdr-socket-perms /usr/lib/toboe/toboe-herdr-socket-perms

systemd-sysusers          # ユーザー toboe、toboe-agent を作る
systemd-tmpfiles --create # ディレクトリと権限を整える
systemctl daemon-reload
```

その後、`/etc/toboe/` に設定とサーバ鍵を、**`toboe` ユーザーの所有で `0600`** で置く。

```sh
install -o toboe -g toboe -m 600 config.toml /etc/toboe/config.toml
```

設定ファイルの herdr のソケットは、次のようにする。

```toml
[runtime.herdr]
socket = "/run/toboe-herdr/herdr.sock"
```

起動：

```sh
systemctl enable --now toboe-herdr.service toboe.service
```

`toboe.service` は `toboe-herdr.service` を必要とする（`Requires=`）。herdr を再起動すると、toboe も再起動される。

## ACP のエージェント（任意）

画面ではなくプロトコル（ACP）で動かすエージェント用（設計 7 章）。`toboe-acp-host.service` が `toboe acp-host` を動かし、アダプタ（エージェントの子プロセス）を持つ。**toboe を再起動しても、アダプタとセッションは生き続ける**（ホストを再起動すると失われる）。

1. `toboe-acp-host.service` の `--allow` に、使うアダプタの絶対パスを書く（`systemctl edit`）。ここにないものは、toboe の設定でも起動できない
2. 設定に `[runtime.acp] socket = "/run/toboe-acp/acp.sock"` と、`backend = "acp"` のプロファイルを足す（`config.example.toml`）
3. **`acp_verified = true` は、そのアダプタで許可要求が実際に届くことを確かめてから書く。** Copilot CLI など、`--acp` で許可要求を送らずに自動承認するものがある。確かめずに使うと、承認なしで書き込まれる
4. `systemctl enable --now toboe-acp-host.service`

ソケットは `/run/toboe-acp`（`2750`、`toboe-agent:toboe`、setgid）に `0660` で作られる。ホストの出力は、メモリにだけ持つ（ディスクには書かない）。ほかの制限は、設計 7.5。

## 起動前の権限の検査

権限が緩すぎる場合は、**起動を拒否する**。検査は 2 か所にある。

| 検査 | どこで | 内容 |
|------|--------|------|
| toboe 本体（`src/perms.rs`） | `toboe` の起動時（ソケットや鍵を開く前）と、`--check-config`（`ExecStartPre=` で、起動の前に分かる） | 設定ファイル、TLS の秘密鍵、SQLite（と `-wal` / `-shm` / `-journal`）、監査ログのディレクトリ（配下も）が、`toboe` 自身の所有で、group / other に権限がない。それらを置き換えられる場所も見る：直接の親ディレクトリ（`/etc/toboe`、`/var/lib/toboe`）は、自分の所有なら group / other に権限がなく、より上の祖先は、自分か root の所有で、group / other が書き込めない（スティッキービットのあるものは除く）。証明書と CA は、group / other が書き込めない。herdr のソケットとそのディレクトリは、other に権限がなく、group に権限があるなら、それは toboe の実効グループ。シンボリックリンクは拒否する。存在しないものは、飛ばす（SQLite と監査ログは、起動の途中で、正しい権限で作られる） |
| `toboe-check-perms herdr` | `toboe-herdr.service` の `ExecStartPre=`（`toboe-agent` で実行） | ホームが `0700`。ソケットのディレクトリが `toboe-agent:toboe` の `0750`。herdr の設定に `pane_history = true` がない |

toboe 本体は、名前を解決しない（ユーザーとグループの ID、モードのビットだけを見る）。ソケットのグループが `toboe` になることは、`tmpfiles.d` と `toboe-herdr-socket-perms` が受け持ち、toboe は、それが自分のグループであることを確かめる（`toboe.service` は `Group=toboe`）。

`TOBOE_PERMS_STRICT=0` を環境変数に指定すると、どちらも拒否せずに警告だけ出す（移行時のみ）。

## 端末の追加と失効

端末は、クライアント証明書の**公開鍵（SPKI）の SHA-256**で識別する。証明書全体ではなく公開鍵なので、同じ鍵で証明書を更新しても、設定を変えなくてよい。

### 証明書を発行する（`toboe cert`）

CA の証明書と鍵（暗号化していない PKCS#8 PEM）を用意して、端末ごとに発行する。**CA の鍵は、サーバとは別の安全な場所で扱うのが望ましい**（サーバが乗っ取られても、新しい端末を発行されないように）。

```sh
toboe cert issue kazto-phone --ca-cert ca.crt --ca-key ca.key --out-dir ./out --days 365
#   ./out/kazto-phone.crt（証明書）と ./out/kazto-phone.key（秘密鍵、0600）を作り、指紋と設定の書き方を表示する
toboe cert issue kazto-phone ... --config /etc/toboe/config.toml   # 許可リストにも追記する
systemctl reload toboe.service
```

- 秘密鍵は、端末に安全に運ぶ。運んだら、発行した場所の鍵は消す。既存のファイルは上書きしない
- 失効: `toboe cert revoke kazto-phone --config /etc/toboe/config.toml` のあと、`systemctl reload toboe.service`（`toboe` ユーザーが設定を所有しているので、`sudo -u toboe` などで実行する）
- 証明書の期限が切れたら、同じ鍵で更新すれば、設定を変えなくてよい。`cert issue` は新しい鍵を作るので、鍵ごと入れ替えるときは、指紋も更新する
- スマートフォンへ入れるときは、PKCS#12 にまとめる（`openssl pkcs12 -export -inkey kazto-phone.key -in kazto-phone.crt -certfile ca.crt -out kazto-phone.p12`）。**実機では未確認**（#10。iOS・Android が、この形式（暗号化方式）を受け付けるか、確かめる）

### 指紋を求める

`toboe cert fingerprint kazto-phone.crt` で求められる。`openssl` でも計算できる（動作確認済み。値は一致する）。

`openssl` で計算できる（動作確認済み。toboe の値と一致する）。

```sh
openssl x509 -in laptop.crt -pubkey -noout \
  | openssl pkey -pubin -outform DER \
  | sha256sum | cut -d' ' -f1
```

### 追加

`/etc/toboe/config.toml` に追記して、SIGHUP を送る（再起動は要らない）。

```toml
[[clients]]
name = "kazto-laptop"
spki_sha256 = "<上で求めた 64 文字>"
```

```sh
systemctl reload toboe.service   # SIGHUP を送る
```

許可リストにない端末が接続しようとすると、ログに `rejected a client certificate: not in the allow list spki=<指紋>` と出る。この指紋を、確認したうえで設定に追加してもよい。

### 失効

端末ごとの権限は、`role`（`viewer` / `responder` / `operator`。既定は `operator`）、`allow_keys`（生のキー入力。既定は**使えない**）、`profiles`（起動できるプロファイル）で決める。詳しくは `docs/design.md` の 5.3。権限を変えて reload すると、その端末の開いている接続は切断される。

端末をなくしたら、`[[clients]]` から外して、同じく `systemctl reload toboe.service` を送る。**開いている接続（SSE を含む）も切断される**。

- 設定が不正だと、再読み込みは**失敗し、今の許可リストが残る**（ログに `keeping the current allow list` と出る）。失効のつもりが反映されていないことに注意する。`sudo -u toboe toboe --config /etc/toboe/config.toml --check-config` で、先に確認できる（権限の検査も行う。設定ファイルの所有者以外、たとえば root で実行すると、権限の検査は飛ばして、その旨を表示する）
- 再読み込みされるのは許可リスト（`[[clients]]`）だけ。`listen` などの変更は、再起動が必要

## 起動時の bind

tailnet のアドレスは、tailscaled が起動するまで存在しない。bind に失敗したら、`server.bind_timeout_secs`（既定 60 秒）の間、1 秒ごとにリトライする。リトライするのは、待てば直りうる失敗（アドレスがまだない、ポートが使用中）だけ。権限の不足などは、すぐに失敗する。リトライ中も、SIGTERM ですぐに終了する。

## セッションの記録

セッションのメタデータ（名前、プロファイル、作成者、状態など。**本文や画面は含まない**）は、`sessions.db_path`（既定 `/var/lib/toboe/toboe.db`）の SQLite に保存する。`toboe` ユーザーだけが読み書きできる（ファイルは 0600、ディレクトリは `tmpfiles.d` の 0700）。バックアップするなら、`toboe` を止めてから、`toboe.db`（と `-wal`、`-shm`）を一緒にコピーする。

toboe を再起動しても、herdr 側のエージェントは動き続け、API から見える。マシンを再起動すると、herdr はレイアウトと `label` を復元するが、エージェントのプロセスは戻らないので、そのセッションは `lost` になる。`DELETE /v1/sessions/{id}` で、残った pane を閉じて、片付けられる。

## 既知の制限（重要）

**`[sandbox]` を設定しないと、エージェントは herdr のソケットに接続できる。ACP のアダプタは、設定しても包まれない。**

エージェントは herdr と同じユーザー（`toboe-agent`）で動く。そのため、エージェントが `/run/toboe-herdr/herdr.sock` に直接接続すると、任意のコマンドで pane を作れて、プロファイルによる起動の制限を回避できる（プロンプトインジェクションからの権限昇格につながる）。

- 防げるのは、`toboe-agent` 以外のユーザーが toboe のファイル・鍵・監査ログに触れること
- 防げないのは、エージェント自身がソケットを使うこと。対策が、次の「サンドボックス」

## サンドボックス（bubblewrap）

`config.toml` に `[sandbox]` を書くと、herdr で動くエージェントを `bwrap` で包んで起動する（`apt`/`pacman` などで `bubblewrap` を入れておく。PATH から探す）。

```toml
[sandbox]
hide  = ["/run/toboe-herdr", "/run/toboe-acp", "/etc/toboe", "/var/lib/toboe"]   # 見えなくする
home  = "/var/lib/toboe-agent"                                                    # 空の tmpfs で覆う
share = ["/var/lib/toboe-agent/.claude", "/var/lib/toboe-agent/.claude.json"]   # 覆ったあとに戻す（認証情報）
```

- 全体は読み取り専用。`/tmp` は空の tmpfs。PID と IPC の名前空間は分ける（herdr や toboe のプロセスが見えない）
- `hide`、`home`、プロファイルの `workspace_roots` は、空の tmpfs で覆う。そのうえで、`share` と、**起動するワークスペースだけ**（書き込める）を bind mount で戻す。ほかのワークスペースは見えない
- **ユーザーのランタイムディレクトリ（`$XDG_RUNTIME_DIR`、なければ `/run/user/<uid>`）は、設定によらず、常に隠す。** セッションバス（`bus`）から systemd のユーザーマネージャを操作でき、サンドボックスの外で任意のコマンドを起動できてしまう（`--ro-bind / /` は、読み取り専用でも、ソケットへの接続は防がない）。gpg-agent などのソケットも同じ
- claude の本体が `home` の中にあるなら（`mise`、`~/.local/bin` など）、その置き場所を `share_ro` に足す（`home` を空にすると、本体も見えなくなる）。本物の claude で、`~/.claude` と `~/.claude.json` を `share`、本体のディレクトリを `share_ro` にして、認証済みで応答することを確認した
- パスは、起動のたびに解決する：**存在しないものは飛ばし**、シンボリックリンクは解決先を使う（`workspace_roots` と同じ扱い）。`hide` はディレクトリだけ（ファイルは飛ばす）。`share` のリンクは、解決先のパスで戻る
- **存在しない `hide` は飛ばすので、あとからできたディレクトリは、見える**。起動のときに存在するものだけが隠れる（`/run/toboe-acp` は、ACP を使うなら、ホストを先に起動する）
- **`hide` と `home` が解決できないとき（「ない」以外のエラー：権限、リンクの輪など）は、エージェントを起動しない**（`502 start_failed`。隠せないまま動かさない）。`share` と `workspace_roots` は、警告を出して飛ばす（ログに、パスは書かない）
- 隠すものは、最後に mount する（ワークスペースの bind に、上書きされない）
- `workspace_roots` と `hide` は、重ならない。`share` は `hide` と重ならない（設定の検査で拒否）
- プロファイルに `sandbox = false` と書くと、そのプロファイルだけ包まない
- 起動できない環境（ユーザー名前空間が使えない）では、エージェントは起動せず、セッションは失敗する（包まずに動かすことはしない）
- `toboe-herdr.service` の `NoNewPrivileges=yes` でも動く。実際の systemd での確認は #4
- **制限**: ネットワークは分けない（エージェントは外に通信できる。abstract なソケットも、同じ理由で使える）。2 ユーザー構成（`toboe` と `toboe-agent`）では、`toboe` が `toboe-agent` の `0700` のホームの中を解決できず、`share` が黙って飛ばされる（#39 で 1 ユーザー構成にまとめる）。ワークスペースの判定から `bwrap` が bind するまでの短い間は、パスの差し替えを防げない。**パスを持たない（abstract namespace の）Unix ソケットは、隠せない**。ネットワークの名前空間を分けないと防げない。ACP のアダプタは包まない（`toboe acp-host` の `--allow` で、`bwrap` 経由のコマンドにすることはできるが、未検証）

## 検証の範囲

- 検証済み：unit の構文（`systemd-analyze verify`）、`sysusers.d` / `tmpfiles.d` の解釈、検査スクリプトの動作、`toboe` と `toboe-agent` を別ユーザーにした権限（ユーザー名前空間の中で、herdr を実際に動かして確認）
- **未検証：実際の systemd での起動**。root 権限が必要なため、まだ動かしていない。`ExecStartPre=+` / `ExecStartPost=+` の動作、`ProtectSystem=full` が herdr とエージェントの動作に影響しないか（書き込み先は `/var/lib/toboe-agent` と `/run/toboe-herdr` のみ）、`tailscaled.service` の名前などを、実機で確認すること
- `toboe` のコマンドラインは `toboe --config <path> [--check-config]`。起動すると mTLS で待ち受け、セッションの API の一部（起動・一覧・指示・画面・キー入力）に応答する（残りは #8 以降）。herdr がまだ起動していなくても起動し、最初の API 呼び出しで接続を確認する（対応しないバージョンなら、その呼び出しはエラーになる）
