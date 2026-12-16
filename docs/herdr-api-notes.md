# herdr socket API 調査メモ

- 対象: Issue #11
- 調査日: 2026-12-16
- 対象バージョン: herdr 0.9.5（`protocol: 22`、Apache-2.0）
- 方法: 公式ドキュメント（herdr.dev/tui/docs/）の確認、`herdr api schema --json` のスキーマの読み取り、使い捨ての herdr サーバ（HOME とソケットを別にしたもの）での動作確認

herdr.dev には 2 つの製品がある。toboe が対象にするのは **Herdr TUI**（`herdr` コマンド）で、herdr-core（`hc`）は別の API を持つため対象外とする。

## 1. 設計に影響する発見

設計ドキュメントの前提と違う、または新しく分かったことを先にまとめる。

| # | 発見 | 影響する章 |
|---|------|------------|
| 1 | `agent.start` は**既存の pane の ID（`pane_id`）が必須**で、その pane はシェルのプロンプトで待っている必要がある。pane は `workspace.create` / `tab.create` / `pane.split` で先に作る | 6.1 |
| 2 | pane は最初から素のシェル。エージェントはそのシェルの中のフォアグラウンドプロセスとして動くので、**エージェントが終了するとシェルのプロンプトに戻る** | 5.5, 6.4 |
| 3 | herdr は自分でソケットを **`0600`** で作る。別ユーザーの toboe からは、そのままでは接続できない | 5.5 |
| 4 | herdr が保存するファイル（`session.json`、`session-snapshots/`、ログ）と、設定ディレクトリは `0644` / `0755` で作られる | 5.5, N3 |
| 5 | `ping` が `version` と `protocol`（整数）を返す。バージョンの確認に使える | 6（冒頭） |
| 6 | `pane.rename` で付けた `label` は、サーバを再起動しても残る | 6.3 |
| 7 | `workspace.create` / `tab.create` / `pane.split` は `cwd` と `env` を受け取る。起動前に、サーバ側で決めた環境変数を渡せる | 5.3 |
| 8 | `agent.start` は `args`（引数の配列）を受け取る | 5.3 |
| 9 | 購読したイベントは永続化されず、遅れると `events_lost` でエラーになって接続が閉じる | 8.5 |

### 発見 2 の影響（重要）

エージェントが終わった pane には、シェルが残る。そのため、`/keys` や問い合わせへの回答を送ると、**シェルへの入力になる**。設計の 5.5 には「終了後にシェルへ戻らない設定で起動する」と書いたが、herdr にはそのための設定が見つからなかった。次のように設計を変える必要がある。

- toboe は、エージェントの終了を検知したら、すぐに `pane.close` で pane を閉じる
- 検知してから閉じるまでの間に入力が届くのを防ぐため、送信の直前に `agent.get` で `agent` が空でないことを確認する
- 確認から送信までの間に終了する競合は残る。完全に防ぐには、エージェントを `sh -c 'exec <agent>'` のように、シェルを置き換える形で起動する方法を試す（未検証。`agent.start` は pane のシェルにコマンドを入力する方式なので、`exec` を前置できるかを確かめる）

### 発見 3 の影響

設計の 5.5 は「ソケットは `0660`、グループ `toboe`」としているが、herdr が `0600` で作る。次のどれかが必要になる。

- herdr の起動後に、systemd の `ExecStartPost=` などで `chmod 0660` と `chgrp` をかける。サーバを再起動するたびに必要
- toboe を `toboe-agent` と同じユーザーで動かす（5.5 のユーザー分離をやめることになるので、非推奨）
- ソケットのディレクトリの権限（`0750`）でアクセスを絞り、ソケット自体は `0666` にする。ディレクトリを通れるのが `toboe` グループだけなら、実質的には同じ効果になる（要検証）

## 2. 通信の仕様

