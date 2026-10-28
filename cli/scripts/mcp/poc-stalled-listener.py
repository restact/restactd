"""A subscriptions/listen client that reads the acknowledgement and then never reads again (used by poc-stalled-listener.sh).

Usage: python3 -I stuck_listener.py PORT RCVBUF
Prints "ACK" once acknowledged, then sleeps holding the socket open.
"""
import json
import socket
import sys
import time

port = int(sys.argv[1])
rcvbuf = int(sys.argv[2])

meta = {
    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
    "io.modelcontextprotocol/clientCapabilities": {},
    "io.modelcontextprotocol/clientInfo": {"name": "stuck", "version": "0"},
}
body = json.dumps({
    "jsonrpc": "2.0",
    "id": 99,
    "method": "subscriptions/listen",
    "params": {"_meta": meta, "notifications": {"toolsListChanged": True}},
}).encode()

s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, rcvbuf)
s.connect(("127.0.0.1", port))
req = (
    "POST /mcp HTTP/1.1\r\n"
    f"Host: 127.0.0.1:{port}\r\n"
    "Content-Type: application/json\r\n"
    "Accept: application/json, text/event-stream\r\n"
    "MCP-Protocol-Version: 2026-07-28\r\n"
    "Mcp-Method: subscriptions/listen\r\n"
    f"Content-Length: {len(body)}\r\n"
    "\r\n"
).encode() + body
s.sendall(req)
buf = b""
while b"subscriptions/acknowledged" not in buf:
    chunk = s.recv(256)
    if not chunk:
        print("EOF before ack", flush=True)
        sys.exit(1)
    buf += chunk
print("ACK", flush=True)
# Never read again; keep the connection open.
while True:
    time.sleep(3600)
