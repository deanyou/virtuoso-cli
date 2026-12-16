"""Tests for vgui_runner.live_executor — LiveExecutor (Task 3).

All tests run against an injected fake command runner; no ssh, vcli, or
X11 is ever invoked. Covers the 2026-09-01 plan requirements:

- precheck: session missing / port mismatch / PID zero / PID fallback
  failure / DISPLAY mismatch / zero or multiple windows / lock conflict;
- baseline: sanitized screenshot without typed input;
- execute: every DSL operation maps to a fixed vcli argv;
- verify: database-first predicate via vcli, X11 only for visibility;
- recover: only already-validated rollback operations;
- input sanitization: typed text never appears in errors or argv logs.
"""
import json
import sys
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).parent.parent / "scripts"
sys.path.insert(0, str(SCRIPTS_DIR))

from vgui_runner.command_runner import CommandResult, SshRunner  # noqa: E402
from vgui_runner.engine import Executor, StepPhase  # noqa: E402
from vgui_runner.live_executor import LiveExecutor, LockHeldError  # noqa: E402
from vgui_runner.model import CellView, Scenario, Step  # noqa: E402

VCLI = "/usr/bin/vcli"
SESSION = "dean-user1-34929"
PID = 45173
DISPLAY = ":0"
PORT = 34929
WINDOW_ID = "0x2e01f16"


def res(exit_code=0, stdout="{}", stderr="", timed_out=False):
    return CommandResult(
        exit_code=exit_code,
        stdout=stdout,
        stderr=stderr,
        duration_ms=4,
        timed_out=timed_out,
    )


def sessions_json(sessions):
    return json.dumps(
        {
            "status": "success",
            "count": len(sessions),
            "sessions": [
                {
                    "id": s[0],
                    "port": s[1],
                    "pid": s[2],
                    "host": "compute-eda-42",
                    "user": "user1",
                    "created": "2026-09-01T10:00:00Z",
                }
                for s in sessions
            ],
        }
    )


SESSIONS_OK = sessions_json([(SESSION, PORT, PID)])

WINDOWS_ONE = json.dumps(
    {
        "display": DISPLAY,
        "xauthority": "/home/user1/.Xauthority",
        "count": 1,
        "windows": [
            {
                "frame_id": "0x1a",
                "window_id": WINDOW_ID,
                "dismiss_id": WINDOW_ID,
                "display": DISPLAY,
                "title": "Virtuoso Schematic Editor : myLib/myCell/schematic",
                "class": ["virtuoso"],
                "geometry": {"x": 0, "y": 0, "w": 1200, "h": 800},
                "pid": PID,
                "visible": True,
            }
        ],
    }
)


class FakeRunner:
    """Records argvs; replies from a per-test script of CommandResults.

    A script entry may also be an Exception to raise, or a callable
    receiving the argv and returning a CommandResult.
    """

    def __init__(self, script=None):
        self.script = list(script or [])
        self.argvs = []
        self.timeouts = []
        self.lock_paths = []

    def run(self, argv, timeout_seconds):
        self.argvs.append(list(argv))
        self.timeouts.append(timeout_seconds)
        if self.script:
            item = self.script.pop(0)
        else:
            item = res(stdout="{}")
        if isinstance(item, Exception):
            raise item
        if callable(item):
            return item(list(argv))
        return item


def make_scenario(steps=(), session_id=SESSION, pid=PID, display=DISPLAY):
    return Scenario(
        version="1.0",
        task_id="task-1",
        session_id=session_id,
        pid=pid,
        display=display,
        cellview=CellView(lib="myLib", cell="myCell", view="schematic"),
        steps=tuple(steps),
    )


def make_step(step_id="s1", operation="WINDOW_ACTIVATE", arguments=None,
              verifier=None, timeout_seconds=30, max_retries=0, rollback=None):
    from types import MappingProxyType

    return Step(
        id=step_id,
        operation=operation,
        arguments=MappingProxyType(arguments or {}),
        verifier=MappingProxyType(verifier or {"predicate": "window_exists", "expected": True}),
        timeout_seconds=timeout_seconds,
        max_retries=max_retries,
        rollback=MappingProxyType(rollback) if rollback else None,
    )


def make_executor(runner, tmpdir, **kwargs):
    params = dict(
        command_runner=runner,
        vcli_path=VCLI,
        ssh_host=None,
        session_id=SESSION,
        output_dir=Path(tmpdir),
    )
    params.update(kwargs)
    return LiveExecutor(**params)


class FakeSshRunner(SshRunner):
    """An SSH runner whose capture only exists after the download.

    In SSH mode vcli writes the PNG on the *remote* host and the executor
    pulls it down with scp — so the local file appears only when
    ``scp_download`` runs.  A check for the local file before that download
    always fails the step.
    """

    def __init__(self, vcli_path=VCLI, ssh_host="compute-eda-42",
                 remote_path="/tmp/remote_shot.png"):
        super().__init__(vcli_path, ssh_host)
        self.remote_path = remote_path
        self.argvs = []
        self.downloads = []

    def run(self, argv, timeout_seconds):
        self.argvs.append(list(argv))
        return res(stdout=json.dumps({"status": "saved", "path": self.remote_path}))

    def scp_download(self, remote_path, local_path, timeout_seconds=60):
        self.downloads.append((remote_path, local_path))
        Path(local_path).parent.mkdir(parents=True, exist_ok=True)
        Path(local_path).write_bytes(b"\x89PNG\r\n\x1a\n")
        return res(stdout="")


