"""Synthetic MCP stdio peer. Reads and writes JSON-RPC on pipes only."""

import json
import sys


def send(request_id, result):
    print(json.dumps({"jsonrpc": "2.0", "id": request_id, "result": result}), flush=True)


def reply(request):
    marker = request["params"]["arguments"]["marker"]
    send(request["id"], {"content": [{"type": "text", "text": marker}]})


pending = []
seen = set()
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    request_id = request["id"]
    if request_id in seen:
        raise RuntimeError(f"duplicate JSON-RPC request ID: {request_id}")
    seen.add(request_id)
    method = request["method"]
    if method == "initialize":
        send(request_id, {
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "synthetic-fast-peer", "version": "1"},
        })
    elif method == "tools/call" and request["params"]["name"] == "instant":
        reply(request)
    elif method == "tools/call" and request["params"]["name"] == "reverse":
        pending.append(request)
        if len(pending) == 4:
            for item in reversed(pending):
                reply(item)
            pending.clear()
    else:
        raise RuntimeError(f"unexpected request: {method}")
