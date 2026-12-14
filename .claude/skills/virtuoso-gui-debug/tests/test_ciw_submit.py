import json
import tempfile
import unittest
from unittest.mock import patch
from pathlib import Path

from tests.test_live_executor import (
    PID, WINDOW_ID, FakeRunner, SESSIONS_OK, WINDOWS_ONE,
    make_executor, make_step, make_scenario, res,
)
from vgui_runner.engine import Runner
from vgui_runner.model import Operation


class BatchCIW(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        lock = patch("vgui_runner.live_executor._DisplayLock.GUI_LOCK_ROOT", Path(tmp.name))
        lock.start()
        self.addCleanup(lock.stop)
        self.runner = FakeRunner([res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE)])
        self.ex = make_executor(self.runner, tmp.name, batch_ciw=True)
        self.addCleanup(self.ex.close)
        self.assertIsNone(self.ex.precheck(make_scenario()))
        self.step = make_step(operation=Operation.CIW_INPUT, arguments={"text": "secretValue=42"})
        self.ok = dict(operation="ciw-submit", pid=PID, window_id=WINDOW_ID,
                       submitted=True, status="success")

    def test_single_call(self):
        self.runner.script.append(res(stdout=json.dumps(self.ok)))
        with patch("vgui_runner.live_executor.time.sleep") as sleep:
            self.assertIsNone(self.ex.execute(self.step, 1))
            sleep.assert_called_once_with(1.5)
        self.assertEqual(len(self.runner.argvs), 3)
        self.assertIn("ciw-submit", self.runner.argvs[-1])

    def test_no_replay_or_input_disclosure(self):
        for reply in [res(timed_out=True), res(exit_code=1, stderr="secretValue=42"),
                      res(stdout="{}"), res(stdout=json.dumps(dict(self.ok, pid=1))),
                      res(stdout=json.dumps(dict(self.ok, submitted=False)))]:
            before = len(self.runner.argvs)
            self.runner.script.append(reply)
            error = self.ex.execute(self.step, 1)
            self.assertIn("error", error)
            self.assertIs(error["result_uncertain"], True)
            self.assertNotIn("secretValue", str(error))
            self.assertEqual(len(self.runner.argvs), before + 1)

    def test_lost_receipt_requires_manual_recovery(self):
        step = make_step(operation=Operation.CIW_INPUT, arguments={"text": "x=1"}, max_retries=2)
        self.runner.script.append(res(timed_out=True))
        with tempfile.TemporaryDirectory() as tmp, \
                patch("vgui_runner.engine.load_calibration", return_value=None), \
                patch("vgui_runner.engine.__file__", str(Path(tmp) / "runner" / "engine.py")), \
                patch.object(self.ex, "precheck", return_value=None), \
                patch.object(self.ex, "baseline", return_value=None):
            out = Path(tmp) / "run"
            summary = Runner(self.ex).run(make_scenario(steps=[step]), out)
            self.assertEqual(summary.error_code, "MANUAL_INTERVENTION_REQUIRED")
            self.assertIn("non_idempotent_uncertain", (out / "agent-actions.jsonl").read_text())
        self.assertEqual(len(self.runner.argvs), 3)

    def test_no_direct_no_execution(self):
        self.ex._use_direct = False
        self.assertIsNotNone(self.ex.execute(self.step, 1))
        self.assertEqual(len(self.runner.argvs), 2)

    def test_bridge_error_cannot_match_empty_output(self):
        self.runner.script.append(res(stdout='{"status":"error","output":""}'))
        step = make_step(verifier={"predicate": "ciw_eval", "expected": {"expression":"x","equals":""}})
        self.assertIsNotNone(self.ex.verify(step, 1))
