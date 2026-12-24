# toboe 設計ドキュメント

- ステータス: ドラフト
- 最終更新: 2026-12-16

## 1. 概要

toboe は、リモートマシン上で動く AI コーディングエージェント（Claude Code、Codex など）を HTTP 経由で操作するためのゲートウェイです。

名前は「遠吠え（tōboe）」と楽器の「oboe」にかけています。離れた場所から声で群れを動かす牧羊犬のように、遠くのエージェントたちへ合図を送ることを表しています。

前身の [agent-gateway](https://github.com/kazto/agent-gateway) を置き換えるものとして、セキュリティと設計を一から見直します。

## 2. 要件

### 2.1 機能要件

| # | 要件 | 優先度 |
|---|------|--------|
| F1 | HTTP プロトコルで通信する | 必須 |
| F2 | エージェントを起動できる | 必須 |
| F3 | エージェントに指示（プロンプト）を送れる | 必須 |
| F4 | エージェントからの問い合わせ（許可要求・質問）を受け取り、回答できる | 必須 |
| F5 | エージェントを終了できる | 必須 |
| F6 | セッションを保持できる（クライアントや gateway が切断・再起動しても作業が続く） | 推奨 |

### 2.2 非機能要件

| # | 要件 |
|---|------|
| N1 | 許可した端末以外からは通信できない（他人に通信を許さない） |
| N2 | 認証を突破されても、被害をサンドボックスの内側に閉じ込める（下記参照） |
| N3 | 秘密情報（認証情報、入力内容、画面の内容）がログや URL に残らない |
| N4 | 誰が・いつ・何をしたかを後から追え、その記録をエージェントが改ざんできない |
| N5 | gateway 自体は薄く保ち、状態の大部分を実行基盤に任せる |

N2 について：toboe の目的はコマンドを実行できるエージェントを遠隔操作することなので、認証を突破されれば、エージェント経由でコマンドを実行されることは避けられません（プロンプトでの指示、許可要求への承認、Claude Code の `!` によるシェル実行、生のキー入力など）。toboe が保証するのは次の 2 点です。

1. 起動できるのはサーバ側で定義したプロファイルだけで、起動するプログラム・引数・環境変数・権限モードをクライアントが変えられない
2. エージェントはサンドボックスの中で動き、toboe・herdr・監査ログ・許可されたワークスペース以外のファイルには触れられない

## 3. 背景：agent-gateway の問題点

agent-gateway のコードを読んで見つかった問題です。toboe ではこれらをすべて解消します。

### 3.1 セキュリティ

1. 既定で `0.0.0.0:3000` の平文 HTTP で待ち受けるため、トークンがネットワーク上で盗聴されうる
2. 自動生成したトークンを `tracing::info!` でログに出力しており、journal を読めるユーザーに漏れる
3. `?token=` による認証を受け付けるため、トークンがプロキシやアクセスログに残りうる
4. `POST /agents` で `command`・`args`・`env`・`cwd` を自由に指定できる。設定ファイルのプロファイルを素通りでき、`env` で `LD_PRELOAD` なども渡せるため、トークンの保持がそのまま任意コード実行になる
5. 単一の共有トークンしかなく、端末ごとの失効ができない
6. stdin の全履歴を保持し、WebSocket 接続時に再送するため、入力した秘密情報が残る

### 3.2 設計

1. 状態がすべてプロセス内メモリにあり、gateway の停止でエージェントも全滅する
2. 終了したセッションがマップから削除されず（`remove` が未使用）、1 セッションあたり最大 2 MiB のバッファが溜まり続ける
3. WebSocket の送信ループが `while let Ok(..) = rx.recv()` のため、`broadcast` が `Lagged` を返すと黙って配信が止まる
4. `stop` が kill の失敗を無視して `Exited` と記録する
5. 問い合わせの検出を PTY 画面のスクレイピングに頼っており、TUI の表示変更で壊れる

### 3.3 toboe での対応

| 問題 | 対応 | 参照 |
|------|------|------|
| 3.1-1 平文・全開放 | tailnet のアドレスにだけ bind し、HTTPS + mTLS を必須にする | 5.1, 5.2 |
| 3.1-2 トークンのログ出力 | トークンを持たない。秘密鍵・画面内容をログに出さない | 5.2, 5.4 |
| 3.1-3 クエリ文字列での認証 | 認証は mTLS のみ | 5.2 |
| 3.1-4 任意コマンドの指定 | プロファイルのみ起動可。env・引数・権限モードはサーバ側で固定 | 5.3 |
| 3.1-5 端末ごとに失効できない | 端末ごとの証明書と SPKI 許可リスト | 5.2 |
| 3.1-6 入力履歴の保持と再送 | 入力は保持しない。再送するのはイベント（画面）だけで、メモリ上に限る | 8.5 |
| 3.2-1 gateway 停止でエージェントが全滅 | プロセスは herdr が持つ | 4, 6.3 |
| 3.2-2 終了セッションのバッファ肥大 | 終了後のバッファ解放と保持期間を定める | 6.6 |
| 3.2-3 `Lagged` で配信が止まる | 遅れたクライアントには `reset` を送って切断し、再接続させる | 8.5 |
| 3.2-4 kill 失敗を無視 | 停止手順を段階化し、終了を確認してから `exited` にする | 6.5 |
| 3.2-5 画面スクレイピング | 状態は herdr の報告を使う。問い合わせの中身は画面を人が読む（将来 ACP） | 6.4, 7 |

## 4. アーキテクチャ

```
 ┌──────────┐   HTTPS + mTLS    ┌──────────────┐   Unix socket   ┌─────────┐    ┌──────────────┐
 │ client   │ ───────────────▶ │ toboe        │ ─────────────▶ │ herdr   │──▶ │ agents       │
 │ (CLI/UI) │   (tailnet only)  │ (gateway)    │   (NDJSON)      │ server  │    │ (bwrap)      │
 └──────────┘                   └──────────────┘                 └─────────┘    └──────────────┘
   user: -                        user: 同一の一般ユーザー           user: 同一の一般ユーザー
                                   │  認証・認可
                                   │  監査ログ
                                   │  イベント中継
                                   └─ SQLite（メタデータ）
```

- **toboe（gateway）**: 認証・認可・監査・イベント中継だけを担う。エージェントのプロセスは持たない
- **herdr（実行基盤）**: エージェントのプロセス、端末、セッションの永続化を担う
- **SQLite**: toboe のセッション ID と herdr 側の識別子の対応、作成者、監査ログを保存する

gateway がプロセスを持たないので、toboe を再起動・更新してもエージェントは動き続けます。

### 4.1 実行基盤の抽象化

将来 ACP（Agent Client Protocol）など別の実行基盤を追加できるよう、実行基盤とのやり取りを trait で抽象化します。

```rust
#[async_trait]
trait Runtime {
    async fn start(&self, spec: &AgentSpec) -> Result<RuntimeHandle>;
    async fn list(&self) -> Result<Vec<RuntimeAgent>>;          // 起動時の突き合わせ用
    async fn prompt(&self, h: &RuntimeHandle, text: &str) -> Result<()>;
    async fn answer(&self, h: &RuntimeHandle, inquiry: &Inquiry, answer: &Answer) -> Result<()>;
    async fn send_keys(&self, h: &RuntimeHandle, keys: &[Key]) -> Result<()>;
    async fn snapshot(&self, h: &RuntimeHandle) -> Result<Snapshot>;
    async fn stop(&self, h: &RuntimeHandle, mode: StopMode) -> Result<StopOutcome>;
    fn events(&self) -> BoxStream<'static, RuntimeEvent>;
}
```

- `RuntimeEvent` が運ぶ状態は toboe 独自の状態（6.2）に変換済みとし、herdr 固有の値を API に漏らさない
- `Answer` は `Keys(Vec<Key>)` と `OptionId(String)`（ACP 用）の enum とする

初期実装は `HerdrRuntime` のみとします。

## 5. セキュリティ設計

### 5.1 ネットワーク層

- Tailscale または WireGuard のインターフェースのアドレスにだけ bind する
- `0.0.0.0` / `::` への bind は設定で明示しない限り拒否する
- インターネットに直接公開しない
- 起動時に tailnet のアドレスがまだない場合がある。`toboe.service` は user unit なので、system unit の `tailscaled.service` は見えない。`After=tailscaled.service` を書いても、user manager の中の同名 unit（無い）との順序になるだけで、system の tailscaled とは並ばない。依存は書かない
- アドレスが無いあいだは、`src/bind.rs` が `server.bind_timeout_secs`（既定 60 秒）まで bind を再試行する。時間切れでプロセスが終わると、unit の `Restart=on-failure`（`RestartSec=2`）で起動し直す。1 回の試行が約 60 秒なので、既定の起動回数の上限（10 秒間に 5 回）には届きにくく、アドレスが付くまで繰り返す

### 5.2 認証（mTLS）

- 自前の CA で、端末ごとにクライアント証明書を発行する
- rustls の `WebPkiClientVerifier` で、CA に連なるクライアント証明書を必須にする
- 加えて、証明書の **SPKI（公開鍵）の SHA-256** を許可リストで照合する。証明書全体ではなく公開鍵で照合するので、同じ鍵で証明書を更新しても許可リストを変えなくてよい
- 照合は `WebPkiClientVerifier` を包む独自の `ClientCertVerifier` でハンドシェイク中に行い、許可リストにない端末は TLS の段階で拒否する。照合済みの端末名は、tokio-rustls の自前 acceptor から axum のリクエスト拡張に渡す
- **端末名は許可リスト（設定ファイルの `[[clients]] name`）から引く**。証明書の CN は使わない（CA の鍵が漏れた場合に CN を偽れるため）
- 端末をなくしたら、許可リストから外して SIGHUP を送る。toboe は再起動せずに許可リストを読み直す。すでに確立している接続（SSE を含む）も、読み直した時点で切断する
- トークン認証は持たない。URL のクエリ文字列による認証も持たない

証明書の発行・失効を楽にするため、`toboe cert` のサブコマンドを用意する。

- `toboe cert issue <端末名> --ca-cert .. --ca-key .. --out-dir ..`: 端末の鍵を作り、CA で署名する（クライアント認証用、既定 365 日）。秘密鍵は `0600` で書き、**画面には出さない**。既存のファイルは上書きしない。CA の秘密鍵は読むだけ。鍵が CA の証明書のものでない、証明書が CA でない、という場合は発行しない。`--config` を付けると、許可リストにも追記する
- `toboe cert fingerprint <証明書>`: `spki_sha256` に書く値（`openssl` で求めた値と一致）
- `toboe cert revoke <端末名> --config ..`: 許可リストから外す。最後の 1 台は外せない（設定が不正になるため）。**SIGHUP は送らない**（`systemctl reload toboe.service` を、利用者が行う。外した端末の接続は、そこで切れる）
- `toboe cert export <端末名> --cert .. --key .. --p12 ..`: 発行済みの証明書と鍵を PKCS#12 にする。ファイルは `0600`。パスワードは端末で 2 回入力するか、`--password-file` か標準入力から読む。引数と環境変数では受け取らない。`--password-file` がグループやほかの利用者にも開ける権限なら、警告する。鍵と証明書は、ファイルに書かず、パイプで `openssl` に渡す（途中で止まっても、出力先に平文の鍵が残らない）。既定の暗号化は legacy（3DES / RC2 / SHA-1）。`--aes` で AES-256-CBC + PBKDF2 + HMAC-SHA256（`openssl` の既定に頼らず、方式を明示する）。iOS の構成プロファイルそのものは作らない。実機での受け付けは未確認（#10。手順は `docs/deployment.md`）
- 設定の編集は、コメントと書式を保ち、書く前に設定として正しいか確かめ、所有者と権限を保って置き換える。重複した名前・指紋は断る
- 範囲の判断: CA の作成は、扱わない（CA の鍵は、サーバとは別の安全な場所に置くのが望ましいので、`openssl` などで作る）。CA の鍵は、暗号化していない PKCS#8 PEM（`BEGIN PRIVATE KEY`）だけ読める

スマートフォンのブラウザでクライアント証明書を扱うのは手間がかかる（iOS では構成プロファイルでのインストールが必要など）。M1 の段階で実機で検証する。運用に耐えない場合は、Tailscale の LocalAPI（`whois`）で接続元のノードを識別する方式を代替または併用として検討する。

### 5.3 認可・入力の制限

- 起動できるのは、サーバ側の設定で定義したプロファイルだけ。クライアントは任意のコマンドや引数を指定できない
- プロファイルでは、エージェントの権限モードも固定する。claude は、何も指定しないと `auto` モードで起動し、許可を求めずにファイルを作った（`docs/herdr-api-notes.md` の 12.10）。そのため、`--permission-mode default` のように**起動引数で明示する**。`--dangerously-skip-permissions` や `auto` など許可要求を省略するモードは、設定で明示しない限り使えないようにする
- 作業ディレクトリは、プロファイルごとに許可したルートの配下に限る。パスは canonicalize してから判定し、シンボリックリンクによる脱出も防ぐ。判定してから起動するまでにパスを差し替えられる問題（TOCTOU）は、サンドボックス側でワークスペースを bind mount して閉じ込めることで防ぐ
- 環境変数はクライアントから受け取らない。必要なものはプロファイルに書く
- 端末ごとに、使える操作とプロファイルを制限できる（`[[clients]]` の `role`、`allow_keys`、`profiles`）。生のキー入力（`/keys`）は最も強い操作なので、ロールとは独立した権限にする

実装の取り決め（`src/auth.rs`、`src/api.rs` の `authorize`）：

| ロール | できること |
|---|---|
| `viewer` | 読み取りだけ（プロファイル・セッションの一覧と取得、画面、イベント、問い合わせの一覧） |
| `responder` | `viewer` ＋ 問い合わせへの回答 |
| `operator`（既定） | `responder` ＋ セッションの作成・停止、プロンプトの送信 |

- `allow_keys`（既定 `false`）: `POST /v1/sessions/{id}/keys` を許す。ロールとは独立で、`allow_keys` だけでは、ほかの操作は増えない。問い合わせの回答に対する `answer_keys` の制限（6.4）は、`/keys` では迂回できるので、`/keys` を許した端末は、権限を広げるキー（claude の `2`、`3`）も送れる。乗っ取られたときの影響を考えて、必要な端末にだけ付ける
- `profiles`（省略すると、すべて）: 起動できるプロファイル。`GET /v1/profiles` にも、使えるものだけが出る。使えないプロファイルでの起動は `403 profile_not_allowed`（存在しない名前は、これまでどおり `400 unknown_profile`）。`operator` だけに指定できる
- 足りない権限は `403 forbidden`（`/keys` は `403 keys_not_allowed`）。ハンドラに届く前に断るので、副作用はない。監査ログには `denied` で残る
- **既定が変わる点**: `/keys` は、`allow_keys = true` を書いた端末だけが使える
- 権限を変えて `SIGHUP`（reload）すると、**その端末の開いている接続は切断**される（端末を外したときと同じ）。再接続すると、新しい権限になる
- 閲覧できるセッションは、端末で絞らない（どの端末も、全セッションを見られる）。端末ごとにセッションの持ち主を分ける必要が出たら、別に設計する

### 5.4 監査ログ

- 操作ごとに「時刻、端末名、操作、対象セッション、結果」を記録する
- プロンプトや回答の本文は既定では記録しない（設定で有効化できる）
- 画面のスナップショットや `output` イベントには、端末に表示された秘密情報が含まれうる。これらはメモリ上のリングバッファにだけ置き、ディスクやログには書かない
- 証明書の秘密鍵や、エージェントが扱う認証情報はログに出さない
- 監査ログは toboe のユーザーだけが書き込めるファイルに置き、エージェントからは読み書きできないようにする（5.5）

実装の取り決め（`src/audit.rs`、`src/api.rs` の `audit`）：

- 1 行 1 件の JSON（JSON Lines）を、日ごと（UTC）のファイル `<audit.dir>/audit-YYYY-MM-DD.jsonl` に追記する。ディレクトリは `0700`、ファイルは `0600`。コードの既定値は `$XDG_STATE_HOME/toboe/audit`（未設定時は `~/.local/state/toboe/audit`、`sessions.db_path` も同様に `$XDG_STATE_HOME/toboe/toboe.db` に改める）。エージェントからは `bwrap` で隠す（5.5）。ディレクトリを用意できなければ、起動しない
- 項目：`time`（RFC 3339）、`client`（許可リストの端末名）、`op`（`session.create` など）、`session`（形が正しい ID だけ）、`status`（HTTP のステータス）、`result`（`ok` / `denied`（401・403・429）/ `error`）、`detail`（プロファイル名、本文の長さ、キーの個数など。本文は含まない）、`payload`
- `payload`（プロンプトの本文、回答のキー）は、`audit.log_payloads = true` のときだけ書く。画面の内容は、どの場合も書かない
- 処理と記録は、別のタスクで最後まで行う。クライアントが切断しても、起きた操作は、必ず 1 行残る（処理が panic したときは、`status` 500 で残る）
- 認証済みの端末からの `/v1` の操作を、ミドルウェアで記録する。レート制限で断ったものも含む。`/healthz` は記録しない。mTLS で断られた接続は、端末が分からないので、ここには書かない（TLS 層のログ）
- `audit.retention_days` を過ぎた日のファイルは、起動時と、日が変わって最初の記録のときに消す（操作がない日が続くと、次の操作まで残る。誤って消すことはない）。名前が決まった形でないファイルには触れない
- すでにあるディレクトリとファイルは、`0700` / `0600` に直す（自分のものでなければ `chmod` が失敗し、起動しない）。シンボリックリンクは使わない
- SSE（`/v1/sessions/{id}/events`、`/v1/events`）は、ストリームを開いた時点で 1 件（`session.events`、`events.stream`）だけ記録する。終了は記録しない
- 書き込みに失敗しても、操作は止めない（すでに行われているため）。`tracing` にエラーを残す

### 5.5 プロセス・ファイルの権限

一般ユーザー 1 つ（運用するユーザー自身）で `toboe`・`herdr`・`toboe acp-host`・エージェントを動かす（#39。従来の `toboe` / `toboe-agent` の 2 ユーザー構成は廃止する。運用に root は不要。ただし、`bwrap` のインストールとユーザー名前空間の有効化は、初回だけ root が要る）。

| プロセス | 役割 | 持つもの（すべて同一ユーザーの所有、`0700` / `0600`） |
|----------|------|--------------------------------------------------|
| `toboe` | API サーバ（mTLS・認可・監査・状態） | 設定ファイル、TLS サーバ鍵・証明書・CA、SQLite、監査ログ |
| `herdr` | pane とセッションの管理（`UMask=0077`） | herdr の状態・ログ、herdr の Unix ソケット |
| `toboe acp-host` | ACP アダプタのホスト | ACP ホストの Unix ソケット |
| エージェント（`bwrap` 内） | コーディング作業 | 起動されたワークスペースと、明示的に共有された認証情報・ツールのみ |

#### `bwrap` による保護と既定で隠すパス

- サンドボックスの実装（#12、PR #36）を前提とし、エージェントの起動行を `exec bwrap ... -- <agent> ... || exit 1` に置き換える（`src/runtime/sandbox.rs`）。方法は bubblewrap（systemd の機能は herdr 全体にしか効かず、エージェントごとに分けられないため採らなかった）。全体を読み取り専用（`--ro-bind / /`）にし、`--unshare-pid --unshare-ipc` で他のプロセスを隔離したうえで、隠すべきディレクトリ・ホーム・`workspace_roots` を `--tmpfs` で覆い、必要な認証情報やツール（`share` / `share_ro`）と**起動するワークスペースだけ**を判定済みのパスとして bind mount で戻す（判定から bind までの短い間の差し替えは防げない）。herdr は `bwrap` 越しでもエージェントを検出する（実際の herdr でテスト済み）
- **環境変数の隔離（`--clearenv`）**: `bwrap` には `--clearenv` を付け、許可リスト（`HOME`、`PATH`、`TERM`、`LANG`、`LC_*`、およびプロファイルで明示した変数名）だけを渡す。そのまま引き継ぐと、`SSH_AUTH_SOCK`（SSH エージェントのソケット）や各種 API トークン・認証情報が環境変数の値としてエージェントに渡ってしまうためである
- **`home` は必須**: `home` は必須とし、常に実際の `$HOME`（`getpwuid` で取得したホームディレクトリ）を覆う。設定で省略した場合は `$HOME` を使い、`$HOME` と異なる値が書かれていれば起動を拒否する
- **fail-closed**: `hide` と `home` の解決で、対象が「存在しない（`NotFound`）」以外のエラー（権限不足・ループ等）になった場合は起動を拒否する（#36）
- 1 ユーザー構成では OS のユーザー分離がないため、**toboe の秘密や実行基盤のソケットをエージェントから守る役割は `bwrap` が担う**。設定の書き漏れで露出しないよう、以下は `[sandbox]` の `hide` に書かなくても**既定で隠すパス**に含める：
  - `toboe` の設定ファイル、`server.tls_key`、`server.tls_cert`、`server.client_ca`：**ファイルごとに隠す**（親ディレクトリに頼らない。なお、CA の秘密鍵は toboe の設定に出てこないため、`$HOME` の外に置かないか、明示的に `hide` に書くこと）
  - `sessions.db_path`（SQLite と `-wal` / `-shm` / `-journal`）の親ディレクトリ
  - `audit.dir`（監査ログ）のディレクトリ
  - `runtime.herdr.socket`（herdr のソケット）の親ディレクトリ
  - `runtime.acp.socket`（ACP ホストのソケット）の親ディレクトリ
  - `$XDG_RUNTIME_DIR`（`/run/user/<uid>`）：`--ro-bind / /` は読み取り専用でも Unix ドメインソケットへの `connect()` を防げない。1 ユーザー構成では `$XDG_RUNTIME_DIR/bus`（ユーザーのセッションバス）経由で `toboe`・`herdr` と同じ systemd のユーザーマネージャを操作し、サンドボックス外で任意のコマンドを起動できてしまうため、常に `--tmpfs` で覆って隠す
  - **ホームの外にある既知のソケット**: `/run/docker.sock`、`/var/run/docker.sock`、podman のソケット（`/run/podman/podman.sock` 等）、`/run/tailscale/tailscaled.sock`、`/run/dbus/system_bus_socket` も既定で隠す（システムバスを隠して困るエージェントは想定しない）
- **自動で隠すパスも重なり検査の対象にする**: 上記の自動で隠すパスも `share` / `share_ro` / `workspace_roots` との重なり検査の対象とし、重なる場合は起動を拒否する
- 起動時の権限検査（`src/perms.rs`）は、他のユーザー（同じマシン上の別アカウント等）から読み書きされないこと（自分自身の所有で `0600` / `0700`、祖先ディレクトリに group / other の書き込み権がないこと、シンボリックリンクの拒否、herdr の `pane_history = true` 拒否）の確認を維持する。2 ユーザー構成で必要だった「herdr ソケットのグループが `toboe` のグループであること」等の検査は不要になる

#### サンドボックスの必須化と ACP アダプタの保護

- **サンドボックスの必須化**: 1 ユーザー構成では `bwrap` が唯一の防御線となるため、開発・CI 環境向けの逃げ道は残さない。`[sandbox]` のない設定およびプロファイルの `sandbox = false` は例外なく拒否する。また、`toboe` は起動時に `bwrap --ro-bind / / --unshare-net true` の自己テストを行い（ネットワークの名前空間を作れない環境でも、起動しない）、失敗したら起動を拒否する（Ubuntu 24.04 などの AppArmor による非特権ユーザー名前空間の制限で動かない環境を早期に検出するため）。移行に伴い、既存のテスト用設定にも `[sandbox]` を足す必要がある
- **エージェント専用の設定ディレクトリ（信頼境界の分離）**: 運用者の `~/.claude` と `~/.claude.json` はエージェントに渡さない。toboe 専用の場所（例：`$XDG_DATA_HOME/toboe/agents/claude`）を `share` にして、`CLAUDE_CONFIG_DIR` などの環境変数（`--clearenv` の許可リストに、プロファイルで明示した環境変数として含める）で切り替える（エージェント用には初回に 1 回ログインが必要）。Claude Code の公式ドキュメントで `CLAUDE_CONFIG_DIR` により設定・認証・`.claude.json` を含むデータ保存先が既定の `~/.claude`・`~/.claude.json` から指定先へ切り替わることを確認済み。`gemini`・`codex` など他のエージェントにも同様に専用の設定ディレクトリを適用する。切り替えの環境変数は、gemini が `GEMINI_CLI_HOME`（その下に `.gemini` を作る）、codex が `CODEX_HOME`（ディレクトリを先に作っておく必要がある）（どちらも公式の資料による。実機での確認は `docs/verification.md` の「エージェントのネットワークと、実際のアダプタ」）
- **ACP のアダプタも包む**: `toboe acp-host` は設定ファイルから `[sandbox]` セクションだけを読み（全体の検証や SIGHUP の対象範囲は広げない）、`--allow` の許可リストをアダプタの実行ファイルパスに適用したうえで、`bwrap` の引数を host 自身が組み立ててアダプタ（stdio 子プロセス）を起動する（#12 の残課題）。包まなければ同一ユーザーで動くアダプタが toboe の鍵や herdr のソケットに直接触れるためである

#### ネットワークの分離（#43）

- **`--unshare-net` は常に付ける**（逃げ道も設定項目もない。`PaneLaunch`・`HostLaunch` のどちらも）。エージェントは新しいネットワーク名前空間に入り、ホストの `127.0.0.1` の待ち受け・abstract namespace の Unix ソケット・LAN・インターネットへ直接は出られない（`bwrap` が `lo` だけ上げる）。ファイルシステム上の Unix ソケットは、従来どおり自動で隠す
- **外への口は、セッションごとのプロキシだけ**: 1 セッションにつき 1 つ、toboe（ACP は host）の中で HTTP CONNECT プロキシ（`src/runtime/net_proxy.rs`）を動かす。待ち受けは Unix ソケット（`0600`）で、ディレクトリ `<net>/<ランダムな ID>/`（`0700`）に置く。`<net>` は toboe では `sessions.db_path` の親の `net/`、host ではソケットの親の `net/`（どちらも自動で隠すパスの下なので、エージェントからは見えない）。**そのセッションのディレクトリだけ**を、サンドボックスの `/tmp/.toboe-net` に `--ro-bind` する（サンドボックスの `/tmp` は tmpfs。読み取り専用でも `connect()` はできる）
- **サンドボックスの中の中継**: `bwrap` の中で、まず `toboe net-bridge --listen 127.0.0.1:3128 --socket /tmp/.toboe-net/proxy.sock -- <agent> <args>` を動かす（`toboe` の実行ファイルは、自分のパスのまま `--ro-bind` する。ホームの tmpfs で見えなくなるため）。中継は、エージェントより先に待ち受けを始め、エージェントを子として起動し、終了コードをそのまま返し、エージェントが終われば終わる（SIGTERM / SIGHUP は子へ転送、SIGINT は端末が両方へ送るので受け流す）。ネットワーク名前空間はセッション専用なので、ポートは固定（3128）でよい。`HTTPS_PROXY` / `https_proxy` / `HTTP_PROXY` / `http_proxy` は `http://127.0.0.1:3128`、`NO_PROXY` / `no_proxy` は `localhost,127.0.0.1,::1`
- **プロキシの方針**: 宛先のドメインは制限しない（2 段目の許可リストは、今は作らない）。ただし、ホスト自身・ループバック・リンクローカル・プライベート・ユニークローカルなどの内部のアドレス（名前解決の結果で判定する。接続するのは判定したアドレス）と、同じリンクのアドレス、25 番ポートは拒否する。平文の HTTP（CONNECT 以外）は拒否する。1 セッションの同時接続は 128（中継は 256）
- **ソケットのパスの長さ**: `<状態のディレクトリ>/net/<ses_ と 32 文字>/proxy.sock`（ACP では、ホストのソケットのディレクトリの下の `net/`）が、Unix ソケットのパスの上限（`sun_path`。Linux では終端の NUL を除いて 107 バイト）を超える置き場所なら、起動の前に止める（`[sessions].db_path` か `--socket` を短くする）
- **寿命**: プロキシはセッションの開始時に作り、終了（`exited`・`lost`・起動失敗・停止）で止めてソケットを消す。
  - **toboe の再起動**: サンドボックスはディレクトリの inode を bind しているので、ディレクトリを消して作り直すと、中から見えなくなる（ソケットを作り直すだけなら、中から新しいソケットにつながる。実機で確認）。そのため、セッションとディレクトリ名の対応を DB（`sessions.net_dir`、スキーマ 3）に、起動（`runtime.start`）の前に記録する。記録できなければ、セッションを起動しない（`503 storage_unavailable`。記録のないディレクトリは、次の起動で消されるため）。toboe が終わるとき、ディレクトリは消さない（ソケットだけが消える）。起動時に、終わっていない（`exited`・`lost` 以外の）セッションのディレクトリでは、同じディレクトリで `proxy.sock` を作り直し（`bind_unix`）、**対応するセッションがないディレクトリだけ**を消す。toboe を再起動しても、herdr のセッションの中から、またプロキシにつながる（テストあり）。作り直せなかったセッション（ディレクトリがない、など）は、警告を出し、外へ出られないまま続く
  - **ACP**: プロキシは host が持つので、toboe の再起動には影響されない。host を再起動すると、セッションごと失われる（7.4）ので、起動時に、残りのディレクトリをすべて消す
- **fd の見積もり**: 1 セッションの最悪は、プロキシの接続 128 × 2（クライアント側と宛先側）＋待ち受け 1 ＝ 約 257。セッション数の上限（`max_sessions`）を掛けた数が、toboe（または host）の fd の上限を超えないようにする（unit は `LimitNOFILE=65536`）
- **既知の限界**: (1) 同じ LAN の、ルータの先のアドレスは、判定できず通る（ルータの管理画面や、ほかの端末など。リンクの外は、経路表だけでは分からない）。(2) `HTTPS_PROXY` を見ないツールは、外に出られない（SSH 経由の git は使えない。HTTPS のリモートを使う。UDP・DNS の直接問い合わせ・ICMP も使えない）。(3) ドメインは制限しない。エージェントは、許されたドメインへデータを送れる（2 段目で扱う）。(4) 起動前の、`toboe` の実行ファイル：起動時に一度だけ解決して持つ（あとでパッケージの更新などで置き換えられても、同じパスの新しい実行ファイルを使う）。隠す範囲（`[sandbox].hide` や自動で隠すパス）の下にあると、中から実行できないので、起動時に、分かりやすいエラーで止める（`toboe` は `~/.local/bin` などに置く）

#### systemd の user unit と linger

- `toboe.service`・`toboe-herdr.service`・`toboe-acp-host.service` は system unit ではなく **systemd の user unit**（`~/.config/systemd/user/`）として配置し、`systemctl --user` で管理する
- ログアウト後やマシン再起動後も常駐させるため、`loginctl enable-linger <user>` を有効にする
- 2 ユーザー構成で必要だった `sysusers.d`・`tmpfiles.d`・ソケットの権限を `0660` に付け替える処理（`ExecStartPost=+`）は削除する
- **unit ごとの制限方針**:
  - `toboe.service` には `ProtectSystem=strict` や `ProtectHome=` などの強い制限を付ける
  - `toboe-herdr.service` にはエージェントの作業を壊す強い制限（`ProtectSystem=strict`、`ProtectHome=`）を付けない。エージェントの隔離は `bwrap` に任せる
  - 参考（`systemd 262`・`bwrap 0.13.1` の実機確認結果）：user unit 内で入れ子の `bwrap` を動かす場合、`RestrictSUIDSGID=yes` は衝突して失敗するため使えない。また `PrivateTmp=yes` と `/tmp` 配下の `ReadWritePaths=` も併用できない

#### 失うものと受け入れの理由

- **失うもの**: 2 ユーザー構成では「OS のファイル権限（`toboe` ユーザーのみ `0600`）」と「`bwrap`」の二重の防御だったが、1 ユーザー構成では toboe の鍵・設定・監査ログの保護が `bwrap`（マウント名前空間）だけになる。万一 `bwrap` の抜け道やカーネルのユーザー名前空間の脆弱性が突かれた場合、エージェントから同一ユーザーのファイルに触れられる（なお、エージェントの設定は専用ディレクトリに分離するため、書き込み可能な `share` 経由で運用者側の `~/.claude` 等を書き換えられる経路は生じない）
- **受け入れの理由**:
  1. 2 ユーザー構成は設置・確認に root が必須であり、ソケット権限の付け替えや setgid ディレクトリなど運用が複雑になりすぎる
  2. ここまでを守り（`bwrap` の必須化・既定パスの自動隠蔽・`--clearenv`・専用設定ディレクトリ・起動時自己テスト・ネットワークの分離）、残る境界（下の「ネットワークの分離」の既知の限界）を明確にできる
  3. 運用に root が不要で `systemctl --user` だけで完結する利点が大きい

#### 起動・入力の基本ルール

- 外部への窓口は toboe だけにする
- herdr の pane は素のシェルで、`agent.start` で起動したエージェントが終了すると、pane はシェルのプロンプトに戻る。そのまま `/keys` や問い合わせへの回答を送るとシェルへの入力になる。そのため、**エージェントは pane のシェルに `exec bwrap ... -- <agent> <args> || exit 1` と入力して起動する**。シェルが `bwrap` に置き換わるので、終了すると pane ごと閉じ、入力を受けるシェルが残らない（動作確認済み。`docs/herdr-api-notes.md` の 12 章）
  - 行の最後に `|| exit 1` を付ける。`exec` が失敗（`bwrap` が PATH にない、など）しても、対話シェルは終了せずにプロンプトへ戻り、以後の `/keys` やプロンプトが、サンドボックスの外のシェルへの入力になってしまうため。失敗したら、シェルごと終わって pane が閉じ、起動は `start_failed` になる（実際の herdr でテスト）
  - コマンドラインはサーバ側のプロファイルから決めた値だけで組み立て、シェルの引用規則に従ってエスケープする。クライアントの入力は混ぜない
  - pane が消えたら `exited` にする（6.2）。`exited` / `lost` のセッションには入力を送らない

### 5.6 リソースの制限

tailnet の中であっても、端末が乗っ取られた場合に備えて次の上限を設ける。

- リクエストボディの上限（例：プロンプトは 256 KiB まで）
- 端末ごとのレート制限
- 同時に動かせるセッション数の上限（全体とプロファイルごと）
- 端末ごとの SSE 同時接続数の上限

## 6. 実行基盤：herdr

[herdr](https://herdr.dev/) は、コーディングエージェント向けのターミナルマルチプレクサです。ローカルの Unix ソケット上で、1 行 1 リクエストの JSON（NDJSON）を受け付けます。

起動時に `ping` を送り、返ってきた `protocol`（整数。herdr 0.9.5 は `22`）が対応する値でなければ、起動を拒否する。`version` は監査ログに記録する。herdr は 1.0 未満なので、対応するバージョンを README に書き、`herdr api schema --json` の出力を CI で保存して、更新時に差分を確認する。デシリアライズでは未知のフィールドを無視する。

パラメータとレスポンスの詳細は調査メモ（`docs/herdr-api-notes.md`）にまとめている。

### 6.1 toboe の操作と herdr のメソッドの対応

| toboe の操作 | herdr のメソッド |
|--------------|-------------------|
| 起動 | `workspace.create`（または `pane.split`）で pane を作り、`pane.rename` でセッション ID を `label` に書き、`pane.send_input` で `exec <agent> <args>` を入力して起動する（`agent.start` は使わない。理由は 5.5） |
| 指示 | `agent.prompt` |
| 状態の取得 | `agent.get` / `agent.list` |
| 画面の取得 | `pane.read`（`source: visible`） |
| 問い合わせへの回答 | `pane.send_keys` |
| 状態変化の購読 | `events.subscribe`（`pane.agent_status_changed`） |
| 起動時の突き合わせ | `pane.list`（`label`）、`session.snapshot` |
| 終了 | `pane.close` |

- 起動は `exec` を入力する方式にする。herdr はエージェントを自動で検知する（`agent.start` と違い、準備ができるまで待たないので、`pane.get` を繰り返して、`agent` が検知されるのを待つ。`idle` までは待たない。エージェントによっては `unknown` のまま始まるため。時間内に検知されなければ、pane を閉じて起動の失敗にする）。名前は付かないので、必要なら `agent.rename` を使う
- `agent.start` を使う場合は、シェルのプロンプトで待っている**既存の pane**（`pane_id`）が必須だが、終了後に pane がシェルへ戻るため使わない
- 作業ディレクトリ（`cwd`）と環境変数（`env`）は pane を作るときに渡し、`agent.start` の引数（`args`）と合わせて、サーバ側のプロファイルから決める（5.3）
- `pane_id`（`w1:p1` など）は場所に基づく ID で、再利用されうる。toboe は `pane_id` を永続的な識別子として使わず、`label` に書いたセッション ID で引く

### 6.2 セッションの状態

toboe は herdr の状態をそのまま返さず、独自の状態に変換して返す。こうすることで、API が herdr に縛られず、別の実行基盤を足しても API が変わらない。

| toboe の `status` | 意味 | herdr の状態 |
|-------------------|------|--------------|
| `starting` | 起動要求を送り、herdr の応答を待っている | （応答前） |
| `working` | 作業中 | `working` |
| `idle` | 指示を待っている | `idle`、`done` |
| `blocked` | 問い合わせへの回答を待っている | `blocked` |
| `unknown` | 状態が分からない | `unknown` |
| `stopping` | 終了処理中 | （toboe が停止を開始） |
| `exited` | プロセスも pane もない | pane がなくなった |
| `lost` | SQLite にはあるが herdr に見つからない | `agent.list` にない |

`stopping` / `exited` / `lost` のセッションには、指示・回答・キー入力を受け付けない（`409 session_not_running`）。

### 6.3 セッションの永続化

- クライアントが切断しても、エージェントは herdr のバックグラウンドサーバ上で動き続ける
- toboe を再起動しても、herdr 側のエージェントは影響を受けない（ネットワークのプロキシも、同じディレクトリに作り直す。5.5）。toboe は起動時に SQLite と `agent.list` を突き合わせて状態を復元する。herdr に見つからないセッションは `lost` にする
- 起動時、`pane.rename` で pane の `label` に toboe のセッション ID を書き込んでおく（`label` はサーバの再起動後も残ることを確認済み）
- **マシンを再起動した場合、会話は再開しない。セッションを作り直す**（2026-12-22 に決定。#25）。herdr はレイアウトと `label` を復元するが、元のプロセスは戻らない。toboe は、エージェントが動いていない pane や、`restore_error` がある pane のセッションを `lost` にする。利用者は、`DELETE` で残った pane を片付けて、同じワークスペースで新しいセッションを作る。作業中のファイルは、ワークスペースに残る
- herdr は状態を数秒おき（3 秒から 6 秒の間）に保存する。サーバを `kill -9` で止めたところ、`label` を付けてから 3 秒以内だと pane ごと失われ、6 秒後なら残った（`docs/herdr-api-notes.md` の 12.9）。クラッシュや電源断では、直近の pane が失われうるので、toboe は SQLite への記録を先に書き、herdr に pane がなければ `lost` にする。実機の再起動は未検証

実装の取り決め（`src/sessions.rs`、`src/store.rs`）：

- 保存するのは、ID、名前、プロファイル、ワークスペース（相対パス）、作成者、作成日時、状態（`starting` / `active` / `stopping` / `exited` / `lost`）、停止の失敗の有無だけ。本文や画面は保存しない。herdr 側の識別子（`pane_id`）も保存しない（`label` で引くため）。ファイルは `0600`、`journal_mode=WAL`、`synchronous=FULL`
- 起動の**前**に記録を書く。書けなければ、起動しない（`503 storage_unavailable`）。起動に失敗したら、記録を消す
- toboe の再起動後は、記録を読み込むだけで、状態は決めない。最初に herdr の一覧が取れたときに、突き合わせる。herdr が答えないうちに `lost` とは決めない
  - pane が見つからない → `lost`（保存する。あとで同じ `label` が現れても戻さない）
  - pane はあるが、エージェントが動いていない、または `restore_error` がある → `lost`（マシンの再起動で、レイアウトと `label` は復元されるが、プロセスは戻らないため）
  - 保存した状態が `stopping` の pane がある → `stopping` のまま。手順は動いていないので、`DELETE` で続きができる
- `lost` は枠を占めない。`DELETE` で、残っている pane を閉じて `exited` にできる
- **限界**: 動いている toboe の目の前で pane が消えた場合は、`exited` にする（`exec` で起動しているので、エージェントが終わると pane も閉じる。herdr のクラッシュで失われた場合と、見分けられない）。`lost` になるのは、toboe の再起動をまたいだ場合だけ

### 6.4 問い合わせの扱い

herdr の `blocked` 状態で「エージェントが返答を待っている」ことは分かるが、何を聞かれているかは画面から読む必要がある。

初期実装では次のように扱う。

1. `blocked` になったら、問い合わせ（inquiry）を 1 件作り、`open` にする
2. そのときの画面スナップショットと、そのハッシュを問い合わせに添付する
3. クライアントは画面を見て回答を決め、`POST /inquiries/{iid}` でキー入力を送る

問い合わせの状態：

| 状態 | 意味 |
|------|------|
| `open` | 回答を待っている |
| `answered` | 回答を送った |
| `stale` | 回答する前に状況が変わった |

- 回答は、問い合わせが `open` の場合にだけ送る。セッションごとのロックの中で状態を確認してから `answered` に変え、キーを送る（compare-and-set）。2 台の端末から同時に回答しても、送られるのは 1 つだけで、もう一方は `409 inquiry_not_open` を受け取る
- キーを送る直前に画面を取り直し、ハッシュが添付時と違えば送らずに `stale` にする（`409 inquiry_stale`）。古い画面への回答が、別の質問への回答やプロンプトの入力にならないようにするため
- `blocked` から抜けたら、`open` の問い合わせはすべて `stale` にする
- `blocked` のまま画面が変わった（次の許可要求に移った）場合、状態変化のイベントは来ない。そのため、`blocked` の間は画面を定期的に取得し、ハッシュが変わったら今の問い合わせを `stale` にして新しい問い合わせを作る
- ハッシュを計算するとき、**行頭の `●` は空白とみなす**。Claude Code（2.1.354 で確認）は、許可を待つ間も、実行中のツールの行頭の `●` を点滅させる。そのまま比べると、同じ質問が約 3 秒ごとに別の問い合わせになり、読んでから答えると `409 inquiry_not_open` になる。無視するのはこの 1 文字だけで、コマンドや選択肢の変化は、今までどおり見分ける

動作確認の結果（claude、`--permission-mode default`）：`agent.prompt` の約 3 秒後に `blocked` になり、画面には「Do you want to proceed?」と番号つきの選択肢（`1. Yes` / `2. Yes, and always allow ...` / `3. Yes, and switch to auto mode` / `4. No`）が出る。`enter` を送ると `1. Yes` が選ばれ、約 2 秒で `idle` に戻った（12.10）。

**回答のキーで、権限を永続的に広げられる**：選択肢 2 は「そのディレクトリを今後は許可」、3 は「auto モードに切り替え」になる。クライアントが `keys: ["2"]` や `["3"]` を送ると、5.3 で固定した権限モードが崩れる。初期実装では、問い合わせへの回答で送れるキーを、プロファイルで許可したもの（例：`1`、`4`、`enter`、`esc`）に限る。許可していないキーは `403 key_not_allowed` を返す。端末ごとの権限（#23）と合わせて、細かい制御を決める。

実装の取り決め（`src/inquiries.rs`、`src/sessions.rs`）：

- 問い合わせは、メモリ上だけ。保存しない（toboe を再起動すると消えるが、`blocked` のままなら、次の確認で新しく作る）。セッションごとに、終わったものを 20 件まで覚える。セッションが終了したら、すぐに解放する。画面の内容は、イベントのバッファ（メモリ）にしか入らず、ディスクにもログにも書かない
- 検出は、状態を更新する 1 か所（`refresh`）と、背景のモニタ（1 秒おき。`blocked` のセッションだけ、画面を取り直す）。`GET .../inquiries` と回答の前にも、同じ処理を行う。`blocked` を抜けたら、`stale`（`inquiry_closed` を、状態の通知より先に出す）
- 回答（`POST .../inquiries/{iid}`）の順：キーの形の確認 → プロファイルの `answer_keys` にあるか（なければ `403 key_not_allowed`。問い合わせの状態は変えない）→ セッションごとのロックの中で、状態と画面を更新 → `open` でなければ `409 inquiry_not_open` → `answered` にする（compare-and-set）→ 送る直前に画面を取り直し、ハッシュが違えば、送らずに `stale`（`409 inquiry_stale`）→ 送る。送れなかったら、`open` に戻す
- 回答のあと 5 秒は、同じ画面から問い合わせを作り直さない（エージェントが `blocked` を抜けるまでの間に、同じ質問が重ねて作られないように）。5 秒たっても同じ画面なら、回答が効いていないので、新しく作る
- `answer_keys` の既定は `["1", "4", "enter", "esc"]`。claude の選択肢 2（今後は許可）と 3（auto モードへ）は、権限を永続的に広げるので、既定では送れない
- **穴（#23 で塞ぐ）**: `POST /v1/sessions/{id}/keys`（緊急用）は、この制限を受けない。端末が乗っ取られた場合、`/keys` で `2` や `3` を送られうる。端末ごとの権限で、`/keys` の可否を決める
- `inquiry` イベントの `data`：`session_id`、`inquiry_id`、`screen`、`screen_hash`。`inquiry_closed`：`session_id`、`inquiry_id`、`status`（`answered` / `stale`）。セッションのストリームにも、横断のストリームにも流れる

問い合わせの中身を構造化して扱いたくなったら、ACP バックエンドを追加する（7 章）。

### 6.5 停止の手順

`DELETE /v1/sessions/{id}` は次の順で停止し、各段階で終了を確認する。

1. `stopping` にする
2. エージェントに正常終了を求める（終了コマンドの入力や Ctrl-C など。プロファイルで指定する）
3. 一定時間内に終わらなければ `pane.close` で閉じる
4. pane がなくなったことを `agent.list` などで確認できたら `exited` にする
5. 確認できなければ `stopping` のまま残し、エラーを監査ログに記録してクライアントにも返す。`exited` とは記録しない

停止には時間がかかりうるので、`DELETE` は `202 Accepted` を返し、完了は `exit` イベントで通知する。

### 6.6 保持期間

- `exited` になったセッションは、イベントのリングバッファと問い合わせをすぐに解放する
- SQLite のセッションレコードは一定期間（設定、既定 30 日）残してから削除する。監査ログは別の保持期間とする

実装の取り決め（`src/store.rs`、`src/sessions.rs`）：

- 保持期間 `sessions.retention_days` の起点は、**終了した時刻**（`ended_at` 列。スキーマ 2）。`exited` になった最初の時刻のまま、保存し直しても延びない。`exited` でなくなったら消える。起動時と 1 時間おきに、期限を過ぎた `exited` の記録を、DB とメモリの両方から消す。消したセッションは `404 session_not_found`
- `lost`（行方不明）と、動いているセッションは、消さない。`lost` は回復しうる
- 移行は 1 つのトランザクションで行う。途中で失敗しても、列も `user_version` も元のままで、次の起動で、やり直せる
- スキーマ 1 のファイルは、起動時に移行する（列を足す）。すでに `exited` だったものは、**移行した時刻**から数える（終了した時刻が分からないので、長めに残る側に倒す）
- 停止の手順（`DELETE`）が `exited` と確認できたときも、問い合わせとセッションごとのロックを、その場で解放する（次に状態を取り直すのを待たない）
- 記録を消すときは、問い合わせ、ロック、イベントのバッファ（閉じた印）も忘れる
- `exited` になったら、イベントのバッファ（セッションごと）と問い合わせは、その場で解放する（6.4、8.5）。横断のバッファには、`exit` イベントまで残り、容量の上限で押し出される

## 7. ACP の実行基盤

ACP（Agent Client Protocol）は、エディタとコーディングエージェントの間をつなぐ、stdio 上の JSON-RPC プロトコルです。toboe は、herdr のほかに、ACP で動くエージェントを扱えます（#22。**偽のアダプタでの検証のみ。実際のアダプタは未検証**）。

- 指示は `session/prompt`、進捗は `session/update` で届く
- 許可要求は `session/request_permission` として選択肢付きで届くため、画面を読まずに問い合わせを扱える
- 会話の再開は、エージェントが対応していれば `session/load` で行える（未実装）

注意点：

- アダプタによって実装に差がある（7.1）
- エージェントのプロセスが toboe の子になると、toboe の再起動で失われる。そのため、`toboe acp-host` が持つ（7.3）

### 7.1 調査結果（2026-12-16）

出典は検索結果の抜粋で、仕様の本文は確認していない。実装する前に、一次資料（<https://agentclientprotocol.com>）で、そのときの版を確かめる。

- **許可要求の形**: `session/request_permission` の `params` に、`sessionId`、`toolCall`、`options`（各 `optionId`、`name`、`kind`）が入る。クライアントは `outcome`（`selected` と `optionId`、または `cancelled`）で答える。`session/cancel` を受けたら、保留中の許可要求のすべてに `cancelled` で答える義務がある。v2 では、`title`、`description`、`subject` が加わる
- **`optionId` は、エージェントが決める不透明な値**: 標準の意味を持つのは `kind`（`allow_once`、`allow_always`、`reject_once`、`reject_always`）。TypeScript SDK の例には `allow` / `deny` のような ID もある。**クライアントは、ID の文字列ではなく `kind` で選ぶ**。toboe の API は、`option_id` をそのまま受け付けたうえで、問い合わせの表示に `kind` を含める
- **許可要求を送らないアダプタがある**: Copilot CLI の `--acp` は、許可要求を送らずに自動承認する（[#845](https://github.com/github/copilot-cli/issues/845)）。1.0.81-1 で再発し、報告されている（[#4537](https://github.com/github/copilot-cli/issues/4537)）。ほかに、Qwen Code でも、承認モードを無視して自動実行するという報告がある（[#11887](https://github.com/QwenLM/qwen-code/issues/11887)）。**toboe の安全の前提（許可要求で止まる）が、アダプタ次第で崩れる**。プロファイルごとに「許可要求が来ること」を確かめる手段（起動時の確認ではなく、ツール実行を試すテスト）が要る。確かめられないアダプタは、`allow_unsafe` 相当の明示がないと使えないようにする
- **アダプタ**: Gemini CLI は ACP をネイティブに話す（フラグは版により `--experimental-acp` または `--acp`）。Claude Code と Codex は、変換するアダプタ（`@agentclientprotocol/claude-agent-acp`、`@agentclientprotocol/codex-acp` など。名前は版で変わる）が要る。名前・フラグは、実装時に確かめる
- 失敗した許可要求の応答は、Copilot CLI では、ユーザーの拒否として記録される（[#5514](https://github.com/github/copilot-cli/issues/5514)）。toboe 側の障害（再接続中など）で応答できないときは、エラーではなく `cancelled` で答える

### 7.2 `AcpRuntime` の設計（実装は 7.4。差分は 7.4 が優先）

- `Runtime` trait を、そのまま実装する。`start` はアダプタを子プロセスとして起動し（`initialize` → `session/new`、`cwd` と環境変数はプロファイルから）、`prompt` は `session/prompt`、`stop` は `session/cancel` のあとにプロセスを終える
- 状態：`working`（`session/prompt` の応答待ち）、`blocked`（許可要求が保留中）、`idle`（それ以外）。herdr のような画面の推定ではなく、**プロトコルから正確に決まる**
- 問い合わせ：許可要求を、そのまま問い合わせにする。`screen` の代わりに、`toolCall` の内容と `options` を JSON で持たせる（画面の `screen` の形は変えず、`details` を足す）。回答は `{ "option_id": ... }`。`Answer::OptionId` が、すでにある。ハッシュによる「古い問い合わせ」の検出は、許可要求の JSON-RPC の `id` で置き換える（`id` が保留中のものと違えば `inquiry_stale`）
- `screen` と `keys`：ACP には、画面がない。`screen` は、直近の出力（`session/update` のテキスト）を、メモリ上のリングバッファから返す。`keys` は、`501 not_supported`
- **`answer_keys` の制限（6.4）に当たるもの**: `allow_always` の選択肢は、権限を永続的に広げる。プロファイルで、許可する `kind`（既定は `allow_once` と `reject_once`）を決める。それ以外は、`403 option_not_allowed`

### 7.3 プロセスを生かし続ける方法

アダプタは stdio の子プロセスなので、親が死ぬと標準入出力が切れる。選択肢は 3 つあった。

1. toboe の子にする：toboe の再起動で、セッションが失われる
2. **ホストプロセスを分ける（採用）**：`toboe acp-host` が、アダプタを子として持ち、Unix ソケットで toboe とつなぐ。toboe を再起動しても、ホストとアダプタは生き続ける
3. herdr の pane の中で動かす：stdio が端末になるので、JSON-RPC に向かない（採らない）

### 7.4 実装（#22）

**構成**: `toboe`（`AcpRuntime`、`src/acp/client.rs`）→ Unix ソケット（改行区切りの JSON）→ `toboe acp-host`（`src/acp/host.rs`）→ アダプタ（stdio）。`RouterRuntime`（`src/runtime/router.rs`）が、プロファイルの `backend`（`herdr` または `acp`）で、herdr と `AcpRuntime` に振り分ける。`[runtime.acp]` がなければ、ACP は使えない（`501`）。一覧は両方に聞き、片方が応答しなければ失敗する（応答しなかった側のセッションを、終了と誤って扱わないため）。

**ホスト**:

- 起動してよい実行ファイルは、`--allow`（絶対パス）で列挙したものだけ。それ以外は、toboe の設定が誤っていても起動しない（`not_allowed`）
- ソケットは `0600`（`--mode` の既定値も `0600` に改め、group / others に権限を与える値は拒否）。デプロイでは `$XDG_RUNTIME_DIR/toboe-acp/acp.sock`（ディレクトリは `0700`）に作る（`docs/deployment.md`）
- `start`：子を起動 → `initialize`（`protocolVersion: 1`） → `session/new`（`cwd` は絶対パス、`mcpServers: []`）。各 30 秒で諦め、失敗したら子を殺して何も残さない
- 状態は、プロトコルから正確に決まる：`working`（`session/prompt` の応答待ち）、`blocked`（許可要求の待ち行列が空でない）、`idle`
- `blocked` のあいだの `prompt` は、`409 agent_blocked`
- 許可要求以外の、アダプタからのリクエスト（ファイル読み書き、端末など）は、`-32601` で断る。toboe は、`fs` と `terminal` の機能を宣言しない
- アダプタからの許可要求は、来た順に待ち行列へ入れる。問い合わせとして見せるのは、先頭の 1 つだけ。それに回答したら、次の要求が新しい問い合わせになる。待ち行列の上限は 16。超えた要求には、その要求だけ `cancelled` で答え、件数をログに出す
- 画面（`screen`）は、待ち行列の先頭の許可要求を文章にしたもの（JSON-RPC の ID、ツールの題名・種類・入力（2000 文字まで）、選択肢）。待ち行列が空なら、出力の末尾（32 KiB まで。メモリにだけ持つ）
- `stop`：`graceful` は、待ち行列のすべての許可要求に `cancelled` で答え、`session/cancel` を送り、標準入力を閉じて、終了を待つ。待っても終わらなければ `still_present`（`force` で `kill`）。ACP v1 の仕様では、`session/cancel` を送ったクライアントは、保留中の `session/request_permission` のすべてに `cancelled` で答える（MUST）。取り消しを始めたあとで届いた許可要求の扱いは、仕様に書かれていない。toboe は、待ち行列に入れずに `cancelled` で答えると決めた。ただし、`session/cancel` を送ったあとすぐに標準入力を閉じるので、そのあとにアダプタが送った許可要求には応答しない（アダプタは標準入力の EOF で終わる）。待ち行列にも入れないので、`blocked` にはならない（テストあり）。`$/cancel_request` は扱わない（仕様では、`$/` で始まる通知は受けた側が無視してよく（free to ignore）、すべてのクライアントやエージェントで実装できるとは限らない（might not be implementable）とされている）
- アダプタは `bwrap` の中で動く。`--unshare-pid` はあるが、それだけでは、アダプタが終わっても内側の `bwrap` と子孫（別セッションにしたものも含む）が残る。host の起動には `--die-with-parent` を付ける。セッションの終了と host の終了（`SIGKILL` を含む）で、子孫も終わる

**問い合わせと回答**:

- 許可要求は、問い合わせになる。待ち行列の先頭だけを見せる。画面と同じ `screen` に加えて、`options`（`id`、`name`、`kind`）を持つ。`inquiry` イベントにも入る
- 古さの検出は、画面のハッシュで行う。**JSON-RPC の ID が画面に入っているので、同じ内容の許可要求が続いても、別の問い合わせになる**。ホストは、回答のときにハッシュを照合する（`inquiry_stale`）
- 回答は `{ "option_id": "..." }`（`keys` とは、どちらか 1 つ。両方・どちらもなければ `400`）。選択肢にない ID は `400 invalid_option`
- **許可する `kind` は、プロファイルの `answer_kinds`（既定は `allow_once` と `reject_once`）**。それ以外は `403 option_not_allowed`。`allow_always` は権限を永続的に広げるため。検査は、問い合わせの状態を変える前に行う
- ACP のセッションへの `keys` と、`keys` での回答は、`501 not_supported`
- `toboe ctl answer <id> latest --option <option-id>`

**安全の前提**（7.1）：`backend = "acp"` のプロファイルは、`acp_verified = true` がないと、設定を読み込めない。そのアダプタで、許可要求が実際に届くことを確かめた、という宣言。起動するのは `acp_command`（絶対パス）で、API からは変えられない。

**制限**:

- ホストを再起動すると、セッションは失われる（`lost` ではなく、ホストの一覧から消える）。toboe の再起動では、失われない（テストあり。ネットワークのプロキシは host が持つので、これも失われない。5.5）
- 許可要求の待ち行列は 16 まで。出力はメモリだけで、ホストの再起動で消える
- `$/cancel_request` は未対応。アダプタが取り下げた要求も、問い合わせとして残る。仕様では、`$/cancel_request` を受けた側は、元の要求に応答する（結果か `-32800`。MUST）。toboe はこの通知を無視するので、人が回答するまで応答しない。回答は、その要求への JSON-RPC の応答としてアダプタに届く。アダプタが `-32800` の応答を待つ作りなら、そのあいだ止まる
- `session/load`（会話の復元）、ファイル・端末の機能、複数セッションを持つアダプタは、未対応
- **実際のアダプタ（gemini、claude、codex）では、確かめていない**。偽のアダプタ（`tests/fixtures/fake_acp_agent.py`）での検証のみ。認証情報が要るため

### 7.5 決めたこと

- アダプタは、プロファイルごとに設定する（`acp_command`）。固定しない
- プロセスの寿命は、7.3 の 2
- 画面の問い合わせと構造化した問い合わせは、同じ `inquiry` に `options` を足して両立させた

## 8. API

ベースパスは `/v1`。リクエスト・レスポンスは JSON。HTTP/1.1 と HTTP/2（ALPN の `h2`）の両方に対応する。

### 8.1 エンドポイント一覧

| メソッド | パス | 説明 |
|----------|------|------|
| `GET` | `/v1/profiles` | 使えるプロファイルの一覧 |
| `POST` | `/v1/sessions` | エージェントを起動する |
| `GET` | `/v1/sessions` | セッションの一覧 |
| `GET` | `/v1/sessions/{id}` | セッションの状態 |
| `POST` | `/v1/sessions/{id}/prompts` | 指示を送る |
| `GET` | `/v1/sessions/{id}/screen` | 現在の画面のスナップショット |
| `GET` | `/v1/sessions/{id}/events` | セッションのイベントストリーム（SSE） |
| `GET` | `/v1/events` | 全セッションを横断するイベントストリーム（SSE） |
| `GET` | `/v1/sessions/{id}/inquiries` | 未回答の問い合わせの一覧 |
| `POST` | `/v1/sessions/{id}/inquiries/{iid}` | 問い合わせに回答する |
| `POST` | `/v1/sessions/{id}/keys` | 生のキー入力を送る（緊急用） |
| `DELETE` | `/v1/sessions/{id}` | エージェントを終了する |
| `GET` | `/healthz` | ヘルスチェック（mTLS は必須のまま） |

### 8.2 起動

```http
POST /v1/sessions
Content-Type: application/json
Idempotency-Key: 6f1c2e0a-...

{
  "profile": "claude",
  "workspace": "toboe",
  "name": "refactor-auth"
}
```

- `profile`: サーバ側で定義したプロファイル名
- `workspace`: プロファイルで許可したルート配下の相対パス
- `name`: 表示用の名前（省略可）

```http
HTTP/1.1 201 Created

{
  "id": "ses_01JF...",
  "name": "refactor-auth",
  "profile": "claude",
  "workspace": "toboe",
  "status": "starting",
  "created_at": "2026-12-15T14:00:00Z",
  "created_by": "kazto-phone"
}
```

### 8.3 冪等性

モバイル回線などで再送したときに、エージェントが二重に起動したり、同じ指示が二度送られたりしないよう、`POST /v1/sessions` と `POST /v1/sessions/{id}/prompts` は `Idempotency-Key` ヘッダを受け付ける。

- 同じ端末から同じキーで届いたリクエストには、最初の結果を返す
- キーは端末ごとに一定時間（例：24 時間）保持する
- 同じキーで中身の違うリクエストが来たら `422 idempotency_key_reused` を返す

実装の取り決め（`src/idempotency.rs`、`src/api.rs` の `idempotency`）：

- キーは、印字できる ASCII の 1〜255 文字。違えば `400 invalid_idempotency_key`
- 「中身」は、メソッド、パス、ボディの SHA-256。パスにセッション ID を含むので、別のセッションへの指示は、別のリクエスト
- 最初のリクエストが処理中のときに同じ内容が来たら、`409 idempotency_key_in_progress`（二重に実行しない）。ハンドラは別のタスクで最後まで動かすので、クライアントが切断しても、副作用と結果の保存は完了する。再送は、処理中なら `409`、終わっていれば保存した結果を受け取る。タスクが panic したときだけ、キーを忘れる
- 最初の結果は、ステータスとボディを保存して、そのまま返す（`Idempotent-Replayed: true` を付ける）。保存するのは成功（`2xx`）だけ。失敗（`4xx`）は、セッションの状態で決まる一時的なもの（`starting` のセッションへの `409` など）があり、副作用の前に返るので、同じキーでやり直せる。ハンドラは動かさない
- **`5xx` は、副作用が起きたかどうかが分からないことがある**。保存しないので、同じキーで再送すると、もう一度実行される。たとえば、`POST /v1/sessions` は、エージェントを起動したあとに状態を取り直すので、そこで実行基盤が一時的に答えなければ `5xx` を返すが、セッションはすでにできている。`POST .../prompts` も、指示を書き込んだあとの応答で失敗しうる。`5xx` を受け取ったクライアントは、再送の前に `GET /v1/sessions`（または `GET /v1/sessions/{id}`）で、できているかを確かめる。確かめずに再送して、二重にならないことは、保証しない
- メモリ上にだけ保持する（24 時間、全端末で最大 10,000 件、1 台あたり最大 1,000 件）。toboe を再起動すると忘れる。保存するのは、セッションの情報などのレスポンスの本文だけで、プロンプトの本文は持たない
- レート制限と監査ログは、再生のときも通る。監査ログの `detail.replayed` が `true` になる

### 8.4 指示

```http
POST /v1/sessions/{id}/prompts
Content-Type: application/json
Idempotency-Key: 0b9d...

{ "text": "認証まわりのテストを追加して" }
```

### 8.5 イベントストリーム（SSE）

ストリーミングには WebSocket ではなく Server-Sent Events を使う。

- 素の HTTP で完結し、F1 の要件に素直に合う
- `Last-Event-ID` ヘッダで、再接続時に取りこぼしたイベントを受け取れる
- 送信方向（指示・回答）は通常の POST で足りる

HTTP/1.1 では、ブラウザが同じオリジンに張れる接続は 6 本程度に限られる。複数のセッションを見るクライアントは、`/v1/events`（横断ストリーム）を使うか、HTTP/2 で接続する。

イベントの種類：

| `event` | 内容 |
|---------|------|
| `status` | 状態の変化（6.2 の `status`） |
| `inquiry` | 問い合わせの発生（ID と画面スナップショット） |
| `inquiry_closed` | 問い合わせが `answered` / `stale` になった |
| `output` | 画面の更新（間引いて送る） |
| `exit` | エージェントの終了 |
| `reset` | 取りこぼしがあったので、状態を取り直してほしい |

`/v1/events` は `output` を送らず、`status` / `inquiry` / `inquiry_closed` / `exit` / `reset` だけを送る。各イベントの `data` に `session_id` を含める。

```
id: 01JF8Q...-42
event: inquiry
data: {"session_id":"ses_01JF...","inquiry_id":"inq_01JF...","screen":"Allow edit to src/auth.rs?\n 1. Yes\n 2. No"}
```

- イベント ID は `<起動ID>-<連番>` の形式にする。起動 ID は toboe を起動するたびに新しく作る
- イベントはセッションごとのリングバッファ（メモリ上）に保持し、`Last-Event-ID` 以降を再送する
- 次の場合は `reset` を送る
  - `Last-Event-ID` の起動 ID が今のものと違う（toboe が再起動した）
  - 指定された ID がすでにバッファから溢れている
- 送信が追いつかないクライアント（内部のチャネルが `Lagged` を返した場合）には、`reset` を送ってから接続を切る。黙って配信を止めることはしない
- herdr からのイベントは永続化されず、遅れると `events_lost` エラーで接続が閉じる。その場合、`HerdrRuntime` は再購読し、`subscription_started` を待ってから、別の接続で `session.snapshot` を取って状態を突き合わせる（6.3 の起動時の突き合わせと共通にする）。購読は pane を指定せずに全体で行う（指定した pane がないとリクエスト全体が拒否されるため）。突き合わせで取りこぼしがあった場合は、該当するセッションの SSE に `reset` を送る

実装の取り決め（`src/events.rs`、`GET /v1/sessions/{id}/events`）：

- 送る順は、`reset`（再送できないときだけ）→ `Last-Event-ID` より後のイベント → 今の状態（`status`、**ID なし**）→ 以後のイベント。今の状態は、再送の後に、ID なしで 1 回送る。クライアントが、常に最新の状態で終われるようにするため
- `reset` の `data` は `{"reason": ...}`。`server_restarted`（起動 ID が違う）、`buffer_overflow`（バッファから溢れた）、`invalid_last_event_id`、`lagged`（送信が追いつかない。送ったあとに接続を切る）。`reset` と `output` と、今の状態には ID を付けない（`Last-Event-ID` を進めないため）
- `status` は、状態（または停止の失敗の有無）が変わったときだけ出す。登録簿の更新箇所（`refresh`）の 1 か所から出すので、API の問い合わせで更新されたときも、背景のモニタ（実行基盤のイベントと、3 秒おきの確認）で更新されたときも、同じように届く。取りこぼし（`Resync`）も、モニタが状態を取り直して埋める
- `exited` になったら、`status` と `exit` を出して、そのセッションのバッファを解放し、ストリームを閉じる。終わったセッションに接続すると、今の状態（`exited`）だけを受け取って閉じる。ブラウザの `EventSource` は、閉じられると再接続するので、クライアントは `exit` を受け取ったら、自分で閉じること
- `output` は、接続ごとに、1 秒おきに画面を取り直して、**ハッシュが変わったときだけ**送る（間引き）。バッファに入れず、再送もしない。ディスクにも、ログにも書かない
- 端末ごとの同時接続数は、`limits.max_sse_per_client`。超えると `429 sse_limit`。接続が切れると、枠が戻る
- セッションごとのイベント数は `limits.event_buffer`。送信先の待ち行列の長さも、同じ値

横断のストリーム（`GET /v1/events`）の取り決め：

- `output` は送らない。`status` / `exit` / `reset`（今後 `inquiry` / `inquiry_closed`）だけ。各イベントの `data` に `session_id` を含める（`reset` は、ストリーム全体の話なので、含めない）
- ID は、セッションのストリームと同じ起動 ID と、全セッションを通した連番。横断用のバッファは、セッションごとのバッファの 4 倍の件数を持つ。`reset` の条件も同じ
- 接続したときの「今の状態」は、**終了していない**全セッション分の `status`（ID なし）。終わったセッションの `exit` は、バッファに残っている間は、再送される
- `exit` を送っても、ストリームは閉じない（セッションのストリームとは違う）
- 端末ごとの同時接続数の枠は、セッションのストリームと共有する。複数のセッションを見るクライアントは、HTTP/1.1 のブラウザの接続数の制限（8.5）を避けるため、この 1 本を使う
- ALPN で `h2` と `http/1.1` の両方に対応している（#2）。HTTP/2 での動作は、curl で確認した

### 8.6 問い合わせへの回答

```http
POST /v1/sessions/{id}/inquiries/{iid}
Content-Type: application/json

{ "keys": ["1"] }
```

```http
{ "keys": ["y", "enter"] }
```

- `keys` はキーの配列で、herdr の `pane.send_keys` の表記をそのまま使う。1 文字はそのまま、特殊キーは小文字の名前で書く（`enter`、`esc`、`tab`、`up`、`ctrl+c`、`alt+x`、`shift+tab`、`f1` など）。完全な一覧は公開されていないため、未対応のキーは herdr が返す `invalid_key` を、そのまま `400 invalid_key` として返す
- 問い合わせが `open` でなければ `409 inquiry_not_open`、画面が変わっていれば `409 inquiry_stale` を返す（6.4）
- `POST /v1/sessions/{id}/keys` も同じ `keys` の形式を使う

ACP のセッションは、`{ "option_id": "allow" }` のように、問い合わせの `options` にある ID で回答する（`keys` とは、どちらか 1 つ。7.4）。許可していない `kind` は `403 option_not_allowed`、選択肢にない ID は `400 invalid_option`、キーは `501 not_supported`。

### 8.7 エラー

```json
{ "error": { "code": "session_not_found", "message": "session not found" } }
```

エラーメッセージに内部のパスやコマンドラインを含めない。

## 9. 設定ファイル

```toml
[server]
listen = "100.64.0.10:8443"   # tailnet のアドレス
tls_cert = "/home/toboe/.config/toboe/server.crt"
tls_key = "/home/toboe/.config/toboe/server.key"
client_ca = "/home/toboe/.config/toboe/ca.crt"

[limits]
max_sessions = 8
max_prompt_bytes = 262144
event_buffer = 1000           # セッションごとに保持するイベント数

[[clients]]
name = "kazto-laptop"
spki_sha256 = "..."

[[clients]]
name = "kazto-phone"
spki_sha256 = "..."

[runtime.herdr]
socket = "/run/user/1000/toboe-herdr/herdr.sock"

# [runtime.acp]
# socket = "/run/user/1000/toboe-acp/acp.sock"

[sandbox]
# 設定・鍵・DB・監査ログ・ソケット・$XDG_RUNTIME_DIR・既知のソケットは既定で隠される
home = "/home/toboe"   # 省略時は $HOME。$HOME（getpwuid）と異なる値は拒否
# エージェント専用の設定ディレクトリ（運用者の ~/.claude 等は渡さず、CLAUDE_CONFIG_DIR 等で切り替える）
share = ["/home/toboe/.local/share/toboe/agents/claude"]
# ツールチェーン（PATH に載る mise 等）と、エージェント専用の GitHub の設定（install.sh --setup-github）は読み取り専用で戻す。
# 運用者の ~/.gitconfig や ~/.git-credentials は渡さない
share_ro = [
  "/home/toboe/.local/share/mise",
  "/home/toboe/.local/share/toboe/agents/github",
]

[audit]
log_payloads = false
retention_days = 365
# dir = "/home/toboe/.local/state/toboe/audit"   # 既定は $XDG_STATE_HOME/toboe/audit

[sessions]
retention_days = 30
# db_path = "/home/toboe/.local/state/toboe/toboe.db"   # 既定は $XDG_STATE_HOME/toboe/toboe.db

[profiles.claude]
agent = "claude"
workspace_roots = ["/home/toboe/src"]
permission_mode = "default"   # 許可要求を省略するモードは allow_unsafe = true のときだけ
stop_keys = ["ctrl+c", "ctrl+c"]
stop_grace_secs = 10            # 正常終了を求めてから pane を閉じるまで（既定 10、1〜300）

[profiles.codex]
agent = "codex"
workspace_roots = ["/home/toboe/src"]
```

パスはすべて絶対パスで書く。`~` はどのユーザーのホームか紛らわしいため使わない。

## 10. 技術スタック（案）

- 言語: Rust
- HTTP: axum（HTTP/1.1 と HTTP/2）
- TLS: rustls、tokio-rustls（`WebPkiClientVerifier` を包む独自の verifier）
- 永続化: SQLite（sqlx または rusqlite）
- 実行基盤: herdr（Unix ソケット、NDJSON）
- サンドボックス: bubblewrap または systemd のサンドボックス機能

## 10.5 クライアント（`toboe ctl`）

クライアントの形（#21）：

- **CLI を、toboe 自身に同梱する**: `toboe ctl [--url ..] [--cert ..] [--key ..] [--ca ..] <command>`（環境変数 `TOBOE_URL`、`TOBOE_CERT`、`TOBOE_KEY`、`TOBOE_CA` も使える）。4 つを 1 つの文字列にした `TOBOE_CLIENT`（`toboe cert bundle` で作る。`toboe1_` + base64url の JSON。暗号化はしない。個別の指定が優先）も使える。`ps` に出るので、引数では受け取らない。HTTPS + mTLS で API を呼ぶ。サーバの証明書は、`--ca` で与えた CA で検証する。`http://` は断る
- コマンド：`profiles`、`ls`、`start <profile> <workspace> [--name]`、`show`、`prompt <id> <text|->`、`screen`、`inquiries`、`answer <id> <inquiry-id|latest> <key>...|--option <id>`、`keys`、`stop`、`events [<id>]`。`--json` で、応答をそのまま出す
- `start` と `prompt` には、操作ごとに新しい `Idempotency-Key` を付ける（8.3）。再送しても、二重に実行されない
- `events` は、切れたら、最後の ID（`Last-Event-ID`）から、つなぎ直す（`--no-reconnect` で止める）。1 つのセッションを見ているときは、`exit` で終わる。`inquiry` イベントが来たら、`toboe ctl answer <id> latest 1` のように答える
- 画面・問い合わせ・イベントの内容は、標準出力に出すだけで、ファイルにもログにも書かない。秘密鍵は、読むだけ
- **スマートフォン向け UI は、作らない**（今は）。ブラウザでのクライアント証明書の運用が、実機で確かめられていない（#10）。確かめたうえで、必要なら、別のクライアント（Web UI など）を作る。API は、そのまま使える
- **プッシュ通知は、toboe には入れない**。`blocked` は、`inquiry` イベント（`toboe ctl events`）で分かる。通知が欲しいときは、`toboe ctl --json events | ...` の出力を、通知の仕組み（ntfy など）に渡す。toboe が外部へ送信する機能を持つと、画面の内容（秘密を含みうる）が、外へ出る経路になるため

## 11. 未決事項

- [x] herdr の socket API の各メソッドのパラメータとレスポンスの確認（`docs/herdr-api-notes.md`）
- [x] herdr の pane が、エージェントの終了後にシェルへ戻らないようにできるか → できない。pane を閉じて対処する（5.5）
- [x] herdr の pane に名前を付けられるか → `label` を付けられ、サーバの再起動後も残る（6.3）
- [x] herdr がスクロールバックや会話をディスクに保存するか → 画面の履歴は既定で保存しない。保存ファイルは `0644`（5.5、`docs/herdr-api-notes.md` の 8 章）
- [x] herdr の成熟度、ライセンス、バージョンを固定する方針 → Apache-2.0、1.0 未満。`protocol` で確認する（6章）
- [x] エージェントを `exec` で起動して、終了後にシェルを残さない方法が使えるか → 使える。終了すると pane ごと閉じる（5.5）
- [x] herdr のログに、入力や画面の内容が出るか → 出ない。ただし `pane_history = true` にすると、画面の内容が `session-history.json`（`0644`）に残る。有効にしない（N3）
- [x] 別ユーザーの toboe が、`0660` に変えた herdr のソケットに接続できるか → 2 ユーザー構成では確認済み（`docs/herdr-api-notes.md` の 12.8）。#39 で 1 ユーザー構成に一本化したため `0600` に変更（5.5）
- [x] 認証済みの claude で、`blocked` への遷移と画面の内容 → 確認した。選択肢 2 と 3 は権限を永続的に広げる（6.4、12.10）
- [x] マシンの再起動後に、会話を再開するか → しない。セッションは `lost` になり、作り直す（6.3、#25）
- [ ] 実機の再起動後に、unit が自動で起動し、セッションが `lost` になって、作り直せるか（#25、`docs/verification.md`）
- [x] 問い合わせへの回答で、送れるキーを制限する方法（`answer_keys`。6.4、5.3）
- [ ] エージェントのサンドボックス化（#12、PR #36 で herdr 側は `bwrap` を実装。残り：ACP アダプタの `bwrap` 包み込み、1 ユーザー構成での必須化）
- [x] **サンドボックス無効化の開発用逃げ道を残すか（#39）**: 逃げ道を残さない方針に決定。`[sandbox]` のない設定およびプロファイルの `sandbox = false` は例外なく拒否し、起動時自己テスト（`bwrap --ro-bind / / --unshare-net true`）に失敗したら起動しない（5.5）
- [x] **user unit で `bwrap` と両立する systemd の制限オプション（#39）**: `toboe.service` には `ProtectSystem=strict` / `ProtectHome=` 等の強い制限を付け、`toboe-herdr.service` にはエージェントの作業を壊す強い制限を付けず隔離は `bwrap` に任せる（5.5）
- [x] **ACP アダプタを `bwrap` で包む方式（#39）**: `toboe acp-host` が設定ファイルの `[sandbox]` だけを読み、`--allow` の許可リストはアダプタのパスに適用したうえで host 自身が `bwrap` の引数を組んで起動する（5.5）
- [x] **書き込み可能な `share`（`~/.claude`、`~/.claude.json`）が信頼境界を越える問題（#39）**: 案 (a)（エージェント専用の設定ディレクトリを使う）に決定。運用者の `~/.claude` と `~/.claude.json` は渡さず、`$XDG_DATA_HOME/toboe/agents/claude` 等を `share` にして `CLAUDE_CONFIG_DIR`（`--clearenv` の許可リストにプロファイルで明示した環境変数として含める）で切り替える（`gemini`・`codex` も同方針、切り替え方法は実装時に確認。5.5）
- [x] **ネットワークの名前空間を分離（`--unshare-net`）するか**: 別 Issue #43 で扱う（5.5）
- [ ] スマートフォンでクライアント証明書を運用できるか。難しい場合に Tailscale の `whois` を使うか
- [ ] 証明書の発行・失効をどこまで toboe のサブコマンドで面倒を見るか
- [ ] クライアント（CLI、スマートフォン向け UI）の形。`blocked` になったときのプッシュ通知の要否
- [x] 端末ごとの権限の粒度（`role`、`allow_keys`、`profiles`。5.3）
- [x] ライセンス → MIT OR Apache-2.0（Rust の慣例。`LICENSE-MIT`、`LICENSE-APACHE`）

## 12. マイルストーン（案）

1. **M1**: mTLS（SPKI 許可リスト）つきの HTTP サーバ、ユーザーの分離、プロファイル定義、herdr 経由の起動・指示・終了、スマートフォンでの証明書の検証
2. **M2**: エージェントのサンドボックス化（herdr ソケットと toboe のファイルを隠す）
3. **M3**: SSE によるイベント配信（セッション別と横断）、問い合わせの検出と回答（状態管理つき）
4. **M4**: SQLite による状態の復元、監査ログ、冪等性
5. **M5**: 証明書管理のサブコマンド、クライアント CLI
6. **M6**: ACP バックエンド（必要になったら）
