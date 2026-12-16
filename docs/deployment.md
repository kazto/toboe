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

## 既知の制限（重要）

**サンドボックスができるまで、エージェントは herdr のソケットに接続できる。**

エージェントは herdr と同じユーザー（`toboe-agent`）で動く。そのため、エージェントが `/run/toboe-herdr/herdr.sock` に直接接続すると、任意のコマンドで pane を作れて、プロファイルによる起動の制限を回避できる（プロンプトインジェクションからの権限昇格につながる）。

- 防げるのは、`toboe-agent` 以外のユーザーが toboe のファイル・鍵・監査ログに触れること
- 防げないのは、エージェント自身がソケットを使うこと。対策は #12（サンドボックス化）で行う。`bwrap --tmpfs /run/toboe-herdr` でソケットのディレクトリを覆うと、接続できなくなることは確認している（`docs/herdr-api-notes.md` の 12.8）

## 検証の範囲

- 検証済み：unit の構文（`systemd-analyze verify`）、`sysusers.d` / `tmpfiles.d` の解釈、検査スクリプトの動作、`toboe` と `toboe-agent` を別ユーザーにした権限（ユーザー名前空間の中で、herdr を実際に動かして確認）
- **未検証：実際の systemd での起動**。root 権限が必要なため、まだ動かしていない。`ExecStartPre=+` / `ExecStartPost=+` の動作、`ProtectSystem=full` が herdr とエージェントの動作に影響しないか（書き込み先は `/var/lib/toboe-agent` と `/run/toboe-herdr` のみ）、`tailscaled.service` の名前などを、実機で確認すること
- `toboe` のコマンドラインは `toboe --config <path> [--check-config]`（#1 で確定）。サーバ本体は未実装で、`ExecStart=` のプロセスは「not implemented yet」で終了する