- トランスポート: Unix ドメインソケット上の NDJSON（1 行 1 リクエスト）
- 既定のソケット: `~/.config/herdr/herdr.sock`。`HERDR_SOCKET_PATH` で上書きできる。名前付きセッションは `~/.config/herdr/sessions/<name>/herdr.sock`
- リクエスト: `{"id":"req_1","method":"ping","params":{}}`
- 成功: `{"id":"req_1","result":{"type":"pong", ...}}`
- 失敗: `{"id":"req_1","error":{"code":"not_found","message":"pane not found"}}`
- スキーマの出力: `herdr api schema --json`。**パラメータの正確な名前はこれで確認できる**（ドキュメントの文章には書かれていないものが多い）。toboe の実装では、このスキーマを使ってテストする（互換性の確認）ことを検討する
- `herdr server` で、画面なしのサーバを起動できる

## 3. バージョンの確認（Issue の項目 2）

```json
{"id":"p","method":"ping","params":{}}
{"id":"p","result":{"type":"pong","version":"0.9.5","protocol":22,"capabilities":{"live_handoff":true,"detached_server_daemon":true,"endpoint_protocol_generation":1,"surface_interest":true,"health_check":true,"ssh_agent_registration":true}}}
```

toboe は起動時に `ping` を送り、`protocol` が対応する値（初期は `22`）でなければ起動を拒否する。`version` は監査ログに記録する。

## 4. メソッドとパラメータ（Issue の項目 1）

`herdr api schema --json`（protocol 22）から読み取った内容。`*` は必須。

| toboe の操作 | メソッド | パラメータ | 結果の `type` |
|--------------|----------|------------|---------------|
| 疎通・バージョン | `ping` | なし | `pong`（`version`、`protocol`、`capabilities`） |
| pane の作成 | `workspace.create` | `label`、`cwd`、`env`（文字列のマップ）、`focus` | `workspace_created`（`root_pane` を含む） |
| 〃 | `tab.create` | `workspace_id`、`label`、`cwd`、`env`、`focus` | `tab_created` |
| 〃 | `pane.split` | `direction`*、`target_pane_id`、`workspace_id`、`cwd`、`env`、`focus`、`ratio` | `pane_info` |
| 起動 | `agent.start` | `name`*、`kind`*、`pane_id`*、`args`（配列）、`timeout_ms`（3000 超 300000 以下） | `agent_started`（`agent`、`argv`） |
| 指示 | `agent.prompt` | `target`*、`text`*、`wait`（`until`、`timeout_ms`） | `agent_prompted` |
| 状態の取得 | `agent.get` | `target`* | `agent_info` |
| 一覧 | `agent.list` | なし | `agent_list` |
| 画面の取得 | `pane.read` | `pane_id`*、`source`*、`lines`、`format`、`strip_ansi` | `pane_read`（`read.text`） |
| 〃 | `agent.read` | `target`*、`source`*、`lines`、`format`、`strip_ansi` | `pane_read` |
| キー入力 | `pane.send_keys` | `pane_id`*、`keys`*（文字列の配列） | `ok` |
| テキスト入力 | `pane.send_text` | `pane_id`*、`text`* | `ok` |
| 入力（両方） | `pane.send_input` | `pane_id`*、`text`、`keys` | `ok` |
| 名前の設定 | `pane.rename` | `pane_id`*、`label` | `pane_info` |
| 終了 | `pane.close` | `pane_id`* | `ok` |
| 状態変化の購読 | `events.subscribe` | `subscriptions`*（配列） | `subscription_started` のあと、イベントが流れる |
| 全体の状態 | `session.snapshot` | なし | `session_snapshot` |

補足：

- `source` は `visible` / `recent` / `recent_unwrapped` / `detection` のいずれか。問い合わせの画面の取得には `visible` を使う
- `agent_status` は `idle` / `working` / `blocked` / `done` / `unknown`
- `AgentInfo` の主な項目: `pane_id`、`name`、`agent`、`agent_status`、`cwd`、`foreground_cwd`、`revision`、`interactive_ready`、`launch_pending`、`state_change_seq`
- `PaneInfo` の主な項目: `pane_id`、`terminal_id`、`workspace_id`、`tab_id`、`label`、`cwd`、`agent_status`、`revision`、`restore_error`
- `agent.get` などの `target` は文字列。ドキュメントによると、エージェントの名前（`[a-z][a-z0-9_-]{0,31}`、生きているエージェントの中で一意）や pane を指せるとされるが、どの形式を受け付けるかは未確認。名前はエージェントが終了すると消える
- `agent.start` は、エージェントを検知して準備ができるまで待ってから返る（既定 30 秒）。起動中に `blocked` を検知すると `agent_not_ready` を返す
- `agent.prompt` は、すでに `blocked` なら何も送らずに `agent_blocked` を返す。`wait` つきで待っている途中のタイムアウトは「何も送られていない」ことを意味しない。リトライする前に画面を読む
- `pane_id` は `w1:p1` のように場所に基づく ID で、再利用されうる。サーバを再起動すると `terminal_id` は変わる。**toboe は `pane_id` を永続的な識別子として使わず、`label`（セッション ID）で引く**

