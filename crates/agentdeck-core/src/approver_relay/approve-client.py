#!/usr/bin/env python3
"""Tiny stdlib client for the laptop approver relay.

Default mode: read one request JSON object from argv[1] or stdin, send it to
relay.sock, print the server lines to stdout unchanged. Exit 0 when a result
line arrived, 1 on protocol errors, 253 on connection errors.

Decode mode (for agent-sudo): `approve-client.py --decode` reads protocol
lines from stdin, writes "out" data to the real stdout/stderr, prints a
one-line pending note to stderr, and exits with the client exit code
(script status; 250 timeout; 251 denied; 253 error/unreachable).
"""
import base64
import json
import os
import socket
import sys

DEFAULT_SOCKET = "/run/agent-approver/relay.sock"


def decode_stream():
    code = 253
    for raw in sys.stdin:
        try:
            msg = json.loads(raw)
        except ValueError:
            continue
        t = msg.get("type")
        if t == "pending":
            sys.stderr.write("agent-sudo: waiting for approval in Telegram (id %s)\n"
                             % msg.get("id", "?"))
            sys.stderr.flush()
        elif t == "out":
            try:
                data = base64.b64decode(msg.get("data", ""))
            except (ValueError, TypeError):
                continue
            out = sys.stdout.buffer if msg.get("stream") == "stdout" else sys.stderr.buffer
            try:
                out.write(data)
                out.flush()
            except (BrokenPipeError, OSError):
                pass
        elif t == "result":
            r = msg.get("result")
            if r == "approved":
                code = int(msg.get("exit", 0)) if "exit" in msg else 0
            elif r == "denied":
                code = 251
            elif r == "timeout":
                code = 250
            else:
                code = 253
                err = msg.get("error")
                if err:
                    sys.stderr.write("agent-sudo: UNREACHABLE: %s\n" % err)
            break
    # Flush Python-level buffers before exiting with an arbitrary code.
    for f in (sys.stdout.buffer, sys.stderr.buffer):
        try:
            f.flush()
        except (BrokenPipeError, OSError):
            pass
    os._exit(code)


def main():
    if len(sys.argv) > 1 and sys.argv[1] == "--decode":
        decode_stream()
    if len(sys.argv) > 1:
        request = sys.argv[1]
    else:
        request = sys.stdin.read()
    request = request.strip() + "\n"
    path = os.environ.get("AGENT_APPROVER_RELAY_SOCKET", DEFAULT_SOCKET)
    try:
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(path)
    except OSError as e:
        sys.stderr.write("approve-client: cannot connect to %s: %s\n" % (path, e))
        return 253
    try:
        s.sendall(request.encode())
        f = s.makefile("r", encoding="utf-8", newline="\n")
        seen_result = False
        for line in f:
            sys.stdout.write(line if line.endswith("\n") else line + "\n")
            sys.stdout.flush()
            try:
                if json.loads(line).get("type") == "result":
                    seen_result = True
                    break
            except ValueError:
                pass
        return 0 if seen_result else 1
    except OSError as e:
        sys.stderr.write("approve-client: connection failed: %s\n" % e)
        return 253


if __name__ == "__main__":
    sys.exit(main())
