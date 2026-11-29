"""Owner-only settings entry point, invoked by pkexec with JSON on stdin."""
import fcntl
import json
import os
from pathlib import Path
import pwd
import re
import stat
import subprocess
import sys
import tempfile
import time

CONFIG = Path("/etc/agent-approver")
LIB = Path("/usr/local/lib/agent-approver")
UNIT = Path("/etc/systemd/system/agent-approver-relay.service")
GROUP_DROP_IN = UNIT.with_name(UNIT.name + ".d") / "group.conf"
WRAPPER = Path("/usr/local/bin/agent-sudo")
SOCKET = Path("/run/agent-approver/relay.sock")
MARKER = "# Managed by Agentdeck Approver\n"
LEGACY_EXEC = "ExecStart=/usr/local/lib/agent-approver/relay.py\n"
LOCAL = {"local", "localhost", "127.0.0.1", "::1"}


def read_json(path):
    try:
        with path.open(encoding="utf-8") as stream:
            result = json.load(stream)
    except FileNotFoundError:
        return {}
    except ValueError:
        raise ValueError(f"Invalid {path.name}") from None
    if not isinstance(result, dict):
        raise ValueError(f"Invalid {path.name}")
    return result


def atomic(path, value, mode):
    if path.is_file() and not path.is_symlink() and path.read_bytes() == value:
        path.chmod(mode)
        return False
    fd, temporary = tempfile.mkstemp(dir=path.parent)
    try:
        with os.fdopen(fd, "wb") as stream:
            os.fchmod(stream.fileno(), mode)
            stream.write(value)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    finally:
        Path(temporary).unlink(missing_ok=True)
    return True


def write_json(path, value):
    return atomic(path, (json.dumps(value, indent=2) + "\n").encode(), 0o600)


def systemctl(*args, check=True):
    result = subprocess.run(["/usr/bin/systemctl", *args], capture_output=True, timeout=45)
    if check and result.returncode:
        raise ValueError(f"systemctl {args[0]} {UNIT.name} failed")
    return result.returncode == 0


def check_unit():
    if UNIT.is_symlink():
        raise ValueError(f"Unexpected system unit link at {UNIT}")
    if UNIT.exists():
        source = UNIT.read_text()
        if not (source.startswith(MARKER) or LEGACY_EXEC in source):
            raise ValueError(f"Unrecognized service at {UNIT}; move it before enabling Approver")


def managed_wrapper():
    return (WRAPPER.is_file() and not WRAPPER.is_symlink()
            and WRAPPER.read_text(errors="replace").startswith("#!/bin/bash\n" + MARKER))


def configure_broker(socket, owner):
    if not isinstance(socket, str) or not socket.startswith("/") or "\0" in socket or len(socket.encode()) > 107:
        raise ValueError("Invalid broker socket path")
    relay_conf = CONFIG / "relay.json"
    config = read_json(relay_conf)
    config.update(broker_socket=socket, broker_uid=owner.pw_uid, host="local")
    return write_json(relay_conf, config)


def enable(request, owner):
    check_unit()
    if (WRAPPER.exists() or WRAPPER.is_symlink()) and not managed_wrapper():
        raise ValueError(f"{WRAPPER} is already in use by another installation")
    active = systemctl("is-active", "--quiet", UNIT.name, check=False)
    enabled = systemctl("is-enabled", "--quiet", UNIT.name, check=False)
    LIB.mkdir(mode=0o755, parents=True, exist_ok=True)
    relay = LIB / "relay.py"
    client = LIB / "approve-client.py"
    previous = {path: (path.read_bytes(), stat.S_IMODE(path.stat().st_mode)) if path.exists() else None
                for path in (UNIT, relay, client, WRAPPER, CONFIG / "relay.json")}
    try:
        configure_broker(request["socket"], owner)
        relay_changed = atomic(relay, request["relay"].encode(), 0o755)
        atomic(client, request["client"].encode(), 0o755)
        atomic(WRAPPER, request["wrapper"].encode(), 0o755)
        unit = request["unit"].replace("@UID@", str(owner.pw_uid))
        unit_changed = atomic(UNIT, unit.encode(), 0o644)
        systemctl("daemon-reload")
        systemctl("enable", "--now", UNIT.name)
        if active and (relay_changed or unit_changed):
            systemctl("restart", UNIT.name)
        for _ in range(40):
            if SOCKET.is_socket():
                break
            time.sleep(0.1)
        else:
            raise ValueError("Approver relay did not create its socket")
    except (ValueError, OSError, subprocess.SubprocessError):
        systemctl("stop", UNIT.name, check=False)
        if not enabled:
            systemctl("disable", UNIT.name, check=False)
        for path, saved in previous.items():
            if saved is None:
                path.unlink(missing_ok=True)
            else:
                atomic(path, *saved)
        systemctl("daemon-reload", check=False)
        if active:
            systemctl("start", UNIT.name, check=False)
        raise


