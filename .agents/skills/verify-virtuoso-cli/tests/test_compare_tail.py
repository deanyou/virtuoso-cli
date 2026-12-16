"""Contract tests for scripts/compare_tail.py.

The script exists because comparing two vcli payloads is not enough: two
builds that fail the same way produce identical bytes and a byte comparison
passes while nothing was read. These tests pin the guards that make that
impossible, using fake vcli binaries so no build, Virtuoso instance or
network is involved.
"""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


SKILL_DIR = Path(__file__).resolve().parents[1]
COMPARE_TAIL = SKILL_DIR / "scripts" / "compare_tail.py"

FAKE_VCLI = """#!/usr/bin/env python3
import json, os, sys

here = os.path.dirname(os.path.abspath(sys.argv[0]))
with open(os.path.join(here, "fake.cfg")) as handle:
    cfg = json.load(handle)

argv = sys.argv[1:]
tail = int(argv[argv.index("--tail") + 1]) if "--tail" in argv else 100
code = cfg.get("rc", 0)
prefix = cfg.get("prefix", "")

if code != 0:
    sys.stdout.write(json.dumps({"error": "not_found", "message": "job not found"}))
    sys.exit(code)

if cfg.get("raw"):
    sys.stdout.write(cfg["raw"])
    sys.exit(0)

lines = ["%sline %d" % (prefix, i) for i in range(cfg.get("lines", 3))]
empty_tail_max = cfg.get("empty_tail_max", 0)
if tail == 0 or 0 < tail <= empty_tail_max:
    out = []
else:
    out = lines[-tail:]
sys.stdout.write(json.dumps({
    "job_id": "job",
    "source": "local",
    "tail_lines": out,
    "count": len(out),
}))
"""


class CompareTailTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="compare-tail-tests-")
        self.root = Path(self.temporary.name).resolve()
        self.env = dict(
            (key, value)
            for key, value in os.environ.items()
            if not key.startswith("VB_") and not key.startswith("VCLI_")
        )

    def tearDown(self):
        self.temporary.cleanup()

    def fake(self, name, lines=3, rc=0, prefix="", raw=None, empty_tail_max=0):
        home = self.root / name
        home.mkdir()
        path = home / "vcli"
        path.write_text(FAKE_VCLI, encoding="utf-8")
        path.chmod(0o755)
        (home / "fake.cfg").write_text(
            json.dumps(
                {
                    "lines": lines,
                    "rc": rc,
                    "prefix": prefix,
                    "raw": raw,
                    "empty_tail_max": empty_tail_max,
                }
            ),
            encoding="utf-8",
        )
        return path

    def compare(self, candidate, baseline, expected=3, tails=("2",)):
        argv = [
            sys.executable,
            str(COMPARE_TAIL),
            "--candidate",
            str(candidate),
            "--baseline",
            str(baseline),
            "--cache-dir",
            str(self.root),
            "--log",
            "log:%s:%d" % ("job-id", expected),
        ]
        for tail in tails:
            argv.extend(["--tail", tail])
        return subprocess.run(
            argv, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, env=self.env
        )

    def test_two_builds_that_both_fail_do_not_pass(self):
        result = self.compare(self.fake("candidate", rc=1), self.fake("baseline", rc=1))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"exited 1", result.stdout)

    def test_two_matching_builds_pass(self):
        result = self.compare(self.fake("candidate"), self.fake("baseline"))
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn(b"identical", result.stdout)

    def test_a_build_that_reads_too_few_lines_fails(self):
        result = self.compare(
            self.fake("candidate", lines=2), self.fake("baseline", lines=3), expected=3
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"expected 3", result.stdout)

    def test_a_build_with_different_content_fails(self):
        result = self.compare(
            self.fake("candidate", prefix="other "), self.fake("baseline")
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"differs", result.stdout)

    def test_a_build_that_exits_zero_with_broken_json_fails(self):
        result = self.compare(
            self.fake("candidate", raw="not json"), self.fake("baseline")
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"non-JSON", result.stdout)

    def test_both_builds_returning_empty_for_a_positive_tail_fail(self):
        result = self.compare(
            self.fake("candidate", empty_tail_max=16),
            self.fake("baseline", empty_tail_max=16),
            expected=3,
            tails=("0", "16"),
        )
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn(b"tail 16, expected 3", result.stdout)

    def test_tail_zero_and_a_covered_tail_still_pass(self):
        result = self.compare(
            self.fake("candidate"),
            self.fake("baseline"),
            expected=3,
            tails=("0", "2", "16"),
        )
        self.assertEqual(result.returncode, 0, result.stdout)

    def test_the_same_binary_on_both_sides_is_rejected(self):
        binary = self.fake("candidate")
        result = self.compare(binary, binary)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"same file", result.stdout)

    def test_a_symlink_to_the_same_binary_is_rejected(self):
        binary = self.fake("candidate")
        link = self.root / "baseline-link"
        link.symlink_to(binary)
        result = self.compare(binary, link)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"same file", result.stdout)


if __name__ == "__main__":
    unittest.main()
