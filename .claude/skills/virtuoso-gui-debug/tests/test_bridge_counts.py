import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from tests.test_live_executor import (
    FakeRunner, SESSION, SESSIONS_OK, WINDOWS_ONE, WINDOW_ID, make_executor,
    make_scenario, make_step, res,
)
from vgui_runner.model import Scenario, ScenarioValidationError, Step
from vgui_runner.verifier_result import VerifyStatus


class SnapshotTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        lock = patch("vgui_runner.live_executor._DisplayLock.GUI_LOCK_ROOT", Path(temp.name))
        lock.start()
        self.addCleanup(lock.stop)
        self.runner = FakeRunner([res(stdout=SESSIONS_OK), res(stdout=WINDOWS_ONE)])
        self.executor = make_executor(self.runner, temp.name)
        self.addCleanup(self.executor.close)

    def test_one_read_for_frozen_scenario(self):
        check = {"predicate": "cellview_counts",
                 "expected": {"shapes": 4, "nets": 2, "instances": 0, "terminals": 3}}
        scenario = Scenario.from_dict({
            "version": "1.0", "task_id": "test", "session_id": SESSION,
            "pid": make_scenario().pid, "display": ":0",
            "cellview": {"lib": "myLib", "cell": "myCell", "view": "schematic"},
            "steps": [{"id": "check", "operation": "VERIFY", "arguments": check,
                       "verifier": check, "timeout_seconds": 5, "max_retries": 0}],
        })
        self.assertIsNone(self.executor.precheck(scenario))
        self.runner.script.append(res(stdout=json.dumps({
            "status": "success", "output": '("myLib" "myCell" "schematic" 0 2 3 4)'})))
        result = self.executor.verify(scenario.steps[0], 1)
        self.assertTrue(result.ok)
        self.assertEqual(result.to_trace_details()["observed"], check["expected"])
        self.assertEqual(len(self.runner.argvs), 3)
        argv = self.runner.argvs[-1]
        self.assertEqual(argv[1:6], ["--session", SESSION, "skill", "exec", "--readonly"])
        self.assertEqual(argv[6].count("geGetEditCellView()"), 1)
        self.assertNotIn("myLib", argv[6])

    def test_batch_nets_and_counts_share_one_cellview(self):
        expected = {"nets": 2, "net_exists": {"VDD!": True, "A<0>": False}}
        check = {"predicate": "cellview_counts", "expected": expected}
        Step._check_verifier(check, "s")
        step = make_step(verifier=check)
        self.assertIsNone(self.executor.precheck(make_scenario()))
        for suffix, status in [("2 0 1", VerifyStatus.PASSED),
                               ("2 1 1", VerifyStatus.FAILED),
                               ("2 0", VerifyStatus.UNAVAILABLE),
                               ("2 0 2", VerifyStatus.UNAVAILABLE)]:
            before = len(self.runner.argvs)
            self.runner.script.append(res(stdout=json.dumps({
                "status": "success", "output": f'("myLib" "myCell" "schematic" {suffix})'})))
            result = self.executor.verify(step, 1)
            self.assertEqual(result.status, status)
            self.assertEqual(len(self.runner.argvs), before + 1)
            expr = next(arg for arg in self.runner.argvs[-1] if "geGetEditCellView()" in arg)
            self.assertEqual(expr.count("geGetEditCellView()"), 1)
            self.assertEqual(expr.count("dbFindNetByName("), 2)
            self.assertLess(expr.index("A<0>"), expr.index("VDD!"))
            if result.ok:
                self.assertEqual(result.to_trace_details()["observed"], expected)

    def test_wrong_cellview_keeps_observed_counts(self):
        check = {"predicate": "cellview_counts",
                 "expected": {"nets": 2, "net_exists": {"key": True}}}
        Step._check_verifier(check, "s")
        step = make_step(verifier=check)
        self.assertIsNone(self.executor.precheck(make_scenario()))
        self.runner.script.append(res(stdout=json.dumps({
            "status": "success", "output": '("myLib" "otherCell" "schematic" 2 1)'})))
        result = self.executor.verify(step, 1)
        self.assertEqual(result.status, VerifyStatus.FAILED)
        self.assertEqual(result.reason_code, "cellview_mismatch")
        details = result.to_trace_details()
        self.assertEqual(details["observed"], {"nets": 2, "net_exists": {"key": True}})

    def test_net_name_colliding_with_secret_key_stays_visible(self):
        from vgui_runner.verifier_result import _redact
        self.assertEqual(
            _redact({"net_exists": {"key": False, "token": True}}),
            {"net_exists": {"key": False, "token": True}},
        )

    def test_bad_net_checks_do_not_launch(self):
        for nets in [{}, {"a": 1}, {'a")': True}, {"a\nb": False},
                     {str(i): True for i in range(17)}]:
            with self.assertRaises(ScenarioValidationError):
                Step._check_verifier({"predicate": "cellview_counts",
                                      "expected": {"net_exists": nets}}, "s")

    def test_invalid_counts(self):
        for bad in (None, [], {}, {"nets": True}, {"instances": -1}, {"shapes": 1.5},
                    {"bad()": 0}, {"nets": "1"}):
            with self.assertRaises(ScenarioValidationError):
                Step._check_verifier({"predicate": "cellview_counts", "expected": bad}, "s")

    def test_fail_closed_without_resubmission(self):
        self.executor._explicit_window_id = WINDOW_ID
        self.assertIsNone(self.executor.precheck(make_scenario()))
        step = make_step(verifier={"predicate": "cellview_counts", "expected": {"nets": 2}})
        good = '("myLib" "myCell" "schematic" 2)'
        for value, status in [
            ({"output": good.replace("myCell", "other")}, VerifyStatus.FAILED),
            ({"output": good.replace("2", "5")}, VerifyStatus.FAILED),
            ({"output": good, "status": "error"}, VerifyStatus.UNAVAILABLE),
            ({"output": good, "errors": ["x"]}, VerifyStatus.UNAVAILABLE),
            ({"output": good + " extra"}, VerifyStatus.UNAVAILABLE),
            ({"output": good.replace("2", "2 3")}, VerifyStatus.UNAVAILABLE),
            ({"output": "nil"}, VerifyStatus.UNAVAILABLE),
            ({}, VerifyStatus.UNAVAILABLE),
        ]:
            before = len(self.runner.argvs)
            self.runner.script.append(res(stdout=json.dumps({"status": "success", **value})))
            self.assertEqual(self.executor.verify(step, 1).status, status)
            self.assertEqual(before + 1, len(self.runner.argvs))
        self.runner.script.append(res(timed_out=True))
        self.assertEqual(self.executor.verify(step, 1).status, VerifyStatus.UNAVAILABLE)

    def test_mismatched_session_stops_before_launch(self):
        self.assertIsNotNone(self.executor.precheck(make_scenario(session_id="other-111")))
        self.assertFalse(self.runner.argvs)

    def test_window_wait_short_backoff_and_bad_reply(self):
        self.assertIsNone(self.executor.precheck(make_scenario()))
        self.runner.script.extend([res(stdout="{}"), res(stdout=WINDOWS_ONE),
                                   res(stdout='{"windows":[],"display":":0"}')])
        with patch("vgui_runner.live_executor.time.sleep") as sleep:
            self.assertIsNone(self.executor._wait_for_window(make_step(arguments={"state": "hidden"})))
            self.assertEqual([c.args[0] for c in sleep.call_args_list], [.05, .1])

    def test_window_wait_obeys_deadline(self):
        self.assertIsNone(self.executor.precheck(make_scenario()))
        with patch("vgui_runner.live_executor.time.monotonic", side_effect=[0, .98, .99, 1]), \
                patch("vgui_runner.live_executor.time.sleep") as sleep, \
                patch.object(self.executor, "_run_json", return_value={}) as run:
            self.assertIn("error", self.executor._wait_for_window(make_step(timeout_seconds=1)))
            self.assertAlmostEqual(run.call_args.args[1], .02)
            self.assertAlmostEqual(sleep.call_args.args[0], .01)

    def test_invalid_window_observations_are_not_hidden(self):
        self.assertIsNone(self.executor.precheck(make_scenario()))
        win = json.loads(WINDOWS_ONE)["windows"][0]
        for row in (dict(win, pid=123), dict(win, visible=0), {}, dict(win, display=":1")):
            self.assertIsNone(self.executor._observed_visibility({"display": ":0", "windows": [row]}))
        self.assertIsNone(self.executor._observed_visibility({"display": ":1", "windows": []}))
        self.assertIsNone(self.executor._observed_visibility({"display": ":0", "windows": [win, win]}))
        self.assertTrue(self.executor._observed_visibility(json.loads(WINDOWS_ONE)))
