#!/usr/bin/env bash
# toboe をこのマシンに入れて、起動するところまで行う。root は要らない。
# もう一度実行すると、実行ファイルと unit を更新する。設定・CA・証明書があれば、そのまま使う。
set -euo pipefail

usage() {
  cat <<'USAGE'
使い方: ./install.sh [オプション]

  --listen <IP[:ポート]>    待ち受けるアドレス（省くと Tailscale のものを使う。なければ尋ねる。ポートは 8443）
  --workspace-root <dir>    エージェントに作業させるフォルダの親（省くと尋ねる。既定は ~/src）
  --client <名前>           最初に登録する端末の名前（既定は laptop）
  --binary <path>           ビルドせずに、この実行ファイルを使う
  --no-start                ファイルを置くだけで、systemd には触らない
  -h, --help                この説明を出す

設定が既にあるとき、--listen・--workspace-root・--client は使えない（設定ファイルを直す）。
USAGE
}

say() { printf '\033[1m==>\033[0m %s\n' "$*"; }
warn() { printf '注意: %s\n' "$*" >&2; }
die() { printf 'エラー: %s\n' "$*" >&2; exit 1; }

LISTEN='' WS_ROOT='' CLIENT='' BINARY='' START=1
while [ $# -gt 0 ]; do
  case "$1" in
    --listen|--workspace-root|--client|--binary)
      [ $# -ge 2 ] || die "$1 には値が要る"
      case "$1" in
        --listen) LISTEN=$2 ;;
        --workspace-root) WS_ROOT=$2 ;;
        --client) CLIENT=$2 ;;
        --binary) BINARY=$2 ;;
      esac
      shift 2 ;;
    --no-start) START=0; shift ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; die "知らないオプション: $1" ;;
  esac
done

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
CONF_DIR="$HOME/.config/toboe"
CONF="$CONF_DIR/config.toml"
CA_DIR="$HOME/.config/toboe-ca"
UNIT_DIR="$HOME/.config/systemd/user"
DATA_DIR="$HOME/.local/share/toboe"
AGENT_DIR="$DATA_DIR/agents/claude"
TOBOE="$HOME/.local/bin/toboe"
umask 077

ask() { # ask <質問> <既定値>
  local answer
  [ -t 0 ] || return 1
  read -r -p "$1${2:+ [$2]}: " answer
  printf '%s' "${answer:-$2}"
}

# ---- 前提 ----

check_requirements() {
  local missing=() c
  [ "$(uname -s)" = Linux ] || die "Linux でだけ動く"
  [ "$(id -u)" != 0 ] || die "root ではなく、普段のユーザーで実行する"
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
  [[ "$CLIENT" =~ ^[A-Za-z0-9][A-Za-z0-9_-]{0,31}$ ]] || die "端末の名前は、英数字と - _ の 32 文字まで: $CLIENT"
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
  FINGERPRINT=$("$TOBOE" cert fingerprint "$CLIENT_DIR/$CLIENT.crt" | grep -oE '[0-9a-f]{64}' | head -n1)
  [ -n "$FINGERPRINT" ] || die "端末の証明書の指紋を求められない"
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

main() {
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
    return
  fi
  if [ "$START" = 1 ]; then
    "$TOBOE" ctl --url "$LISTEN" --ca "$CLIENT_DIR/ca.crt" --cert "$CLIENT_DIR/$CLIENT.crt" \
      --key "$CLIENT_DIR/$CLIENT.key" profiles >/dev/null || die "起動したが、API につながらない"
    say "起動して、API につながることを確かめた（$LISTEN）"
  fi
  cat <<NEXT

残りの作業:

1. このマシンで、作業するフォルダごとに一度、Claude にログインしてフォルダを信頼し、/exit で終わる
     cd $WS_ROOT/<フォルダ>
     CLAUDE_CONFIG_DIR=$AGENT_DIR claude

2. 手元の端末に、証明書一式をコピーして使う（端末にも toboe の実行ファイルが要る）
     scp -r $(id -un)@$LISTEN_IP:$CLIENT_DIR ~/toboe-client
     . ~/toboe-client/env
     toboe ctl start claude <フォルダ>

3. 端末を足し終えたら、$CA_DIR/ca.key を安全な場所へ移す（これがあれば、誰でも端末を登録できる証明書を作れる）
NEXT
}

main