def disable():
    if not UNIT.exists():
        return
    check_unit()
    systemctl("disable", "--now", UNIT.name)
    UNIT.unlink()
    if GROUP_DROP_IN.is_file() and re.fullmatch(
        r"\[Service\]\nEnvironment=AGENT_APPROVER_GROUP=[a-zA-Z0-9_.-]+\n?", GROUP_DROP_IN.read_text()
    ):
        GROUP_DROP_IN.unlink()
    if managed_wrapper():
        WRAPPER.unlink()
    for path in (LIB / "relay.py", LIB / "approve-client.py"):
        path.unlink(missing_ok=True)
    for directory in (GROUP_DROP_IN.parent, LIB):
        if directory.is_dir() and not any(directory.iterdir()):
            directory.rmdir()
    systemctl("daemon-reload")


def sudo_settings(request):
    hosts = read_json(CONFIG / "hosts.json")
    passwords_path = CONFIG / "sudo-passwords.json"
    passwords = read_json(passwords_path)
    endpoints = {}
    for name, entry in sorted(hosts.items()):
        if (name.lower() in LOCAL or not re.fullmatch(r"[A-Za-z0-9._-]{1,64}", name)
                or not isinstance(entry, dict) or not entry.get("hostname") or not entry.get("user")
                or not entry.get("sudo", entry["user"] != "root")):
            continue
        try:
            port = int(entry.get("port", 22))
        except (ValueError, TypeError, OverflowError):
            continue
        if 1 <= port <= 65535:
            endpoints[name] = [str(entry["hostname"]), str(entry["user"]), port]

    if request["operation"] == "sudo-password":
        name, password = request["name"], request["password"]
        endpoint = endpoints.get(name)
        if endpoint is None or endpoint != request["endpoint"]:
            raise ValueError("Host configuration changed; reload the host list before saving")
        if not isinstance(password, str) or len(password) > 4096 or any(c in password for c in "\r\n\0"):
            raise ValueError("Password contains an invalid character or is too long")
        passwords[name] = {"endpoint": endpoint, "password": password}
        write_json(passwords_path, passwords)

    result = []
    for name, endpoint in endpoints.items():
        saved = passwords.get(name, {})
        password = (saved.get("password") if isinstance(saved, dict) and saved.get("endpoint") == endpoint
                    else hosts[name].get("sudo_password"))
        result.append(dict(name=name, endpoint=endpoint, sudo_password_set=bool(password)))
    return result


def main():
    if os.geteuid() != 0 or "PKEXEC_UID" not in os.environ:
        raise ValueError("Owner authentication through Polkit is required")
    owner = pwd.getpwuid(int(os.environ["PKEXEC_UID"]))
    request = json.loads(sys.stdin.buffer.read(1024 * 1024 + 1))
    operation = request["operation"]
    if operation == "disable" and not UNIT.exists():
        return []
    CONFIG.mkdir(mode=0o700, exist_ok=True)
    if CONFIG.is_symlink() or CONFIG.stat().st_uid != 0:
        raise ValueError("Invalid owner or symlink at /etc/agent-approver")
    CONFIG.chmod(0o700)
    with (CONFIG / ".settings.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if operation == "enable":
            if LIB.exists() and (LIB.is_symlink() or LIB.stat().st_uid != 0 or LIB.stat().st_mode & 0o022):
                raise ValueError(f"Invalid ownership or permissions at {LIB}")
            enable(request, owner)
        elif operation == "disable":
            disable()
        elif operation == "broker":
            check_unit()
            configure_broker(request["socket"], owner)
        elif operation in ("list", "sudo-password"):
            return sudo_settings(request)
        else:
            raise ValueError("Unknown Approver settings operation")
    return []


if __name__ == "__main__":
    try:
        print(json.dumps(main()))
    except (KeyError, TypeError, ValueError, OSError, subprocess.SubprocessError) as error:
        print(str(error) if isinstance(error, ValueError) and not isinstance(error, json.JSONDecodeError)
              else "Unable to apply root relay settings", file=sys.stderr)
        sys.exit(1)
