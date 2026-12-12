"""Compare two release binaries on synthetic Finder records in an isolated home."""
import json
import math
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import time


def measure(base, candidate, runs=30):
    with tempfile.TemporaryDirectory() as tmp:
        home = Path(tmp)
        doc = home / "doc"
        doc.mkdir()
        for group in range(100):
            with (doc / f"group{group:03}.fnd").open("w", encoding="utf-8") as out:
                for i in range(group * 500, group * 500 + 500):
                    name = f"dbSample{i:05}"
                    print(f'("{name}" "({name} cellView @optional name)" '
                          f'"Synthetic description for {name} with additional text to parse.")', file=out)
        env = dict(PATH=os.environ["PATH"], HOME=tmp, VB_HOME=tmp,
                   VB_CACHE_DIR=str(home / "cache"), VB_SKILL_FINDER_DIR=str(doc))
        binaries = [base, candidate]

        def run(idx, args):
            start = time.perf_counter_ns()
            result = subprocess.check_output([binaries[idx], "skill", *args],
                                             env=env, timeout=30)
            return result, (time.perf_counter_ns() - start) / 1e6

        cold = []
        args = ["info", "dbSample42021"]
        for idx in [0, 1]:
            out, elapsed = run(idx, args)
            if json.loads(out).get("name") != args[1]:
                raise ValueError("bad fixture")
            cold.append(elapsed)
        print("first query ms", cold)
        for label, args in [
            ("info", args),
            ("exact", ["find", "dbSample42021", "--mode", "exact"]),
            ("missing", ["info", "notInFixture"]),
        ]:
            times = [[], []]
            for i in range(runs):
                results = []
                for idx in [i % 2, 1 - i % 2]:
                    out, elapsed = run(idx, args)
                    times[idx].append(elapsed)
                    results.append(out)
                if results[0] != results[1]:
                    raise ValueError(f"{label} output differs")
            print(label, "median ms", [statistics.median(t) for t in times],
                  "p95 ms", [sorted(t)[math.ceil(runs * .95) - 1] for t in times])


if __name__ == "__main__":
    measure(*sys.argv[1:3])
