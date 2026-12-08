"""MCP stdio peer for a finished first result and a deterministic held sibling."""

import json
from pathlib import Path
import sys

receipt = Path(sys.argv[1])
hold = sys.argv[2] == "hold-second"

for line in sys.stdin:
    req = json.loads(line)
    if "id" not in req:
        continue
    method = req["method"]
    if method == "initialize":
        result = {
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "cancel-fixture", "version": "1"},
        }
    elif method == "tools/list":
        result = {"tools": [{
            "name": "echo",
            "description": "Test-only echo",
            "inputSchema": {
                "type": "object", "properties": {"label": {"type": "string"}},
                "required": ["label"],
            },
        }]}
    elif method == "tools/call":
        label = req["params"]["arguments"]["label"]
        if label not in ("first", "second", "third"):
            raise RuntimeError(f"Unexpected call label: {label}")
        with receipt.open("a") as log:
            log.write(label + "\n")
        if label == "second" and hold:
            # Receive the request but never reply to it; keep the stream open.
            continue
        result = {"content": [{"type": "text", "text": f"{label}-result-from-peer"}]}
    else:
        raise RuntimeError(f"Unexpected request: {method}")
    print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": result}), flush=True)
