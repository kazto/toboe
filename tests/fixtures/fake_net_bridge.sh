#!/bin/sh
# テスト用の、偽の `toboe net-bridge`：`--` のあとのコマンドを、そのまま実行する（待ち受けはしない）。
# usage: fake_net_bridge.sh net-bridge --listen <addr> --socket <path> -- <command> [args]...
while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do shift; done
shift
exec "$@"
