import json
import subprocess
import unittest
from unittest.mock import patch

from vgui_runner.bridge_batch import read_batch


@patch("vgui_runner.bridge_batch.subprocess.run")
class BatchTest(unittest.TestCase):
    def read(self, run, output, queries):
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

    def test_timeout_no_retry(self, run):
        run.side_effect = subprocess.TimeoutExpired("vcli", 7)
        with self.assertRaises(subprocess.TimeoutExpired):
            self.read(run, "", ["nets"])
        run.assert_called_once()
