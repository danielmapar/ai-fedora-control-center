"""Black-box checks using the release scheduler and a private fake user manager."""
import fcntl
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SERVICE = ROOT / "systemd/ai-control-update.service"


class ScheduleTests(unittest.TestCase):
    def setUp(self):
        box = tempfile.TemporaryDirectory()
        self.addCleanup(box.cleanup)
        self.home = Path(box.name)
        self.bin = self.home / ".local/bin"
        self.bin.mkdir(parents=True)
        self.state = self.home / "scenarios"
        self.state.mkdir()
        self.timer = self.home / "custom/systemd/user/ai-control-update.timer"
        self.env = {"HOME": str(self.home), "PATH": f"{ROOT}/verify/fakebin:/usr/bin",
                    "XDG_CONFIG_HOME": str(self.home / "custom"), "XDG_DATA_HOME": str(self.home / "data"),
                    "DBUS_SESSION_BUS_ADDRESS": "unix:path=/dev/null"}
        shutil.copy2(ROOT / "target/release/ai-control-schedule", self.bin)
        shutil.copy2(ROOT / "verify/fake-updater.sh", self.bin / "ai-control-updater")
        units = self.home / "data/systemd/user"
        units.mkdir(parents=True)
        shutil.copy2(SERVICE, units)

    def cli(self, *args, ok=True):
        p = subprocess.run([ROOT / "app/ai-control", "schedule", *args], env=self.env,
                           capture_output=True, text=True, timeout=5, check=False)
        self.assertEqual(p.returncode == 0, ok, f"{args}: {p.stderr}")
        if ok:
            return json.loads(p.stdout)

    def test_01_defaults(self):
        self.assertEqual(self.cli()["time"], "09:00")
        self.assertFalse(self.cli("status")["active"])
        self.assertFalse(self.cli("off")["enabled"])
        self.assertFalse(self.timer.exists())

    def test_02_reject_unsafe_calendar(self):
        for args in (("daily",), ("weekly", "12:00"), ("daily", "12:00", "--now"),
                     ("daily", "12:34\nUnit=other.service"), ("daily", "*:*"), ("daily", "23:60")):
            self.cli(*args, ok=False)
        self.assertFalse(self.timer.exists())
        self.assertFalse((self.state / 'systemctl.log').exists())

    def test_03_save_retry_resume(self):
        self.assertTrue(self.cli("daily", "23:59")["active"])
        self.assertTrue(self.cli("daily", "23:59")["enabled"])
        self.assertEqual((self.state / "systemctl.log").read_text().count("restart "), 1)
        self.assertEqual(self.cli("daily", "00:00")["time"], "00:00")
        self.assertFalse(self.cli("off")["enabled"])
        self.assertFalse(self.cli("off")["active"])
        self.assertEqual(self.cli("status")["time"], "00:00")
        self.assertTrue(self.cli("daily", "00:00")["enabled"])
        self.assertEqual(len(list(self.timer.parent.glob("*.timer"))), 1)
        self.assertEqual(self.timer.stat().st_mode & 0o077, 0)

    def test_04_manager_failure_rolls_back(self):
        for op in ("daemon-reload", "enable", "restart"):
            (self.state / "fail-once").write_text(op)
            self.cli("daily", "10:30", ok=False)
            self.assertFalse(self.timer.exists())
            self.assertFalse((self.state / "enabled").exists())
        self.cli("daily", "01:00")
        for op in ("daemon-reload", "enable", "restart"):
            (self.state / "fail-once").write_text(op)
            self.cli("daily", "11:30", ok=False)
            self.assertTrue(self.cli()["active"])
            self.assertEqual(self.cli()["time"], "01:00")
        self.cli("off")
        (self.state / "fail-once").write_text("restart")
        self.cli("daily", "12:30", ok=False)
        self.assertFalse(self.cli()["enabled"])

    def test_05_duplicate_lock_and_foreign_file(self):
        self.timer.parent.mkdir(parents=True)
        fd = os.open(self.timer.parent, os.O_RDONLY)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX)
            self.cli("daily", "05:00", ok=False)
            self.assertFalse(self.timer.exists())
        finally:
            os.close(fd)
        self.timer.write_text("handmade")
        self.cli("daily", "10:00", ok=False)
        self.assertEqual(self.timer.read_text(), "handmade")

    def test_06_repair_inactive(self):
        self.cli("daily", "18:30")
        (self.state / "active").unlink()
        self.assertFalse(self.cli()["active"])
        self.assertTrue(self.cli("daily", "18:30")["active"])

    def test_07_missing_updater(self):
        (self.bin / "ai-control-updater").unlink()
        self.cli("daily", "05:00", ok=False)
        self.assertFalse(self.timer.exists())

    def test_08_units_and_calendar(self):
        self.cli("daily", "09:00")
        lines = self.timer.read_text().splitlines()
        self.assertIn("Persistent=true", lines)
        self.assertIn("WantedBy=timers.target", lines)
        calendar = [s.split("=", 1)[1] for s in lines if s.startswith("OnCalendar=")]
        self.assertEqual(calendar, ["*-*-* 09:00:00"])
        unit = SERVICE.read_text()
        calls = [s for s in unit.splitlines() if s.startswith("Exec")]
        self.assertEqual(calls, [
            "ExecStart=%h/.local/bin/ai-control-updater --no-sudo --cleanup none --snapshot-file none",
            "ExecStopPost=%h/.local/bin/ai-control-updater --check --stream --no-sudo --cleanup deep",
        ])
        for line in ("Type=oneshot", "StandardInput=null", "RestartForceExitStatus=3", "StartLimitBurst=4"):
            self.assertIn(line, unit.splitlines())
        if shutil.which("systemd-analyze"):
            for args in (["calendar", "--iterations=3", calendar[0]], ["--user", "verify", str(self.timer),
                           str(self.timer.with_suffix(".service"))]):
                # Verify with the temporary executable even before first installation.
                self.timer.with_suffix(".service").write_text(unit.replace("%h/", f"{self.home}/"))
                subprocess.run(["systemd-analyze", *args], check=True, stdout=subprocess.DEVNULL, timeout=10)


if __name__ == "__main__":
    unittest.main(verbosity=2)