class TestLiveExecutorConstruction(unittest.TestCase):
    def test_implements_executor_protocol(self):
        self.assertTrue(issubclass(LiveExecutor, Executor))

    def test_rejects_empty_session(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(ValueError):
                make_executor(FakeRunner(), tmp, session_id="")

    def test_ssh_host_validated_by_runner(self):
        import tempfile

        from vgui_runner.command_runner import CommandError

        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(CommandError):
                LiveExecutor(
                    command_runner=FakeRunner(),
                    vcli_path=VCLI,
                    ssh_host="bad host\n",
                    session_id=SESSION,
                    output_dir=Path(tmp),
                )


class TestPrecheck(unittest.TestCase):
    def _precheck(self, script, tmpdir):
        runner = FakeRunner(script)
        ex = make_executor(runner, tmpdir)
        return ex, ex.precheck(make_scenario()), runner

    def test_happy_path(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            ex, err, runner = self._precheck(
                [res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE)], tmp
            )
            self.assertIsNone(err, f"precheck failed: {err}")
            # session list then window list
            self.assertIn("session", " ".join(runner.argvs[0]))
            self.assertIn("list-windows-x11", " ".join(runner.argvs[1]))
            # resolved window id is stored as run state
            self.assertEqual(ex.window_id, WINDOW_ID)

    def test_session_missing(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            _, err, _ = self._precheck([res(stdout=sessions_json([]))], tmp)
            self.assertIsNotNone(err)
            self.assertIn("session", err["error"])

    def test_port_mismatch(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            _, err, _ = self._precheck(
                [res(stdout=sessions_json([(SESSION, 9999, PID)]))], tmp
            )
            self.assertIsNotNone(err)
            self.assertIn("port", err["error"])

    def test_pid_zero_rejected(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            _, err, _ = self._precheck(
                [res(stdout=sessions_json([(SESSION, PORT, 0)]))], tmp
            )
            self.assertIsNotNone(err)
            self.assertIn("PID", err["error"])

    def test_pid_fallback_failure(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            # bridge reports zero PID; fallback window-list also has zero pid
            windows_no_pid = json.dumps(
                {
                    "display": DISPLAY,
                    "count": 1,
                    "windows": [
                        {
                            "frame_id": "0x1a",
                            "window_id": WINDOW_ID,
                            "dismiss_id": WINDOW_ID,
                            "title": "t",
                            "geometry": {"x": 0, "y": 0, "w": 10, "h": 10},
                            "visible": True,
                        }
                    ],
                }
            )
            _, err, _ = self._precheck(
                [res(stdout=sessions_json([(SESSION, PORT, 0)])),
                 res(stdout=windows_no_pid)], tmp
            )
            self.assertIsNotNone(err)

    def test_pid_binding_mismatch_rejected(self):
        """When session reports a positive PID, scenario must match it."""
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            MISMATCH_SESSION = sessions_json([(SESSION, PORT, 99999)])
            _, err, _ = self._precheck([res(stdout=MISMATCH_SESSION)], tmp)
            self.assertIsNotNone(err)
            # Must short-circuit BEFORE window list — no second call expected
            self.assertIn("PID binding", err["error"])

    def test_display_mismatch(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE)])
            ex = make_executor(runner, tmp)
            err = ex.precheck(make_scenario(display=":99"))
            self.assertIsNotNone(err)
            self.assertIn("DISPLAY", err["error"])

    def test_zero_windows(self):
        import tempfile

        empty = json.dumps({"display": DISPLAY, "count": 0, "windows": []})
        with tempfile.TemporaryDirectory() as tmp:
            _, err, _ = self._precheck(
                [res(stdout=SESSIONS_OK), res(stdout=empty)], tmp
            )
            self.assertIsNotNone(err)
            self.assertIn("window", err["error"].lower())

    def test_multiple_windows_ambiguous(self):
        import tempfile

        two = json.loads(WINDOWS_ONE)
        two["count"] = 2
        two["windows"].append(dict(two["windows"][0], window_id="0xdead", dismiss_id="0xdead"))
        with tempfile.TemporaryDirectory() as tmp:
            _, err, _ = self._precheck(
                [res(stdout=SESSIONS_OK), res(stdout=json.dumps(two))], tmp
            )
            self.assertIsNotNone(err)
            self.assertIn("window", err["error"].lower())

    def test_nonzero_exit_structured_error(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            _, err, _ = self._precheck([res(exit_code=2, stdout="not json")], tmp)
            self.assertIsNotNone(err)

    def test_timeout_structured_error(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            _, err, _ = self._precheck([res(timed_out=True)], tmp)
            self.assertIsNotNone(err)
            self.assertIn("timed out", err["error"].lower())

    def test_lock_conflict(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            # First executor holds the lock; second one must fail.
            ex1 = make_executor(FakeRunner([res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE)]), tmp)
            self.assertIsNone(ex1.precheck(make_scenario()))
            ex2 = make_executor(FakeRunner([res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE)]), tmp)
            err = ex2.precheck(make_scenario())
            self.assertIsNotNone(err)
            self.assertIn("lock", err["error"].lower())


class TestBaseline(unittest.TestCase):
    def test_baseline_takes_sanitized_screenshot(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            png = Path(tmp) / "baseline.png"
            png.write_bytes(b"\x89PNG\r\n\x1a\n")
            runner = FakeRunner(
                [res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE),
                 res(stdout=json.dumps({"status": "saved", "path": str(png)}))]
            )
            ex = make_executor(runner, tmp)
            self.assertIsNone(ex.precheck(make_scenario()))
            err = ex.baseline(make_scenario())
            self.assertIsNone(err, f"baseline failed: {err}")
            argv = " ".join(runner.argvs[-1])
            self.assertIn("screenshot", argv)

    def test_baseline_passes_the_bound_window_id(self):
        """The window id is always passed, so vcli can fall back to a
        per-window capture on hosts that refuse a root-window grab."""
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            png = Path(tmp) / "baseline.png"
            png.write_bytes(b"\x89PNG\r\n\x1a\n")
            runner = FakeRunner(
                [res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE),
                 res(stdout=json.dumps({"status": "saved", "path": str(png)}))]
            )
            ex = make_executor(runner, tmp)
            self.assertIsNone(ex.precheck(make_scenario()))
            self.assertIsNone(ex.baseline(make_scenario()))
            argv = " ".join(runner.argvs[-1])
            self.assertIn("screenshot", argv)
            self.assertIn(WINDOW_ID, argv)
            self.assertIn("--window-id", argv)

    def test_baseline_reports_a_failed_capture(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([
                res(stdout=SESSIONS_OK),
                res(stdout=WINDOWS_ONE),
                res(exit_code=1, stderr="screenshot failed: nil"),
            ])
            ex = make_executor(runner, tmp)
            self.assertIsNone(ex.precheck(make_scenario()))
            err = ex.baseline(make_scenario())
            self.assertIsNotNone(err)
            self.assertIn("screenshot failed", err["error"])

    def test_baseline_requires_precheck(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            ex = make_executor(FakeRunner(), tmp)
            err = ex.baseline(make_scenario())
            self.assertIsNotNone(err)


class TestExecuteMapping(unittest.TestCase):
    def _setup(self, tmp):
        runner = FakeRunner([res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE)])
        ex = make_executor(runner, tmp)
        self.assertIsNone(ex.precheck(make_scenario()))
        return ex, runner

    def _with_action(self, tmp, action_result=None):
        runner = FakeRunner(
            [res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE),
             action_result or res(stdout=json.dumps({"status": "success"}))]
        )
        ex = make_executor(runner, tmp)
        self.assertIsNone(ex.precheck(make_scenario()))
        return ex, runner

    def test_window_activate_maps_to_activate(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            ex, runner = self._with_action(tmp)
            step = make_step(operation="WINDOW_ACTIVATE", arguments={"window_title": "Virtuoso"})
            self.assertIsNone(ex.execute(step, 0))
            argv = " ".join(runner.argvs[-1])
            self.assertIn("action-x11", argv)
            self.assertIn("activate", argv)
            self.assertIn(WINDOW_ID, argv)

    def test_key_maps_to_key_operation(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            ex, runner = self._with_action(tmp)
            step = make_step(operation="KEY", arguments={"keys": "ctrl+s"})
            self.assertIsNone(ex.execute(step, 0))
            argv = " ".join(runner.argvs[-1])
            self.assertIn("action-x11", argv)
            self.assertIn("key", argv)
            self.assertIn("ctrl+s", argv)

    def test_type_maps_to_type_operation(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            ex, runner = self._with_action(tmp)
            step = make_step(operation="TYPE", arguments={"text": "hello"})
            self.assertIsNone(ex.execute(step, 0))
            argv = " ".join(runner.argvs[-1])
            self.assertIn("type", argv)
            self.assertIn("hello", argv)

    def test_click_rel_maps_with_coordinates(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            ex, runner = self._with_action(tmp)
            step = make_step(operation="CLICK_REL", arguments={"x": 10, "y": 20, "button": 1})
            self.assertIsNone(ex.execute(step, 0))
            argv = " ".join(runner.argvs[-1])
            self.assertIn("click-rel", argv)
            self.assertIn("10", argv)
            self.assertIn("20", argv)

    def test_drag_rel_maps_with_coordinates(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            ex, runner = self._with_action(tmp)
            step = make_step(
                operation="DRAG_REL",
                arguments={"x1": 1, "y1": 2, "x2": 3, "y2": 4, "button": 1},
            )
            self.assertIsNone(ex.execute(step, 0))
            argv = " ".join(runner.argvs[-1])
            self.assertIn("drag-rel", argv)

    def test_screenshot_maps_with_output_dir(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            png = Path(tmp) / f"window_{WINDOW_ID}.png"
            png.write_bytes(b"\x89PNG\r\n\x1a\n")
            ex, runner = self._with_action(
                tmp, res(stdout=json.dumps({"status": "saved", "path": str(png)}))
            )
            step = make_step(operation="SCREENSHOT", arguments={"path": "shot.png"})
            self.assertIsNone(ex.execute(step, 0))
            argv = " ".join(runner.argvs[-1])
            self.assertIn("screenshot", argv)

    def test_failed_action_returns_error(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            ex, runner = self._with_action(
                tmp, res(exit_code=1, stdout=json.dumps({"status": "failed"}))
            )
            step = make_step(operation="WINDOW_ACTIVATE", arguments={"window_title": "x"})
            err = ex.execute(step, 0)
            self.assertIsNotNone(err)

    def test_execute_requires_precheck(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            ex, runner = self._setup(tmp)
            # fresh executor without precheck
            ex2 = make_executor(FakeRunner(), tmp)
            step = make_step(operation="WINDOW_ACTIVATE", arguments={})
            err = ex2.execute(step, 0)
            self.assertIsNotNone(err)


class TestVerify(unittest.TestCase):
    def test_database_first_verify_calls_vcli(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner(
                [res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE),
                 res(stdout=WINDOWS_ONE)]
            )
            ex = make_executor(runner, tmp)
            self.assertIsNone(ex.precheck(make_scenario()))
            step = make_step(
                operation="VERIFY",
                arguments={"predicate": "window_exists", "expected": True},
                verifier={"predicate": "window_exists", "expected": True},
            )
            err = ex.verify(step, 0)
            self.assertIsNone(err, f"verify failed: {err}")
            argv = " ".join(runner.argvs[-1])
            self.assertIn("list-windows-x11", argv)

    def test_verify_failure_on_vcli_error(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner(
                [res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE),
                 res(exit_code=1, stdout="{}")]
            )
            ex = make_executor(runner, tmp)
            self.assertIsNone(ex.precheck(make_scenario()))
            step = make_step(
                operation="VERIFY",
                arguments={"predicate": "window_exists", "expected": True},
                verifier={"predicate": "window_exists", "expected": True},
            )
            err = ex.verify(step, 0)
            self.assertIsNotNone(err)


class TestRecover(unittest.TestCase):
    def test_recover_rolls_back_with_validated_operation(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner(
                [res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE),
                 res(stdout=json.dumps({"status": "success"}))]
            )
            ex = make_executor(runner, tmp)
            self.assertIsNone(ex.precheck(make_scenario()))
            step = make_step(
                operation="KEY",
                arguments={"keys": "ctrl+z"},
                rollback={
                    "operation": "KEY",
                    "arguments": {"keys": "ctrl+z"},
                },
            )
            err = ex.recover(step, 0, dict(step.rollback))
            self.assertIsNone(err, f"recover failed: {err}")
            argv = " ".join(runner.argvs[-1])
            self.assertIn("action-x11", argv)

    def test_recover_rejects_unknown_rollback(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE)])
            ex = make_executor(runner, tmp)
            self.assertIsNone(ex.precheck(make_scenario()))
            step = make_step(operation="KEY", arguments={"keys": "ctrl+z"})
            err = ex.recover(step, 0, {"operation": "BOGUS", "arguments": {}})
            self.assertIsNotNone(err)

    def test_recover_without_rollback_returns_error(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE)])
            ex = make_executor(runner, tmp)
            self.assertIsNone(ex.precheck(make_scenario()))
            # Non-dialog operation requires explicit rollback
            step = make_step(operation="WINDOW_ACTIVATE", arguments={"window_title": "x"})
            err = ex.recover(step, 0, None)
            self.assertIsNotNone(err)
            self.assertIn("no rollback", err["error"])

    def test_recover_without_rollback_returns_error_for_key_op(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([
                res(stdout=SESSIONS_OK),
                res(stdout=WINDOWS_ONE),
            ])
            ex = make_executor(runner, tmp)
            self.assertIsNone(ex.precheck(make_scenario()))
            step = make_step(operation="KEY", arguments={"keys": "ctrl+z"})
            err = ex.recover(step, 0, None)
            # Strict recovery: no rollback means no action, never auto-dismiss.
            self.assertIsNotNone(err)
            self.assertIn("no rollback", err["error"])


class TestSanitization(unittest.TestCase):
    def test_typed_text_not_in_error_output(self):
        import tempfile

        secret = "SECRETPASSWORD123"
        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner(
                [res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE),
                 res(exit_code=1, stderr=f"boom {secret}")]
            )
            ex = make_executor(runner, tmp)
            self.assertIsNone(ex.precheck(make_scenario()))
            step = make_step(operation="TYPE", arguments={"text": secret})
            err = ex.execute(step, 0)
            self.assertIsNotNone(err)
            self.assertNotIn(secret, json.dumps(err), f"secret leaked: {err}")

    def test_typed_text_not_in_sanitize_helpers(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE)])
            ex = make_executor(runner, tmp)
            self.assertIsNone(ex.precheck(make_scenario()))
            sanitized = ex._sanitize_argv(
                [VCLI, "window", "action-x11", "--text", "secrettext"]
            )
            self.assertNotIn("secrettext", json.dumps(sanitized))
            self.assertIn("text_length", json.dumps(sanitized))


class TestLockLifecycle(unittest.TestCase):
    def test_release_lock_on_close(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE)])
            ex = make_executor(runner, tmp)
            self.assertIsNone(ex.precheck(make_scenario()))
            ex.close()
            # After close, a new executor can take the lock.
            runner2 = FakeRunner([res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE)])
            ex2 = make_executor(runner2, tmp)
            self.assertIsNone(ex2.precheck(make_scenario()))
            ex2.close()


class TestNewOperationsLive(unittest.TestCase):
    """Tests for DISMISS_DIALOG, CLOSE, WINDOW_DISCOVER in live executor."""

    def _prechecked_executor(self, tmp, extra_responses=None):
        script = [res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE)]
        if extra_responses:
            script.extend(extra_responses)
        runner = FakeRunner(script)
        ex = make_executor(runner, tmp)
        self.assertIsNone(ex.precheck(make_scenario()))
        return ex, runner

    def test_dismiss_dialog_maps_to_vcli(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            ex, runner = self._prechecked_executor(
                tmp, [res(stdout='{"status":"success"}')])
            step = make_step(operation="DISMISS_DIALOG", arguments={})
            self.assertIsNone(ex.execute(step, 0))
            # Verify the argv contains dismiss-dialog (dedicated subcommand)
            action_argv = runner.argvs[-1]
            self.assertIn("dismiss-dialog", action_argv)

    def test_dismiss_dialog_with_window_id(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            ex, runner = self._prechecked_executor(
                tmp, [res(stdout='{"status":"success"}')])
            step = make_step(operation="DISMISS_DIALOG",
                             arguments={"window_id": "0xdeadbeef"})
            self.assertIsNone(ex.execute(step, 0))
            action_argv = runner.argvs[-1]
            self.assertIn("0xdeadbeef", action_argv)

    def test_dismiss_dialog_accepts_dismissed_status(self):
        # `vcli window dismiss-dialog --x11` reports status "dismissed" on
        # success — that is a success, not a failure.
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            ex, runner = self._prechecked_executor(
                tmp, [res(stdout='{"status":"dismissed"}')])
            step = make_step(operation="DISMISS_DIALOG", arguments={})
            self.assertIsNone(ex.execute(step, 0))

    def test_dismiss_dialog_rejects_failed_status(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            ex, runner = self._prechecked_executor(
                tmp, [res(stdout='{"status":"failed"}')])
            step = make_step(operation="DISMISS_DIALOG", arguments={})
            err = ex.execute(step, 0)
            self.assertIsNotNone(err)
            self.assertIn("failed", err["error"])

    def test_close_maps_to_vcli(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            ex, runner = self._prechecked_executor(
                tmp, [res(stdout='{"status":"success"}')])
            step = make_step(operation="CLOSE", arguments={})
            self.assertIsNone(ex.execute(step, 0))
            action_argv = runner.argvs[-1]
            self.assertIn("close", action_argv)

    def test_window_discover_calls_discover_windows(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            ex, runner = self._prechecked_executor(
                tmp, [res(stdout='{"windows":[{"window_id":"0x1","title":"Virtuoso Editor"}]}')])
            step = make_step(operation="WINDOW_DISCOVER",
                             arguments={"title": "Virtuoso"})
            self.assertIsNone(ex.execute(step, 0))
            discover_argv = runner.argvs[-1]
            self.assertIn("list-windows-x11", discover_argv)

    def test_window_discover_no_match_returns_error(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            ex, runner = self._prechecked_executor(
                tmp, [res(stdout='{"windows":[]}')])
            step = make_step(operation="WINDOW_DISCOVER", arguments={})
            err = ex.execute(step, 0)
            self.assertIsNotNone(err)
            self.assertIn("no windows matched", err["error"])

    def test_scroll_maps_to_vcli_scroll(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            ex, runner = self._prechecked_executor(
                tmp, [res(stdout='{"status":"success"}')])
            step = make_step(operation="SCROLL",
                             arguments={"direction": "down", "count": 3,
                                        "x": 40, "y": 60})
            self.assertIsNone(ex.execute(step, 0))
            action_argv = runner.argvs[-1]
            self.assertIn("scroll", action_argv)
            # --text carries direction:count
            self.assertIn("down:3", action_argv)
            self.assertIn("--x", action_argv)
            self.assertIn("40", action_argv)
            self.assertIn("--y", action_argv)
            self.assertIn("60", action_argv)

    def test_scroll_defaults_to_down_1(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            ex, runner = self._prechecked_executor(
                tmp, [res(stdout='{"status":"success"}')])
            step = make_step(operation="SCROLL", arguments={})
            self.assertIsNone(ex.execute(step, 0))
            action_argv = runner.argvs[-1]
            self.assertIn("down:1", action_argv)


class TestNewVerifierPredicatesLive(unittest.TestCase):
    """Tests for title_matches and geometry_matches in live executor."""

    def _prechecked_executor(self, tmp, verify_response):
        runner = FakeRunner([
            res(stdout=SESSIONS_OK),
            res(stdout=WINDOWS_ONE),
            res(stdout=verify_response),
        ])
        ex = make_executor(runner, tmp)
        self.assertIsNone(ex.precheck(make_scenario()))
        return ex

    def test_title_matches_success(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            ex = self._prechecked_executor(tmp, WINDOWS_ONE)
            step = make_step(verifier={"predicate": "title_matches",
                                       "expected": "Virtuoso"})
            self.assertIsNone(ex.verify(step, 0))

    def test_title_matches_failure(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            ex = self._prechecked_executor(tmp, WINDOWS_ONE)
            step = make_step(verifier={"predicate": "title_matches",
                                       "expected": "Nonexistent"})
            err = ex.verify(step, 0)
            self.assertIsNotNone(err)
            self.assertIn("title_matches", err["error"])

    def test_geometry_matches_success(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            ex = self._prechecked_executor(tmp, WINDOWS_ONE)
            step = make_step(verifier={"predicate": "geometry_matches",
                                       "expected": {"w": 1200, "h": 800}})
            self.assertIsNone(ex.verify(step, 0))

    def test_geometry_matches_failure(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            ex = self._prechecked_executor(tmp, WINDOWS_ONE)
            step = make_step(verifier={"predicate": "geometry_matches",
                                       "expected": {"w": 9999}})
            err = ex.verify(step, 0)
            self.assertIsNotNone(err)
            self.assertIn("geometry_matches", err["error"])


class TestWindowIdDisambiguation(unittest.TestCase):
    """Tests for --window-id override in multi-window PID scenarios."""

    def test_multi_window_without_window_id_rejected(self):
        import tempfile
        windows_two = json.dumps({
            "display": DISPLAY,
            "count": 2,
            "windows": [
                {"window_id": "0x1", "dismiss_id": "0x1", "display": DISPLAY,
                 "title": "Window A", "pid": PID, "visible": True,
                 "geometry": {"x": 0, "y": 0, "w": 100, "h": 100}},
                {"window_id": "0x2", "dismiss_id": "0x2", "display": DISPLAY,
                 "title": "Window B", "pid": PID, "visible": True,
                 "geometry": {"x": 0, "y": 0, "w": 200, "h": 200}},
            ],
        })
        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([res(stdout=SESSIONS_OK), res(stdout=windows_two)])
            ex = make_executor(runner, tmp)
            err = ex.precheck(make_scenario())
            self.assertIsNotNone(err)
            self.assertIn("--window-id", err["error"])

    def test_multi_window_with_window_id_succeeds(self):
        import tempfile
        window_b = json.dumps({
            "display": DISPLAY,
            "count": 1,
            "windows": [
                {"window_id": "0x2", "dismiss_id": "0x2", "display": DISPLAY,
                 "title": "Window B", "pid": PID, "visible": True,
                 "geometry": {"x": 0, "y": 0, "w": 200, "h": 200}},
            ],
        })
        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([res(stdout=SESSIONS_OK), res(stdout=window_b)])
            ex = make_executor(runner, tmp, window_id="0x2")
            self.assertIsNone(ex.precheck(make_scenario()))
            self.assertEqual(ex.window_id, "0x2")

    def test_multi_window_with_bad_window_id_rejected(self):
        import tempfile
        windows_two = json.dumps({
            "display": DISPLAY,
            "count": 2,
            "windows": [
                {"window_id": "0x1", "dismiss_id": "0x1", "display": DISPLAY,
                 "title": "Window A", "pid": PID, "visible": True,
                 "geometry": {"x": 0, "y": 0, "w": 100, "h": 100}},
                {"window_id": "0x2", "dismiss_id": "0x2", "display": DISPLAY,
                 "title": "Window B", "pid": PID, "visible": True,
                 "geometry": {"x": 0, "y": 0, "w": 200, "h": 200}},
            ],
        })
        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([res(stdout=SESSIONS_OK), res(stdout=windows_two)])
            ex = make_executor(runner, tmp, window_id="0xdead")
            err = ex.precheck(make_scenario())
            self.assertIsNotNone(err)
            self.assertIn("not found", err["error"])

    def test_explicit_display_mismatch_root_level(self):
        """Root-level DISPLAY mismatch: server reports a different DISPLAY."""
        import tempfile
        server_display = ":9"
        win_data = json.dumps({
            "display": server_display,
            "count": 1,
            "windows": [
                {"window_id": "0x2", "dismiss_id": "0x2",
                 "display": server_display,
                 "title": "Window B", "pid": PID, "visible": True,
                 "geometry": {"x": 0, "y": 0, "w": 200, "h": 200}},
            ],
        })
        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([res(stdout=SESSIONS_OK), res(stdout=win_data)])
            ex = make_executor(runner, tmp, window_id="0x2")
            err = ex.precheck(make_scenario())
            self.assertIsNotNone(err)
            self.assertIn("DISPLAY mismatch", err["error"])
            self.assertIn(":0", err["error"])
            self.assertIn(":9", err["error"])

    def test_explicit_display_mismatch_window_level(self):
        """Window-level DISPLAY mismatch: window exists but on a different DISPLAY."""
        import tempfile
        win_data = json.dumps({
            "display": DISPLAY,
            "count": 2,
            "windows": [
                {"window_id": "0x1", "dismiss_id": "0x1",
                 "display": DISPLAY,
                 "title": "Window A", "pid": PID, "visible": True,
                 "geometry": {"x": 0, "y": 0, "w": 100, "h": 100}},
                {"window_id": "0x2", "dismiss_id": "0x2",
                 "display": ":9",  # wrong display
                 "title": "Window B", "pid": PID, "visible": True,
                 "geometry": {"x": 0, "y": 0, "w": 200, "h": 200}},
            ],
        })
        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([res(stdout=SESSIONS_OK), res(stdout=win_data)])
            ex = make_executor(runner, tmp, window_id="0x2")
            err = ex.precheck(make_scenario())
            self.assertIsNotNone(err)
            self.assertIn("not found", err["error"])


class TestSingleSnapshot(unittest.TestCase):
    def test_failed_snapshot_never_binds_from_a_second_scan(self):
        import tempfile
        duplicate = json.loads(WINDOWS_ONE)
        duplicate["windows"] *= 2
        duplicate["count"] = 2
        for first in (res(stdout=json.dumps(duplicate)), res(stdout='{"windows":[]}'),
                      res(timed_out=True), res(stdout="not json")):
            with self.subTest(first=first), tempfile.TemporaryDirectory() as tmp:
                runner = FakeRunner([res(stdout=SESSIONS_OK), first, res(stdout=WINDOWS_ONE)])
                ex = make_executor(runner, tmp, window_id=WINDOW_ID)
                self.assertIn("error", ex.precheck(make_scenario()))
                self.assertEqual(len(runner.argvs), 2)
                self.assertIsNone(ex._lock)

    def test_prefixed_object_must_consume_the_output(self):
        import tempfile
        prefix = '[INFO] waiting\r\n' * 3000 + '{"bad":}\n'
        payload = '  {\r\n "name": "中文", "rows": [1, 2]\r\n}'
        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([res(stdout=prefix + payload),
                                 res(stdout=prefix + payload + "\nextra"),
                                 res(stdout=prefix + "[1, 2]")])
            ex = make_executor(runner, tmp)
            self.assertEqual(ex._run_json([VCLI], 2), json.loads(payload))
            for _ in range(2):
                with self.assertRaises(RuntimeError):
                    ex._run_json([VCLI], 2)


class TestWindowWaitFastPath(unittest.TestCase):
    # Also compared against a serialized action_x11 result by Rust tests.
    fixture = Path(__file__).resolve().parents[4] / "tests" / "x11_wait.json"
    reply = json.loads(fixture.read_text(encoding="utf-8"))

    def test_wait_rejects_foreign_or_incomplete_result(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE)])
            ex = make_executor(runner, tmp, window_id=WINDOW_ID)
            self.addCleanup(ex.close)
            self.assertIsNone(ex.precheck(make_scenario()))
            step = make_step(operation="WINDOW_WAIT",
                             arguments={"window_title": "Virtuoso", "state": "visible"})
            for invalid in ({"status": "success"}, dict(self.reply, pid=PID + 1),
                            dict(self.reply, display=":1"), dict(self.reply, operation="key"),
                            dict(self.reply, window_id="0x1")):
                runner.script.append(res(stdout=json.dumps(invalid)))
                self.assertIn("error", ex.execute(step, 1))

    def test_hidden_wait_tracks_dialog_not_anchor(self):
        import tempfile
        from unittest.mock import patch
        data = json.loads(WINDOWS_ONE)
        dialog = dict(data["windows"][0], dismiss_id="0x22", window_id="0x22", title="Save As")
        data["windows"].append(dialog)
        data["count"] = 2
        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE)])
            ex = make_executor(runner, tmp, window_id=WINDOW_ID)
            self.addCleanup(ex.close)
            self.assertIsNone(ex.precheck(make_scenario()))
            step = make_step(operation="WINDOW_WAIT",
                             arguments={"window_title": "Save", "state": "hidden"})
            runner.script.append(res(stdout=json.dumps(data)))
            dialog["pid"] = None
            runner.script.append(res(stdout=json.dumps(data)))
            dialog["pid"] = PID + 1
            runner.script.append(res(stdout=json.dumps(data)))
            with patch("vgui_runner.live_executor.time.sleep") as sleep:
                self.assertIsNone(ex.execute(step, 1))
                self.assertEqual(sleep.call_count, 2)


    def test_visible_title_wait_uses_one_rust_poll(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([
                res(stdout=SESSIONS_OK),
                res(stdout=WINDOWS_ONE),
                res(stdout=json.dumps(self.reply)),
            ])
            ex = make_executor(runner, tmp, window_id=WINDOW_ID)
            self.assertIsNone(ex.precheck(make_scenario()))
            step = make_step(
                operation="WINDOW_WAIT",
                arguments={"window_title": "Virtuoso", "state": "visible"},
                timeout_seconds=120,
            )
            self.assertIsNone(ex.execute(step, 1))
            self.assertGreater(runner.timeouts[-1], 120)
            self.assertEqual(len(runner.argvs), 3)
            argv = runner.argvs[-1]
            self.assertEqual(argv[1:4], ["window", "action-x11", "--window-id"])
            self.assertIn("--operation", argv)
            self.assertEqual(argv[argv.index("--operation") + 1], "wait")
            self.assertEqual(argv[argv.index("--text") + 1], "Virtuoso")
            self.assertEqual(argv[argv.index("--timeout") + 1], "120")

    def test_visible_title_wait_reports_timeout(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([
                res(stdout=SESSIONS_OK),
                res(stdout=WINDOWS_ONE),
                res(stdout=json.dumps(dict(self.reply, status="failure"))),
            ])
            ex = make_executor(runner, tmp, window_id=WINDOW_ID)
            self.assertIsNone(ex.precheck(make_scenario()))
            step = make_step(
                operation="WINDOW_WAIT",
                arguments={"window_title": "missing", "state": "visible"},
                timeout_seconds=2,
            )
            result = ex.execute(step, 1)
            self.assertIn("did not become visible", result["error"])
            self.assertEqual(len(runner.argvs), 3)


class TestSessionAwareArgv(unittest.TestCase):
    """Tests for _vcli_argv_with_session (PR #74)."""

    def test_argv_without_session(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([])
            ex = make_executor(runner, tmp)
            argv = ex._vcli_argv("session", "list")
            self.assertEqual(argv[0], VCLI)
            self.assertNotIn("--session", argv)
            self.assertIn("--format", argv)

    def test_argv_with_session(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([])
            ex = make_executor(runner, tmp)
            argv = ex._vcli_argv_with_session("skill", "exec", "1+1")
            self.assertEqual(argv[0], VCLI)
            self.assertIn("--session", argv)
            self.assertIn(SESSION, argv)
            # --session comes before subcommand args
            session_idx = argv.index("--session")
            self.assertEqual(argv[session_idx + 1], SESSION)
            self.assertIn("skill", argv)
            self.assertIn("exec", argv)
            self.assertIn("1+1", argv)


class TestDynamicCiwCoordinates(unittest.TestCase):
    """Tests for dynamic CIW click coordinate calculation (PR #74)."""

    def _precheck_with_geometry(self, w, h):
        """Run precheck with a window of given geometry, return executor."""
        import tempfile
        windows = json.dumps({
            "display": DISPLAY,
            "count": 1,
            "windows": [{
                "window_id": WINDOW_ID, "dismiss_id": WINDOW_ID,
                "display": DISPLAY, "title": "CIW", "pid": PID,
                "visible": True,
                "geometry": {"x": 0, "y": 0, "w": w, "h": h},
            }],
        })
        tmp = tempfile.TemporaryDirectory()
        runner = FakeRunner([res(stdout=SESSIONS_OK), res(stdout=windows)])
        ex = make_executor(runner, tmp.name)
        err = ex.precheck(make_scenario())
        self.assertIsNone(err, f"precheck failed: {err}")
        return ex, tmp

    def test_precheck_sets_window_geometry(self):
        ex, tmp = self._precheck_with_geometry(900, 700)
        try:
            self.assertEqual(ex._window_width, 900)
            self.assertEqual(ex._window_height, 700)
        finally:
            tmp.cleanup()

    def test_large_window_not_capped(self):
        """High-DPI windows (1200+ wide) should not be artificially capped."""
        ex, tmp = self._precheck_with_geometry(1400, 1000)
        try:
            self.assertEqual(ex._window_width, 1400)
            self.assertEqual(ex._window_height, 1000)
        finally:
            tmp.cleanup()

    def test_ciw_input_requires_geometry(self):
        """_ciw_input should raise if precheck hasn't set geometry."""
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner([])
            ex = make_executor(runner, tmp)
            # Simulate window bound but geometry missing (shouldn't happen
            # in practice since precheck sets both, but test the guard)
            ex.window_id = WINDOW_ID
            self.assertIsNone(ex._window_width)
            with self.assertRaises(RuntimeError) as ctx:
                ex._ciw_input("1+1")
            self.assertIn("geometry", str(ctx.exception))


class TestSshScreenshotDownload(unittest.TestCase):
    """In SSH mode the PNG is written on the remote host.

    The local file only exists after the scp, so the existence check has to
    run *after* the download — otherwise every SSH capture fails with "no PNG
    was written to ...".
    """

    def test_the_png_is_downloaded_and_then_checked(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeSshRunner()
            ex = make_executor(runner, tmp, ssh_host="compute-eda-42")
            ex.window_id = WINDOW_ID
            result = ex._capture_screenshot("baseline.png", None, 5)
            self.assertEqual(len(runner.downloads), 1,
                             "the capture must be pulled down from the remote host")
            self.assertTrue(
                (Path(tmp) / "baseline.png").exists(),
                "the downloaded PNG must be exposed under the requested name",
            )
            self.assertEqual(result.get("status"), "success")

    def test_a_failed_download_is_reported(self):
        import tempfile

        class FailingSshRunner(FakeSshRunner):
            def scp_download(self, remote_path, local_path, timeout_seconds=60):
                return res(exit_code=1, stderr="scp: no such file")

        with tempfile.TemporaryDirectory() as tmp:
            runner = FailingSshRunner()
            ex = make_executor(runner, tmp, ssh_host="compute-eda-42")
            ex.window_id = WINDOW_ID
            with self.assertRaises(RuntimeError) as ctx:
                ex._capture_screenshot("baseline.png", None, 5)
            self.assertIn("download failed", str(ctx.exception))


class TestClientGeometryFailsClosed(unittest.TestCase):
    """The client geometry must never fall back to the frame geometry.

    The frame geometry (from list-windows-x11) includes the WM decorations:
    a click computed from it lands outside the client area and silently
    misses.  Failing closed aborts the step instead.
    """

    def _executor(self, tmp, script):
        runner = FakeRunner(script)
        ex = make_executor(runner, tmp)
        ex.window_id = WINDOW_ID
        # The precheck geometry is the frame geometry.
        ex._window_width = 800
        ex._window_height = 600
        return ex, runner

    def test_a_failing_geometry_query_aborts(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            ex, _ = self._executor(tmp, [res(exit_code=1, stderr="boom")])
            with self.assertRaises(RuntimeError) as ctx:
                ex._client_geometry()
            self.assertIn("boom", str(ctx.exception))

    def test_a_geometry_without_a_size_aborts(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            ex, _ = self._executor(
                tmp, [res(stdout=json.dumps({"status": "success", "geometry": {}}))]
            )
            with self.assertRaises(RuntimeError) as ctx:
                ex._client_geometry()
            self.assertIn("client geometry", str(ctx.exception))

    def test_the_frame_geometry_is_not_used_as_a_fallback(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            ex, _ = self._executor(
                tmp, [res(stdout=json.dumps({"status": "success", "geometry": {}}))]
            )
            with self.assertRaises(RuntimeError):
                ex._client_geometry()
            # The precheck (frame) geometry must not have been handed out.
            self.assertEqual(ex._window_width, 800)
            self.assertEqual(ex._window_height, 600)

    def test_the_client_geometry_is_used_when_it_is_available(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            ex, _ = self._executor(
                tmp,
                [res(stdout=json.dumps({"status": "success",
                                        "geometry": {"w": 641, "h": 584}}))],
            )
            w, h = ex._client_geometry()
            self.assertEqual((w, h), (641, 584))
            self.assertEqual(ex._window_width, 641)


if __name__ == "__main__":
    unittest.main()
