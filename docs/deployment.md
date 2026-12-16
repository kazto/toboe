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

## 起動前の権限の検査

`toboe-check-perms` が、起動の直前（`ExecStartPre=`）に権限を確認し、緩すぎる場合は**起動を拒否する**。

| 検査 | 対象 | 内容 |
|------|------|------|
| `gateway` | `toboe.service`（`toboe` で実行） | `/etc/toboe` と `/var/lib/toboe` の配下がすべて `toboe` の所有で、group/other に権限がない。ソケットのディレクトリが `toboe-agent:toboe` の `0750`、ソケットが `0660` |
| `herdr` | `toboe-herdr.service`（`toboe-agent` で実行） | ホームが `0700`。ソケットのディレクトリが `0750`。herdr の設定に `pane_history = true` がない |

`TOBOE_PERMS_STRICT=0` を環境変数に指定すると、拒否せずに警告だけ出す（移行時のみ）。

toboe 本体を実装したら（#1）、同じ検査を起動時にコードで行い、このスクリプトを置き換える。

## 端末の追加と失効

端末は、クライアント証明書の**公開鍵（SPKI）の SHA-256**で識別する。証明書全体ではなく公開鍵なので、同じ鍵で証明書を更新しても、設定を変えなくてよい。

### 指紋を求める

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

- 設定が不正だと、再読み込みは**失敗し、今の許可リストが残る**（ログに `keeping the current allow list` と出る）。失効のつもりが反映されていないことに注意する。`toboe --config /etc/toboe/config.toml --check-config` で、先に確認できる
- 再読み込みされるのは許可リスト（`[[clients]]`）だけ。`listen` などの変更は、再起動が必要

## 起動時の bind

tailnet のアドレスは、tailscaled が起動するまで存在しない。bind に失敗したら、`server.bind_timeout_secs`（既定 60 秒）の間、1 秒ごとにリトライする。リトライするのは、待てば直りうる失敗（アドレスがまだない、ポートが使用中）だけ。権限の不足などは、すぐに失敗する。リトライ中も、SIGTERM ですぐに終了する。

## セッションの記録

セッションのメタデータ（名前、プロファイル、作成者、状態など。**本文や画面は含まない**）は、`sessions.db_path`（既定 `/var/lib/toboe/toboe.db`）の SQLite に保存する。`toboe` ユーザーだけが読み書きできる（ファイルは 0600、ディレクトリは `tmpfiles.d` の 0700）。バックアップするなら、`toboe` を止めてから、`toboe.db`（と `-wal`、`-shm`）を一緒にコピーする。

toboe を再起動しても、herdr 側のエージェントは動き続け、API から見える。マシンを再起動すると、herdr はレイアウトと `label` を復元するが、エージェントのプロセスは戻らないので、そのセッションは `lost` になる。`DELETE /v1/sessions/{id}` で、残った pane を閉じて、片付けられる。

## 既知の制限（重要）

**サンドボックスができるまで、エージェントは herdr のソケットに接続できる。**

エージェントは herdr と同じユーザー（`toboe-agent`）で動く。そのため、エージェントが `/run/toboe-herdr/herdr.sock` に直接接続すると、任意のコマンドで pane を作れて、プロファイルによる起動の制限を回避できる（プロンプトインジェクションからの権限昇格につながる）。

- 防げるのは、`toboe-agent` 以外のユーザーが toboe のファイル・鍵・監査ログに触れること
- 防げないのは、エージェント自身がソケットを使うこと。対策は #12（サンドボックス化）で行う。`bwrap --tmpfs /run/toboe-herdr` でソケットのディレクトリを覆うと、接続できなくなることは確認している（`docs/herdr-api-notes.md` の 12.8）

## 検証の範囲

- 検証済み：unit の構文（`systemd-analyze verify`）、`sysusers.d` / `tmpfiles.d` の解釈、検査スクリプトの動作、`toboe` と `toboe-agent` を別ユーザーにした権限（ユーザー名前空間の中で、herdr を実際に動かして確認）
- **未検証：実際の systemd での起動**。root 権限が必要なため、まだ動かしていない。`ExecStartPre=+` / `ExecStartPost=+` の動作、`ProtectSystem=full` が herdr とエージェントの動作に影響しないか（書き込み先は `/var/lib/toboe-agent` と `/run/toboe-herdr` のみ）、`tailscaled.service` の名前などを、実機で確認すること
- `toboe` のコマンドラインは `toboe --config <path> [--check-config]`。起動すると mTLS で待ち受け、セッションの API の一部（起動・一覧・指示・画面・キー入力）に応答する（残りは #8 以降）。herdr がまだ起動していなくても起動し、最初の API 呼び出しで接続を確認する（対応しないバージョンなら、その呼び出しはエラーになる）
