# 実機での確認

[Issue #39](https://github.com/kazto/toboe/issues/39) の「実機での確認」と、[Issue #25](https://github.com/kazto/toboe/issues/25)（マシン再起動後の herdr の復元）の手順です。上から順に実行します。各手順のあとにあるチェックボックスへ、結果を書きます。

マシンの再起動と、実行者の systemd user unit を使います。root は要りません。設定の置き方の全体は [docs/deployment.md](deployment.md) にあります。ここには、確認に必要なコマンドと、成功と失敗の見分け方だけを書きます。

## この手順が触るもの

- `~/.local/bin/toboe` と `~/.local/bin/herdr`（unit の `ExecStart=`）
- `~/.config/systemd/user/` の `toboe.service`、`toboe-herdr.service`、`toboe-acp-host.service`
- `~/.config/toboe/`（設定と TLS）
- `~/.config/herdr/`（herdr の設定と `session.json`。unit はここを分けない）
- `$XDG_RUNTIME_DIR/toboe/herdr.sock` と `$XDG_RUNTIME_DIR/toboe-acp/acp.sock`
- 手順 8 の `exec claude` は、pane のシェルで動く。unit は `bwrap` を掛けないので、実行者の `~/.claude` を使う。toboe 経由の起動（専用の `CLAUDE_CONFIG_DIR`）とは別である

普段の herdr が動いているアカウントでは、手順 0 を飛ばさないこと。

## 手順書を書くときに見たもの

起動、`systemctl --user`、`loginctl`、マシンの再起動は、この文書を書くときには行っていません。次だけを、ファイルとマニュアルから確かめています。

- unit は `deploy/systemd/`。`toboe.service` は `After=toboe-herdr.service` と `Requires=toboe-herdr.service` だけを持つ。`tailscaled.service` への `After=` / `Wants=` / `Requires=` は無い。設計 5.1 の「`After=tailscaled.service` を指定する」は、unit には入っていない
- `Requires=` は、相手を明示的に stop / restart すると、こちらも stop / restart される（`systemd.unit(5)`）。`docs/deployment.md` の「herdr を再起動すると、toboe も再起動される」と一致する。`toboe-acp-host.service` は、どちらにも依存しない
- bind の再試行は `src/bind.rs`。一時的な失敗（アドレスがまだ無い、ポートが使用中）だけを、`server.bind_timeout_secs`（既定 60 秒）のあいだ、1 秒ごとに繰り返す。ログは `cannot bind yet; retrying`（1 回目と、以降 10 回ごと）、成功が 2 回目以降なら `bound after retrying`、待ち受け開始は `listening (mTLS required)`。時間切れは `cannot bind <addr>:` で起動に失敗する
- herdr への接続ログは `connected to herdr`（`src/server.rs`）。ソケットがまだ無いときは `herdr is not reachable yet; will retry on each request`。`protocol` が 22 でなければ `herdr is not usable: unsupported runtime protocol`（`src/runtime/herdr.rs` の `SUPPORTED_PROTOCOL`）
- ソケットの検査に失敗したときは、標準エラーに `toboe: refusing to start: file permissions are too loose` と、`has mode ...; group and other must have no permissions`（`src/perms.rs`、`src/main.rs`）
- ACP の unit は `--mode 600`。`src/main.rs` はこれを 8 進で読むので、権限は `0600`。`--mode` を付けないときの既定は `660` だが、unit は `600` を渡す
- herdr 0.9.5（このマシンの `/usr/bin/herdr`）の `herdr api schema` は protocol 22。`pane.list` の結果は `type = pane_list` で、各 pane に `label`、`agent`、`agent_status`、`restore_error` がある。`workspace.create` の結果は `type = workspace_created` で、`root_pane.pane_id` を持つ。`herdr pane list` の表の列名は、サーバを起動していないので未確認
- `resume_agents_on_restore` の既定は有効（`herdr --default-config` の `[session]` が、コメントで `true`）。unit は `HERDR_CONFIG_PATH` を設定しない。`herdr --help` は、設定の既定を `~/.config/herdr/config.toml`、上書きを `HERDR_CONFIG_PATH` と表示する
- `session.json` というファイル名は herdr 0.9.5 のバイナリにある。配置は、既定のレイアウトでは設定ディレクトリ（`docs/herdr-api-notes.md` の 8 章）。`HERDR_SOCKET_PATH` だけを変えたときの絶対パスは、起動して確かめていない
- unit の構文は、実行ファイルのパスだけを一時ディレクトリの `/bin/true` に差し替えた複製で `systemd-analyze verify` し、終了コード 0（systemd 262）。利用者の `~/.local/bin` は使っていない

## 0. 普段の herdr を避ける

`toboe-herdr.service` は `HERDR_SOCKET_PATH=%t/toboe/herdr.sock` だけを分ける。設定ディレクトリは分けない。そのまま起動すると、`~/.config/herdr/session.json` を読み、普段の pane を復元する。

```sh
# 既定のソケットが残っているあいだは、ディレクトリを動かさない
if [ -S "${HOME}/.config/herdr/herdr.sock" ]; then
  echo "既定の herdr ソケットがある。その herdr を自分で終了してから、やり直す"
  exit 1
fi
if [ -d "${HOME}/.config/herdr" ]; then
  mv "${HOME}/.config/herdr" "${HOME}/.config/herdr.backup-toboe-verify"
  mkdir -p -m 700 "${HOME}/.config/herdr"
fi
```

普段の herdr を止めるコマンドは、ここに書かない。`herdr server stop` は、既定のソケットのサーバを止める。

終わったあとの戻し方は、手順 11。

- [ ] 既定のソケットが無いことを確かめた
- [ ] `~/.config/herdr` を退避した（無かった場合はその旨）
- 退避先のパス:

## 1. 前提

リポジトリのルートで、バイナリを作る。cargo は `mise exec rust@stable --` 経由で動かす（[docs/development.md](development.md)）。

```sh
mise exec rust@stable -- cargo build --release
install -m 755 target/release/toboe "${HOME}/.local/bin/toboe"
# unit の ExecStart は ~/.local/bin/herdr。別のパスにあるときだけコピーする
command -v herdr
herdr --version
if [ "$(command -v herdr)" != "${HOME}/.local/bin/herdr" ]; then
  install -m 755 "$(command -v herdr)" "${HOME}/.local/bin/herdr"
fi
```

unit を置く（[docs/deployment.md](deployment.md) と同じ）。

```sh
mkdir -p -m 700 "${HOME}/.config/toboe"
install -Dm644 deploy/systemd/toboe.service          "${HOME}/.config/systemd/user/toboe.service"
install -Dm644 deploy/systemd/toboe-herdr.service    "${HOME}/.config/systemd/user/toboe-herdr.service"
install -Dm644 deploy/systemd/toboe-acp-host.service "${HOME}/.config/systemd/user/toboe-acp-host.service"
systemctl --user daemon-reload
```

設定と鍵は `0600`、ディレクトリは `0700`。中身は `docs/deployment.md` の例に従い、次のパスだけ unit に合わせる。

| 設定 | 値 |
|------|----|
| `runtime.herdr.socket` | `$XDG_RUNTIME_DIR/toboe/herdr.sock` の絶対パス（unit の `%t/toboe/herdr.sock`） |
| `server.listen` | tailnet のアドレス。`0.0.0.0` / `::` は、`allow_unspecified_listen = true` が無いと拒否する |
| `[sandbox]` | 必須。無いと設定を読めない |
| `sessions.db_path` / `audit.dir` | 省略すると `~/.local/state/toboe/`（`$XDG_STATE_HOME` が空でないときはその下） |

`StateDirectory=toboe` は、user manager の状態ディレクトリ（既定は `~/.local/state/toboe`）を `0700` で作る。unit の `ReadWritePaths=` は `%h/.local/state/toboe` 固定である。user manager の `XDG_STATE_HOME` が `~/.local/state` と違うと、書き込みに失敗しうる。そのときは journal に `cannot open the session database` が出る。

`bwrap` が PATH にあり、`bwrap --ro-bind / / true` が成功すること。失敗すると `--check-config` が `toboe: refusing to start: the sandbox does not work here:` で終わる。

linger は、手順 9 で有効にする。ここではまだ実行しない。

- [ ] `~/.local/bin/toboe` と `~/.local/bin/herdr` がある
- [ ] unit を 3 つ置き、`daemon-reload` した
- [ ] 設定の `runtime.herdr.socket` が `$XDG_RUNTIME_DIR/toboe/herdr.sock` と一致する
- herdr のバージョン:
- `server.listen`:

## 2. 起動前の検査

systemd は起動しない。

```sh
"${HOME}/.local/bin/toboe" --config "${HOME}/.config/toboe/config.toml" --check-config
```

成功すると、標準出力の最後が次の形になる。`N` と `M` は 1 以上。

```text
ok: N clients, M profiles
```

失敗したとき:

- 権限: `toboe: refusing to start: file permissions are too loose` と、その上の `toboe: ... has mode ...`
- herdr の `pane_history = true`: `herdr config: ... pane_history = true writes screen contents to disk`。読むファイルは `$XDG_CONFIG_HOME/herdr/config.toml`、無指定なら `~/.config/herdr/config.toml`（`HERDR_CONFIG_PATH` は見ない。`src/perms.rs`）
- sandbox: `the sandbox does not work here`

- [ ] `ok: N clients, M profiles` が出た
- 出た行:
- 失敗したときに見た出力:

## 3. 三つの unit を起動する

```sh
systemctl --user start toboe-herdr.service toboe.service toboe-acp-host.service
systemctl --user is-active toboe-herdr.service toboe.service toboe-acp-host.service
```

成功は、3 行とも `active`。`is-active` の終了コードは 0。

ソケットとディレクトリ:

```sh
stat -c '%a %U %n' \
  "${XDG_RUNTIME_DIR}/toboe" \
  "${XDG_RUNTIME_DIR}/toboe/herdr.sock" \
  "${XDG_RUNTIME_DIR}/toboe-acp" \
  "${XDG_RUNTIME_DIR}/toboe-acp/acp.sock"
```

成功は、ディレクトリが `700`、ソケットが `600`、所有者が自分。herdr のソケットを `0600` にするのは herdr 自身（調査メモ 12.7）。ディレクトリの `0700` は unit の `RuntimeDirectoryMode=0700`。ACP の `0600` は `--mode 600`。

journal:

```sh
journalctl --user -u toboe.service -u toboe-herdr.service -u toboe-acp-host.service -b --no-pager
```

`toboe.service` に、次の文言がある。

- `listening (mTLS required)`
- `connected to herdr`

`toboe-acp-host.service` に `acp host listening` がある。`--allow` の既定は `/usr/bin/gemini`。ファイルが無くても、host の起動そのものは拒否しない（起動を拒否するのは、あとから許可外のコマンドを頼まれたとき。ログは `refused to start a command that is not allowed`）。

`After=` はプロセスの起動順だけで、ソケットの作成完了は待たない。先に `herdr is not reachable yet; will retry on each request` が出て、`connected to herdr` が無いことがある。そのあとの API 呼び出しで接続する実装で、接続できたことを示す 2 回目のログは無い。この行が出て `active` のままなら、失敗にはしない。`protocol` 不一致のときは `active` にならない。

失敗したとき:

```sh
systemctl --user status toboe.service toboe-herdr.service toboe-acp-host.service --no-pager
journalctl --user -u toboe.service -u toboe-herdr.service -u toboe-acp-host.service -b --no-pager
```

- `ExecStartPre` の失敗は、手順 2 と同じ `refusing to start` が `toboe.service` の journal に出る
- bind できない: `cannot bind yet; retrying` のあと、約 60 秒で `cannot bind <addr>:`。アドレスが tailnet に付いているかを、設定の `server.listen` と `ip -4 addr` で比べる
- herdr が落ちている: `toboe-herdr.service` の journal と、`~/.config/herdr/herdr-server.log`（`herdr --help` が表示するログの場所）

- [ ] 3 つとも `active`
- [ ] ソケットが `600`、ディレクトリが `700`
- [ ] journal に `listening (mTLS required)` と `acp host listening` がある
- `connected to herdr` の有無（無い場合は、その前の warn の有無）:
- `stat` の出力:

## 4. 三つの unit を止める

```sh
systemctl --user stop toboe.service toboe-herdr.service toboe-acp-host.service
systemctl --user is-active toboe.service toboe-herdr.service toboe-acp-host.service || true
```

成功は、3 行とも `inactive`。`is-active` は、active 以外だと終了コードが 0 以外になる。`inactive` と表示されていれば、その終了コードは失敗ではない。`failed` なら手順 3 の journal を見る。

ソケットのファイルは、プロセスが消えると消える（残っていたら、パスと `stat` を記録する）。

- [ ] 3 つとも `inactive`
- 表示:

## 5. もう一度起動する

手順 6 以降は、動いている状態で行う。

```sh
systemctl --user start toboe-herdr.service toboe.service toboe-acp-host.service
systemctl --user is-active toboe-herdr.service toboe.service toboe-acp-host.service
```

成功は、手順 3 と同じ（3 行 `active`、ソケット `600`）。

- [ ] 再び 3 つとも `active`

## 6. herdr を再起動する（ソケットの権限と、toboe の再接続）

再起動の前に、ソケットのモードを記録する。

```sh
stat -c '%a %n' "${XDG_RUNTIME_DIR}/toboe/herdr.sock"
systemctl --user restart toboe-herdr.service
systemctl --user is-active toboe-herdr.service toboe.service toboe-acp-host.service
stat -c '%a %U %n' \
  "${XDG_RUNTIME_DIR}/toboe" \
  "${XDG_RUNTIME_DIR}/toboe/herdr.sock"
```

成功:

- `toboe-herdr.service` と `toboe.service` が `active`。`Requires=` により、herdr の restart で toboe も restart される
- `toboe-acp-host.service` は `active` のまま（依存が無い。unit のコメントどおり、toboe の再起動では host を止めていない）
- 再起動後のソケットが `600`、ディレクトリが `700`。調査メモ 12.7 では、再起動でソケットが `0600` に戻る

journal:

```sh
journalctl --user -u toboe.service -b --no-pager
```

新しい方の起動に、`listening (mTLS required)` と `connected to herdr` がある。`received SIGTERM` は、再起動で止めた側のログ（`src/server.rs`）。

権限が `0600` でないと、次の起動の `ExecStartPre` が拒否する。journal に `refusing to start: file permissions are too loose` と `runtime.herdr.socket: ... has mode` が出て、`toboe.service` は `active` にならない。

- [ ] herdr と toboe が `active`、ACP host も `active`
- [ ] 再起動後の `herdr.sock` が `600`
- [ ] 再起動後の journal に `connected to herdr` がある
- `stat` の出力:
- `connected to herdr` の行:

## 7. tailscaled への依存が unit に無いこと

再起動そのものは手順 10。ここでは、依存の宣言だけを見る。

```sh
systemctl --user show toboe.service -p After -p Requires -p Wants -p BindsTo -p PartOf
systemctl is-active tailscaled.service || true
```

unit どおりなら、`After=` と `Requires=` は `toboe-herdr.service` だけである。`tailscaled.service` は出ない。`tailscaled.service` は system unit なので、`systemctl is-active` に `--user` は付けない。`active` でなくても、この手順の失敗にはしない（bind の結果は手順 10 で見る）。

設計 5.1 は `After=tailscaled.service` と書いている。実装は、その依存を unit に持たず、`src/bind.rs` の再試行でアドレスの出現を待つ。

- [ ] `After=` と `Requires=` に `toboe-herdr.service` があり、`tailscaled.service` が無い
- `show` の出力:
- `tailscaled.service` の状態:

## 8. Issue #25 の pane を作る

対象は、unit が作るソケットだけにする。`HERDR_SOCKET_PATH` を外すと、既定の `~/.config/herdr/herdr.sock` へ繋がる。

ラベルを付けてから再起動まで、10 秒以上空ける。調査メモ 12.9 では、`kill -9` の場合、ラベルから 3 秒以内は pane が消え、6 秒後は残った。`systemctl reboot` は SIGTERM で止まるため、終了時の保存も期待できる。その保存が実際に行われるかは、今回の再起動で確かめることである。

作業ディレクトリは、普段のリポジトリ以外にする。

```sh
mkdir -p -m 700 "${HOME}/src/toboe-verify-25"
export HERDR_SOCKET_PATH="${XDG_RUNTIME_DIR}/toboe/herdr.sock"
export VERIFY_CWD="${HOME}/src/toboe-verify-25"
```

pane を作り、`pane_id` を表示する。`herdr pane list` の表の列は未確認なので、判定はソケットの応答で行う。

```sh
python3 - <<'PY'
import json, os, socket
path = os.environ["HERDR_SOCKET_PATH"]
cwd = os.environ["VERIFY_CWD"]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(5)
s.connect(path)
req = {"id": "1", "method": "workspace.create", "params": {"cwd": cwd, "label": "verify-25"}}
s.sendall((json.dumps(req) + "\n").encode())
line = b""
while b"\n" not in line:
    line += s.recv(65536)
msg = json.loads(line.split(b"\n", 1)[0])
print(json.dumps(msg, ensure_ascii=False))
if "error" in msg:
    raise SystemExit(1)
pane = msg["result"]["root_pane"]["pane_id"]
open(os.path.expanduser("~/.config/toboe/verify-25-pane"), "w").write(pane + "\n")
print("pane_id", pane)
PY
```

成功は、`result.type` が `workspace_created` で、`pane_id` が表示される。ファイル `~/.config/toboe/verify-25-pane` は、再起動後に id を忘れないためだけに書く（toboe は読まない）。

claude を、`exec` で起動する。引数は 1 つの文字列にする（`herdr pane send-text` の `<TEXT>`）。

```sh
PANE=$(cat "${HOME}/.config/toboe/verify-25-pane")
herdr pane send-text "$PANE" 'exec claude --permission-mode default'
herdr pane send-keys "$PANE" enter
```

ログインシェルの PATH は、systemd のサービスに入らないことがある。pane の中で `claude` が見つからなければ、ログインシェルで `command -v claude` を見て、その絶対パスで `exec` を送り直す。サービスの PATH は、この文書を書くときには未確認。

数秒待ってから、一覧を取る。

```sh
python3 - <<'PY'
import json, os, socket
path = os.environ["HERDR_SOCKET_PATH"]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(5)
s.connect(path)
req = {"id": "1", "method": "pane.list", "params": {}}
s.sendall((json.dumps(req) + "\n").encode())
line = b""
while b"\n" not in line:
    line += s.recv(65536)
msg = json.loads(line.split(b"\n", 1)[0])
panes = msg.get("result", {}).get("panes", [])
for p in panes:
    keep = {k: p.get(k) for k in ("pane_id", "label", "agent", "agent_status", "restore_error")}
    print(json.dumps(keep, ensure_ascii=False))
PY
```

`agent` が `claude` になるまで、同じコマンドを繰り返す。調査メモ 12.10 では、認証済みの claude は約 5 秒で `idle` になった。ここでの待ち時間の上限は未確認。`agent` が `null` のままなら、pane の画面を見る。

```sh
herdr pane read "$PANE" --source visible
```

画面の読み方の列は未確認。読めなければ、ソケットへ `pane.read`（`source` は `visible`）を送る。認証の画面のままなら、そのアカウントでは会話の再開は確かめられない。

ラベルを付ける。CLI は `herdr pane rename <PANE_ID> [LABEL]...`。

```sh
herdr pane rename "$PANE" verify-25
```

もう一度 `pane.list` を取り、対象の `label` が `verify-25` であることを確かめる。そのあと 10 秒以上待つ。

```sh
sleep 10
find "${HOME}/.config/herdr" \( -name session.json -o -name herdr-server.log -o -name session-snapshots \) -printf '%a %y %p\n'
```

`session.json` が `~/.config/herdr` にあり、モードが `600` なら、unit の `UMask=0077` と調査メモ 12.7 に合う。ここに無い場合は、再起動しない。`HERDR_SOCKET_PATH` だけを変えたときの保存場所は未確認なので、見つかったパスを記録してから進む。`~/.config/herdr` 以外にできていたら、普段の設定ディレクトリへ書いていないかを確かめる。

`resume_agents_on_restore = false` が `~/.config/herdr/config.toml` に無いこと。手順 0 で空のディレクトリにしていれば、ファイルは無い（既定は有効）。

- [ ] `workspace_created` と `pane_id` を記録した
- [ ] 再起動前の `agent` が `claude`
- [ ] `label` が `verify-25`
- [ ] ラベルのあと 10 秒以上待った
- [ ] `session.json` のパスとモードを記録した（`600` であること）
- pane_id:
- `pane.list` の行:
- `session.json` の `find` の出力:

## 9. 自動起動（linger）

```sh
systemctl --user enable toboe-herdr.service toboe.service toboe-acp-host.service
loginctl enable-linger "$USER"
loginctl show-user "$USER" -p Linger
ls -l "${HOME}/.config/systemd/user/default.target.wants"/toboe.service \
      "${HOME}/.config/systemd/user/default.target.wants"/toboe-herdr.service \
      "${HOME}/.config/systemd/user/default.target.wants"/toboe-acp-host.service
```

成功は、`Linger=yes`（`loginctl(1)` の enable-linger。ログインしていなくても、起動時に user manager が残る）。`WantedBy=default.target` なので、enable は `default.target.wants/` にリンクを作る。

- [ ] `Linger=yes`
- [ ] wants に unit が 3 つある
- `show-user` の出力:

## 10. マシンを再起動する

```sh
systemctl reboot
```

権限で拒否されたら、デスクトップの再起動でよい。どちらの方法だったかを記録する。再起動できる権限がこのアカウントにあるかは、未確認。

再起動のあと、手順 8 で作った pane を、手で作り直さない。unit が自分で上がるかを見る。

## 11. 再起動のあと

ログインしてから、次を実行する。

```sh
systemctl --user is-active toboe-herdr.service toboe.service toboe-acp-host.service
stat -c '%a %n' "${XDG_RUNTIME_DIR}/toboe/herdr.sock" "${XDG_RUNTIME_DIR}/toboe-acp/acp.sock"
journalctl --user -u toboe.service -b --no-pager
```

自動起動の成功は、3 つとも `active`。ソケットは再び `600`。

bind の成功は、この起動の journal に `listening (mTLS required)` があること。アドレスが遅れたときは、その前に `cannot bind yet; retrying` があり、2 回目以降の bind で `bound after retrying` がある。1 回で bind できたときは、`bound after retrying` は出ない（`attempts > 1` のときだけ出す）。

失敗は、`toboe.service` が `failed` で、`cannot bind <addr>:` があること。`ip -4 addr` に、設定の `server.listen` のアドレスが無いまま 60 秒を超えていないかを見る。`tailscaled.service` の状態は `systemctl status tailscaled.service`。

herdr の復元:

```sh
export HERDR_SOCKET_PATH="${XDG_RUNTIME_DIR}/toboe/herdr.sock"
python3 - <<'PY'
import json, os, socket
path = os.environ["HERDR_SOCKET_PATH"]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(5)
s.connect(path)
req = {"id": "1", "method": "pane.list", "params": {}}
s.sendall((json.dumps(req) + "\n").encode())
line = b""
while b"\n" not in line:
    line += s.recv(65536)
msg = json.loads(line.split(b"\n", 1)[0])
panes = msg.get("result", {}).get("panes", [])
for p in panes:
    keep = {k: p.get(k) for k in ("pane_id", "label", "agent", "agent_status", "restore_error", "cwd")}
    print(json.dumps(keep, ensure_ascii=False))
if not panes:
    print("no panes")
PY
```

Issue #25 の成功:

- `label` が `verify-25` の pane がある（レイアウトの復元）
- その `agent` が `claude`（`resume_agents_on_restore`。既定で有効）
- `restore_error` が `null`

`agent` がすぐには付かないことがある。30 秒ほど待って、同じ一覧をもう一度取る。30 秒の根拠は調査メモ 12.10 の起動の待ちで、復元の上限としては未確認。

`label` が残って `agent` が `null`、または `restore_error` が null でないときは、レイアウトだけ復元され、会話の再開は失敗。値を記録する。pane 自体が無いときは、`session.json` に載る前に落ちた場合と同じ結果（12.9）。`~/.config/herdr/herdr-server.log` に `persist.restore` または `parse_error` が無いかを見る。ログ行の完全な形は未確認（バイナリにこの文字列がある）。

再開時のコマンドが `claude --resume` であることは、Issue #25 の文面である。herdr 0.9.5 のバイナリには `failed to send deferred agent resume command` がある。実際に渡した引数は未確認。判定は `agent` と `restore_error` で行う。

toboe 側は、この手順ではセッションを API から作っていない。再起動後に toboe が herdr へ繋がったかは、`connected to herdr` で足りる。`label` が空、または `restore_error` がある pane を、toboe は `lost` にする（設計 6.3、`src/sessions.rs`）。そのログ文言は無い。

保存ファイル:

```sh
find "${HOME}/.config/herdr" \( -name session.json -o -name herdr-server.log -o -name session-snapshots \) -printf '%a %y %p\n'
```

`UMask=0077` なら、ファイルは `600`、`session-snapshots` は `700`（調査メモ 12.7 を、この unit で再確認する）。

- [ ] 再起動後、手で start せずに 3 つとも `active`（linger）
- [ ] ソケットが `600`
- [ ] `listening (mTLS required)` がある
- [ ] `cannot bind yet; retrying` の有無を記録した（無くても、1 回で bind できていれば成功）
- [ ] `label` が `verify-25` の pane がある
- [ ] その `agent` が `claude` で、`restore_error` が null
- [ ] `session.json` が `600`
- 再起動の方法:
- bind の journal の行:
- 再起動後の `pane.list`:
- `find` の出力:

### 戻す

確認が終わったら、unit を止めて、退避した herdr の設定を戻す。検証でできたディレクトリは、上書きせずに残す。

```sh
systemctl --user disable --now toboe.service toboe-herdr.service toboe-acp-host.service
loginctl disable-linger "$USER"
if [ -d "${HOME}/.config/herdr.backup-toboe-verify" ]; then
  mv "${HOME}/.config/herdr" "${HOME}/.config/herdr.verify-result"
  mv "${HOME}/.config/herdr.backup-toboe-verify" "${HOME}/.config/herdr"
fi
```

linger を、この確認の前から有効にしていた場合は、`disable-linger` しない。手順 9 で初めて有効にしたときだけ、無効にする。

- [ ] unit を止めた
- [ ] 退避した `~/.config/herdr` を戻した（退避が無かった場合はその旨）
- linger を無効にしたか:
