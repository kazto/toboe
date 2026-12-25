#!/usr/bin/env bash
# toboe を入れる。root は要らない。
#   ./install.sh                                    サーバ（エージェントを動かすマシン）
#   ./install.sh --client-only                      クライアント（接続の情報は、環境変数 TOBOE_CLIENT）
#   ./install.sh --add-client <名前>                サーバで、端末を足す
#   ./install.sh --setup-github                     サーバで、エージェントが GitHub を使えるようにする
#   ./install.sh --setup-mise                       サーバで、エージェントが mise のツールを使えるようにする
# もう一度実行すると、実行ファイル（サーバでは unit も）を更新する。設定・CA・証明書があれば、そのまま使う。
set -euo pipefail

usage() {
  cat <<'USAGE'
使い方:
  ./install.sh [オプション]                       サーバに入れる
  ./install.sh --client-only [オプション]         手元の端末（クライアント）に入れる
  ./install.sh --add-client <名前> [--no-start]   サーバで、接続を許す端末を足す
  ./install.sh --setup-github [--no-start]       サーバで、エージェントが gh と git で GitHub を使えるようにする
  ./install.sh --setup-mise [--no-start]         サーバで、エージェントが mise で入れたツールを使えるようにする

サーバ:
  --listen <IP[:ポート]>    待ち受けるアドレス（省くと Tailscale のものを使う。なければ尋ねる。ポートは 8443）
  --workspace-root <dir>    エージェントに作業させるフォルダの親（省くと尋ねる。既定は ~/src）
  --client <名前>           最初に登録する端末の名前（既定は laptop）
  --no-start                ファイルを置くだけで、systemd には触らない
  設定が既にあるとき、--listen・--workspace-root・--client は使えない（設定ファイルを直す）。
  端末から実行すると、最後に、--setup-github と --setup-mise を実行するかを尋ねる（設定済みなら尋ねない）。

GitHub（--setup-github）:
  エージェント専用のトークンを尋ねる（画面には出ない。標準入力からも渡せる）。普段のトークンは使わない。
  toboe を更新し、設定ファイルに必要な項目を足して、toboe を再起動する（動いているエージェントは止まらない）。
  もう一度実行すると、トークンと gh を更新する。

mise（--setup-mise）:
  ツールを読み取り専用で見せる。設定への追記と再起動は、--setup-github と同じ。
  mise use -g などでツールを足したら、./install.sh か ./install.sh --setup-mise を、もう一度実行する。

クライアント:
  環境変数 TOBOE_CLIENT に、サーバで作った文字列（clients/<名前>/secret の中身）があれば、それを使う。
  --from <user@host>        サーバから、証明書一式を scp で ~/toboe-client に取ってくる
  --client <名前>           取ってくる端末の名前（既定は laptop）
  どちらも無ければ、実行ファイルだけを入れる（~/toboe-client があれば、接続を確かめる）。

共通:
  --binary <path>           ビルドせずに、この実行ファイルを使う
  -h, --help                この説明を出す
USAGE
}

say() { printf '\033[1m==>\033[0m %s\n' "$*"; }
warn() { printf '注意: %s\n' "$*" >&2; }
die() { printf 'エラー: %s\n' "$*" >&2; exit 1; }

MODE=server LISTEN='' WS_ROOT='' CLIENT='' BINARY='' FROM='' START=1
while [ $# -gt 0 ]; do
  case "$1" in
    --listen|--workspace-root|--client|--binary|--from|--add-client)
      [ $# -ge 2 ] || die "$1 には値が要る"
      case "$1" in
        --listen) LISTEN=$2 ;;
        --workspace-root) WS_ROOT=$2 ;;
        --client) CLIENT=$2 ;;
        --binary) BINARY=$2 ;;
        --from) FROM=$2 ;;
        --add-client)
          [ "$MODE" = server ] && [ -z "$CLIENT" ] || die "--add-client は、--client-only・--client と一緒に使えない"
          MODE=add CLIENT=$2 ;;
      esac
      shift 2 ;;
    --no-start) START=0; shift ;;
    --setup-github|--setup-mise)
      [ "$MODE" = server ] || die "$1 は、--add-client・--client-only・ほかの --setup-* と一緒に使えない"
      MODE=${1#--setup-}; shift ;;
    --client-only)
      [ "$MODE" = server ] || [ "$MODE" = client ] || die "--client-only は、--add-client・--setup-* と一緒に使えない"
      MODE=client; shift ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; die "知らないオプション: $1" ;;
  esac
done

case "$MODE" in
  server) [ -z "$FROM" ] || die "--from は、--client-only と一緒に使う" ;;
  client) [ -z "$LISTEN$WS_ROOT" ] && [ "$START" = 1 ] || die "--listen・--workspace-root・--no-start は、サーバに入れるときだけ使える" ;;
  add) [ -z "$LISTEN$WS_ROOT$BINARY$FROM" ] || die "--add-client と一緒に使えるのは --no-start だけ" ;;
  github|mise) [ -z "$LISTEN$WS_ROOT$CLIENT$FROM" ] || die "--setup-$MODE と一緒に使えるのは --binary と --no-start だけ" ;;
esac

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
CONF_DIR="$HOME/.config/toboe"
CONF="$CONF_DIR/config.toml"
CA_DIR="$HOME/.config/toboe-ca"
UNIT_DIR="$HOME/.config/systemd/user"
DATA_DIR="$HOME/.local/share/toboe"
AGENT_DIR="$DATA_DIR/agents/claude"
GITHUB_DIR="$DATA_DIR/agents/github" # エージェントには、読み取り専用で見せる
MISE_DIR="$DATA_DIR/agents/mise"     # 同じ
TOBOE="$HOME/.local/bin/toboe"
BUNDLE="$HOME/toboe-client" # クライアントで、証明書一式を置く場所
umask 077

ask() { # ask <質問> <既定値>
  local answer
  [ -t 0 ] || return 1
  read -r -p "$1${2:+ [$2]}: " answer
  printf '%s' "${answer:-$2}"
}

# ---- 前提 ----

check_user() {
  [ "$(uname -s)" = Linux ] || die "Linux でだけ動く"
  [ "$(id -u)" != 0 ] || die "root ではなく、普段のユーザーで実行する"
}

check_client_name() {
  [[ "$CLIENT" =~ ^[A-Za-z0-9][A-Za-z0-9_-]{0,31}$ ]] || die "端末の名前は、英数字と - _ の 32 文字まで: $CLIENT"
}

check_requirements() {
  local missing=() c
  for c in bwrap openssl herdr claude; do
    command -v "$c" >/dev/null || missing+=("$c")
  done
  [ "$START" = 0 ] || command -v systemctl >/dev/null || missing+=(systemctl)
  if [ ${#missing[@]} -gt 0 ]; then
    die "見つからないコマンドがある: ${missing[*]}
  bwrap:  bubblewrap パッケージ    herdr: https://herdr.dev/    claude: https://code.claude.com/"
  fi
  bwrap --ro-bind / / --unshare-net true || die "bwrap のサンドボックスが、このマシンで動かない。
  非特権のユーザー名前空間が制限されていないか確かめる（Ubuntu 24.04 では kernel.apparmor_restrict_unprivileged_userns）"
}

# ---- claude を、サンドボックスの中から見えるようにする ----

# ホームは中から見えないので、claude の本体がホームにあれば、読み取り専用で見せる。
# AGENT_SHARES（見せる場所）と AGENT_PATH（PATH に足す場所）を決める
find_agent() {
  local cmd real dir prefix tool rest
  AGENT_SHARES=()
  cmd=$(type -P claude)
  if [ "$(basename "$(readlink -f "$cmd")")" = mise ]; then
    cmd=$(mise which claude) || die "mise で claude の場所が分からない"
  fi
  real=$(readlink -f "$cmd")
  dir=$(dirname "$cmd")
  prefix=$(dirname "$dir")

  case "$real" in
    "$HOME"/*) ;;
    *) AGENT_PATH=$(dirname "$cmd")
       case "$cmd" in "$HOME"/*) link_agent "$real" ;; esac
       return ;;
  esac
  if [[ "$real" =~ ^(.*/mise/installs/[^/]+)/[^/]+/(.*)$ ]]; then
    # 版ごとの場所ではなく latest を指す（更新しても、設定を変えなくてよい）
    tool=${BASH_REMATCH[1]} rest=${BASH_REMATCH[2]}
    if [ -x "$tool/latest/$rest" ] && [ "$(basename "$rest")" = claude ]; then
      AGENT_SHARES=("$tool")
      AGENT_PATH=$(dirname "$tool/latest/$rest")
      return
    fi
  fi
  if [ "$(basename "$dir")" = bin ] && [ "$prefix" != "$HOME" ] && [ "$prefix" != "$HOME/.local" ] &&
    [[ "$real" == "$prefix"/* ]]; then
    # npm や nvm：<prefix>/bin/claude → <prefix>/lib/...（node も同じ prefix にある）
    AGENT_SHARES=("$prefix")
    AGENT_PATH=$dir
    return
  fi
  # claude という名前のリンクを置いて、本体を見せる
  case "$real" in
    "$HOME/.local/share/claude/versions/"*) AGENT_SHARES=("$(dirname "$real")") ;; # 公式のインストーラ。版が変わっても同じ場所
    *) AGENT_SHARES=("$real") ;;
  esac
  link_agent "$real"
}

link_agent() {
  mkdir -p "$DATA_DIR/bin"
  ln -sfn "$1" "$DATA_DIR/bin/claude"
  AGENT_SHARES+=("$DATA_DIR/bin")
  AGENT_PATH="$DATA_DIR/bin"
}

check_agent() {
  local args=(--ro-bind / / --dev /dev --proc /proc --tmpfs /tmp --tmpfs "$HOME") s
  for s in ${AGENT_SHARES[@]+"${AGENT_SHARES[@]}"}; do args+=(--ro-bind "$s" "$s"); done
  bwrap "${args[@]}" --unshare-pid --unshare-net --chdir / --clearenv --setenv HOME "$HOME" \
    --setenv PATH "$AGENT_PATH:/usr/local/bin:/usr/bin:/bin" claude --version >/dev/null 2>&1 ||
    die "サンドボックスの中で claude を起動できない（場所: $(type -P claude)）。
  claude --version が普段のシェルで動くか確かめる"
}

# ---- 設定の値 ----

choose_values() {
  local ip port o
  if [ -z "$LISTEN" ] && command -v tailscale >/dev/null; then
    LISTEN=$(tailscale ip -4 2>/dev/null | head -n1 || true)
  fi
  if [ -z "$LISTEN" ]; then
    if [ -t 0 ] && command -v ip >/dev/null; then
      echo "このマシンのアドレス:"
      ip -4 -br addr | awk '{ for (i = 3; i <= NF; i++) { sub("/.*", "", $i); print "  " $i "  (" $1 ")" } }'
    fi
    LISTEN=$(ask "待ち受けるアドレス（VPN など、閉じたネットワークのもの）" "") || true
    [ -n "$LISTEN" ] || die "--listen で、待ち受けるアドレスを指定する"
  fi
  ip=${LISTEN%%:*} port=8443
  case "$LISTEN" in *:*) port=${LISTEN#*:} ;; esac
  [[ "$ip" =~ ^([0-9]{1,3})\.([0-9]{1,3})\.([0-9]{1,3})\.([0-9]{1,3})$ ]] || die "IPv4 のアドレスで指定する: $LISTEN"
  for o in "${BASH_REMATCH[@]:1}"; do [ "$((10#$o))" -le 255 ] || die "アドレスが正しくない: $LISTEN"; done
  [ "$ip" != 0.0.0.0 ] || die "0.0.0.0 では待ち受けない。閉じたネットワークのアドレスを指定する"
  [[ "$port" =~ ^[0-9]{1,5}$ ]] && [ "$((10#$port))" -ge 1 ] && [ "$((10#$port))" -le 65535 ] || die "ポートが正しくない: $LISTEN"
  LISTEN_IP=$ip LISTEN="$ip:$port"

  if [ -z "$WS_ROOT" ]; then
    WS_ROOT=$(ask "エージェントに作業させるフォルダの親" "$HOME/src") || die "--workspace-root を指定する"
  fi
  # shellcheck disable=SC2088 # 入力された ~ を、自分で展開する
  case "$WS_ROOT" in "~/"*) WS_ROOT="$HOME/${WS_ROOT#\~/}" ;; esac
  case "$WS_ROOT" in /*) ;; *) WS_ROOT="$PWD/$WS_ROOT" ;; esac
  [ "$(readlink -m "$WS_ROOT")" != "$(readlink -m "$HOME")" ] || die "ホーム全体は指定できない。~/src のような、中のフォルダにする"
  mkdir -p "$WS_ROOT"
  WS_ROOT=$(readlink -f "$WS_ROOT")

  CLIENT=${CLIENT:-laptop}
  check_client_name
  case "$HOME$WS_ROOT${AGENT_SHARES[*]-}$AGENT_PATH" in
    *[\"\\]*|*$'\n'*) die "パスに、引用符・バックスラッシュ・改行は使えない" ;;
  esac
}

# ---- 実行ファイルと unit ----

install_binary() {
  if [ -z "$BINARY" ]; then
    say "ビルドする（初回は数分かかる）"
    if command -v cargo >/dev/null && cargo --version >/dev/null 2>&1; then
      (umask 022; cd "$REPO" && cargo build --release --locked)
    elif command -v mise >/dev/null; then
      (umask 022; cd "$REPO" && mise exec rust@stable -- cargo build --release --locked)
    else
      die "cargo が無い。https://rustup.rs/ から Rust を入れるか、--binary で実行ファイルを渡す"
    fi
    BINARY="${CARGO_TARGET_DIR:-$REPO/target}/release/toboe"
  fi
  [ -x "$BINARY" ] || die "実行ファイルが無い: $BINARY"
  mkdir -p "$HOME/.local/bin"
  install -m755 "$BINARY" "$TOBOE"
}

install_units() {
  local herdr dropin="$UNIT_DIR/toboe-herdr.service.d/10-herdr-path.conf"
  mkdir -p "$UNIT_DIR"
  install -m644 "$REPO/deploy/systemd/toboe.service" "$REPO/deploy/systemd/toboe-herdr.service" "$UNIT_DIR/"
  herdr=$(type -P herdr)
  if [ "$herdr" != "$HOME/.local/bin/herdr" ]; then
    mkdir -p "$(dirname "$dropin")"
    printf '[Service]\nExecStart=\nExecStart="%s" server\n' "$herdr" > "$dropin"
  else
    rm -f "$dropin"
  fi
}

# ---- 証明書 ----

make_ca() {
  mkdir -p "$CA_DIR/clients"
  chmod 700 "$CA_DIR"
  if [ -f "$CA_DIR/ca.crt" ] && [ -f "$CA_DIR/ca.key" ]; then
    say "既にある CA を使う（$CA_DIR）"
    return
  fi
  [ ! -e "$CA_DIR/ca.crt" ] && [ ! -e "$CA_DIR/ca.key" ] || die "$CA_DIR に、ca.crt と ca.key の片方だけがある。両方を揃えるか、どちらも無い状態にする"
  openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$CA_DIR/ca.key" 2>/dev/null
  openssl req -x509 -new -key "$CA_DIR/ca.key" -sha256 -days 3650 -subj "/CN=toboe CA" \
    -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign" \
    -out "$CA_DIR/ca.crt"
}

make_server_cert() {
  local tmp f
  for f in server.crt server.key ca.crt; do
    [ ! -e "$CONF_DIR/$f" ] || mv "$CONF_DIR/$f" "$CONF_DIR/$f.bak.$(date +%Y%m%d%H%M%S)"
  done
  tmp=$(mktemp -d)
  printf '%s\n' 'basicConstraints=critical,CA:FALSE' 'keyUsage=critical,digitalSignature' \
    'extendedKeyUsage=serverAuth' "subjectAltName=IP:$LISTEN_IP" > "$tmp/ext"
  openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$CONF_DIR/server.key" 2>/dev/null
  openssl req -new -key "$CONF_DIR/server.key" -subj "/CN=toboe" -out "$tmp/csr"
  openssl x509 -req -in "$tmp/csr" -CA "$CA_DIR/ca.crt" -CAkey "$CA_DIR/ca.key" \
    -set_serial "0x$(openssl rand -hex 16 | sed 's/^./1/')" -sha256 -days 365 -extfile "$tmp/ext" \
    -out "$CONF_DIR/server.crt" 2>/dev/null
  install -m600 "$CA_DIR/ca.crt" "$CONF_DIR/ca.crt"
  rm -rf "$tmp"
}

# 端末に渡すもの一式を、1 つのフォルダにまとめる
make_client() {
  CLIENT_DIR="$CA_DIR/clients/$CLIENT"
  mkdir -p "$CLIENT_DIR"
  if [ ! -f "$CLIENT_DIR/$CLIENT.crt" ] || [ ! -f "$CLIENT_DIR/$CLIENT.key" ]; then
    "$TOBOE" cert issue "$CLIENT" --ca-cert "$CA_DIR/ca.crt" --ca-key "$CA_DIR/ca.key" \
      --out-dir "$CLIENT_DIR" --days 365 >/dev/null
  fi
  write_bundle
  FINGERPRINT=$("$TOBOE" cert fingerprint "$CLIENT_DIR/$CLIENT.crt" | grep -oE '[0-9a-f]{64}' | head -n1)
  [ -n "$FINGERPRINT" ] || die "端末の証明書の指紋を求められない"
}

# CLIENT_DIR に、CA の証明書と、接続の設定（env）を足す
write_bundle() {
  install -m600 "$CA_DIR/ca.crt" "$CLIENT_DIR/ca.crt"
  cat > "$CLIENT_DIR/env" <<ENV
# 端末のシェルで読み込む:  . ~/toboe-client/env
# ほかの場所に置いたら、先に TOBOE_DIR を設定する
: "\${TOBOE_DIR:=\$HOME/toboe-client}"
export TOBOE_URL="$LISTEN"
export TOBOE_CA="\$TOBOE_DIR/ca.crt"
export TOBOE_CERT="\$TOBOE_DIR/$CLIENT.crt"
export TOBOE_KEY="\$TOBOE_DIR/$CLIENT.key"
ENV
  # 同じものを 1 つの文字列にしたもの。画面には出さない（秘密鍵が入っている）
  "$TOBOE" cert bundle --url "$LISTEN" --ca "$CLIENT_DIR/ca.crt" --cert "$CLIENT_DIR/$CLIENT.crt" \
    --key "$CLIENT_DIR/$CLIENT.key" > "$CLIENT_DIR/secret"
}

# CLIENT_DIR の証明書で、API につながるか
bundle_works() {
  "$TOBOE" ctl --url "$LISTEN" --ca "$CLIENT_DIR/ca.crt" --cert "$CLIENT_DIR/$CLIENT.crt" \
    --key "$CLIENT_DIR/$CLIENT.key" profiles >/dev/null
}

client_steps() { # client_steps <サーバのアドレス>
  cat <<STEPS
     次のファイルの中身（1 行）を、端末の環境変数 TOBOE_CLIENT に、シークレットとして登録する。
     秘密鍵が入っているので、チャットやログに貼らない
       $CLIENT_DIR/secret
     そのあと、端末で
       git clone https://github.com/kazto/toboe.git && cd toboe
       ./install.sh --client-only
     ssh でつながる端末なら、シークレットの代わりに、ファイルを取ってくることもできる
       ./install.sh --client-only --client $CLIENT --from $(id -un)@$1
STEPS
}

# ---- 設定 ----

write_config() {
  local shares='' s tmp
  for s in ${AGENT_SHARES[@]+"${AGENT_SHARES[@]}"}; do shares+="${shares:+, }\"$s\""; done
  tmp=$(mktemp "$CONF_DIR/.config.XXXXXX")
  cat > "$tmp" <<TOML
# install.sh が作った設定。すべての項目は、リポジトリの config.example.toml にある
[server]
listen = "$LISTEN"
tls_cert = "$CONF_DIR/server.crt"
tls_key = "$CONF_DIR/server.key"
client_ca = "$CONF_DIR/ca.crt"

# 接続を許す端末
[[clients]]
name = "$CLIENT"
spki_sha256 = "$FINGERPRINT"

[runtime.herdr]
socket = "/run/user/$(id -u)/toboe/herdr.sock"

# エージェントに見せるもの。ホームのほかの場所は見えない
[sandbox]
share = ["$AGENT_DIR"]
share_ro = [$shares]

[profiles.claude]
agent = "claude"
workspace_roots = ["$WS_ROOT"]
env = { CLAUDE_CONFIG_DIR = "$AGENT_DIR", PATH = "$AGENT_PATH:/usr/local/bin:/usr/bin:/bin" }
permission_mode = "default"
TOML
  if ! "$TOBOE" --config "$tmp" --check-config >/dev/null; then
    rm -f "$tmp"
    die "作った設定が検査に通らない（上のメッセージを見る）"
  fi
  mv "$tmp" "$CONF"
}

# ---- 起動 ----

start_services() {
  local was_active=0 i
  systemctl --user is-active --quiet toboe.service && was_active=1
  if [ "$was_active" = 0 ] && ! systemctl --user is-active --quiet toboe-herdr.service && pgrep -u "$(id -u)" -x herdr >/dev/null; then
    warn "別の herdr が動いている。toboe 用の herdr と ~/.config/herdr を共有するので、終了してから使うのがよい"
  fi
  systemctl --user daemon-reload
  systemctl --user enable --quiet toboe-herdr.service toboe.service
  if [ "$was_active" = 1 ]; then
    systemctl --user restart toboe.service # herdr は再起動しない（動いているエージェントが終わるため）
  else
    systemctl --user reset-failed toboe.service 2>/dev/null || true
    systemctl --user start toboe-herdr.service toboe.service
  fi
  if [ "$(loginctl show-user "$(id -un)" -p Linger --value 2>/dev/null)" != yes ]; then
    loginctl enable-linger "$(id -un)" || warn "linger を有効にできない。ログアウトすると toboe が止まる"
  fi

  # 待ち受けるまで待つ
  for ((i = 0; i < 20; i++)); do
    if grep -q 'listening (mTLS required)' < <(journalctl --user -o cat --no-pager \
      "_PID=$(systemctl --user show -p MainPID --value toboe.service)" 2>/dev/null); then
      return
    fi
    sleep 1
  done
  journalctl --user -u toboe.service -n 10 --no-pager >&2 || true
  die "toboe が待ち受けを始めない。上のログを見る"
}

# ---- 端末を足す（サーバで実行する） ----

add_client() {
  local i ok=0
  check_client_name
  [ -x "$TOBOE" ] && [ -f "$CONF" ] || die "先に ./install.sh で、サーバを入れる"
  [ -f "$CA_DIR/ca.crt" ] && [ -f "$CA_DIR/ca.key" ] || die "$CA_DIR に ca.crt と ca.key が無い。別の場所へ移したなら、一度戻す"
  CLIENT_DIR="$CA_DIR/clients/$CLIENT"
  [ ! -e "$CLIENT_DIR" ] || die "$CLIENT_DIR が既にある。別の名前にするか、要らないものか確かめて消す"
  LISTEN=$(sed -nE 's/^[[:space:]]*listen[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p' "$CONF" | head -n1)
  [ -n "$LISTEN" ] || die "$CONF の listen を読めない"

  mkdir -p "$CLIENT_DIR"
  if ! "$TOBOE" cert issue "$CLIENT" --ca-cert "$CA_DIR/ca.crt" --ca-key "$CA_DIR/ca.key" \
    --out-dir "$CLIENT_DIR" --days 365 --config "$CONF" >/dev/null; then
    rm -rf "$CLIENT_DIR" # この実行で作ったもの
    die "端末を足せない（上のメッセージを見る）"
  fi
  write_bundle
  say "端末 $CLIENT を許可リストに足した（$CONF）"

  if [ "$START" = 1 ]; then
    systemctl --user reload toboe.service || die "toboe に反映できない。systemctl --user status toboe.service を見る"
    # 設定に誤りがあると、前の許可リストのまま動き続ける。つながるところまで確かめる
    for ((i = 0; i < 10; i++)); do
      if bundle_works 2>/dev/null; then ok=1; break; fi
      sleep 0.5
    done
    [ "$ok" = 1 ] || die "反映したが、新しい証明書でつながらない。journalctl --user -u toboe.service を見る"
    say "新しい証明書で、API につながることを確かめた"
  else
    warn "まだ反映していない。systemctl --user reload toboe.service を実行する"
  fi
  cat <<NEXT

この端末は、起動・停止・指示ができる（role = "operator"）。絞るときは、$CONF の [[clients]] に role を書いて、reload する。

端末で、クライアントを入れる:
$(client_steps "${LISTEN%:*}")
NEXT
}

# ---- エージェントが GitHub を使えるようにする（サーバで実行する） ----

setup_github() {
  local c cmd real token='' tmp key value
  [ -f "$CONF" ] || die "先に ./install.sh で、サーバを入れる"
  check_requirements
  for c in gh git; do
    command -v "$c" >/dev/null || die "$c が無い（gh: https://cli.github.com/）"
  done
  case "$HOME" in
    *[\"\\]*|*$'\n'*) die "パスに、引用符・バックスラッシュ・改行は使えない" ;;
  esac
  cmd=$(type -P gh)
  if [ "$(basename "$(readlink -f "$cmd")")" = mise ]; then
    cmd=$(mise which gh) || die "mise で gh の場所が分からない"
  fi
  real=$(readlink -f "$cmd")

  if [ -t 0 ]; then
    cat <<'NOTE'
エージェント専用のトークン（fine-grained personal access token）を使う。普段の gh のトークンは渡さない。
  作る場所: https://github.com/settings/personal-access-tokens/new
  対象:     エージェントに使わせるリポジトリだけ
  権限:     Contents・Pull requests・Issues は Read and write、Actions は Read-only
エージェントは、このトークンを読める。main への直接の push を防ぐには、GitHub の側でブランチを保護する。
NOTE
    if [ -f "$GITHUB_DIR/gh/hosts.yml" ]; then
      echo "空のまま Enter を押すと、今のトークンを使い続ける。"
    else
      echo "空のまま Enter を押すと、GitHub の設定をやめる。"
    fi
    printf 'トークン（画面には出ない）: '
    IFS= read -r -s token || true
    echo
  else
    IFS= read -r token || true
  fi
  if [ -z "$token" ]; then
    [ -f "$GITHUB_DIR/gh/hosts.yml" ] || die "トークンが要る"
  else
    [[ "$token" =~ ^[A-Za-z0-9_]+$ ]] || die "トークンの形が正しくない"
    case "$token" in
      github_pat_*) ;;
      *) warn "fine-grained のトークン（github_pat_ で始まる）ではない。広い権限を渡していないか確かめる" ;;
    esac
  fi

  mkdir -p "$GITHUB_DIR"
  chmod 700 "$GITHUB_DIR"
  if [ -n "$token" ]; then
    # GitHub で確かめてから、置き換える。キーリングは中から使えないので、ファイル（0600）に置く
    tmp=$(mktemp -d "$GITHUB_DIR/.gh.XXXXXX")
    if ! printf '%s\n' "$token" | env -u GH_TOKEN -u GITHUB_TOKEN -u GH_HOST GH_CONFIG_DIR="$tmp" \
      "$cmd" auth login --hostname github.com --git-protocol https --insecure-storage --with-token; then
      rm -rf "$tmp"
      die "このトークンで GitHub にログインできない（上のメッセージを見る）。前の設定は変えていない"
    fi
    rm -rf "$GITHUB_DIR/gh"
    mv "$tmp" "$GITHUB_DIR/gh"
  fi

  # ホームは中から見えない。版ごとに場所が変わる入れ方もあるので、本体を写す
  case "$real" in
    "$HOME"/*)
      mkdir -p "$GITHUB_DIR/bin"
      install -m755 "$real" "$GITHUB_DIR/bin/gh" ;;
    *) rm -f "$GITHUB_DIR/bin/gh" ;;
  esac

  # 既にあれば、手で直したものとして残す
  if [ ! -f "$GITHUB_DIR/gitconfig" ]; then
    tmp=$(mktemp "$GITHUB_DIR/.gitconfig.XXXXXX")
    for key in user.name user.email; do
      if value=$(git config --global --get "$key"); then
        git config --file "$tmp" "$key" "$value"
      else
        warn "git の $key が無い。$GITHUB_DIR/gitconfig に書く"
      fi
    done
    # サンドボックスから SSH は使えないので、HTTPS に読み替える
    git config --file "$tmp" --add url.https://github.com/.insteadOf git@github.com:
    git config --file "$tmp" --add url.https://github.com/.insteadOf ssh://git@github.com/
    # 空の値は、/etc/gitconfig などのヘルパーを打ち消す
    git config --file "$tmp" --add credential.https://github.com.helper ''
    git config --file "$tmp" --add credential.https://github.com.helper '!gh auth git-credential'
    mv "$tmp" "$GITHUB_DIR/gitconfig"
  fi

  # 中で gh が動き、git に認証が渡ること（通信はしない）
  printf 'protocol=https\nhost=github.com\n\n' |
    bwrap --ro-bind / / --dev /dev --proc /proc --tmpfs /tmp --tmpfs "$HOME" --ro-bind "$GITHUB_DIR" "$GITHUB_DIR" \
      --unshare-pid --unshare-net --chdir / --clearenv --setenv HOME "$HOME" \
      --setenv PATH "$GITHUB_DIR/bin:/usr/local/bin:/usr/bin:/bin" --setenv GIT_TERMINAL_PROMPT 0 \
      --setenv GH_CONFIG_DIR "$GITHUB_DIR/gh" --setenv GIT_CONFIG_GLOBAL "$GITHUB_DIR/gitconfig" \
      git credential fill >/dev/null ||
    die "サンドボックスの中で、gh か git の認証が動かない（gh の場所: $cmd）"
  say "サンドボックスの中で、gh と git の認証が動くことを確かめた（$GITHUB_DIR）"

  install_binary
  local add=(--ro "$GITHUB_DIR" --env "GH_CONFIG_DIR=$GITHUB_DIR/gh" --env "GIT_CONFIG_GLOBAL=$GITHUB_DIR/gitconfig")
  [ ! -f "$GITHUB_DIR/bin/gh" ] || add+=(--path "$GITHUB_DIR/bin")
  apply_config "GitHub" "${add[@]}"
}

# ---- 設定に足して、反映する（--setup-github と --setup-mise） ----

apply_config() { # apply_config <使えるようになるもの> <toboe config share の引数>...
  local what=$1 tmp note bak
  shift
  # 写しで検査に通ってから、本物を置き換える（コメントは残る）
  tmp=$(mktemp "$CONF_DIR/.config.XXXXXX")
  cat "$CONF" > "$tmp"
  if ! note=$("$TOBOE" config share --config "$tmp" "$@") ||
    ! "$TOBOE" --config "$tmp" --check-config >/dev/null; then
    rm -f "$tmp"
    die "設定に足せない（上のメッセージを見る）。$CONF は変えていない"
  fi
  [ -z "$note" ] || warn "$note"
  if cmp -s "$tmp" "$CONF"; then
    say "設定には、もう書いてある（$CONF）"
  else
    bak="$CONF.bak.$(date +%Y%m%d%H%M%S)"
    cp -p "$CONF" "$bak"
    mv "$tmp" "$CONF"
    say "設定に足した（$CONF。前のものは $bak）"
  fi
  rm -f "$tmp"

  install_units
  if [ "$START" = 1 ]; then
    say "toboe を再起動する"
    start_services
    say "済んだ。これから起動するセッションで、$what を使える（動いているセッションには、反映されない）"
  else
    warn "まだ反映していない。systemctl --user daemon-reload のあと、systemctl --user restart toboe.service を実行する"
  fi
}

# ---- mise のツールを、エージェントが使えるようにする（サーバで実行する） ----

# エージェント用の mise の設定。利用者の設定は、[env] に秘密がありうるので見せず、ツールの名前と版だけを写す
write_mise_config() {
  local tmp
  mkdir -p "$MISE_DIR"
  tmp=$(mktemp "$MISE_DIR/.config.XXXXXX")
  if ! (cd "$HOME" && mise ls --global --json) | "$TOBOE" config mise-tools > "$tmp"; then
    rm -f "$tmp"
    return 1
  fi
  mv "$tmp" "$MISE_DIR/config.toml"
}

setup_mise() {
  local data mise real rustup l p add shares args=()
  [ -f "$CONF" ] || die "先に ./install.sh で、サーバを入れる"
  check_requirements
  mise=$(type -P mise) || die "mise が無い（https://mise.jdx.dev/）"
  data=${MISE_DATA_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/mise}
  [ -d "$data/installs" ] && [ -d "$data/shims" ] || die "mise で入れたツールが無い（$data）。mise install のあと、mise reshim を実行する"

  install_binary
  write_mise_config || die "mise のツールの一覧を読めない（上のメッセージを見る）"

  shares=("$MISE_DIR" "$data/installs" "$data/shims")
  add=(--env "MISE_GLOBAL_CONFIG_FILE=$MISE_DIR/config.toml" --env "MISE_DATA_DIR=$data" --path "$data/shims")
  # shim は、mise の本体へのリンク
  real=$(readlink -f "$mise")
  case "$real" in "$HOME"/*) shares+=("$real") ;; esac
  # Rust だけは、本体が installs の外（~/.cargo/bin と ~/.rustup）にある。~/.cargo の認証情報は見せない
  if [ -d "$data/installs/rust" ]; then
    for l in "$data/installs/rust"/*; do
      p=$(readlink -f "$l") || continue
      case "$p" in
        "$HOME"/*/bin) [[ " ${shares[*]} " == *" $p "* ]] || shares+=("$p") ;;
      esac
    done
    rustup=${RUSTUP_HOME:-$HOME/.rustup}
    if [ -d "$rustup" ]; then
      shares+=("$rustup")
      add+=(--env "RUSTUP_HOME=$rustup")
    fi
  fi
  for p in "${shares[@]}"; do args+=(--ro-bind "$p" "$p") add+=(--ro "$p"); done

  # 入っているはずのものが足りなければ、mise exec は入れようとして失敗する
  bwrap --ro-bind / / --dev /dev --proc /proc --tmpfs /tmp --tmpfs "$HOME" "${args[@]}" \
    --unshare-pid --unshare-net --chdir / --clearenv --setenv HOME "$HOME" \
    --setenv PATH "$data/shims:/usr/local/bin:/usr/bin:/bin" --setenv MISE_DATA_DIR "$data" \
    --setenv MISE_GLOBAL_CONFIG_FILE "$MISE_DIR/config.toml" "$real" exec -- true >/dev/null ||
    die "サンドボックスの中で、mise のツールを使えない（上のメッセージを見る）。設定は変えていない"
  say "サンドボックスの中で、mise のツールを使えることを確かめた"
  apply_config "mise のツール" "${add[@]}"
}

# ---- サーバに入れるときに、--setup-github と --setup-mise を勧める ----

# 設定の env に、その変数があるか（コメントの行は数えない）
configured() { grep -qE "^[^#]*$1" "$CONF"; }

# 端末から実行したときだけ尋ねる。失敗しても、ここまでのインストールは成功のままにする
offer() { # offer <github|mise> <質問>
  local answer='' args=("--setup-$1" --binary "$BINARY")
  [ -t 0 ] || return 0
  read -r -p "$2 [y/N]: " answer || true
  case "$answer" in [Yy]|[Yy][Ee][Ss]) ;; *) return 0 ;; esac
  [ "$START" = 1 ] || args+=(--no-start)
  # 別のプロセスで動かす（途中の die で、ここまで終わらせない。set -e も効いたままになる）
  "$BASH" "$REPO/install.sh" "${args[@]}" ||
    warn "--setup-$1 は終わらなかった。原因を直してから ./install.sh --setup-$1 を実行する（toboe の状態は systemctl --user status toboe.service で確かめる）"
}

offer_setups() {
  local data=${MISE_DATA_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/mise}
  if command -v gh >/dev/null && command -v git >/dev/null && ! configured GH_CONFIG_DIR; then
    offer github "エージェントが GitHub を使えるようにする（--setup-github。専用のトークンが要る）？"
  fi
  if command -v mise >/dev/null && [ -d "$data/installs" ] && [ -d "$data/shims" ] &&
    ! configured MISE_GLOBAL_CONFIG_FILE; then
    offer mise "エージェントが mise で入れたツールを使えるようにする（--setup-mise）？"
  fi
}

# ---- クライアント ----

install_client() {
  local tmp f
  CLIENT=${CLIENT:-laptop}
  check_client_name
  if [ -n "$FROM" ]; then
    [[ "$FROM" =~ ^[A-Za-z0-9_][A-Za-z0-9_.@-]*$ ]] || die "--from は user@host の形で指定する: $FROM"
    command -v scp >/dev/null || die "scp が無い。openssh を入れる"
    [ ! -e "$BUNDLE" ] || die "$BUNDLE が既にある。取り直すなら、別の場所へ移してから実行する（更新だけなら --from を付けない）"
  fi

  install_binary

  if [ -n "$FROM" ]; then
    say "証明書一式を取ってくる（$FROM）"
    tmp=$(mktemp -d "$HOME/.toboe-client.XXXXXX")
    if ! scp -r "$FROM:.config/toboe-ca/clients/$CLIENT" "$tmp/"; then
      rm -rf "$tmp"
      die "取ってこられない。サーバで ./install.sh --add-client $CLIENT を実行したか、ssh でつながるかを確かめる"
    fi
    for f in env ca.crt "$CLIENT.crt" "$CLIENT.key"; do
      [ -f "$tmp/$CLIENT/$f" ] || { rm -rf "$tmp"; die "サーバの一式に $f が無い"; }
    done
    chmod 700 "$tmp/$CLIENT"
    chmod 600 "$tmp/$CLIENT"/*
    mv "$tmp/$CLIENT" "$BUNDLE"
    rmdir "$tmp"
  fi

  case ":$PATH:" in
    *":$HOME/.local/bin:"*) ;;
    *) warn "$HOME/.local/bin が PATH に無い。シェルの設定に足す" ;;
  esac
  if [ -z "$FROM" ] && [ -n "${TOBOE_CLIENT:-}" ]; then
    # 個別の指定が優先されるので、外してから確かめる
    env -u TOBOE_URL -u TOBOE_CA -u TOBOE_CERT -u TOBOE_KEY "$TOBOE" ctl profiles >/dev/null ||
      die "toboe は入れたが、サーバにつながらない。TOBOE_CLIENT の値と、このマシンからサーバに届くかを確かめる"
    say "TOBOE_CLIENT で、サーバにつながることを確かめた"
    printf '\n使い方:\n  toboe ctl start claude <フォルダ>\n'
    return
  fi
  if [ ! -f "$BUNDLE/env" ]; then
    say "toboe を入れた。接続の情報がまだ無いので、環境変数 TOBOE_CLIENT を設定するか、--from <user@host> を付けて、もう一度実行する"
    return
  fi
  # shellcheck disable=SC1091 # サーバの install.sh が作ったもの
  (export TOBOE_DIR="$BUNDLE"; . "$BUNDLE/env"; "$TOBOE" ctl profiles >/dev/null) ||
    die "toboe は入れたが、サーバにつながらない。VPN と、サーバの toboe.service が動いているかを確かめる"
  say "サーバにつながることを確かめた"
  cat <<NEXT

使い方:
  . ~/toboe-client/env      # シェルを開くたびに。~/.bashrc などに書いてもよい
  toboe ctl start claude <フォルダ>
NEXT
}

install_server() {
  local fresh=0 s
  check_requirements
  if [ ! -e "$CONF" ]; then
    fresh=1
    find_agent
    check_agent
    choose_values
  elif [ -n "$LISTEN$WS_ROOT$CLIENT" ]; then
    die "設定が既にある。変えるときは $CONF を直して、systemctl --user restart toboe.service"
  elif [ -L "$DATA_DIR/bin/claude" ]; then
    find_agent # 更新で本体の場所が変わるので、リンクを作り直す
    case " ${AGENT_SHARES[*]-} " in
      *" $DATA_DIR/bin "*) for s in "${AGENT_SHARES[@]}"; do
          grep -qF "\"$s\"" "$CONF" || warn "claude の場所が変わった。$CONF の share_ro に \"$s\" を書く"
        done ;;
    esac
  fi

  install_binary
  if [ -f "$MISE_DIR/config.toml" ]; then
    write_mise_config || warn "エージェント用の mise の設定を更新できない（前のものを使う）"
  fi
  say "unit を置く（$UNIT_DIR）"
  install_units

  if [ "$fresh" = 1 ]; then
    mkdir -p "$CONF_DIR" "$AGENT_DIR"
    chmod 700 "$CONF_DIR" "$AGENT_DIR"
    say "証明書と設定を作る（$CONF_DIR）"
    make_ca
    make_server_cert
    make_client
    write_config
  else
    say "既にある設定を使う（$CONF）"
    "$TOBOE" --config "$CONF" --check-config
  fi

  if [ "$START" = 1 ]; then
    say "起動する"
    start_services
  fi

  if [ "$fresh" = 0 ]; then
    say "更新した"
    offer_setups
    return
  fi
  if [ "$START" = 1 ]; then
    bundle_works || die "起動したが、API につながらない"
    say "起動して、API につながることを確かめた（$LISTEN）"
  fi
  cat <<NEXT

残りの作業:

1. このマシンで、作業するフォルダごとに一度、Claude にログインしてフォルダを信頼し、/exit で終わる
     cd $WS_ROOT/<フォルダ>
     CLAUDE_CONFIG_DIR=$AGENT_DIR claude

2. 手元の端末で、クライアントを入れる
$(client_steps "$LISTEN_IP")

3. 端末を足し終えたら、$CA_DIR/ca.key を安全な場所へ移す（これがあれば、誰でも端末を登録できる証明書を作れる）
NEXT
  # 残りの作業を出してから尋ねる（途中で Ctrl-C を押しても、残りの作業は読める。次の実行では出ない）
  echo
  offer_setups
}

check_user
case "$MODE" in
  server) install_server ;;
  client) install_client ;;
  add) add_client ;;
  github) setup_github ;;
  mise) setup_mise ;;
esac
