#!/bin/bash
# 偽の ACP アダプタ。子孫を残し、initialize と session/new だけ返す。
# usage: fake_acp_descendants.sh <workspace> [stay]
# stay のときは、標準入力が閉じても終わらない。
ws="$1"
mode="$2"

(
  trap '' HUP TERM
  while true; do
    date +%s%N > "$ws/alive-bg"
    sleep 0.2
  done
) &

setsid bash -c 'trap "" HUP TERM; while true; do date +%s%N > "$1/alive-setsid"; sleep 0.2; done' _ "$ws" &

json_id() {
  printf '%s' "$1" | sed -n 's/.*"id":[[:space:]]*\([^,}]*\).*/\1/p'
}

while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*|*'"method": "initialize"'*)
      id=$(json_id "$line")
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{},"authMethods":[]}}\n' "$id"
      ;;
    *'"method":"session/new"'*|*'"method": "session/new"'*)
      id=$(json_id "$line")
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"sess_fake"}}\n' "$id"
      ;;
  esac
done

if [ "$mode" = stay ]; then
  while true; do sleep 30; done
fi
