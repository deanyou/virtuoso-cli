import json
import subprocess
import unittest
from unittest.mock import patch

from vgui_runner.bridge_batch import BatchError, read_batch


@patch("vgui_runner.bridge_batch.subprocess.run")
class BatchTest(unittest.TestCase):
    def read(self, run, output, queries):
        run.return_value.returncode = 0
        run.return_value.stdout = json.dumps({"status": "success", "output": output})
        return read_batch("s1", ("lib", "cell", "layout"), queries, timeout=5)

    def test_one_call_and_order(self, run):
        keys = ["net:VDD!", "instances", "instance:M0", "nets", "instances"]
        rows = self.read(run, '("lib" "cell" "layout" 0 4 1 nil)', keys)
        self.assertEqual([r["query"] for r in rows], keys)
        self.assertIs(rows[0]["value"], False)
        self.assertIs(rows[2]["value"], True)
        self.assertEqual(rows[3]["error"], "read_failed")
        self.assertEqual(rows[4]["value"], 4)
        run.assert_called_once()
        argv = run.call_args.args[0]
        self.assertIn("--readonly", argv)
        self.assertIn("s1", argv)
        self.assertEqual(run.call_args.kwargs["env"]["VB_SESSION"], "s1")
        self.assertEqual(run.call_args.kwargs["timeout"], 10)
        code = run.call_args.kwargs["input"]
        self.assertEqual(code.count("length(cv~>instances)"), 1)
        self.assertEqual(code.count("errset("), 4)
        self.assertIn('dbFindAnyInstByName(cv "M0")', code)

    def test_reject_before_launch(self, run):
        for keys in ([], ["nets"] * 33, ["nets", 'net:x")'], ["dbSave(cv)"], [None]):
            with self.assertRaises(ValueError):
                read_batch("s", ("a", "b", "c"), keys)
        run.assert_not_called()

    def test_bad_snapshot(self, run):
        for output in ('nil', '("lib" "cell" "layout" 2)', '("lib" "cell" "layout" 1 0)',
                       '("lib" "cell" "schematic" 1)', None):
            with self.assertRaises(ValueError):
                self.read(run, output, ["net:A"])

    def test_vcli_error_with_trace_prefix(self, run):
        run.return_value.returncode = 1
        run.return_value.stderr = 'INFO session\n{"error":"execution_failed","message":"blocked"}\n'
        with self.assertRaisesRegex(BatchError, "blocked") as caught:
            read_batch("s1", ("lib", "cell", "layout"), ["net:evalstring"])
        self.assertEqual(caught.exception.code, "execution_failed")
        run.assert_called_once()

    def test_vcli_plain_stderr(self, run):
        run.return_value.returncode = 2
        run.return_value.stderr = "Error: invalid target"
        with self.assertRaisesRegex(BatchError, "invalid target") as caught:
            read_batch("s1", ("lib", "cell", "layout"), ["nets"])
        self.assertEqual(caught.exception.code, "vcli_failed")

    def test_timeout_no_retry(self, run):
        run.side_effect = subprocess.TimeoutExpired("vcli", 10)
        with self.assertRaises(BatchError) as caught:
            self.read(run, "", ["nets"])
        self.assertEqual(caught.exception.code, "process_timeout")
        run.assert_called_once()
