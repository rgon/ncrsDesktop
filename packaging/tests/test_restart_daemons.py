"""packaging/ncrs-restart-daemons against a fake /proc and stub tools.

No real process is looked at, signalled or restarted: NCRS_PROC points at a
directory made here, and ncrs-ctl, systemctl and setpriv are shell stubs that
record how they were called.
"""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent.parent / "ncrs-restart-daemons"


class RestartDaemons(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.proc = self.root / "proc"
        self.run_user = self.root / "run"
        self.stubs = self.root / "stubs"
        self.calls = self.root / "calls"
        for d in (self.proc, self.run_user, self.stubs, self.root / "bin"):
            d.mkdir()
        self.bin = self.root / "bin" / "ncrs"
        self.bin.write_text("new")
        self.bin.chmod(0o755)
        self.uid, self.gid = os.getuid(), os.getgid()
        # A working hand-over: the daemon becomes the new binary.
        self.ctl(
            'ln -sfn "$NCRS_TEST_BIN" "$NCRS_TEST_PROC/$NCRS_TEST_PID/exe"'
        )
        self.stub("systemctl", f'echo "systemctl $*" >> {self.calls}')

    def stub(self, name, body):
        path = self.stubs / name
        path.write_text(f"#!/bin/sh\n{body}\n")
        path.chmod(0o755)

    def ctl(self, then):
        # ncrs-ctl runs under `env -i`, so the test's own values are baked in.
        self.stub(
            "ncrs-ctl",
            f'echo "ctl $* HOME=$HOME RUNTIME=$XDG_RUNTIME_DIR" >> {self.calls}\n'
            f"NCRS_TEST_BIN={self.root}/bin/ncrs NCRS_TEST_PROC={self.root}/proc\n"
            "NCRS_TEST_PID=$(cat $HOME/pid)\n"
            f"{then}",
        )

    def daemon(self, pid, exe=None, args=(), cgroup=None, root="/"):
        d = self.proc / str(pid)
        d.mkdir()
        (d / "exe").symlink_to(exe if exe is not None else f"{self.bin} (deleted)")
        (d / "root").symlink_to(root)
        home = self.root / f"home{pid}"
        home.mkdir()
        (home / "pid").write_text(str(pid))
        (d / "environ").write_bytes(f"HOME={home}\0XDG_RUNTIME_DIR=/run/x{pid}\0".encode())
        (d / "cmdline").write_bytes("\0".join(["ncrs", *args, ""]).encode())
        (d / "status").write_text(f"Uid:\t{self.uid}\t0\nGid:\t{self.gid}\t0\n")
        if cgroup:
            (d / "cgroup").write_text(
                f"0::/user.slice/user-{self.uid}.slice/user@{self.uid}.service/app.slice/{cgroup}\n"
            )

    def run_script(self, *args):
        env = {
            "PATH": f"{self.stubs}:/usr/bin:/bin",
            "NCRS_PROC": str(self.proc),
            "NCRS_BIN": str(self.bin),
            "NCRS_CTL": str(self.stubs / "ncrs-ctl"),
            "NCRS_RUNTIME_ROOT": str(self.run_user),
            "NCRS_RESTART_WAIT": "1",
        }
        r = subprocess.run(["sh", str(SCRIPT), *args], env=env, capture_output=True, text=True, timeout=60)
        self.assertEqual(r.returncode, 0, r.stderr)
        calls = self.calls.read_text().splitlines() if self.calls.exists() else []
        return calls, r.stderr

    def test_nothing_running_does_nothing(self):
        calls, err = self.run_script()
        self.assertEqual((calls, err), ([], ""))

    def test_replaced_daemons_hand_over_with_their_own_environment_and_account(self):
        self.daemon(10, cgroup="ncrs.service")
        self.daemon(11, args=("--account", "work"), cgroup="ncrs-work.scope")
        self.daemon(12, args=("--account=home",))
        calls, _ = self.run_script()
        self.assertEqual(
            sorted(calls),
            [
                f"ctl --account home restart HOME={self.root}/home12 RUNTIME=/run/x12",
                f"ctl --account work restart HOME={self.root}/home11 RUNTIME=/run/x11",
                f"ctl restart HOME={self.root}/home10 RUNTIME=/run/x10",
            ],
        )

    def test_up_to_date_and_foreign_processes_are_left_alone(self):
        self.daemon(20, exe=str(self.bin))
        self.daemon(21, exe="/usr/bin/bash")
        self.daemon(22, exe=f"{self.root}/elsewhere/ncrs (deleted)")
        self.daemon(23, root=str(self.root))  # a container's
        calls, _ = self.run_script()
        self.assertEqual(calls, [])

    def test_a_unit_that_cannot_hand_over_is_try_restarted_never_started(self):
        self.ctl("exit 1")
        self.daemon(30, cgroup="ncrs@work.service")
        calls, err = self.run_script()
        self.assertIn("systemctl --user try-restart ncrs@work.service", calls)
        self.assertFalse([c for c in calls if c.startswith("systemctl") and " start " in c])
        self.assertIn("restarted ncrs@work.service", err)

    def test_an_ok_reply_without_a_new_binary_counts_as_a_failure(self):
        self.ctl("exit 0")
        self.daemon(31, cgroup="ncrs.service")
        calls, _ = self.run_script()
        self.assertIn("systemctl --user try-restart ncrs.service", calls)

    def test_a_bare_daemon_that_cannot_hand_over_is_only_reported(self):
        self.ctl("exit 1")
        self.daemon(32, cgroup="ncrs.scope")
        calls, err = self.run_script()
        self.assertFalse([c for c in calls if c.startswith("systemctl")])
        self.assertIn("could not restart", err)

    def test_running_user_managers_reload_their_units(self):
        (self.run_user / str(self.uid) / "systemd").mkdir(parents=True)
        calls, _ = self.run_script()
        self.assertEqual(calls, ["systemctl --user daemon-reload"])

    def test_removal_only_reports(self):
        self.daemon(40, cgroup="ncrs.service")
        calls, err = self.run_script("removed")
        self.assertEqual(calls, [])
        self.assertIn("1 ncrs service(s) still running", err)


if __name__ == "__main__":
    unittest.main()