### 状態変化のイベント

```json
{"id":"sub_1","method":"events.subscribe","params":{"subscriptions":[{"type":"pane.agent_status_changed"}]}}
```

`pane.agent_status_changed` のイベントの項目: `pane_id`*、`workspace_id`*、`agent_status`*、`agent`、`display_agent`、`state_labels`、`title`。購読できる種類は `pane.output_matched` / `pane.agent_status_changed` / `pane.scroll_changed`（ほかにワークスペースなどのイベントがある）。

- 購読の最初の応答は `subscription_started`
- 購読に指定した pane がなければ、リクエスト全体が拒否されて接続が閉じる。pane を指定せずに全体を購読すれば避けられる
- イベントは永続化されない。遅れると `events_lost` エラーで接続が閉じる。復旧は、再購読して `subscription_started` を待ち、別の接続で `session.snapshot` を取って突き合わせる。toboe の `HerdrRuntime` はこの手順を実装する（設計 6.3 の突き合わせと共通化できる）

## 5. キー名（Issue の項目 6）

`pane.send_keys` / `pane.send_input` の `keys` に書けるのは、次の形式。

- 1 文字の印字可能なキー
- `enter`、`esc`（別名 `escape`）、`tab`、`up` など
- 修飾キーつき：`ctrl+c`、`alt+x`、`shift+tab`
- ファンクションキー：`f1`
- 記号の名前：`minus`、`plus`

未対応のキーは `{"error":{"code":"invalid_key","message":"unsupported key bogus_key"}}` で拒否される（動作確認済み）。完全な一覧は公開されていない。

設計 8.6 のキー名（`Enter`、`Escape`、`Ctrl-C` など）は、herdr の表記（小文字、`ctrl+c`）に合わせて変える。toboe の API では herdr の表記をそのまま受け付け、サーバ側で検証して、`invalid_key` として返す。

## 6. pane の挙動（Issue の項目 3）

動作確認の結果（使い捨てのサーバ）：

- `workspace.create` で作った pane は、**シェルのプロンプトで待っている**
- `workspace.create` に渡した `env`（`{"FOO":"bar"}`）は、そのシェルの環境変数になった。`echo $FOO` で確認した
- エージェントが動いていない pane の `agent_status` は `unknown`

エージェントの終了後にシェルへ戻らないようにする設定は見つからなかった。対処は 1 章の「発見 2」を参照。

## 7. 名前とメタデータ、再起動後の復元（Issue の項目 4）

- `pane.rename` の `label`: **サーバの再起動後も残る**（動作確認済み。`pane_id` は同じ `w2:p1`、`terminal_id` は変わった）
- `pane.report_metadata` のトークン: ドキュメントに「サーバの再起動後は復元されない」とある（動作確認はしていない）
- エージェントの名前（`agent.start` の `name`）: エージェントの終了で消える。復元には使えない
- サーバの再起動で、プロセスは復元されない。レイアウト、cwd、フォーカスは復元される。対応するエージェント（claude、codex など）は、`resume_agents_on_restore`（既定で有効）によって、各エージェント自身の再開コマンドで会話を再開する。再開できないものは、保存したディレクトリの普通のシェルとして戻る
- マシンの再起動も、同じ保存データから復元されるので、サーバの再起動と同じ扱いになると考えられる（マシンの再起動そのものは未検証）

