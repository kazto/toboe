#!/usr/bin/env python3
"""テスト用の、偽の ACP アダプタ。

usage: fake_acp_agent.py <log-file> [mode]
  mode: (なし) 普通 / noauth: session/new を失敗させる / stubborn: 標準入力が閉じても終わらない
        askoncancel: session/cancel を受けたら許可要求を 1 つ送り、続けて "after-ask" を出力する。標準入力が閉じても終わらない
プロンプトの文字列で動きを決める:
  perm...   許可要求を 1 つ送る（選択肢 allow / always / deny）。答えが来たら、続きを送る
  perms N   許可要求を N 個、続けて送る。すべてに答えが来たら、ターンを終える
  exit      プロセスを終わらせる
  それ以外  "echo: <text>" を返して、ターンを終える
"""
import json
import sys
import time

log = sys.argv[1] if len(sys.argv) > 1 else None
mode = sys.argv[2] if len(sys.argv) > 2 else ""
pending = {}
left = {}
cancelled_turn = set()
next_id = 1000


def send(o):
    sys.stdout.write(json.dumps(o) + "\n")
    sys.stdout.flush()


def rec(s):
    if log:
        with open(log, "a") as f:
            f.write(s + "\n")


def chunk(text):
    send({"jsonrpc": "2.0", "method": "session/update", "params": {
        "sessionId": "sess_fake",
        "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}}})


for line in sys.stdin:
    m = json.loads(line)
    if "method" in m:
        meth = m["method"]
        if meth == "initialize":
            send({"jsonrpc": "2.0", "id": m["id"], "result": {
                "protocolVersion": 1, "agentCapabilities": {}, "authMethods": []}})
        elif meth == "session/new":
            if mode == "noauth":
                send({"jsonrpc": "2.0", "id": m["id"], "error": {"code": -32000, "message": "auth_required"}})
            else:
                send({"jsonrpc": "2.0", "id": m["id"], "result": {"sessionId": "sess_fake"}})
        elif meth == "session/prompt":
            text = m["params"]["prompt"][0]["text"]
            rec("prompt:" + text)
            if text.startswith("perm"):
                n = 1
                if text.startswith("perms "):
                    n = int(text.split()[1])
                pid = m["id"]
                left[pid] = n
                for i in range(n):
                    rid = next_id
                    next_id += 1
                    pending[rid] = pid
                    title = "Write " + text if n == 1 else "Write %s #%d" % (text, i + 1)
                    send({"jsonrpc": "2.0", "id": rid, "method": "session/request_permission", "params": {
                        "sessionId": "sess_fake",
                        "toolCall": {"toolCallId": "t%d" % (i + 1), "title": title, "kind": "edit",
                                     "rawInput": {"path": "a.txt"}},
                        "options": [
                            {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                            {"optionId": "always", "name": "Always allow", "kind": "allow_always"},
                            {"optionId": "deny", "name": "Reject", "kind": "reject_once"}]}})
                    rec("ask:" + str(rid))
            elif text == "exit":
                sys.exit(0)
            else:
                chunk("echo: " + text)
                send({"jsonrpc": "2.0", "id": m["id"], "result": {"stopReason": "end_turn"}})
        elif meth == "session/cancel":
            rec("cancel")
            if mode == "askoncancel":
                send({"jsonrpc": "2.0", "id": 5000, "method": "session/request_permission", "params": {
                    "sessionId": "sess_fake",
                    "toolCall": {"toolCallId": "t-late", "title": "Write late", "kind": "edit"},
                    "options": [{"optionId": "allow", "name": "Allow once", "kind": "allow_once"}]}})
                rec("ask:5000")
                chunk("after-ask")
    elif "result" in m or "error" in m:
        rid = m["id"]
        out = m.get("result", {}).get("outcome", {})
        rec("rid:" + str(rid))
        rec("outcome:" + json.dumps(out, sort_keys=True))
        pid = pending.pop(rid, None)
        if pid is not None:
            chunk("outcome: " + str(out.get("optionId") or out.get("outcome")))
            if out.get("outcome") == "cancelled":
                cancelled_turn.add(pid)
            left[pid] -= 1
            if left[pid] == 0:
                send({"jsonrpc": "2.0", "id": pid, "result": {
                    "stopReason": "cancelled" if pid in cancelled_turn else "end_turn"}})

if mode in ("stubborn", "askoncancel"):
    rec("stdin closed, staying alive")
    time.sleep(60)
