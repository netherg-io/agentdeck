import os
from pathlib import Path
import socket
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import admin
import relay


class RelaySettingsTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="ad-relay-")
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        config = root / "conf"
        config.mkdir()
        unit = root / "agent-approver-relay.service"
        paths = patch.multiple(
            admin, CONFIG=config, LIB=root / "lib", UNIT=unit,
            GROUP_DROP_IN=root / "unit.d" / "group.conf", WRAPPER=root / "agent-sudo",
            SOCKET=root / "relay.sock",
        )
        paths.start()
        self.addCleanup(paths.stop)
        self.sock = socket.socket(socket.AF_UNIX)
        self.addCleanup(self.sock.close)
        self.calls = []
        self.active = False
        self.enabled = False
        self.fail_enable = False
        self.owner = SimpleNamespace(pw_uid=os.getuid())
        fake_systemctl = patch.object(admin, "systemctl", self.systemctl)
        fake_systemctl.start()
        self.addCleanup(fake_systemctl.stop)

    def systemctl(self, command, *args, check=True):
        self.calls.append(command)
        if command == "is-active":
            return self.active
        if command == "is-enabled":
            return self.enabled
        if command == "enable":
            self.enabled = True
            if self.fail_enable:
                raise ValueError("mock start failure")
            self.active = True
            if not admin.SOCKET.exists():
                self.sock.close()
                self.sock = socket.socket(socket.AF_UNIX)
                self.addCleanup(self.sock.close)
                self.sock.bind(str(admin.SOCKET))
        if command in ("stop", "disable"):
            self.active = False
            admin.SOCKET.unlink(missing_ok=True)
        if command == "disable":
            self.enabled = False
        return True

    def request(self):
        return dict(socket="/run/user/1000/agentdeck/approver.sock", unit=admin.MARKER + "@UID@",
                    relay="relay", client="client", wrapper="#!/bin/bash\n" + admin.MARKER)

    def test_disable_removes_service_and_reenable_preserves_root_settings(self):
        hosts_file = admin.CONFIG / "hosts.json"
        admin.write_json(hosts_file, {"test": {"hostname": "test.example", "user": "test", "ssh_password": "value"}})
        initial = hosts_file.read_bytes()
        admin.enable(self.request(), self.owner)
        self.assertTrue(self.active)
        self.assertEqual(admin.UNIT.read_text(), admin.MARKER + str(self.owner.pw_uid))
        self.assertEqual(admin.read_json(admin.CONFIG / "relay.json")["broker_uid"], self.owner.pw_uid)
        admin.disable()
        admin.disable()
        self.assertFalse(self.active or self.enabled)
        self.assertFalse(any(path.exists() for path in (admin.UNIT, admin.SOCKET, admin.WRAPPER, admin.LIB)))
        admin.enable(self.request(), self.owner)
        self.assertTrue(self.active and self.enabled)
        self.assertEqual(hosts_file.read_bytes(), initial)
        self.assertEqual(hosts_file.stat().st_mode & 0o777, 0o600)

    def test_failed_enable_removes_partial_install(self):
        self.fail_enable = True
        with self.assertRaisesRegex(ValueError, "mock start failure"):
            admin.enable(self.request(), self.owner)
        self.assertFalse(self.active or self.enabled)
        self.assertFalse(admin.UNIT.exists())
        self.assertFalse(admin.WRAPPER.exists())
        self.assertFalse((admin.CONFIG / "relay.json").exists())

    def test_relay_rejects_broker_running_as_another_user(self):
        self.sock.bind(str(admin.SOCKET))
        self.sock.listen(1)
        with self.assertRaisesRegex(ConnectionError, "unexpected user"):
            relay.broker_request(str(admin.SOCKET), os.getuid() + 1, {}, None, None)

    def test_pending_reply_at_deadline_stops_polling(self):
        with (patch.object(relay.time, "monotonic", side_effect=[0, 59, 61]),
              patch.object(relay.time, "sleep") as sleep,
              patch.object(relay, "api_call", return_value={"state": "pending"}) as call):
            with self.assertRaisesRegex(ConnectionError, "deadline exceeded"):
                relay.poll_decision("http://localhost", "test", "request", 1)
            call.assert_called_once()
            sleep.assert_not_called()

    def test_sudo_password_overrides_do_not_change_hosts(self):
        hosts_file = admin.CONFIG / "hosts.json"
        hosts = {
            "test": {"hostname": "test.example", "user": "test", "port": 2222,
                     "ssh_password": "example-ssh", "sudo_password": "old-sudo"},
            "direct-root": {"hostname": "other.example", "user": "root"},
        }
        admin.write_json(hosts_file, hosts)
        before = hosts_file.stat()
        content = hosts_file.read_bytes()
        request = dict(operation="sudo-password", name="test",
                       endpoint=["test.example", "test", 2222], password="example-sudo")
        with patch.dict(os.environ, {"AGENT_APPROVER_HOSTS_CONFIG": str(hosts_file)}):
            self.assertEqual(relay.resolve_remote_host("test")[1]["sudo_password"], "old-sudo")
            summary = admin.sudo_settings(request)
            self.assertEqual([host["name"] for host in summary], ["test"])
            self.assertTrue(summary[0]["sudo_password_set"])
            self.assertNotIn("example-sudo", str(summary))
            _, entry = relay.resolve_remote_host("test")
            self.assertEqual(entry["ssh_password"], "example-ssh")
            self.assertEqual(entry["sudo_password"], "example-sudo")
            self.assertEqual((admin.CONFIG / "sudo-passwords.json").stat().st_mode & 0o777, 0o600)
            summary = admin.sudo_settings(dict(request, password=""))
            self.assertFalse(summary[0]["sudo_password_set"])
            self.assertEqual(relay.resolve_remote_host("test")[1]["sudo_password"], "")
            self.assertEqual(hosts_file.read_bytes(), content)
            self.assertEqual(hosts_file.stat().st_mtime_ns, before.st_mtime_ns)
            self.assertEqual(hosts_file.stat().st_mode, before.st_mode)

            admin.sudo_settings(request)
            hosts["test"]["hostname"] = "replacement.example"
            del hosts["test"]["sudo_password"]
            admin.write_json(hosts_file, hosts)
            self.assertNotIn("sudo_password", relay.resolve_remote_host("test")[1])
            with self.assertRaisesRegex(ValueError, "Host configuration changed"):
                admin.sudo_settings(request)