**結論**: toboe は、起動時に `pane.rename` で `label` にセッション ID（`ses_...`）を書き込み、再起動後は `pane.list` の `label` から結び付け直す。設計 6.3 の方針でよい。`label` が空の pane（再開に失敗してシェルに戻ったもの）は、`restore_error` も見て `lost` にする。

## 8. ディスクへの保存と権限（Issue の項目 5）

| ファイル | 内容 | 既定 | 権限（実測） |
|----------|------|------|--------------|
| `session.json` | レイアウト、エージェントのセッション参照（ID）。会話の本文は含まない | 保存する | `0644` |
| `session-snapshots/` | `session.json` の履歴（最大 48） | 保存する | `0755` |
| `session-backups/` | 読み込みに失敗したときの退避（3 件） | 保存する | 未確認 |
| `session-history.json` | **pane の画面の履歴** | **保存しない**（`[experimental] pane_history = true` で有効） | 未確認 |
| `herdr-server.log` | サーバのログ | 保存する | `0644` |
| ソケット | | | `0600` |

- N3 の観点では、`pane_history` を有効にしてはいけない（画面に出た秘密情報がディスクに残る）。toboe の導入手順に「有効にしない」と書き、起動時に `config.toml` を確認して、有効なら起動を拒否する
- 保存ファイルは `0644` だが、ディレクトリ（`toboe-agent:toboe`、`0750`）で他のユーザーから隠せる。ただしエージェントは同じユーザーなので、サンドボックス（#12）で見えなくする必要がある
- `session.json` のログや保存内容に、画面の中の秘密情報が入るかは、`pane_history` が無効の状態では「入らない」と読み取れるが、`herdr-server.log` の内容は未確認

## 9. 成熟度とバージョンの固定（Issue の項目 7）

- ライセンス: Apache-2.0
- 公式のドキュメントの最新は 0.9.5。0.5.11 から 0.9.5 まで公開されている。**1.0 未満**で、ライブハンドオーバー（`update --handoff`）とプラグイン API は実験的とされている
- ソケット API には「Protocol stability」の節があり、JSON のクライアントは未知のフィールドを無視し、未対応のメソッドを通常のエラーとして扱うことになっている
- 方針案：
  - `ping` の `protocol` が想定の値のときだけ動く（3 章）
  - 対応する herdr のバージョンを README に書き、`herdr api schema --json` の出力を CI で保存して、更新時に差分を確認する
  - デシリアライズでは、未知のフィールドを無視する（`#[serde(deny_unknown_fields)]` を使わない）

## 10. 未確認のこと

- マシンを再起動したときの復元（サーバの再起動での確認にとどまる）
- エージェント（claude など）を実際に `agent.start` で起動したときの動作。使い捨ての環境にエージェントを入れていないため、起動後の状態遷移（`blocked` への遷移と `visible` の画面の内容）は確かめていない
- `pane.report_metadata` の正しいパラメータと、トークンの寿命
- `exec` を前置して、エージェントの終了後にシェルを残さない起動ができるか（1 章の発見 2）
- `session-backups/` と `session-history.json` の権限
- `herdr-server.log` に、入力や画面の内容が出るか
- ソケットのディレクトリを `0750`、ソケットを `0666` にする方式で、別ユーザーが接続できるか

## 11. 設計ドキュメントへの反映案

別のコミットで `docs/design.md` を直す。

1. 6.1: `agent.start` の前に pane を作る手順（`workspace.create` / `pane.split`）と、`env` / `args` をサーバ側で決めることを追記する
2. 5.5 / 6.4: 「終了後にシェルへ戻らない設定」を、「終了を検知したら pane を閉じる。送信の直前に `agent` を確認する」に直す
3. 5.5: ソケットの権限を、herdr が `0600` で作ることを前提にした方法に直す
4. 6（冒頭）: `ping` の `protocol` で確認することを書く
5. 6.3: `pane.rename` の `label` にセッション ID を書き込むことを書く
6. 8.5 / 8.6: イベントの購読が失われたときの復旧手順（`events_lost` → 再購読 → `session.snapshot`）と、herdr の表記に合わせたキー名に直す
7. 11 章: 調べ終わった項目にチェックを入れ、「10. 未確認のこと」を未決事項に移す
