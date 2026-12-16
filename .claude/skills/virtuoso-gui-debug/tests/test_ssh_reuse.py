import os
from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch

from vgui_runner.command_runner import SshRunner


@unittest.skipUnless(os.name == "posix", "OpenSSH multiplexing")
class TestReuse(unittest.TestCase):
    def runner(self):
        runner = SshRunner("/bin/vcli", "eda", reuse=True)
        self.addCleanup(runner.close)
        return runner

    @patch("vgui_runner.command_runner.subprocess.run")
    def test_private_path_for_ssh_scp_and_cleanup(self, run):
        run.return_value = subprocess.CompletedProcess([], 0, "", "")
        runner = self.runner()
        runner.run(["/bin/vcli", "session", "list"], 5)
        runner.ensure_remote_dir("/tmp/output")
        runner.scp_download("/tmp/output/foo.png", "foo.png")
        calls = [call.args[0] for call in run.call_args_list]
        self.assertEqual([args[0] for args in calls], ["ssh", "ssh", "scp"])
        path = Path(runner._mux.name) / "ctl"
        self.assertEqual(path.parent.stat().st_mode & 0o777, 0o700)
        for args in calls:
            self.assertIn("ControlPath=" + str(path), args)
            self.assertIn("ControlMaster=auto", args)
            self.assertIn("ControlPersist=30s", args)
        self.assertNotIn("ControlPath=" + str(path), self.runner().ssh_argv(["/bin/vcli"]))
        path.touch()
        runner.close()
        runner.close()
        self.assertEqual(run.call_count, 4)
        self.assertEqual(run.call_args.args[0], ["ssh", "-S", str(path), "-O", "exit", "--", "eda"])
        self.assertFalse(path.parent.exists())

    @patch("vgui_runner.command_runner.subprocess.run")
    def test_no_retry_on_timeout_or_disconnect(self, run):
        runner = self.runner()
        run.side_effect = [subprocess.TimeoutExpired("ssh", 2),
                           subprocess.CompletedProcess([], 255, "", "lost")]
        argv = ["/bin/vcli", "window", "action-x11"]
        self.assertTrue(runner.run(argv, 2).timed_out)
        self.assertEqual(run.call_count, 1)
        self.assertEqual(runner.run(argv, 2).exit_code, 255)
        self.assertEqual(run.call_count, 2)
