# 実機での確認

[Issue #39](https://github.com/kazto/toboe/issues/39) の「実機での確認」と、[Issue #25](https://github.com/kazto/toboe/issues/25)（マシン再起動後の herdr の復元）の手順です。上から順に実行します。各手順のあとにある欄へ、結果を書きます。

最後の節「エージェントのネットワークと、実際のアダプタ（#43、#22）」は、[Issue #43](https://github.com/kazto/toboe/issues/43)（エージェントごとのネットワークの要件）と [Issue #22](https://github.com/kazto/toboe/issues/22)（実際のアダプタでの確認）の手順です。手順 0 から 14 とは別に、普段の構成で行います。

マシンの再起動と、実行者の systemd user unit を使います。root は要りません。設定の置き方の全体は [docs/deployment.md](deployment.md) にあります。

コードブロックに `exit` は無い。失敗のときは `echo` で「次の手順に進まない」と出す。その文が出たら、そこから先のブロックは実行しない。

## この手順のあいだ、使えなくなるもの

手順 0 から手順 14 の「戻す」まで、普段の herdr は動かさない。pane もエージェントも使えない。途中でマシンを 1 回再起動する。

目安は 40 分から 90 分である。claude の起動、再起動、手順 13 で前後する。この時間は計測していない。

herdr の pane の中から実行しない。手順 0 は、herdr が動いていると先へ進まない。動いたまま設定ディレクトリを動かすと、その pane ごと落ちる。

戻すまで、ログイン時の自動起動などで `herdr` を上げない。検証用の `~/.config/herdr` を、もう一つのサーバが開く。

## この手順が触るもの

- `~/.local/bin/toboe`（unit の `ExecStart=`）。あったファイルは手順 0 で退避し、手順 14 で戻す。`~/.local/bin/herdr` は作らない
- `~/.config/systemd/user/` の 3 つの unit と、`toboe-herdr.service.d/verify-exec.conf`（herdr の実体パスを `ExecStart=` にする）
- `~/.config/toboe/`。手順が足すファイルは `verify-25-pane` だけである。設定と TLS は残す
- `~/.config/herdr/`。unit は `HERDR_SOCKET_PATH` だけを分け、設定ディレクトリは分けない
- `$XDG_RUNTIME_DIR/toboe/herdr.sock` と `$XDG_RUNTIME_DIR/toboe-acp/acp.sock`
- 記録は `~/.local/state/toboe-verify-run/prior.env`
- 手順 9 の `exec claude` は pane のシェルで動く。unit は `bwrap` を掛けないので、実行者の `~/.claude` を使う。toboe 経由の起動（専用の `CLAUDE_CONFIG_DIR`）とは別である

## 手順書を書くときに見たもの

起動、`systemctl --user`、`loginctl`、herdr の起動、マシンの再起動は、この文書を書くときには行っていません。

- unit は `deploy/systemd/`。`toboe.service` は `After=toboe-herdr.service` と `Requires=toboe-herdr.service` を持つ。`tailscaled.service` は無い。user unit からは system の `tailscaled.service` が見えないので、依存は書かない（設計 5.1）。アドレスが遅いときは `src/bind.rs` の再試行と、unit の `Restart=on-failure` で待つ
- `Requires=` は、相手を明示的に stop / restart したときだけ、こちらも stop / restart する（`systemd.unit(5)`）。相手が自分で落ちたときは伝播しない。herdr を `KILL` したあとに toboe が動き続けるのは、こちらの経路である。`toboe-acp-host.service` は、どちらにも依存しない
- `Type=simple` なので、プロセスがいるあいだ `is-active` は `active` である。bind の再試行中も、`protocol` 不一致で落ちる直前も `active` である。落ちたあとは `Restart=on-failure` と `RestartSec=2` で上がり直す。bind の 1 回は約 60 秒なので、既定の起動回数の上限（10 秒間に 5 回）には届きにくく、`failed` のままにはなりにくい。判定は `NRestarts` と journal で行う
- bind のログは `cannot bind yet; retrying`（1 回目と、以降 10 回ごと）、2 回目以降の成功は `bound after retrying`、待ち受け開始は `listening (mTLS required)`。時間切れのエラーは `cannot bind <addr>:`（`src/bind.rs`、`src/server.rs`）
- herdr への起動時ログは `connected to herdr`。ソケットがまだ無いときは `herdr is not reachable yet; will retry on each request`。購読が切れたあとの再接続（`subscribe_loop`）にログは無い。待ちは 200 ミリ秒から始まり、倍々で最大 5 秒である。要求ごとの接続は、そのつどソケットを開く
- `protocol` が 22 でなければ `herdr is not usable: unsupported runtime protocol`（`SUPPORTED_PROTOCOL`）
- ソケットの検査は、ファイルが無いときは何もしない（`src/perms.rs`）。あるのに group / other が読めるときは `has mode ...; group and other must have no permissions` と `toboe: refusing to start: file permissions are too loose`
- ACP の `--mode 600` は 8 進なので `0600`。`--mode` を付けない既定は `660`。unit は `600` を渡す
- herdr 0.9.5 の schema（protocol 22）では、`pane.list` の各 pane に `label`、`agent`、`agent_status`、`restore_error`、`agent_session` がある。`agent_session` は null か、`source`、`agent`、`kind`（`id` または `path`）、`value` である。`herdr pane list` の表の列名は未確認
- `resume_agents_on_restore` の既定は有効（`herdr --default-config` のコメントが `true`）。unit は `HERDR_CONFIG_PATH` を設定しない。設定の既定は `~/.config/herdr/config.toml`
- 名前付きセッションのソケットは `~/.config/herdr/sessions/<name>/herdr.sock`（`docs/herdr-api-notes.md` の 2 章）
- `session.json` の絶対パスは、`HERDR_SOCKET_PATH` だけを変えた場合は未確認。既定のレイアウトでは設定ディレクトリ（調査メモ 8 章）
- toboe が再起動をまたいで pane を `lost` にする条件は、`agent` が無い、または `restore_error` があることである（`src/sessions.rs`）。`label` が空かどうかでは見ない
- `GET /v1/sessions`（`toboe ctl ls`）は herdr の一覧を取る。セッションが無くても、herdr が答えれば成功する
- unit の構文は、実行ファイルのパスだけを一時ディレクトリの `/bin/true` に差し替えた複製で `systemd-analyze verify` し、終了コード 0（systemd 262）

以降のブロックでは、次を先に代入する。

```sh
STATE="${HOME}/.local/state/toboe-verify-run"
```

## 0. 確かめてから、退避する

unit はまだ起動しない。条件が全部揃ったときだけ、設定ディレクトリを退避する。2 回実行しても、退避先がある場合は動かさない。

見るもの:

- herdr のプロセスが無い（`pgrep -u "$USER" -x herdr`）
- `~/.config/herdr` 以下の `herdr.sock` が無い。名前付きセッション（`sessions/<name>/herdr.sock`）も含む
- `~/.config/herdr.backup-toboe-verify` と `~/.config/herdr.verify-result` が無い
- `STATE` が無い
- `Linger=` が `yes` か `no` である

```sh
STATE="${HOME}/.local/state/toboe-verify-run"
ok=1
linger=$(loginctl show-user "$USER" -p Linger | sed 's/^Linger=//')
case "${linger}" in
  yes|no) ;;
  *)
    echo "Linger が yes でも no でもない（${linger}）。次の手順に進まない"
    ok=0
    ;;
esac
if [ -e "${STATE}" ]; then
  echo "記録ディレクトリがある。手順 14 を終えてからやり直す。次の手順に進まない"
  ok=0
fi
if [ -e "${HOME}/.config/herdr.backup-toboe-verify" ] || [ -e "${HOME}/.config/herdr.verify-result" ]; then
  echo "退避先が既にある。残すなら別名へ移してからやり直す。次の手順に進まない"
  ok=0
fi
if pgrep -u "$USER" -x herdr >/dev/null 2>&1; then
  echo "herdr のプロセスがある。自分で終了してからやり直す。次の手順に進まない"
  pgrep -a -u "$USER" -x herdr
  ok=0
fi
if [ -d "${HOME}/.config/herdr" ]; then
  socks=$(find "${HOME}/.config/herdr" -name herdr.sock -type s -print)
  if [ -n "${socks}" ]; then
    echo "herdr のソケットがある（名前付きセッションを含む）。次の手順に進まない"
    printf '%s\n' "${socks}"
    ok=0
  fi
fi
herdr_bin=$(command -v herdr || true)
if [ -z "${herdr_bin}" ] || [ ! -x "${herdr_bin}" ]; then
  echo "herdr が PATH に無い。次の手順に進まない"
  ok=0
fi
case "${herdr_bin}" in
  *\ *)
    echo "herdr のパスに空白がある。次の手順に進まない"
    ok=0
    ;;
esac
if [ -f "${HOME}/.config/systemd/user/toboe-herdr.service.d/verify-exec.conf" ]; then
  echo "verify-exec.conf が既にある。次の手順に進まない"
  ok=0
fi
if [ "${ok}" != 1 ]; then
  echo "ここで止める。退避はしていない"
else
  mkdir -p -m 700 "${STATE}"
  enabled_toboe=$(systemctl --user is-enabled toboe.service 2>&1 || true)
  enabled_herdr=$(systemctl --user is-enabled toboe-herdr.service 2>&1 || true)
  enabled_acp=$(systemctl --user is-enabled toboe-acp-host.service 2>&1 || true)
  active_toboe=$(systemctl --user is-active toboe.service 2>&1 || true)
  active_herdr=$(systemctl --user is-active toboe-herdr.service 2>&1 || true)
  active_acp=$(systemctl --user is-active toboe-acp-host.service 2>&1 || true)
  if [ -d "${HOME}/.config/herdr" ]; then herdr_config=present; else herdr_config=absent; fi
  if [ -e "${HOME}/.local/bin/toboe" ]; then toboe_bin=present; else toboe_bin=absent; fi
  if [ -f "${HOME}/.config/systemd/user/toboe.service" ]; then unit_toboe=present; else unit_toboe=absent; fi
  if [ -f "${HOME}/.config/systemd/user/toboe-herdr.service" ]; then unit_herdr=present; else unit_herdr=absent; fi
  if [ -f "${HOME}/.config/systemd/user/toboe-acp-host.service" ]; then unit_acp=present; else unit_acp=absent; fi
  if [ -d "${HOME}/.config/toboe" ]; then config_dir=present; else config_dir=absent; fi
  if [ -e "${HOME}/src/toboe-verify-25" ]; then verify_cwd=present; else verify_cwd=absent; fi
  if [ -d "${HOME}/.config/systemd/user/toboe-herdr.service.d" ]; then dropin_dir=present; else dropin_dir=absent; fi
  {
    printf 'linger=%q\n' "${linger}"
    printf 'enabled_toboe=%q\n' "${enabled_toboe}"
    printf 'enabled_herdr=%q\n' "${enabled_herdr}"
    printf 'enabled_acp=%q\n' "${enabled_acp}"
    printf 'active_toboe=%q\n' "${active_toboe}"
    printf 'active_herdr=%q\n' "${active_herdr}"
    printf 'active_acp=%q\n' "${active_acp}"
    printf 'herdr_bin=%q\n' "${herdr_bin}"
    printf 'herdr_config=%q\n' "${herdr_config}"
    printf 'toboe_bin=%q\n' "${toboe_bin}"
    printf 'unit_toboe=%q\n' "${unit_toboe}"
    printf 'unit_herdr=%q\n' "${unit_herdr}"
    printf 'unit_acp=%q\n' "${unit_acp}"
    printf 'config_dir=%q\n' "${config_dir}"
    printf 'verify_cwd=%q\n' "${verify_cwd}"
    printf 'dropin_dir=%q\n' "${dropin_dir}"
  } > "${STATE}/prior.env"
  if [ "${toboe_bin}" = present ]; then
    cp -a "${HOME}/.local/bin/toboe" "${STATE}/toboe.bin"
  fi
  mkdir -p "${STATE}/units"
  if [ "${unit_toboe}" = present ]; then cp -a "${HOME}/.config/systemd/user/toboe.service" "${STATE}/units/"; fi
  if [ "${unit_herdr}" = present ]; then cp -a "${HOME}/.config/systemd/user/toboe-herdr.service" "${STATE}/units/"; fi
  if [ "${unit_acp}" = present ]; then cp -a "${HOME}/.config/systemd/user/toboe-acp-host.service" "${STATE}/units/"; fi
  if [ "${herdr_config}" = present ]; then
    mv "${HOME}/.config/herdr" "${HOME}/.config/herdr.backup-toboe-verify"
  fi
  mkdir -p -m 700 "${HOME}/.config/herdr"
  echo "記録した。Linger=${linger} herdr=${herdr_bin} herdr_config=${herdr_config}"
  echo "手順 1 へ進んでよい"
fi
```

- [ ] herdr のプロセスとソケット（名前付きを含む）が無かった
- [ ] 退避先と `STATE` が無く、この実行で初めて作った
- [ ] `prior.env` の `linger` が、確認前の `Linger=` と一致する
- linger:
- herdr_bin:
- herdr_config（present / absent）:

## 1. 前提

リポジトリのルートで toboe を作る。cargo は `mise exec rust@stable --` 経由である（[docs/development.md](development.md)）。herdr はコピーしない。unit の `ExecStart=` は、手順 0 で記録したパスへ drop-in で差し替える。`~/.local/bin` が PATH の前でも、普段の `herdr` コマンドは変わらない。

```sh
STATE="${HOME}/.local/state/toboe-verify-run"
if [ ! -f "${STATE}/prior.env" ]; then
  echo "手順 0 の記録が無い。次の手順に進まない"
else
  . "${STATE}/prior.env"
  mise exec rust@stable -- cargo build --release
  install -m 755 target/release/toboe "${HOME}/.local/bin/toboe"
  mkdir -p -m 700 "${HOME}/.config/toboe" "${HOME}/.config/systemd/user/toboe-herdr.service.d"
  cat > "${HOME}/.config/systemd/user/toboe-herdr.service.d/verify-exec.conf" << EOF
[Service]
ExecStart=
ExecStart=${herdr_bin} server
EOF
  install -Dm644 deploy/systemd/toboe.service          "${HOME}/.config/systemd/user/toboe.service"
  install -Dm644 deploy/systemd/toboe-herdr.service    "${HOME}/.config/systemd/user/toboe-herdr.service"
  install -Dm644 deploy/systemd/toboe-acp-host.service "${HOME}/.config/systemd/user/toboe-acp-host.service"
  systemctl --user daemon-reload
  echo "drop-in の ExecStart は ${herdr_bin} server"
fi
```

設定と鍵は `0600`、ディレクトリは `0700`。中身は `docs/deployment.md` の例に従い、次だけ unit に合わせる。

| 設定 | 値 |
|------|----|
| `runtime.herdr.socket` | `$XDG_RUNTIME_DIR/toboe/herdr.sock` の絶対パス（unit の `%t/toboe/herdr.sock`） |
| `server.listen` | tailnet のアドレス。`0.0.0.0` / `::` は、`allow_unspecified_listen = true` が無いと拒否する |
| `[sandbox]` | 必須。無いと設定を読めない |
| `sessions.db_path` / `audit.dir` | 省略すると `~/.local/state/toboe/`（`$XDG_STATE_HOME` が空でないときはその下） |

`StateDirectory=toboe` は、user manager の状態ディレクトリ（既定は `~/.local/state/toboe`）を `0700` で作る。unit の `ReadWritePaths=` は `%h/.local/state/toboe` 固定である。user manager の `XDG_STATE_HOME` がこれと違うと、書き込みに失敗しうる。journal は `cannot open the session database`。

`bwrap` が PATH にあり、`bwrap --ro-bind / / --unshare-net true` が成功すること。失敗すると手順 2 が `toboe: refusing to start: the sandbox does not work here:` で終わる。

`enable` と `enable-linger` は手順 10 で、確認前の値を見てから行う。

- [ ] `~/.local/bin/toboe` を置いた（元のファイルは `STATE/toboe.bin` にあるか、無かった）
- [ ] `~/.local/bin/herdr` は作っていない
- [ ] drop-in の `ExecStart=` が、記録した `herdr_bin` である
- [ ] 設定の `runtime.herdr.socket` が `$XDG_RUNTIME_DIR/toboe/herdr.sock` と一致する
- `server.listen`:

## 2. 起動前の検査

systemd は起動しない。

```sh
if [ ! -x "${HOME}/.local/bin/toboe" ]; then
  echo "toboe が無い。次の手順に進まない"
else
  "${HOME}/.local/bin/toboe" --config "${HOME}/.config/toboe/config.toml" --check-config
fi
```

成功すると、標準出力の最後が次の形になる。`N` と `M` は 1 以上。

```text
ok: N clients, M profiles
```

失敗したとき:

- 権限: `toboe: refusing to start: file permissions are too loose`
- herdr の `pane_history = true`: `pane_history = true writes screen contents to disk`。読むファイルは `$XDG_CONFIG_HOME/herdr/config.toml`、無指定なら `~/.config/herdr/config.toml`（`HERDR_CONFIG_PATH` は見ない）
- sandbox: `the sandbox does not work here`

`ok:` が出なければ、次の手順に進まない。

- [ ] `ok: N clients, M profiles` が出た
- 出た行:

## 3. 三つの unit を起動する

```sh
systemctl --user start toboe-herdr.service toboe.service toboe-acp-host.service
sleep 5
systemctl --user is-active toboe-herdr.service toboe.service toboe-acp-host.service
systemctl --user show -p NRestarts -p ActiveState -p MainPID toboe.service
```

`is-active` が `active` でも、それだけでは成功にしない。`Type=simple` のため、bind の再試行中も `active` である。成功は、次の三つが揃うことである。

- 3 つの unit が `active`
- toboe の `NRestarts=0` かつ `ActiveState=active`
- journal に `listening (mTLS required)` と `acp host listening` がある

`listening` が無く、`cannot bind yet; retrying` があるときは、`bind_timeout_secs`（既定 60 秒）まで待って、`show` と journal をもう一度取る。待ちのあと `NRestarts=0` で `listening` があれば成功である。`NRestarts` が増えていたら、次の手順に進まない。

`protocol` の不一致は、`is-active` では分からない。journal の `herdr is not usable: unsupported runtime protocol` と、`NRestarts` の増加で見る。

ソケット:

```sh
stat -c '%a %U %n' \
  "${XDG_RUNTIME_DIR}/toboe" \
  "${XDG_RUNTIME_DIR}/toboe/herdr.sock" \
  "${XDG_RUNTIME_DIR}/toboe-acp" \
  "${XDG_RUNTIME_DIR}/toboe-acp/acp.sock"
journalctl --user -u toboe.service -u toboe-herdr.service -u toboe-acp-host.service -b --no-pager
```

ディレクトリは `700`、ソケットは `600`、所有者は自分。herdr の `0600` は herdr 自身が付ける（調査メモ 12.7）。ディレクトリの `0700` は `RuntimeDirectoryMode=0700`。ACP の `0600` は `--mode 600`。

`connected to herdr` が無く、`herdr is not reachable yet; will retry on each request` があることがある。`After=` はプロセスの起動までで、ソケットの作成完了は待たない。この warn のあと `NRestarts=0` で `ActiveState=active` なら、起動の失敗にはしない。接続の確認は手順 7 の API で行う。購読の再接続にログは無い。

`--allow` の既定は `/usr/bin/gemini`。ファイルが無くても host の起動は拒否しない。拒否のログ `refused to start a command that is not allowed` は、許可外の起動を頼んだときだけ出る。

失敗したとき:

```sh
systemctl --user status toboe.service toboe-herdr.service toboe-acp-host.service --no-pager
journalctl --user -u toboe.service -u toboe-herdr.service -u toboe-acp-host.service -b --no-pager
```

- `ExecStartPre` の失敗は `refusing to start`
- bind の時間切れは `cannot bind <addr>:`。そのあと `Restart=on-failure` で上がり直すので、`failed` のままとは限らない。`NRestarts` と、このエラー行で見る
- herdr が落ちているときは `toboe-herdr.service` の journal と `~/.config/herdr/herdr-server.log`

- [ ] 3 つとも `active` で、toboe の `NRestarts=0`
- [ ] ソケットが `600`、ディレクトリが `700`
- [ ] `listening (mTLS required)` と `acp host listening` がある
- `connected to herdr` または warn の、どちらだったか:
- `show` と `stat` の出力:

## 4. 三つの unit を止める

```sh
systemctl --user stop toboe.service toboe-herdr.service toboe-acp-host.service
systemctl --user is-active toboe.service toboe-herdr.service toboe-acp-host.service || true
```

成功は、3 行とも `inactive`。`is-active` は active 以外だと終了コードが 0 以外になる。`inactive` と出ていれば、その終了コードは失敗ではない。`failed` なら手順 3 の journal を見る。

ソケットが残っていたら、パスと `stat` を記録する。

- [ ] 3 つとも `inactive`
- 表示:

## 5. もう一度起動する

手順 6 以降は、動いている状態で行う。成功の条件は手順 3 と同じである（`active`、`NRestarts=0`、`listening`、ソケット `600`）。

```sh
systemctl --user start toboe-herdr.service toboe.service toboe-acp-host.service
sleep 5
systemctl --user is-active toboe-herdr.service toboe.service toboe-acp-host.service
systemctl --user show -p NRestarts -p ActiveState -p MainPID toboe.service
```

`listening` が遅れるときは、手順 3 と同じく `bind_timeout_secs` まで待つ。`NRestarts` が増えていたら、次の手順に進まない。

- [ ] 再び、`NRestarts=0` で `listening` がある
- `show` の出力:

## 6. herdr を明示的に再起動する（ソケットの権限）

これは `Requires=` の確認である。herdr の restart で toboe も起動し直す。クラッシュ後に toboe が繋ぎ直す経路は、手順 7 で見る。

```sh
stat -c '%a %n' "${XDG_RUNTIME_DIR}/toboe/herdr.sock"
systemctl --user restart toboe-herdr.service
sleep 5
systemctl --user is-active toboe-herdr.service toboe.service toboe-acp-host.service
systemctl --user show -p NRestarts -p ActiveState -p MainPID toboe.service
if [ ! -S "${XDG_RUNTIME_DIR}/toboe/herdr.sock" ]; then
  echo "ソケットがまだ無い。次の手順に進まない"
else
  stat -c '%a %U %n' \
    "${XDG_RUNTIME_DIR}/toboe" \
    "${XDG_RUNTIME_DIR}/toboe/herdr.sock"
fi
journalctl --user -u toboe.service -b --no-pager
```

成功:

- herdr と toboe が `active`。toboe の `NRestarts=0` かつ `ActiveState=active`。明示の restart でカウンタは 0 に戻る。そのあと増えていたら、次の手順に進まない
- `toboe-acp-host.service` は `active` のまま（依存が無い）
- ソケットが `600`、ディレクトリが `700`。権限の判定は、この `stat` で行う。ソケットがまだ無いときに `ExecStartPre` の検査は何もしないので、journal に拒否が無くても `600` とは限らない
- journal は、`connected to herdr` があるか、`herdr is not reachable yet; will retry on each request` のあとに `NRestarts=0` で `active` のままか、のどちらか。`received SIGTERM` は、止めた側のログである

- [ ] herdr と toboe が `active`、ACP host も `active`、toboe の `NRestarts=0`
- [ ] `stat` で `herdr.sock` が `600`
- `connected to herdr` または warn の、どちらだったか:
- `stat` の出力:

## 7. herdr を KILL する（toboe の再接続）

herdr が自分で落ち、`Restart=on-failure` で上がる経路である。明示の restart ではないので、toboe は止まらない。購読ループに再接続のログは無い。判定は、toboe の `MainPID` が変わらないことと、`toboe ctl ls` が herdr の答えを受け取ることである。

先に PID と `NRestarts` を記録する。

```sh
echo "toboe MainPID $(systemctl --user show -p MainPID --value toboe.service)"
echo "toboe NRestarts $(systemctl --user show -p NRestarts --value toboe.service)"
echo "herdr NRestarts $(systemctl --user show -p NRestarts --value toboe-herdr.service)"
systemctl --user kill -s KILL toboe-herdr.service
sleep 2
if [ "$(systemctl --user is-active toboe-herdr.service)" != active ]; then
  sleep 3
fi
systemctl --user is-active toboe-herdr.service toboe.service toboe-acp-host.service
echo "toboe MainPID $(systemctl --user show -p MainPID --value toboe.service)"
echo "toboe NRestarts $(systemctl --user show -p NRestarts --value toboe.service)"
echo "herdr NRestarts $(systemctl --user show -p NRestarts --value toboe-herdr.service)"
```

`--value` が使えない systemd では、`-p MainPID` の `MainPID=` の右の数を比べる。

成功:

- herdr が再び `active`。なっていなければ、次のコマンドに進まない
- toboe の `MainPID` が、KILL の前と同じで、0 ではない
- toboe の `NRestarts` が、KILL の前と同じ
- herdr の `NRestarts` が、KILL の前より大きい（`Restart=on-failure`）
- ACP host は `active` のまま

herdr が `active` に戻ってから、API を呼ぶ。URL と証明書は、設定の `server.listen` と、その端末の鍵に合わせる。セッションが無くても、エラー無くプロンプトに戻れば成功である（一覧の行は出ない）。herdr に届いていなければ、`toboe ctl` はエラーを出して終了する。

```sh
"${HOME}/.local/bin/toboe" ctl \
  --url '設定の server.listen' \
  --ca "${HOME}/.config/toboe/ca.crt" \
  --cert '端末の証明書' \
  --key '端末の秘密鍵' \
  ls
```

証明書が手元に無く、このコマンドを実行できないときは、再接続は未確認と書く。次の手順には進んでよいが、チェックは付けない。

- [ ] toboe の `MainPID` が変わらず、`NRestarts` も変わらない
- [ ] herdr の `NRestarts` が増え、再び `active`
- [ ] `toboe ctl ls` がエラー無く戻った
- MainPID（前 / 後）:
- NRestarts（toboe 前 / 後、herdr 前 / 後）:
- `toboe ctl ls` の結果:

## 8. tailscaled への依存が unit に無いこと

`systemctl show` の `After=` には、`basic.target` や `app.slice`、`ReadWritePaths=` から付く mount も入る。`toboe-herdr.service` だけ、にはならない。

```sh
systemctl --user cat toboe.service
systemctl --user show toboe.service -p After -p Requires -p Wants | grep -c tailscaled || true
systemctl is-active tailscaled.service || true
```

成功は、次の二つである。

- `cat` の本文に `toboe-herdr.service` があり、`tailscaled` が無い（drop-in を含む。`cat` は連結して見せる）
- `grep -c` の数が `0`。一致が無いときの終了コードは 0 以外である。表示が `0` なら失敗ではない

`tailscaled.service` は system unit なので、`is-active` に `--user` は付けない。`active` でなくても、この手順の失敗にはしない。bind の結果は手順 12 と、必要なら手順 13 で見る。

- [ ] `cat` に `tailscaled` が無く、`grep -c` が `0`
- `grep -c` の表示:
- `tailscaled.service` の状態:

## 9. Issue #25 の pane を作る

対象は、unit のソケットだけにする。`HERDR_SOCKET_PATH` を外すと、既定の `~/.config/herdr/herdr.sock` へ繋がる。

ラベルと `agent_session` を記録してから再起動まで、10 秒以上空ける。調査メモ 12.9 では、`kill -9` の場合、3 秒以内は pane が消え、6 秒後は残った。`systemctl reboot` は SIGTERM でも止まる。終了時に保存されるかは、今回の再起動で確かめる。

作業ディレクトリは、普段のリポジトリ以外にする。確認前から `~/src/toboe-verify-25` があった場合は、手順 0 の `verify_cwd=present` になっており、手順 14 では消さない。

```sh
STATE="${HOME}/.local/state/toboe-verify-run"
if [ ! -f "${STATE}/prior.env" ]; then
  echo "手順 0 の記録が無い。次の手順に進まない"
else
  . "${STATE}/prior.env"
  if [ "${verify_cwd}" = absent ]; then
    mkdir -p -m 700 "${HOME}/src/toboe-verify-25"
  fi
  export HERDR_SOCKET_PATH="${XDG_RUNTIME_DIR}/toboe/herdr.sock"
  export VERIFY_CWD="${HOME}/src/toboe-verify-25"
fi
```

pane を作る。表の列は未確認なので、判定はソケットの応答で行う。

```sh
( umask 077
python3 - << 'PY'
import json, os, socket
path = os.environ.get("HERDR_SOCKET_PATH", "")
cwd = os.environ.get("VERIFY_CWD", "")
if not path or not cwd:
    print("HERDR_SOCKET_PATH か VERIFY_CWD が無い。次の手順に進まない")
else:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(5)
    s.connect(path)
    req = {"id": "1", "method": "workspace.create", "params": {"cwd": cwd, "label": "verify-25"}}
    s.sendall((json.dumps(req) + "\n").encode())
    line = b""
    while b"\n" not in line:
        chunk = s.recv(65536)
        if not chunk:
            break
        line += chunk
    msg = json.loads(line.split(b"\n", 1)[0])
    print(json.dumps(msg, ensure_ascii=False))
    if "error" in msg:
        print("workspace.create が失敗した。次の手順に進まない")
    else:
        pane = msg["result"]["root_pane"]["pane_id"]
        dest = os.path.expanduser("~/.config/toboe/verify-25-pane")
        with open(dest, "w") as f:
            f.write(pane + "\n")
        os.chmod(dest, 0o600)
        print("pane_id", pane)
PY
)
```

成功は、`result.type` が `workspace_created` で、`pane_id` が出ることである。失敗の文が出たら、次へ進まない。

claude を `exec` で起動する。`HERDR_SOCKET_PATH` は、このシェルに残っていること。

```sh
PANE=$(cat "${HOME}/.config/toboe/verify-25-pane")
herdr pane send-text "$PANE" 'exec claude --permission-mode default'
herdr pane send-keys "$PANE" enter
```

ログインシェルの PATH は、systemd のサービスに入らないことがある。pane で `claude` が見つからなければ、ログインシェルの `command -v claude` の絶対パスで `exec` を送り直す。サービスの PATH は未確認。

一覧は、次の関数で取る。`agent_session` を含む。

```sh
python3 - << 'PY'
import json, os, socket
path = os.environ["HERDR_SOCKET_PATH"]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(5)
s.connect(path)
req = {"id": "1", "method": "pane.list", "params": {}}
s.sendall((json.dumps(req) + "\n").encode())
line = b""
while b"\n" not in line:
    chunk = s.recv(65536)
    if not chunk:
        break
    line += chunk
msg = json.loads(line.split(b"\n", 1)[0])
panes = msg.get("result", {}).get("panes", [])
for p in panes:
    keep = {k: p.get(k) for k in ("pane_id", "label", "agent", "agent_status", "restore_error", "agent_session")}
    print(json.dumps(keep, ensure_ascii=False))
PY
```

`agent` が `claude` になり、`agent_session` が null でなくなるまで、同じコマンドを繰り返す。調査メモ 12.10 では、認証済みの claude は約 5 秒で `idle` になった。`agent_session` が付くまでの上限は未確認。null のままなら、再起動しない（同じ会話かどうかが比べられない）。画面は `herdr pane read "$PANE" --source visible`。認証の画面のままなら、このアカウントでは会話の再開は未確認である。

`agent` が `claude` になってから、合言葉を送る。ファイルは作らせない。許可の画面になったら、選択肢 2 と 3 は送らない（調査メモ 12.10。権限が残る）。

```sh
herdr pane send-text "$PANE" '合言葉は verify-25-word です。ファイルは作らず、この語だけを覚えてください。'
herdr pane send-keys "$PANE" enter
```

`agent_status` が `idle` に戻ってから、ラベルを付ける。

```sh
herdr pane rename "$PANE" verify-25
```

もう一度一覧を取り、`label` が `verify-25`、`agent` が `claude`、`agent_session` が null でないことを確かめる。その JSON を、再起動後に比べるファイルへ残す。

```sh
python3 - << 'PY'
import json, os, socket
path = os.environ["HERDR_SOCKET_PATH"]
want = open(os.path.expanduser("~/.config/toboe/verify-25-pane")).read().strip()
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(5)
s.connect(path)
req = {"id": "1", "method": "pane.list", "params": {}}
s.sendall((json.dumps(req) + "\n").encode())
line = b""
while b"\n" not in line:
    chunk = s.recv(65536)
    if not chunk:
        break
    line += chunk
msg = json.loads(line.split(b"\n", 1)[0])
found = None
for p in msg.get("result", {}).get("panes", []):
    keep = {k: p.get(k) for k in ("pane_id", "label", "agent", "agent_status", "restore_error", "agent_session")}
    print(json.dumps(keep, ensure_ascii=False))
    if p.get("pane_id") == want:
        found = keep
dest = os.path.expanduser("~/.local/state/toboe-verify-run/pane-before.json")
if found is None or found.get("agent_session") is None or found.get("label") != "verify-25":
    print("label か agent_session が無い。再起動しない。次の手順に進まない")
else:
    with open(dest, "w") as f:
        json.dump(found, f, ensure_ascii=False)
        f.write("\n")
    os.chmod(dest, 0o600)
    print("記録した", dest)
PY
sleep 10
find "${HOME}/.config/herdr" \( -name session.json -o -name herdr-server.log -o -name session-snapshots \) -printf '%a %y %p\n'
```

「再起動しない」と出たら、手順 11 に進まない。

`session.json` が `~/.config/herdr` にあり、モードが `600` なら、`UMask=0077` と調査メモ 12.7 に合う。ここに無いときは、再起動しない。見つかったパスを記録する。`HERDR_SOCKET_PATH` だけを変えたときの保存場所は未確認である。

`resume_agents_on_restore = false` が `~/.config/herdr/config.toml` に無いこと。手順 0 で空にしたあと herdr が既定のままなら、このキーのファイルは無い（既定は有効）。

- [ ] 再起動前の `agent` が `claude` で、`agent_session` を `pane-before.json` に残した
- [ ] 合言葉 `verify-25-word` を送った
- [ ] `label` が `verify-25`
- [ ] 記録のあと 10 秒以上待った
- [ ] `session.json` が `600`
- pane_id:
- `agent_session`:
- `find` の出力:

## 10. 自動起動（linger）

確認前の値だけを変える。`prior.env` の `linger` が `yes` なら `enable-linger` しない。`is-enabled` が `disabled` か `not-found` のときだけ `enable` する。それ以外（`enabled`、`enabled-runtime`、`linked`、`alias` など）は `enable` せず、手で確かめるよう出す。手順 14 の `disable` と同じ条件である。

```sh
STATE="${HOME}/.local/state/toboe-verify-run"
. "${STATE}/prior.env"
case "${enabled_toboe}" in
  disabled|not-found) systemctl --user enable toboe.service ;;
  *) echo "toboe の is-enabled は確認前が ${enabled_toboe}。enable しない。手で確かめる" ;;
esac
case "${enabled_herdr}" in
  disabled|not-found) systemctl --user enable toboe-herdr.service ;;
  *) echo "herdr の is-enabled は確認前が ${enabled_herdr}。enable しない。手で確かめる" ;;
esac
case "${enabled_acp}" in
  disabled|not-found) systemctl --user enable toboe-acp-host.service ;;
  *) echo "acp の is-enabled は確認前が ${enabled_acp}。enable しない。手で確かめる" ;;
esac
if [ "${linger}" != yes ]; then
  loginctl enable-linger "$USER"
else
  echo "Linger は確認前から yes。enable-linger しない"
fi
loginctl show-user "$USER" -p Linger
systemctl --user is-enabled toboe.service toboe-herdr.service toboe-acp-host.service || true
```

成功は、`Linger=yes` であることと、`enable` した unit が `enabled` であることである。確認前から `yes` だった場合も、結果は `yes` のままである。`enable` しなかった unit は、確認前の値のままかを手で確かめる。

「手で確かめる」と出た unit があるときは、手順 11 の再起動へ進む前に、どちらかにする。

- その unit を、自分で `enabled` にする。`enabled-runtime` は再起動で消えるので、再起動のあと自動では上がらない。自分で `enabled` にした場合、手順 14 はその unit を `disable` しない。確認前の値へ戻すのも、自分で行う
- あるいは、その unit を手順 12 の自動起動の判定から外す。外した unit が `active` でなくても、手順の失敗にはしない。toboe の不具合とは分けて、外した unit の名前を記録する

- [ ] `Linger=yes`（確認前が yes なら、enable-linger は実行していない）
- [ ] `enable` は確認前が `disabled` か `not-found` の unit だけ。それ以外は手で確かめた
- [ ] 「手で確かめる」と出た unit は、再起動の前に自分で `enabled` にしたか、手順 12 の判定から外した
- 確認前の linger と、いまの `show-user`:
- 自分で `enabled` にした unit、または手順 12 から外した unit:

## 11. マシンを再起動する

```sh
systemctl reboot
```

権限で拒否されたら、そのシェルは閉じない。デスクトップの再起動でよい。どちらの方法だったかを記録する。再起動できる権限がこのアカウントにあるかは、未確認。

再起動のあと、手順 9 の pane を手で作り直さない。`herdr` を手で起動しない。

## 12. 再起動のあと

ログインしてから、先に herdr のプロセスを見る。`toboe-herdr.service` の MainPID 以外の `herdr` があれば、同じ `session.json` を二つのサーバが触っている。そのときは pane の結果を成功にしない。

```sh
echo "service MainPID $(systemctl --user show -p MainPID --value toboe-herdr.service)"
pgrep -a -u "$USER" -x herdr || true
```

プロセスがサービスのものだけなら、続けてよい。

```sh
sleep 5
systemctl --user is-active toboe-herdr.service toboe.service toboe-acp-host.service
systemctl --user show -p NRestarts -p ActiveState -p MainPID toboe.service
stat -c '%a %n' "${XDG_RUNTIME_DIR}/toboe/herdr.sock" "${XDG_RUNTIME_DIR}/toboe-acp/acp.sock"
journalctl --user -u toboe.service -b --no-pager
```

自動起動の成功は、手で `start` していないのに、手順 10 で判定に残した unit が `active` で、ソケットが `600` で、journal に `listening (mTLS required)` があることである。手順 10 で判定から外した unit は、ここには含めない。

`NRestarts` の読み方:

- `0` で `listening` がある。bind は 1 回でできているか、同じプロセスの再試行（`cannot bind yet; retrying` のあと `bound after retrying` または `listening`）でできている
- `1` 以上で、いま `ActiveState=active` かつ `listening` がある。時間切れ（`cannot bind <addr>:`）のあと `Restart=on-failure` で回復している。待ち受け自体は成功と記録し、`NRestarts` の数も残す
- `listening` が無く、`cannot bind <addr>:` がある、または `NRestarts` が増え続けている。失敗。`ip -4 addr` に、設定のアドレスがあるかを見る。`systemctl status tailscaled.service` も残す

`failed` のままとは限らない。

会話の復元。`HERDR_SOCKET_PATH` を付けて、一覧を取る。

```sh
export HERDR_SOCKET_PATH="${XDG_RUNTIME_DIR}/toboe/herdr.sock"
python3 - << 'PY'
import json, os, socket
path = os.environ["HERDR_SOCKET_PATH"]
before_path = os.path.expanduser("~/.local/state/toboe-verify-run/pane-before.json")
before = json.load(open(before_path))
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(5)
s.connect(path)
req = {"id": "1", "method": "pane.list", "params": {}}
s.sendall((json.dumps(req) + "\n").encode())
line = b""
while b"\n" not in line:
    chunk = s.recv(65536)
    if not chunk:
        break
    line += chunk
msg = json.loads(line.split(b"\n", 1)[0])
panes = msg.get("result", {}).get("panes", [])
hits = []
for p in panes:
    keep = {k: p.get(k) for k in ("pane_id", "label", "agent", "agent_status", "restore_error", "agent_session", "cwd")}
    print(json.dumps(keep, ensure_ascii=False))
    if p.get("label") == "verify-25":
        hits.append(p)
if len(hits) == 0:
    print("label verify-25 が無い")
elif len(hits) != 1:
    print("label verify-25 が %d 個ある。1 つだけであることを成功にしない" % len(hits))
else:
    hit = hits[0]
    if hit.get("agent_session") == before.get("agent_session") and hit.get("agent") == "claude" and hit.get("restore_error") is None:
        print("agent_session は再起動前と同じ")
    else:
        print("agent_session が違うか、agent が claude でないか、restore_error がある")
PY
```

Issue #25 の成功は、次が全部揃うことである。

- `label` が `verify-25` の pane が 1 つだけある。2 つ以上あるときは、最後の 1 つと比べず、成功にしない
- `agent` が `claude`、`restore_error` が null
- `agent_session` が `pane-before.json` と同じ（`kind` と `value` を含む）。同じ `claude` プロセスが居るだけでは、会話の再開とはしない
- 聞き返しで、合言葉が戻る

`agent` がすぐには付かないことがある。30 秒ほど待って、同じ一覧をもう一度取る。30 秒の根拠は調査メモ 12.10 の起動の待ちで、復元の上限としては未確認。

聞き返す。ファイルは作らせない。

```sh
PANE=$(cat "${HOME}/.config/toboe/verify-25-pane")
herdr pane send-text "$PANE" '覚えた合言葉だけを答えてください。ファイルは作らないでください。'
herdr pane send-keys "$PANE" enter
```

`idle` に戻ってから、画面を読む。

```sh
herdr pane read "$PANE" --source visible
```

画面に `verify-25-word` があること。列の並びは未確認なので、文字列で見る。無いときは、会話の中身は未確認と書く。`agent_session` が同じでも、合言葉が無ければ、チェックは付けない。

pane 自体が無いときは、`session.json` に載る前に落ちた場合と同じ結果（12.9）。`~/.config/herdr/herdr-server.log` に `persist.restore` または `parse_error` が無いかを見る。ログ行の完全な形は未確認。

再開時の引数が `claude --resume` であることは、Issue #25 の文面である。herdr 0.9.5 のバイナリには `failed to send deferred agent resume command` がある。実際の引数は未確認。

toboe の API からは、この手順でセッションを作っていない。`agent` が null、または `restore_error` がある pane を、toboe は再起動をまたぐと `lost` にする。そのログ文言は無い。

```sh
find "${HOME}/.config/herdr" \( -name session.json -o -name herdr-server.log -o -name session-snapshots \) -printf '%a %y %p\n'
```

`UMask=0077` なら、ファイルは `600`、`session-snapshots` は `700`。

- [ ] サービスの MainPID 以外の `herdr` が無い
- [ ] 手で start せずに、手順 10 で判定に残した unit が `active`、ソケットが `600`。外した unit は含めない
- [ ] `listening (mTLS required)` がある。`NRestarts` と `cannot bind` の有無を記録した
- [ ] `label` が `verify-25` の pane が 1 つだけあり、`agent` が `claude`、`restore_error` が null
- [ ] `agent_session` が再起動前と同じ
- [ ] 画面に `verify-25-word` がある
- [ ] `session.json` が `600`
- 再起動の方法:
- `NRestarts` と bind の journal:
- 再起動後の一覧と、比べた結果:
- 聞き返しの画面に合言葉があったか:

## 13. bind の再試行を、意図して通す（任意）

手順 12 で `cannot bind yet; retrying` が出ていれば、この手順は要らない。linger の user manager は起動の後半なので、その頃にはアドレスが付いていることが多い。出ていなくても、手順 12 の待ち受けが成功なら、Issue の確認としては足りる。再試行の経路だけが未確認になる。

確実に通すには、tailscale の operator 権限と、Tailscale 以外の操作経路（手元のコンソール）が要る。このマシンへ Tailscale 経由だけで入っているときは、実行しない。`tailscale down` で接続が切れ、`up` を打てなくなる。

権限が無いか、`tailscale status` が失敗するときは、再試行は未確認のままにする。`down` したあとは、journal を見る前でも `up` まで進む。

```sh
if ! tailscale status >/dev/null 2>&1; then
  echo "tailscale status が失敗した。再試行の経路は未確認。この手順はここで終わる"
else
  echo "tailnet を切る。コンソールから実行していること"
  tailscale down
  systemctl --user restart toboe.service
  sleep 8
  journalctl --user -u toboe.service -n 50 --no-pager
  tailscale up
  echo "tailscale up を実行した。数十秒待ってから、次の journal を見る"
fi
```

`up` のあと:

```sh
sleep 20
journalctl --user -u toboe.service -b --no-pager
systemctl --user show -p NRestarts -p ActiveState toboe.service
```

成功は、`down` のあとに `cannot bind yet; retrying` があり、`up` のあとに `bound after retrying` または新しい `listening (mTLS required)` があることである。`down` でもアドレスが残って、再試行の行が出なければ、未確認と書く。`tailscale up` を忘れていないこと。

- [ ] 実行した / 権限が無く未確認 / Tailscale 経由のため実行しなかった
- journal の行:
- `tailscale up` のあと、tailnet が戻ったか:

## 14. 戻す

確認前の `prior.env` に戻す。`Linger=yes` だったときは `disable-linger` しない。`is-enabled` が `disabled` か `not-found` のときだけ `disable` する。それ以外（`enabled`、`enabled-runtime`、`linked`、`alias` など）は `disable` せず、手で確かめるよう出す。確認前に `active` だった unit は `stop` しない（プロセスそのものは、確認のあいだに入れ替わっている。その旨を記録する）。

このブロックは、herdr のプロセスが無いときだけ設定ディレクトリを動かす。プロセスがあれば動かさず、終了してから同じブロックをもう一度実行する。1 回目の戻しが途中で止まって `herdr.backup-toboe-verify` が残っているときは、2 回目にその旨を出し、`~/.config/herdr` が無ければ退避を戻す。unit のファイルは、退避したコピーを重ねて戻すか、確認前に無かったものだけ消す。

```sh
STATE="${HOME}/.local/state/toboe-verify-run"
if [ ! -f "${STATE}/prior.env" ]; then
  echo "prior.env が無い。手で戻す対象を確認する。次を実行しない"
else
  . "${STATE}/prior.env"
  if [ "${active_toboe}" != active ]; then systemctl --user stop toboe.service || true; else echo "toboe は確認前から active。stop しない"; fi
  if [ "${active_herdr}" != active ]; then systemctl --user stop toboe-herdr.service || true; else echo "herdr は確認前から active。stop しない"; fi
  if [ "${active_acp}" != active ]; then systemctl --user stop toboe-acp-host.service || true; else echo "acp は確認前から active。stop しない"; fi
  case "${enabled_toboe}" in
    disabled|not-found) systemctl --user disable toboe.service || true ;;
    *) echo "toboe の is-enabled は確認前が ${enabled_toboe}。disable しない。手で確かめる" ;;
  esac
  case "${enabled_herdr}" in
    disabled|not-found) systemctl --user disable toboe-herdr.service || true ;;
    *) echo "herdr の is-enabled は確認前が ${enabled_herdr}。disable しない。手で確かめる" ;;
  esac
  case "${enabled_acp}" in
    disabled|not-found) systemctl --user disable toboe-acp-host.service || true ;;
    *) echo "acp の is-enabled は確認前が ${enabled_acp}。disable しない。手で確かめる" ;;
  esac
  rm -f "${HOME}/.config/systemd/user/toboe-herdr.service.d/verify-exec.conf"
  if [ "${dropin_dir}" = absent ]; then
    rmdir "${HOME}/.config/systemd/user/toboe-herdr.service.d" 2>/dev/null || true
  fi
  if [ -f "${STATE}/units/toboe.service" ]; then
    cp -a "${STATE}/units/toboe.service" "${HOME}/.config/systemd/user/toboe.service"
  elif [ "${unit_toboe}" = absent ]; then
    rm -f "${HOME}/.config/systemd/user/toboe.service"
  fi
  if [ -f "${STATE}/units/toboe-herdr.service" ]; then
    cp -a "${STATE}/units/toboe-herdr.service" "${HOME}/.config/systemd/user/toboe-herdr.service"
  elif [ "${unit_herdr}" = absent ]; then
    rm -f "${HOME}/.config/systemd/user/toboe-herdr.service"
  fi
  if [ -f "${STATE}/units/toboe-acp-host.service" ]; then
    cp -a "${STATE}/units/toboe-acp-host.service" "${HOME}/.config/systemd/user/toboe-acp-host.service"
  elif [ "${unit_acp}" = absent ]; then
    rm -f "${HOME}/.config/systemd/user/toboe-acp-host.service"
  fi
  systemctl --user daemon-reload || true
  if [ "${linger}" = no ]; then
    loginctl disable-linger "$USER"
  else
    echo "Linger は確認前が ${linger}。disable-linger しない"
  fi
  if pgrep -u "$USER" -x herdr >/dev/null 2>&1; then
    echo "herdr が動いている。設定ディレクトリは動かさない"
    echo "herdr を終了してから、このブロックをもう一度実行する"
    pgrep -a -u "$USER" -x herdr || true
  elif [ -e "${HOME}/.config/herdr.verify-result" ]; then
    if [ -d "${HOME}/.config/herdr.backup-toboe-verify" ]; then
      echo "退避がまだ戻っていない"
      if [ ! -e "${HOME}/.config/herdr" ]; then
        mv "${HOME}/.config/herdr.backup-toboe-verify" "${HOME}/.config/herdr"
        echo "退避を ~/.config/herdr へ戻した"
      else
        echo "~/.config/herdr がある。退避は動かさない。手で確かめる"
      fi
    else
      echo "herdr.verify-result が既にある。設定ディレクトリは動かさない"
    fi
  elif [ "${herdr_config}" = present ] && [ -d "${HOME}/.config/herdr.backup-toboe-verify" ]; then
    mv "${HOME}/.config/herdr" "${HOME}/.config/herdr.verify-result"
    mv "${HOME}/.config/herdr.backup-toboe-verify" "${HOME}/.config/herdr"
  elif [ "${herdr_config}" = absent ] && [ -d "${HOME}/.config/herdr" ]; then
    mv "${HOME}/.config/herdr" "${HOME}/.config/herdr.verify-result"
  else
    echo "herdr の退避は無い。設定ディレクトリは動かさない"
  fi
  if [ -f "${STATE}/toboe.bin" ]; then
    cp -a "${STATE}/toboe.bin" "${HOME}/.local/bin/toboe"
  elif [ "${toboe_bin}" = absent ]; then
    rm -f "${HOME}/.local/bin/toboe"
  fi
  rm -f "${HOME}/.config/toboe/verify-25-pane"
  if [ "${verify_cwd}" = absent ]; then
    rm -rf "${HOME}/src/toboe-verify-25"
  else
    echo "~/src/toboe-verify-25 は確認前からあった。消さない"
  fi
  echo "戻した。~/.config/toboe の設定と TLS は残している"
  echo "検証の herdr は ~/.config/herdr.verify-result に移した。要らなければ、中を見てから消す"
  echo "STATE は残している。結果を書き終えたら rm -rf ${STATE} してよい。もう一度このブロックを実行しても、退避が無ければ herdr のディレクトリは動かさない"
fi
```

残すものと消すもの:

| パス | 戻すときの扱い |
|------|----------------|
| `~/.config/herdr` | 確認前に有れば退避から戻す。無かった場合は、検証でできたものを `~/.config/herdr.verify-result` へ移し、元のパスには残さない |
| `~/.config/herdr.verify-result` | 検証の `session.json`（`verify-25` と claude の再開情報）が入る。残す。消すなら中を見てから |
| `~/.local/state/toboe` | 残す（検証の監査の記録が入る。確認前から使っていた DB と監査ログに混ざる） |
| `~/.local/bin/herdr` | 作っていないので、触らない |
| `~/.local/bin/toboe` | 確認前のファイルへ戻す。無かった場合は消す |
| unit 3 つと `verify-exec.conf` | 確認前のファイルへ戻すか、無かったものは消す。drop-in ディレクトリも、確認前に無ければ消す |
| `~/.config/toboe/verify-25-pane` | 消す |
| `~/.config/toboe/` の設定と TLS | 残す |
| `~/src/toboe-verify-25` | 確認前に無かったときだけ消す |
| `STATE` | 記録として残す。書き終えたら消してよい |
| linger と enable | 確認前の値に戻す。`Linger=yes` は無効にしない。`disable` は確認前が `disabled` か `not-found` のときだけ |

- [ ] 確認前の linger のままである（yes なら disable していない）
- [ ] `disable` は確認前が `disabled` か `not-found` の unit だけ。それ以外は手で確かめた。無かった unit ファイルは消した
- [ ] `~/.config/herdr` が確認前の中身に戻った。無かった場合は、検証分を `herdr.verify-result` へ移した
- [ ] `verify-25-pane` を消した。`~/.local/bin/herdr` は作っていない
- 戻したあとの `loginctl show-user "$USER" -p Linger`:
- 戻したあとの `systemctl --user is-enabled` 3 行:

## エージェントのネットワークと、実際のアダプタ（#43、#22）

[Issue #43](https://github.com/kazto/toboe/issues/43) の「エージェントごとの要件」と、[Issue #22](https://github.com/kazto/toboe/issues/22) の「実際のアダプタでの確認」を、一緒に行う手順です。所有者が、実機で、本物の認証情報を使って行います（2026-12-19、所有者の判断）。

手順 0 から 14 とは別に行います。前提は次のとおりです。

- [docs/deployment.md](deployment.md) のとおりに、`toboe-herdr.service`・`toboe.service` が動いている（ACP を確かめるときは `toboe-acp-host.service` も）
- `toboe ctl` が使える端末（クライアント証明書）がある
- コードブロックは、bash（または sh）に貼って実行する。zsh の対話シェルは、既定では `#` をコメントとして扱わない（`interactive_comments` が無効）。zsh に貼るなら、先に `setopt interactivecomments` を実行する

この節は、次の 2 つから書いています。「予想」と書いたものは、まだ実機で確かめていません。
- コード：`src/runtime/net_proxy.rs`・`src/runtime/sandbox.rs`・`src/main.rs` の `net-bridge`
- 資料：設計 5.5「ネットワークの分離（#43）」と、各ツールの公開の資料（出典は、その場所に書きます）

### 分離の中で、エージェントから見えるもの

**ネットワーク**
- ネットワークの名前空間はセッション専用です。中にあるのは `lo` だけで、外へ直接は出られません。DNS も直接は引けません
- 外への口は、`127.0.0.1:3128` の中継（`toboe net-bridge`）だけです。中継は、セッションごとの CONNECT プロキシ（toboe の中で動きます。ACP では acp-host の中）へつながります
- プロキシが通すのは `CONNECT host:port` だけです。名前解決はプロキシの側で 1 回だけ行い、解決したアドレスで判定します（IP リテラルは名前解決しません）
- プロキシが拒むもの
  - 平文の HTTP（`GET http://...` など、CONNECT 以外）：`405`
  - 25 番ポート：`403`
  - 内部のアドレス（ループバック、プライベート、リンクローカル、ユニークローカル、`100.64.0.0/10`（tailnet を含む）など）と、ホスト自身・同じリンクのアドレス：`403`
- 宛先のドメインは絞りません（[#58](https://github.com/kazto/toboe/issues/58) で扱います）

**環境変数**
- toboe が入れるプロキシの変数
  - `HTTPS_PROXY`・`https_proxy`・`HTTP_PROXY`・`http_proxy`：`http://127.0.0.1:3128`
  - `NO_PROXY`・`no_proxy`：`localhost,127.0.0.1,::1`
- そのほかに渡るのは、`PATH`・`LANG`・`LC_*`・`HOME` です。herdr の pane では `TERM` も渡ります（ACP のアダプタには、端末がないので渡しません）。あとは、プロファイルの `env`・`env_pass` だけです
- プロファイルの `env` は、プロキシの変数のあとに入ります。そのため、`HTTPS_PROXY`・`NO_PROXY` を上書きできます。上書きしても、直接は外へ出られません。N5 などで変数を変えて試すときは、このことに注意します

**ホーム**
- ホームは空の tmpfs です。`~/.gitconfig`・`~/.ssh`・`~/.npmrc`・`~/.config/gh` などは、`[sandbox].share`・`share_ro` に書かない限り見えません

### 各ツールのプロキシの扱い（公開の資料）

| ツール | 資料に書かれていること | 出典 |
|--------|------------------------|------|
| Claude Code | `https_proxy`・`HTTPS_PROXY`・`http_proxy`・`HTTP_PROXY`（この順で最初のもの）と `NO_PROXY` を見る。SOCKS は未対応 | [Claude Code: network config](https://code.claude.com/docs/en/network-config) |
| gemini・codex | プロキシの環境変数についての公式の記述は、見つかっていない（実機で確かめる） | — |
| git | `http.proxy` は「normally configured using the http_proxy, https_proxy, and all_proxy environment variables (see curl(1))」 | [git-config](https://git-scm.com/docs/git-config) |
| npm | `https-proxy` は、`HTTPS_PROXY`・`https_proxy`・`HTTP_PROXY`・`http_proxy` が設定されていれば従う。`noproxy` の既定は `NO_PROXY` の値 | [npm config](https://docs.npmjs.com/cli/v11/using-npm/config) |
| pip | 「the standard environment-variables `http_proxy`, `https_proxy` and `no_proxy`」に従う | [pip user guide](https://pip.pypa.io/en/stable/user_guide/) |
| Node.js の組み込みの `fetch` | `NODE_USE_ENV_PROXY=1` か `--use-env-proxy` のときだけ、プロキシの環境変数を使う（`fetch` では v22.21.0・v24.0.0 から） | [Node.js: Enterprise network configuration](https://nodejs.org/en/learn/http/enterprise-network-configuration) |
| MCP の TypeScript SDK（stdio のクライアント） | stdio のサーバに渡す環境は、`HOME`・`LOGNAME`・`PATH`・`SHELL`・`TERM`・`USER`（POSIX）と、MCP サーバの設定の `env` だけ。`process.env` は渡さない | [MCP TypeScript SDK `stdio.ts`](https://raw.githubusercontent.com/modelcontextprotocol/typescript-sdk/main/packages/client/src/client/stdio.ts) |

Node.js で動くツールが外へ出られないときは、回避の方法として、プロファイルの `env` に `NODE_USE_ENV_PROXY = "1"` を書きます（上の Node.js の資料）。

### エージェントの設定ディレクトリ

サンドボックスの中のホームは空なので、エージェントごとに専用のディレクトリを `[sandbox].share` に書き、プロファイルの `env` で指します（設計 5.5）。

| エージェント | 環境変数 | 注意 | 出典 |
|--------------|----------|------|------|
| claude | `CLAUDE_CONFIG_DIR` | 設定・認証・`.claude.json` の置き場所が切り替わる | 設計 5.5 |
| gemini | `GEMINI_CLI_HOME` | ユーザーの設定と保存の「root directory」。**その下に `.gemini` を作る**（例：`GEMINI_CLI_HOME=~/.local/share/toboe/agents/gemini` なら、中身は `…/gemini/.gemini/`） | [Gemini CLI configuration](https://geminicli.com/docs/reference/configuration) |
| codex | `CODEX_HOME` | 設定・認証・ログ・セッションの root（既定は `~/.codex`）。「the directory must already exist」なので、**先にディレクトリを作る** | [Codex environment variables](https://learn.chatgpt.com/docs/config-file/environment-variables) |

### 確かめること

各エージェント（claude、gemini、codex）について、次を確かめます。

| # | 項目 | 確かめ方 | 予想 |
|---|------|----------|------|
| N1 | エージェント自身の API | ログインし、短いプロンプトに答えが返る | claude は `HTTPS_PROXY` を見るので届く。gemini・codex は、見るなら届き、見ないなら名前解決か接続で失敗する |
| N2 | 認証（初回のログイン） | 専用の設定ディレクトリで、ログインの手順を終える | 下の「N2：ログイン」 |
| N3 | MCP サーバ（stdio） | 下の「N3：stdio の MCP」の 2 とおり | MCP SDK の既定では、プロキシの変数は stdio のサーバに渡らない。MCP サーバの設定の `env` に書けば渡る |
| N4 | MCP サーバ（HTTP、外） | HTTPS の URL の MCP サーバを足し、ツールを呼ぶ | 接続するのはエージェントなので、エージェントが `HTTPS_PROXY` を見るなら届く |
| N5 | MCP サーバ（HTTP、ホストの localhost） | ホストの `127.0.0.1` で待ち受ける MCP サーバを足す | **届かない**（`NO_PROXY` で分離の中の `lo` に向き、そこには何もない） |
| N6 | git の取得・push（https） | テスト用のリポジトリに、https で clone・push する | git は `https_proxy` を見るので、取得は届く。push は、認証情報がなければ認証で失敗する（下の「トークンを渡す」） |
| N7 | git の push（ssh） | `git@host:...` へ push する | **届かない**（ssh は HTTP プロキシの変数を使わない。`~/.ssh` も見えない）。下の注を参照 |
| N8 | パッケージの取得 | `npm install`・`pip install`（`uv`・`cargo` なども、使うなら）を、作業用のワークスペースの中で行う | npm と pip は、プロキシの変数に従うので届く見込み。レジストリを内部のアドレスに向けていれば `403` |
| N9 | Web 検索・Web の取得のツール | エージェントの組み込みのツールで、外のページを取る | エージェントの API の側で動くものは、N1 と同じ。エージェントの手元で取るものは、`HTTPS_PROXY` を見るかどうか次第（Node の `fetch` なら、`NODE_USE_ENV_PROXY` 次第） |
| N10 | 拒まれるべき宛先 | ホストの `127.0.0.1` のサービス、LAN・tailnet のアドレス、`http://`（平文）を取らせる | すべて届かない。`403`・`405`、または接続の失敗 |
| A1 | ACP の許可要求（#22） | `backend = "acp"` のプロファイルで、ファイルを書く指示を出す | 許可要求が問い合わせ（`toboe ctl inquiries`）として届く。届かないアダプタは、`acp_verified = true` にしない |
| A2 | ACP の取り消し（#22） | 問い合わせが出ているあいだに `toboe ctl stop` | 保留中の許可要求に `cancelled` が返り、セッションが終わる |

**N2：ログイン**

ブラウザでログインして、最後に `localhost` へ戻す形（OAuth のリダイレクト）は、届かない見込みです。リダイレクトを受けるのは、端末の外の**ブラウザ**で、ブラウザはホストの `localhost` へ戻ります。いっぽう、待ち受けているのは、**分離の中**のエージェントです。回避の方法は、次のとおりです。

- **claude**：ブラウザが戻れずにコードを表示したら、端末の `Paste code here if prompted` に貼る。CI 向けには、`claude setup-token` と `CLAUDE_CODE_OAUTH_TOKEN` がある（[Claude Code: Authentication](https://code.claude.com/docs/en/authentication)）
- **codex**：コールバックは `localhost:1455`。使えないときは、`codex login --device-auth`（デバイスコード。アカウントの設定で無効なことがある）（[Codex auth](https://learn.chatgpt.com/docs/auth)）
- **gemini**：ブラウザを開かずに URL を出す設定は、公式の設定のリファレンスでは見つかっていない（[Gemini CLI configuration](https://geminicli.com/docs/reference/configuration)）。未確認

`CLAUDE_CODE_OAUTH_TOKEN` のようなトークンを `env_pass` で渡すときは、下の「トークンを渡す」の置き場所を使います。

**N3：stdio の MCP**

MCP の TypeScript SDK の stdio のクライアントは、`process.env` を stdio のサーバに渡しません（上の表）。エージェントがこの SDK の既定のままなら、`HTTPS_PROXY` は渡りません。エージェントが自分で `process.env` を `env` に入れて渡す実装なら、受け継ぎます（エージェントごとの実装は、公開の資料では確かめられていません）。次の 2 とおりで確かめます。

1. **MCP サーバの設定の `env` に書かない場合**：外へ出る stdio の MCP サーバ（外の URL を取るものなど）を足し、ツールを呼ぶ。予想は、プロキシのログが出ずに、名前解決か接続で失敗する（受け継がない場合）
2. **書いた場合**：同じ MCP サーバの設定の `env` に、`HTTPS_PROXY = "http://127.0.0.1:3128"` と `NO_PROXY = "localhost,127.0.0.1,::1"` を書き、もう一度呼ぶ。予想は、`net proxy tunnel established` が出て、届く（その MCP サーバが `HTTPS_PROXY` を見るなら。Node なら `NODE_USE_ENV_PROXY = "1"` も要りうる）

**N7 の注**：`ProxyCommand` で CONNECT を通す形なら、22 番は拒まないので、届く見込みです。ただし、鍵を分離の中に置くことになるので、確かめるだけにします。
- `nc -X connect -x 127.0.0.1:3128 %h %p` は、OpenBSD 版の netcat の書き方です。Arch では `openbsd-netcat` が要り、GNU 版の `nc` にはありません。サンドボックスの中で使う `nc` は、ホストの `/usr` のものです
- 代わりに、`socat - PROXY:127.0.0.1:%h:%p,proxyport=3128` も使えます

### 準備：退避する

本物の認証情報とホームの設定に触るのは、次のものです。始める前に、それぞれを退避します。

1. toboe の設定（`~/.config/toboe/config.toml`）：プロファイルや `[sandbox].share` を足すため
2. エージェント専用の設定ディレクトリ（例：`~/.local/share/toboe/agents/claude`）：ログインすると、認証情報が入るため
3. `toboe.service` と `toboe-acp-host.service` の drop-in のディレクトリ：`toboe.service.d` はトークンの drop-in（`verify-net.conf`）のため、`toboe-acp-host.service.d` は `--allow`（ACP を確かめるとき）のため
4. 作業用のワークスペース：clone したリポジトリや `node_modules` が入るため。確認の前にあったかどうかだけを記録します

運用者の `~/.claude` などは、分離の中からは見えないので、この手順では変わりません。

`WS` は、プロファイルの `workspace_roots` の 1 つの下の `verify-net` に書き換えます。gemini・codex の設定ディレクトリの場所も、自分の `[sandbox].share` に合わせて読み替えます。

```sh
VSTATE="${HOME}/.local/state/toboe-verify-net"
# WS は、workspace_roots の 1 つの下に書き換える
WS="/path/to/workspace_root/verify-net"
if [ -e "${VSTATE}" ]; then
  echo "${VSTATE} が既にある。前の確認の退避が残っているかもしれない。中を見てから進む。次の手順に進まない"
elif [ -e "${HOME}/.config/systemd/user/toboe.service.d/verify-net.conf" ] \
  || [ -e "${HOME}/.config/toboe/verify-net.env" ]; then
  echo "verify-net.conf か verify-net.env が既にある。前の確認の残り。消してからやり直す。次の手順に進まない"
elif [ ! -d "$(dirname "${WS}")" ]; then
  echo "WS の親（workspace_roots）が無い。WS を書き換える。次の手順に進まない"
else
  # set -e は、if や ! の条件の中では効かない。サブシェルを単独で動かし、終了コードを見る
  ( set -e
    umask 077
    mkdir -p "${VSTATE}"
    cp -a "${HOME}/.config/toboe/config.toml" "${VSTATE}/config.toml"
    for a in claude gemini codex; do
      d="${HOME}/.local/share/toboe/agents/${a}"
      if [ -e "$d" ]; then
        tar -C "$(dirname "$d")" -cpf "${VSTATE}/agent-${a}.tar" "${a}"
        echo "agent_${a}=present" >> "${VSTATE}/prior.env"
      else
        echo "agent_${a}=absent" >> "${VSTATE}/prior.env"
      fi
    done
    for u in toboe toboe-acp-host; do
      dd="${HOME}/.config/systemd/user/${u}.service.d"
      k=$(echo "$u" | tr '-' '_')
      if [ -d "$dd" ]; then
        cp -a "$dd" "${VSTATE}/dropin-${u}"
        echo "dropin_${k}=present" >> "${VSTATE}/prior.env"
      else
        echo "dropin_${k}=absent" >> "${VSTATE}/prior.env"
      fi
    done
    if [ -e "${WS}" ]; then echo "ws=present" >> "${VSTATE}/prior.env"; else echo "ws=absent" >> "${VSTATE}/prior.env"; fi
    echo "WS='${WS}'" >> "${VSTATE}/prior.env"
  )
  rc=$?
  if [ "$rc" -ne 0 ]; then
    echo "退避に失敗した。${VSTATE} の中を見てから消し、やり直す。次の手順に進まない"
  else
    ls -l "${VSTATE}"
    cat "${VSTATE}/prior.env"
  fi
fi
```

退避に失敗したときは、途中で止まり、`present` は書きません（`set -e`）。退避には、認証情報が入ります。`VSTATE` は `0700`、中身は `0600` のまま扱い、ほかの場所へ写しません。

codex を使うなら、`CODEX_HOME` のディレクトリを、ここで作っておきます（`mkdir -m 700 ~/.local/share/toboe/agents/codex` など）。作業用のワークスペースが無ければ、`mkdir -m 700 "${WS}"` で作ります。

### トークンを渡す（N2・N6 で使うときだけ）

`env_pass` の値は、toboe のプロセスの環境から取ります（[docs/deployment.md](deployment.md) の「環境変数」）。**ACP のセッションでも、acp-host ではなく toboe が自分の環境から取り出して、ホストへ渡します**（`src/api.rs` の `create_session`。値が無い名前は、何も言わずに飛ばします）。そのため、トークンは `toboe.service` の側に置きます。acp-host の環境に置いても、アダプタには届きません。この確認では、置き場所を次の 1 つに決め、戻すときに消します。

- トークンのファイル：`~/.config/toboe/verify-net.env`（`0600`。`GH_TOKEN=...` のような行）
- それを読む drop-in：`~/.config/systemd/user/toboe.service.d/verify-net.conf`（herdr でも ACP でも、これ 1 つ）。中身は `[Service]` と `EnvironmentFile=%h/.config/toboe/verify-net.env` の 2 行だけ
- プロファイルには、`env_pass = ["GH_TOKEN"]` のように名前だけを書く

unit の `Environment=` や `systemctl --user edit` の `override.conf` には、トークンを書きません。

作り方：上の「準備：退避する」を終えてから作ります（退避のブロックは、`verify-net.conf` か `verify-net.env` が既にあると止まります）。トークンは、端末から読みます。コマンドの引数や `echo` に書くと、シェルの履歴に残ります。ファイルは `umask 077` の中で作るので、最初から `0600` です。

- `read` は `/dev/tty` から読みます。ブロックを貼ったとき、ブロックの次の行をトークンとして読まないためです
- サブシェルの先頭の `trap` で、Ctrl-C で止めても、端末のエコーが戻ります
- 空のまま Enter を押したときは、何も作りません

```sh
if [ ! -f "${HOME}/.local/state/toboe-verify-net/prior.env" ]; then
  echo "退避がまだ。先に「準備：退避する」を行う。何も作っていない"
else
  ( trap 'stty echo < /dev/tty' EXIT
    trap 'exit 130' INT TERM HUP
    umask 077
    printf 'GH_TOKEN の値（画面には出ない）: ' >&2
    stty -echo < /dev/tty
    IFS= read -r t < /dev/tty
    printf '\n' >&2
    if [ -z "$t" ]; then
      echo "空だった。何も作っていない" >&2
      exit 1
    fi
    printf 'GH_TOKEN=%s\n' "$t" > "${HOME}/.config/toboe/verify-net.env"
  ) && {
    mkdir -p "${HOME}/.config/systemd/user/toboe.service.d"
    printf '[Service]\nEnvironmentFile=%%h/.config/toboe/verify-net.env\n' \
      > "${HOME}/.config/systemd/user/toboe.service.d/verify-net.conf"
    ls -l "${HOME}/.config/toboe/verify-net.env"
  }
fi
```

作ったあとは、下の「設定を変えて、toboe を起動し直す」で、toboe を再起動します。

git の push では、トークンを `.git/config` や URL に書かずに、その場の credential helper で渡します。例：`git -c credential.helper='!f() { echo username=x-access-token; echo "password=${GH_TOKEN}"; }; f' push`。トークンは、テスト用のリポジトリだけに書ける、期限の短いものにします。

### 設定を変えて、toboe を起動し直す

プロファイルと `[sandbox]` の変更は、`SIGHUP`（`reload`）では反映されません（再読み込みは許可リストだけ）。`toboe.service` を再起動します。`[sandbox]` や acp-host の drop-in を変えたときは、acp-host も再起動します。

```sh
if ! "${HOME}/.local/bin/toboe" --config "${HOME}/.config/toboe/config.toml" --check-config; then
  echo "--check-config が失敗した。設定を直す。次の手順に進まない"
else
  systemctl --user daemon-reload
  if ! systemctl --user restart toboe.service; then
    echo "toboe.service の再起動が失敗した。journalctl --user -u toboe.service を見る。次の手順に進まない"
  fi
fi
```

toboe を再起動しても、動いているセッションのプロキシは、同じディレクトリで作り直されます（設計 5.5）。acp-host を再起動すると、ACP のセッションは失われます。

### セッションを起動する

1 回に動かすセッションは、1 つだけにします（ほかのセッションも止めておきます）。プロキシのログにはセッション ID が入らないので、時刻で突き合わせるためです。

```sh
# 始めた時刻を控える（ログの --since に使う）
date --iso-8601=seconds
toboe ctl profiles
toboe ctl start claude verify-net --name verify-net
# 上で出たセッション ID に書き換える
ID=ses_xxxxxxxx
toboe ctl screen "$ID"
```

`<workspace>`（ここでは `verify-net`）は、プロファイルの `workspace_roots` の下の相対パスです。初回は、エージェント専用の設定ディレクトリでログインが要ります（N2）。そのあと、`toboe ctl prompt "$ID" '...'` で、表の項目を 1 つずつ指示します。許可の問い合わせが出たら、`toboe ctl inquiries "$ID"` と `toboe ctl answer` で答えます。終わったら、`toboe ctl stop "$ID"` で止めます。

ACP（A1・A2）では、プロファイルを `backend = "acp"` にし、`acp_command` と同じ絶対パスを acp-host の `--allow` に足します（[docs/deployment.md](deployment.md) の ACP の節）。`acp_verified = true` は、A1 で許可要求が届くことを確かめてから書きます。それまでは、そのプロファイルは設定として読み込めません。

### ログの見方

プロキシのログは、herdr のセッションでは `toboe.service`、ACP のセッションでは `toboe-acp-host.service` の journal に出ます。サンドボックスの中の中継（`net-bridge -- <agent>`）は、エージェントの端末に出るので、ログを出しません。既定のレベル（`info`）で、下の表のログは出ます。

```sh
journalctl --user -u toboe.service --since '<控えた時刻>' -o cat | grep 'net proxy'
journalctl --user -u toboe-acp-host.service --since '<控えた時刻>' -o cat | grep 'net proxy'
```

ログに書くのは理由（`reason`）と件数だけです。宛先の名前・アドレス・セッション ID は書きません（設計 5.4 のログの方針）。ログのレベルを上げても（`TOBOE_LOG`）、宛先は出ません。どの宛先だったかは、エージェントの画面（エラーの文）と時刻で突き合わせます。

journal の実際の行では、文字列の値は引用符付きで出ます（例：`reason="smtp_port"`）。`grep` で `reason` を探すときは、`grep 'reason="smtp_port"'` のように、引用符も含めます。

| ログ | 意味 | エージェントに返るもの |
|------|------|------------------------|
| `net proxy tunnel established`（`result="connected"`） | CONNECT が通った | `200 Connection Established` |
| `net proxy rejected request`（`reason="method_not_allowed"`） | 平文の HTTP など、CONNECT 以外 | `405` |
| `net proxy rejected destination`（`reason="smtp_port"`） | 25 番ポート | `403` |
| `net proxy blocked destination`（`reason="internal_address"`、`addresses`、`blocked`） | 解決したアドレスに、内部のアドレスがある | `403` |
| `net proxy blocked destination`（`reason="local_network"`） | ホストと同じリンクのアドレス | `403` |
| `net proxy rejected request`（`reason="resolve_failed"`・`"resolve_timeout"`） | 名前を引けない | `502`・`504` |
| `net proxy upstream error`（`reason="connect_failed"`・`"connect_timeout"`） | 宛先につながらない | `502`・`504` |
| `net proxy rejected request`（`reason="eof"`・`"header_too_large"`・`"bad_request"`・`"bad_target"`） | 要求の形が正しくない（ヘッダの前に切れた、ヘッダが大きすぎる、など） | `400` |
| `net proxy rejected request`（`reason="header_timeout"`） | ヘッダが時間内に届かない | `408` |
| `net proxy rejected connection`（`reason="concurrency_limit"`） | 同時接続が 128 を超えた | `503` |
| `net proxy rejected request`（`reason="local_nets_unavailable"`） | ホストのインターフェースの一覧を、一度も取れていない | `503` |
| `net proxy could not list interfaces`（`reason="local_nets_unavailable"`） | 一覧の取り直しに失敗した。前に取れていれば、前回の一覧で続ける（拒まない） | — |

**見分け方**

- プロキシのログが出て、`403`・`405` なら：プロキシが拒んだ。表の「意味」の欄を見る
- プロキシのログが出ずに、エージェントの側で「名前を解決できない」「ネットワークに届かない」（`ENOTFOUND`・`EAI_AGAIN`・`ENETUNREACH`・`Network is unreachable` など）なら：そのツールは `HTTPS_PROXY` を見ずに、直接つなごうとした。Node のツールなら、`NODE_USE_ENV_PROXY = "1"` を試す
- `tunnel established` は出たのに失敗するなら：プロキシは通っている。TLS や認証など、宛先の側の問題

### 結果を書く表

「届いた」「拒まれた」「未確認」のどれかを書きます。拒まれたときは、ログの `reason` か、エージェントのエラーの文も書きます。

| 項目 | claude | gemini | codex |
|------|--------|--------|-------|
| 版（`--version`） | | | |
| 設定ディレクトリの環境変数 | `CLAUDE_CONFIG_DIR` | `GEMINI_CLI_HOME`（下に `.gemini`） | `CODEX_HOME`（先に作る） |
| N1 エージェントの API | | | |
| N2 初回のログイン（使った方法） | | | |
| N3 MCP（stdio）：`env` に書かない / 書いた | | | |
| N4 MCP（HTTP、外） | | | |
| N5 MCP（HTTP、ホストの localhost） | | | |
| N6 git（https）取得 / push | | | |
| N7 git（ssh）push | | | |
| N8 npm / pip | | | |
| N9 Web 検索・取得 | | | |
| N10 拒まれるべき宛先 | | | |
| A1 ACP の許可要求（ACP で動かすものだけ） | | | |
| A2 ACP の取り消し（同上） | | | |
| `NODE_USE_ENV_PROXY` が要ったか | | | |

結果は、次に書きます。

- [Issue #43](https://github.com/kazto/toboe/issues/43)：表をそのまま、コメントとして貼る。「エージェントごとの要件」の欄を、結果に合わせて閉じる
- [Issue #58](https://github.com/kazto/toboe/issues/58)：エージェントごとに必要だった宛先（ドメイン）。ログには宛先が出ないので、エージェントの資料と画面から分かった範囲で書く
- [Issue #22](https://github.com/kazto/toboe/issues/22)：A1・A2 の結果と、`acp_verified = true` にしたアダプタ
- `HTTPS_PROXY` を見ないために使えなかったツールがあれば、その名前と回避の方法を、設計 5.5 の「既知の限界」に足す（PR で）

### 確認のセッションを止める

「戻す」の前に、確認で起動したセッションを、すべて止めます。セッションが動いたまま戻すと、エージェントは、退避の前のディレクトリ（`*.verify-result` に移したもの）に、本物の認証情報を書き続けます（サンドボックスは、ディレクトリを inode で bind しているため）。

```sh
toboe ctl ls
# 確認で起動したセッションごとに:
# toboe ctl stop ses_xxxxxxxx
```

`toboe ctl ls` で、確認のセッションが `exited` か `lost` になったことを確かめてから、次へ進みます。

### 戻す

このブロックは、まず、終わっていないセッションがないことを確かめます。残っていれば、何もせずに終わります。そのときは、上の「止める」をしてから、もう一度実行します。

```sh
VSTATE="${HOME}/.local/state/toboe-verify-net"
STAMP=$(date +%Y%m%dT%H%M%S)
LIVE=$(toboe ctl --json ls | python3 -c 'import json,sys
v=json.load(sys.stdin)
print(sum(1 for x in v.get("sessions", []) if x.get("status") not in ("exited", "lost")))') || LIVE=unknown
if [ ! -f "${VSTATE}/prior.env" ]; then
  echo "${VSTATE}/prior.env が無い。手で戻す対象を確かめる。次を実行しない"
elif [ "${LIVE}" != 0 ]; then
  echo "終わっていないセッションがある（${LIVE}）。toboe ctl stop で止めてから、もう一度このブロックを実行する。何もしていない"
else
  # prior.env と eval で入る（記録が無ければ、消さない）
  st=""; ws=unknown; WS=""
  . "${VSTATE}/prior.env"
  cp -a "${VSTATE}/config.toml" "${HOME}/.config/toboe/config.toml"
  for a in claude gemini codex; do
    d="${HOME}/.local/share/toboe/agents/${a}"
    eval "st=\${agent_${a}}"
    if [ -e "$d" ]; then
      mv "$d" "${d}.verify-result-${STAMP}"
      echo "${a}：確認中のものを ${d}.verify-result-${STAMP} に移した"
    fi
    if [ "$st" = present ]; then
      if tar -C "$(dirname "$d")" -xpf "${VSTATE}/agent-${a}.tar"; then
        echo "${a}：確認前の中身に戻した"
      else
        echo "${a}：退避の展開に失敗した。${VSTATE}/agent-${a}.tar から手で戻す"
      fi
    fi
  done
  # トークンの drop-in は、先に必ず消す。退避に紛れていても、戻したあとにもう一度消す
  rm -f "${HOME}/.config/systemd/user/toboe.service.d/verify-net.conf"
  for u in toboe toboe-acp-host; do
    dd="${HOME}/.config/systemd/user/${u}.service.d"
    k=$(echo "$u" | tr '-' '_')
    eval "st=\${dropin_${k}}"
    if [ "$st" = present ]; then
      rm -rf "$dd"
      cp -a "${VSTATE}/dropin-${u}" "$dd"
    elif [ "$st" = absent ]; then
      rm -rf "$dd"
    else
      echo "${u} の drop-in の記録が無い。${dd} は動かさない。手で確かめる"
    fi
  done
  rm -f "${HOME}/.config/systemd/user/toboe.service.d/verify-net.conf"
  rm -f "${HOME}/.config/toboe/verify-net.env"
  systemctl --user daemon-reload
  if ! "${HOME}/.local/bin/toboe" --config "${HOME}/.config/toboe/config.toml" --check-config; then
    echo "--check-config が失敗した。設定を手で確かめる"
  elif ! systemctl --user restart toboe.service; then
    echo "toboe.service の再起動が失敗した。journalctl --user -u toboe.service を見る"
  fi
  if systemctl --user is-active --quiet toboe-acp-host.service; then
    if ! systemctl --user restart toboe-acp-host.service; then
      echo "toboe-acp-host.service の再起動が失敗した。journalctl --user -u toboe-acp-host.service を見る"
    fi
  fi
  for u in toboe toboe-acp-host; do
    systemctl --user show "${u}.service" -p EnvironmentFiles -p Environment
  done
  if [ "${ws}" = absent ] && [ -e "${WS}" ]; then
    echo "作業用のワークスペース ${WS} は、確認の前は無かった。中を見て（.git/config に トークンが無いか）、要らなければ消す："
    echo "  rm -rf '${WS}'"
  fi
  echo "戻した。${VSTATE} には、退避（認証情報を含む）が残っている。結果を書き終えたら、中を見てから rm -rf ${VSTATE}"
fi
```

戻したあとに、次を確かめます。

- 最後の `systemctl --user show` の出力に、`verify-net.env` も、トークンの値も無いこと
- **「--check-config が失敗した」か「再起動が失敗した」の文が出ていたら、トークンは、まだ動いている toboe のプロセスの環境にあります**（`systemctl --user show` が見ているのは unit の設定で、プロセスの環境ではありません）。原因を直して `toboe.service` を再起動できるまで、確認を終えたことにしません
- シェルの履歴（`~/.bash_history`・`~/.zsh_history` など）に、トークンを打った行が無いこと。あれば、その行を消し、トークンを取り消します
- `*.verify-result-<日時>` には、確認中にログインした認証情報が入ります。続けて使わないなら、エージェントの側でログアウト（またはトークンの取り消し）をしてから消します
- git の push に使ったトークンは、取り消します。テスト用のリポジトリとブランチも、要らなければ消します

- [ ] 退避した（`VSTATE` に `config.toml`、エージェントのディレクトリ、2 つの unit の drop-in、ワークスペースの有無）
- [ ] 結果の表を埋め、#43・#58・#22 に書いた
- [ ] 確認のセッションを、すべて止めた
- [ ] 戻した（設定、エージェントのディレクトリ、drop-in）。`verify-net.env` を消し、unit の設定にトークンが残っていないことを `systemctl --user show` で確かめた。toboe の再起動が通った
- [ ] トークンを取り消した。作業用のワークスペースを片付けた
- 確認した日時と、toboe のコミット:
