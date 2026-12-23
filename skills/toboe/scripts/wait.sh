#!/usr/bin/env bash
# セッションが、指示待ち（idle）・問い合わせ（blocked）・終了のどれかになるまで待つ。
#   wait.sh <session-id> [秒数]
# 状態を標準出力に 1 行で出す。終了コード: 0 idle / 10 blocked / 11 終了 / 12 時間切れ / 1 エラー
set -uo pipefail

ID="${1:-}"
LIMIT="${2:-90}"
INTERVAL="${TOBOE_WAIT_INTERVAL:-2}" # 確認の間隔（秒）
# 指示を送った直後は、まだ idle に見える。続けてこの回数だけ idle なら、本当に待っているとみなす
IDLE_COUNT=4
MAX_ERRORS=3

if [ -z "$ID" ] || ! [[ "$LIMIT" =~ ^[0-9]+$ ]]; then
  echo "usage: wait.sh <session-id> [seconds]" >&2
  exit 1
fi

idle=0
errors=0
status=unknown
SECONDS=0
while :; do
  if out=$(toboe ctl show "$ID" 2>&1); then
    errors=0
    status=$(sed -n 's/^ *"status": *"\([a-z]*\)".*/\1/p' <<<"$out" | head -n 1)
    status="${status:-unknown}"
  else
    # 一時的な失敗では、やめない
    errors=$((errors + 1))
    if [ "$errors" -ge "$MAX_ERRORS" ]; then
      printf '%s\n' "$out" >&2
      exit 1
    fi
    status=unknown
  fi

  case "$status" in
    idle)
      idle=$((idle + 1))
      if [ "$idle" -ge "$IDLE_COUNT" ]; then
        echo idle
        exit 0
      fi
      ;;
    blocked)
      idle=0
      # 答えた直後は、問い合わせが無いまま blocked が残る。答えるものがあるときだけ知らせる
      if [ -n "$(toboe ctl inquiries "$ID" 2>/dev/null)" ]; then
        echo blocked
        exit 10
      fi
      ;;
    exited | lost | stopping)
      echo "$status"
      exit 11
      ;;
    *) idle=0 ;;
  esac

  if [ "$SECONDS" -ge "$LIMIT" ]; then
    echo "timeout $status"
    exit 12
  fi
  sleep "$INTERVAL"
done
