#!/usr/bin/env python3
"""Device root relay: relay.sock -> approval API over HTTPS, executes approved script.

For kind "root" the request is posted as kind "approve" with a fresh nonce;
the script runs locally as root ONLY if the API answers approved with the
same nonce and sha256(script utf-8). Other kinds pass through untouched.
Stdlib only (urllib).
"""
import grp
import hashlib
import json
import os
import re
import secrets
import select
import shlex
import shutil
import socket
import struct
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

MAX_BYTES = 256 * 1024
DEFAULT_SOCKET = "/run/agent-approver/relay.sock"
DEFAULT_CONFIG = "/etc/agent-approver/relay.json"
DEFAULT_HOSTS_CONFIG = "/etc/agent-approver/hosts.json"
DEFAULT_CP_CONSOLE_CONFIG = "/etc/agent-approver/cp-console.json"
DEFAULT_KNOWN_HOSTS = "/etc/agent-approver/known_hosts"
LOCAL_HOSTS = {"", "local", "localhost", "127.0.0.1", "::1"}
HOST_NAME_RE = re.compile(r"^[A-Za-z0-9._-]{1,64}$")
HTTP_TIMEOUT = 30
POLL_WAIT = 25
EXEC_ENV = {
    "PATH": "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    "LANG": "C.UTF-8",
    "HOME": "/root",
}
# Console lines the relay may show and execute: one line as typed, at most
# 1000 chars, like the MCP tool and CP agree (cpv2/core.py CONSOLE_READ_ONLY
# re-checks the scope; the relay never decides what is read-only).
CP_CONSOLE_LINE_MAX = 1000
CP_CONSOLE_OUTPUT_MAX = 8192
CP_CONSOLE_SETTLED = {"effective", "rejected", "unknown", "expired", "partial"}
CP_CONSOLE_LOOPBACK = {"127.0.0.1", "localhost", "[::1]", "::1"}


def clamp_timeout(v):
    try:
        v = int(v)
    except (TypeError, ValueError):
        return 600
    return max(30, min(1800, v))


def result_line(**kw):
    return (json.dumps({"type": "result", **kw}) + "\n").encode()


def load_config():
    path = os.environ.get("AGENT_APPROVER_RELAY_CONFIG", DEFAULT_CONFIG)
    with open(path, "r", encoding="utf-8") as f:
        cfg = json.load(f)
    broker_socket = cfg.get("broker_socket", "")
    if isinstance(broker_socket, str) and broker_socket.strip():
        host = cfg.get("host", "local")
        if not isinstance(host, str) or not host.strip():
            host = "local"
        return {
            "mode": "broker",
            "broker_socket": broker_socket.strip(),
            "broker_uid": cfg.get("broker_uid"),
            "host": host.strip(),
        }
    url = cfg.get("url", "").rstrip("/")
    token = cfg.get("token", "")
    if not url or not token:
        raise ValueError("bad relay config")
    return {"mode": "http", "url": url, "token": token}


def broker_request(broker_socket, broker_uid, body, client_conn, send):
    """Send one approval request to the local Unix socket broker and wait for result.

    Forwards pending keepalives to client_conn and closes the broker socket immediately
    if client_conn performs a full disconnect so Telegram buttons are cancelled.
    """
    bs = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        bs.settimeout(10.0)
        try:
            bs.connect(broker_socket)
            if broker_uid is not None:
                _, peer_uid, _ = struct.unpack("3i", bs.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
                if peer_uid != broker_uid:
                    raise ConnectionError("broker is running under an unexpected user")
            bs.sendall((json.dumps(body) + "\n").encode("utf-8"))
        except OSError as e:
            raise ConnectionError("broker connect failed: %s" % str(e)[:120])
        bs.setblocking(False)
        poller = select.poll()
        poller.register(bs, select.POLLIN | select.POLLERR | select.POLLHUP)
        poller.register(client_conn, select.POLLERR | select.POLLHUP)
        bs_fd = bs.fileno()
        client_fd = client_conn.fileno()
        buf = b""
        while True:
            events = poller.poll(5000)
            for fd, ev in events:
                if fd == client_fd and (ev & (select.POLLERR | select.POLLHUP)):
                    return None
                if fd == bs_fd:
                    try:
                        chunk = bs.recv(65536)
                    except BlockingIOError:
                        continue
                    except OSError as e:
                        raise ConnectionError("broker read failed: %s" % str(e)[:120])
                    if not chunk:
                        raise ConnectionError("broker closed connection before result")
                    buf += chunk
                    while b"\n" in buf:
                        raw_line, buf = buf.split(b"\n", 1)
                        line = raw_line.decode("utf-8", errors="replace").strip()
                        if not line:
                            continue
                        try:
                            msg = json.loads(line)
                        except ValueError:
                            continue
                        t = msg.get("type")
                        if t == "pending":
                            if not send(line):
                                return None
                        elif t == "result":
                            return msg
    finally:
        try:
            bs.close()
        except OSError:
            pass


def api_call(method, url, token, body=None):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(url, data=data, method=method)
    req.add_header("Authorization", "Bearer " + token)
    if data is not None:
        req.add_header("Content-Type", "application/json")
    with urllib.request.urlopen(req, timeout=HTTP_TIMEOUT) as r:
        raw = r.read()
        if r.status == 204 or not raw:
            return None
        return json.loads(raw.decode("utf-8"))


def post_request(base, token, body):
    try:
        resp = api_call("POST", base + "/api/request", token, body)
    except urllib.error.HTTPError as e:
        if e.code == 401:
            raise LookupError("unauthorized")
        raise ConnectionError("api request failed: HTTP %s" % e.code)
    except (OSError, ValueError) as e:
        raise ConnectionError("api request failed: %s" % str(e)[:120])
    if not isinstance(resp, dict) or not resp.get("id"):
        raise ConnectionError("api request failed: bad response")
    return resp["id"]


def poll_decision(base, token, rid, timeout):
    """Poll until a final decision dict or raise. Transient errors retry."""
    deadline = time.monotonic() + timeout + 60
    backoff = 1.0
    while True:
        try:
            q = urllib.parse.urlencode({"id": rid, "wait": POLL_WAIT})
            resp = api_call("GET", base + "/api/request?" + q, token)
        except urllib.error.HTTPError as e:
            if e.code == 401:
                raise LookupError("unauthorized")
            resp = None  # transient: fall through to retry
        except (OSError, ValueError):
            resp = None
        if isinstance(resp, dict):
            state = resp.get("state")
            if state == "pending":
                pass  # keep polling; no backoff needed, server long-polls
            elif state in ("approved", "denied", "timeout"):
                return resp
            # unknown shape: treat as transient
            resp = None
        if resp is None:
            if time.monotonic() >= deadline:
                raise ConnectionError("api poll failed: deadline exceeded")
            time.sleep(backoff)
            backoff = min(backoff * 2, 5.0)
            continue


def post_result(base, token, rid, exit_code):
    try:
        api_call("POST", base + "/api/result", token,
                 {"id": rid, "exit": exit_code})
    except (OSError, ValueError, LookupError):
        pass  # result reporting is best-effort; local result still counts


def cp_console_line(line):
    """One console line as typed; anything else never reaches approval."""
    import unicodedata
    if not isinstance(line, str):
        raise ValueError("bad console line")
    if (
        not line
        or len(line) > CP_CONSOLE_LINE_MAX
        or any(unicodedata.category(c) == "Cc" for c in line)
    ):
        raise ValueError("bad console line")
    return line


def cp_console_text(target, line):
    return "CP console [%s]:\n%s" % (target, line)


def load_cp_console():
    """Root-only CP console config: internal URL, run-token file, targets.

    The owner PC never holds the run token: only this relay (root on the
    homeserver) reads it, after the owner's Telegram approval.
    """
    path = os.environ.get("AGENT_APPROVER_CP_CONSOLE_CONFIG",
                          DEFAULT_CP_CONSOLE_CONFIG)
    with open(path, "r", encoding="utf-8") as f:
        cfg = json.load(f)
    url = str(cfg.get("url", "")).rstrip("/")
    host = urllib.parse.urlsplit(url).hostname or ""
    if not url or not (
        url.startswith("https://")
        or (url.startswith("http://") and host in CP_CONSOLE_LOOPBACK)
    ):
        raise ValueError("bad console url")
    try:
        with open(cfg.get("token_file", ""), "r", encoding="utf-8") as f:
            bearer = f.read().strip()
    except OSError:
        raise ValueError("bad console token file")
    if not bearer or any(c.isspace() for c in bearer):
        raise ValueError("bad console token file")
    targets = cfg.get("targets")
    if not isinstance(targets, dict) or not targets:
        raise ValueError("bad console targets")
    for name, dest in targets.items():
        if (
            not isinstance(dest, dict)
            or not dest.get("consumerId")
            or not dest.get("generation")
        ):
            raise ValueError("bad console targets")
    return url, bearer, targets


def cp_http(url, bearer, path, body=None, timeout=HTTP_TIMEOUT):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(url + path, data=data,
                                 method="POST" if body is not None else "GET")
    req.add_header("Authorization", "Bearer " + bearer)
    if data is not None:
        req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            raw = r.read()
    except urllib.error.HTTPError as e:
        try:
            detail = json.loads(e.read().decode() or "{}")
            code = detail.get("error", "")
        except (ValueError, OSError):
            code = ""
        raise ConnectionError("CP %s: HTTP %s%s" % (
            path, e.code, (" " + code) if code else ""))
    except (OSError, ValueError) as e:
        raise ConnectionError("CP %s: %s" % (path, str(e)[:120]))
    try:
        return json.loads(raw.decode() or "{}")
    except ValueError:
        raise ConnectionError("CP %s: bad response" % path)


def execute_cp_console(url, bearer, targets, target, line, timeout, send):
    """After approval: run the exact line on CP over the internal network."""
    try:
        dest = targets[target]
    except (KeyError, TypeError):
        send(json.dumps({"type": "result", "result": "error",
                          "error": "unknown console target"}))
        return
    try:
        receipt = cp_http(url, bearer, "/v2/actions/console.run", {
            "idempotencyKey": secrets.token_hex(16),
            "environment": "prod",
            "backend": "game",
            "consumerId": dest["consumerId"],
            "generation": dest["generation"],
            "command": line,
        })
        operation_id = receipt["operationId"]
        if not isinstance(operation_id, str):
            raise KeyError("operationId")
    except (ConnectionError, KeyError, TypeError):
        send(json.dumps({"type": "result", "result": "error",
                          "error": "CP console.run failed"}))
        return
    deadline = time.monotonic() + timeout
    status, output = "pending", ""
    try:
        while True:
            try:
                op = cp_http(url, bearer,
                             "/v2/operations/" + operation_id)
            except ConnectionError:
                op = None
            if isinstance(op, dict):
                status = op.get("status", "pending")
                receipts = op.get("receipts") or []
                last = receipts[-1] if receipts else {}
                result = last.get("result") if isinstance(last, dict) else None
                text = result.get("output") if isinstance(result, dict) else None
                if isinstance(text, str):
                    output = text
                if status in CP_CONSOLE_SETTLED:
                    break
            if time.monotonic() >= deadline:
                break
            time.sleep(1)
    except (OSError, ValueError, KeyError, TypeError):
        pass
    send(json.dumps({"type": "result", "result": "approved",
                     "status": status,
                     "output": output[:CP_CONSOLE_OUTPUT_MAX]}))


SWEEP_WAKE = threading.Event()


def sweeper():
    """Ask the API to delete closed requests when due; it answers ms until the next one."""
    while True:
        SWEEP_WAKE.clear()
        delay = None
        try:
            cfg = load_config()
            if cfg["mode"] != "http":
                delay = 300
            else:
                resp = api_call("POST", cfg["url"] + "/api/sweep", cfg["token"], {})
                if isinstance(resp, dict) and isinstance(resp.get("next"), (int, float)):
                    delay = resp["next"] / 1000 + 1
        except (OSError, ValueError, LookupError):
            delay = 60
        SWEEP_WAKE.wait(delay)


def load_hosts_config():
    path = os.environ.get("AGENT_APPROVER_HOSTS_CONFIG", DEFAULT_HOSTS_CONFIG)
    with open(path, "r", encoding="utf-8") as f:
        data = json.load(f)
    if not isinstance(data, dict):
        raise ValueError("bad hosts config")
    return data


def sudo_password_override(name, entry):
    hosts = os.environ.get("AGENT_APPROVER_HOSTS_CONFIG", DEFAULT_HOSTS_CONFIG)
    path = os.path.join(os.path.dirname(hosts), "sudo-passwords.json")
    try:
        with open(path, encoding="utf-8") as f:
            passwords = json.load(f)
    except FileNotFoundError:
        return None
    except ValueError:
        raise ValueError("bad sudo passwords config") from None
    if not isinstance(passwords, dict):
        raise ValueError("bad sudo passwords config")
    saved = passwords.get(name)
    endpoint = [str(entry["hostname"]), str(entry["user"]), int(entry.get("port", 22))]
    if isinstance(saved, dict) and saved.get("endpoint") == endpoint:
        password = saved.get("password")
        if not isinstance(password, str):
            raise ValueError("bad sudo password entry")
        return password
    return None


def resolve_remote_host(host_name):
    if not isinstance(host_name, str):
        raise ValueError("bad host")
    name = host_name.strip()
    if name.lower() in LOCAL_HOSTS:
        return None
    if not HOST_NAME_RE.fullmatch(name):
        raise ValueError("invalid host name")
    hosts = load_hosts_config()
    entry = hosts.get(name)
    if not isinstance(entry, dict) or not entry.get("hostname") or not entry.get("user"):
        raise KeyError("unknown remote host: %s" % name)
    if entry.get("sudo", entry["user"] != "root"):
        password = sudo_password_override(name, entry)
        if password is not None:
            entry = dict(entry, sudo_password=password)
    return name, entry


REMOTE_SUDO_RUNNER = (
    "import json,os,shutil,subprocess,sys,tempfile\n"
    "d=json.loads(sys.stdin.readline())\n"
    "pw=d.get('pw') or ''\n"
    "sf=tempfile.TemporaryFile()\n"
    "sf.write(d['script'].encode('utf-8'))\n"
    "sf.seek(0)\n"
    "td=None\n"
    "try:\n"
    " if subprocess.run(['sudo','-n','true'],stdin=subprocess.DEVNULL,"
    "stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL).returncode==0:\n"
    "  p=subprocess.run(['sudo','-n','bash','-s'],stdin=sf)\n"
    " elif pw:\n"
    "  td=tempfile.mkdtemp(prefix='agent-sudo-ap-');os.chmod(td,0o700)\n"
    "  pf=os.path.join(td,'p');ap=os.path.join(td,'a')\n"
    "  open(pf,'w').write(pw);os.chmod(pf,0o600)\n"
    "  open(ap,'w').write('#!/bin/sh\\ncat '+pf+'\\n');os.chmod(ap,0o700)\n"
    "  env=dict(os.environ,SUDO_ASKPASS=ap)\n"
    "  p=subprocess.run(['sudo','-k','-A','bash','-s'],stdin=sf,env=env)\n"
    " else:\n"
    "  sys.stderr.write('remote sudo requires password (not configured)\\n');sys.exit(1)\n"
    " sys.exit(p.returncode)\n"
    "finally:\n"
    " sf.close()\n"
    " if td: shutil.rmtree(td,ignore_errors=True)\n"
)


def _stream_process(p, send, stdin_bytes=None):
    """Feed optional stdin_bytes, stream stdout/stderr live via send, return exit code."""
    import base64
    lock = threading.Lock()
    alive = True

    def pump(stream, name):
        while True:
            data = stream.read(65536)
            if not data:
                return
            line = json.dumps({"type": "out", "stream": name,
                               "data": base64.b64encode(data).decode()})
            with lock:
                if alive:
                    if not send(line):
                        pass  # client gone; script still runs to completion

    ts = [threading.Thread(target=pump, args=(p.stdout, "stdout")),
          threading.Thread(target=pump, args=(p.stderr, "stderr"))]
    for t in ts:
        t.start()
    if stdin_bytes is not None and p.stdin is not None:
        try:
            p.stdin.write(stdin_bytes)
            p.stdin.flush()
        except OSError:
            pass
        finally:
            try:
                p.stdin.close()
            except OSError:
                pass
    p.wait()
    for t in ts:
        t.join()
    with lock:
        alive = False
    return p.returncode if p.returncode >= 0 else 128 - p.returncode


def execute_script(script, send):
    """Run bash -c script as root; stream out lines live via send; return exit."""
    p = subprocess.Popen(
        ["bash", "-c", script], cwd="/", env=EXEC_ENV,
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    return _stream_process(p, send)


def execute_remote_ssh(host_cfg, script, send):
    """Run approved script as root on a remote host over SSH using root-only creds."""
    ssh_bin = os.environ.get("AGENT_APPROVER_SSH_BIN", "ssh")
    hostname = str(host_cfg["hostname"])
    user = str(host_cfg["user"])
    port = int(host_cfg.get("port", 22))
    key_file = host_cfg.get("key_file") or ""
    key_passphrase = host_cfg.get("key_passphrase") or ""
    ssh_password = host_cfg.get("ssh_password") or ""
    sudo_password = host_cfg.get("sudo_password") or ""
    use_sudo = bool(host_cfg.get("sudo", user != "root"))
    known_hosts = str(host_cfg.get("known_hosts") or DEFAULT_KNOWN_HOSTS)

    cmd = [
        ssh_bin,
        "-T",
        "-p", str(port),
        "-o", "ConnectTimeout=15",
        "-o", "ServerAliveInterval=30",
        "-o", "ServerAliveCountMax=3",
        "-o", "StrictHostKeyChecking=yes",
        "-o", "UserKnownHostsFile=" + known_hosts,
    ]
    if key_file:
        cmd += ["-i", str(key_file), "-o", "IdentitiesOnly=yes"]

    askpass_secret = key_passphrase or ssh_password
    env = dict(EXEC_ENV)
    tmp_dir = None
    try:
        if askpass_secret:
            tmp_dir = tempfile.mkdtemp(prefix="agent-approver-askpass-")
            os.chmod(tmp_dir, 0o700)
            sec_file = os.path.join(tmp_dir, "secret")
            ap_file = os.path.join(tmp_dir, "askpass.sh")
            with open(sec_file, "w", encoding="utf-8") as f:
                f.write(askpass_secret)
            os.chmod(sec_file, 0o600)
            with open(ap_file, "w", encoding="utf-8") as f:
                f.write("#!/bin/sh\ncat %s\n" % shlex.quote(sec_file))
            os.chmod(ap_file, 0o700)
            env["SSH_ASKPASS"] = ap_file
            env["SSH_ASKPASS_REQUIRE"] = "force"
            env["DISPLAY"] = "none"
            if not key_file:
                cmd += ["-o", "PubkeyAuthentication=no"]
        else:
            cmd += ["-o", "BatchMode=yes"]

        if use_sudo:
            remote_cmd = "python3 -c " + shlex.quote(REMOTE_SUDO_RUNNER)
            stdin_bytes = (json.dumps({"pw": sudo_password, "script": script}) + "\n").encode("utf-8")
        else:
            remote_cmd = "bash -s"
            stdin_bytes = script.encode("utf-8")

        cmd += ["--", "%s@%s" % (user, hostname), remote_cmd]
        p = subprocess.Popen(
            cmd,
            cwd="/",
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
        return _stream_process(p, send, stdin_bytes=stdin_bytes)
    finally:
        if tmp_dir:
            shutil.rmtree(tmp_dir, ignore_errors=True)


def handle(conn):
    try:
        _handle(conn)
    finally:
        SWEEP_WAKE.set()
        try:
            conn.close()
        except OSError:
            pass


def _handle(conn):
    try:
        f = conn.makefile("r", encoding="utf-8", newline="\n")
        raw = f.readline(MAX_BYTES + 2)
    except OSError:
        return
    if not raw:
        return
    if len(raw.encode()) > MAX_BYTES + 1 or not raw.endswith("\n"):
        try:
            conn.sendall(result_line(result="error", error="oversize request"))
        except OSError:
            pass
        return
    try:
        req = json.loads(raw)
        kind = req.get("kind")
        if kind not in ("root", "approve", "confirm", "secret", "cp-console"):
            raise ValueError("unknown kind")
        script = req.get("script", "")
        if kind in ("root", "approve") and not isinstance(script, str):
            raise ValueError("bad script")
        if kind == "cp-console":
            target = req.get("target", "")
            line = cp_console_line(req.get("line", ""))
            if not isinstance(target, str) or not target or len(target) > 64:
                raise ValueError("bad console target")
    except (ValueError, AttributeError):
        try:
            conn.sendall(result_line(result="error", error="malformed request"))
        except OSError:
            pass
        return

    if "timeout" in req:
        req["timeout"] = clamp_timeout(req.get("timeout"))
    else:
        req["timeout"] = 600

    def send(obj):
        try:
            conn.sendall((obj + "\n").encode())
            return True
        except OSError:
            return False  # client went away; keep going, never kill root work

    try:
        cfg = load_config()
    except (OSError, ValueError) as e:
        send(json.dumps({"type": "result", "result": "error",
                         "error": "relay config: %s" % str(e)[:120]}))
        return

    remote_host = None
    if kind in ("root", "approve") and req.get("host") is not None:
        try:
            remote_host = resolve_remote_host(req.get("host"))
        except (OSError, ValueError, KeyError) as e:
            send(json.dumps({"type": "result", "result": "error",
                             "error": str(e)[:120]}))
            return

    is_broker = cfg["mode"] == "broker"
    extra = {}
    if is_broker:
        extra["host"] = remote_host[0] if remote_host else cfg["host"]
        for k in ("thread_id", "app"):
            if isinstance(req.get(k), str) and req[k].strip():
                extra[k] = req[k].strip()

    if kind in ("root", "approve"):
        nonce = secrets.token_hex(8)
        body = {"kind": "approve", "reason": req.get("reason", ""),
                "script": script, "nonce": nonce, "timeout": req["timeout"],
                **extra}
        held = script
    elif kind == "cp-console":
        # Same approval shape and nonce+sha256 binding as root: the owner
        # sees the exact line and target, the relay runs exactly that.
        try:
            url, bearer, targets = load_cp_console()
            script = cp_console_text(target, line)
            if target not in targets:
                raise ValueError("unknown console target")
        except (OSError, ValueError) as e:
            send(json.dumps({"type": "result", "result": "error",
                             "error": "console not configured"}))
            return
        nonce = secrets.token_hex(8)
        if is_broker:
            body = {"kind": "cp-console", "reason": req.get("reason", ""),
                    "target": target, "line": line, "nonce": nonce,
                    "timeout": req["timeout"], **extra}
        else:
            body = {"kind": "approve", "reason": req.get("reason", ""),
                    "script": script, "nonce": nonce, "timeout": req["timeout"]}
        held = script
    elif kind == "confirm":
        nonce, held = None, None
        body = {"kind": "confirm", "title": req.get("title", ""),
                "text": req.get("text", ""), "timeout": req["timeout"], **extra}
        if is_broker and isinstance(req.get("reason"), str) and req["reason"]:
            body["reason"] = req["reason"]
    else:
        nonce, held = None, None
        body = {"kind": "secret", "title": req.get("title", ""),
                "text": req.get("text", ""), "timeout": req["timeout"], **extra}
        if is_broker and isinstance(req.get("reason"), str) and req["reason"]:
            body["reason"] = req["reason"]

    if is_broker:
        try:
            final = broker_request(cfg["broker_socket"], cfg["broker_uid"], body, conn, send)
        except ConnectionError as e:
            send(json.dumps({"type": "result", "result": "error", "error": str(e)}))
            return
        if final is None:
            return
        state = final.get("result")
        if state == "error":
            send(json.dumps({"type": "result", "result": "error",
                             "error": final.get("error") or "broker error"}))
            return
        rid = None
    else:
        base, token = cfg["url"], cfg["token"]
        try:
            rid = post_request(base, token, body)
        except LookupError:
            send(json.dumps({"type": "result", "result": "error",
                             "error": "api: unauthorized (401)"}))
            return
        except ConnectionError as e:
            send(json.dumps({"type": "result", "result": "error", "error": str(e)}))
            return
        if not send(json.dumps({"type": "pending", "id": rid})):
            return

        try:
            final = poll_decision(base, token, rid, req["timeout"])
        except LookupError:
            send(json.dumps({"type": "result", "result": "error",
                             "error": "api: unauthorized (401)"}))
            return
        except ConnectionError as e:
            send(json.dumps({"type": "result", "result": "error", "error": str(e)}))
            return
        state = final.get("state")

    if state in ("denied", "timeout"):
        send(json.dumps({"type": "result", "result": state}))
        return
    if state != "approved":
        send(json.dumps({"type": "result", "result": "error",
                         "error": "api: bad decision"}))
        return
    if kind in ("confirm",):
        send(json.dumps({"type": "result", "result": "approved"}))
        return
    if kind == "secret":
        out = {"type": "result", "result": "approved"}
        if "value" in final:
            out["value"] = final["value"]
        send(json.dumps(out))
        return
    # Verify before executing: nonce echo and hash of the exact held script.
    want = hashlib.sha256(held.encode("utf-8")).hexdigest()
    if final.get("nonce") != nonce or final.get("sha256") != want:
        send(json.dumps({"type": "result", "result": "error",
                         "error": "approval mismatch: nonce/sha256"}))
        return
    if kind == "cp-console":
        execute_cp_console(url, bearer, targets, target, line,
                           req["timeout"], send)
        return
    if remote_host is not None:
        outs_code = execute_remote_ssh(remote_host[1], held, send)
    else:
        outs_code = execute_script(held, send)
    if not is_broker and rid is not None:
        post_result(cfg["url"], cfg["token"], rid, outs_code)
    send(json.dumps({"type": "result", "result": "approved", "exit": outs_code}))


def main():
    path = os.environ.get("AGENT_APPROVER_RELAY_SOCKET", DEFAULT_SOCKET)
    try:
        os.makedirs(os.path.dirname(path), exist_ok=True)
    except OSError:
        pass
    try:
        os.unlink(path)
    except OSError:
        pass
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(path)
    uid = os.environ.get("AGENT_APPROVER_UID")
    group = os.environ.get("AGENT_APPROVER_GROUP")
    if uid is not None and group is None:
        os.chown(path, int(uid), 0)
        os.chmod(path, 0o600)
    else:
        try:
            os.chown(path, 0, grp.getgrnam(group or "agent-approver").gr_gid)
        except (KeyError, OSError):
            if uid is not None:
                raise
        os.chmod(path, 0o660)
    srv.listen(50)
    threading.Thread(target=sweeper, daemon=True).start()
    while True:
        conn, _ = srv.accept()
        threading.Thread(target=handle, args=(conn,), daemon=True).start()


if __name__ == "__main__":
    main()
