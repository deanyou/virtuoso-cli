"""Compare Finder index states or two release binaries on synthetic Finder records in an isolated home."""
import argparse
import json
import math
import os
from pathlib import Path
import statistics
import subprocess
import tempfile
import time


def measure(base, candidate=None, runs=30, fresh=False):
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
                   VB_SKILL_FINDER_DIR=str(doc))
        rebuild = candidate is None
        if fresh:
            print("fresh cache per timed query")
        binaries = [base, candidate or base]
        print("columns:", "rebuild, warm" if rebuild else "baseline, candidate")
        caches = [home / "cache0", home / "cache1"]
        indexes = [p / "virtuoso_bridge" / "finder-index-v1" for p in caches]

        def run(idx, args):
            if rebuild and idx == 0:
                for index in indexes[0].glob("*"):
                    index.unlink()
            settings = dict(env, VB_CACHE_DIR=str(caches[idx]))
            start = time.perf_counter_ns()
            result = subprocess.check_output([binaries[idx], "skill", *args],
                                             env=settings, timeout=30)
            elapsed = (time.perf_counter_ns() - start) / 1e6
            if rebuild:
                files = list(indexes[idx].glob("*"))
                if len(files) != 1 or not files[0].is_file():
                    raise RuntimeError("expected one Finder index for each cache")
            return result, elapsed

        cold = []
        args = ["info", "dbSample42021"]
        for idx in [0, 1]:
            out, elapsed = run(idx, args)
            if json.loads(out).get("name") != args[1]:
                raise ValueError("bad fixture")
            cold.append(elapsed)
        print("first query ms", cold)
        if rebuild:
            warm = next(indexes[1].iterdir())
            original = warm.stat()
        cases = [
            ("info", args),
            ("exact", ["find", "dbSample42021", "--mode", "exact"]),
            ("missing", ["info", "notInFixture"]),
        ]
        if not rebuild:
            cases.extend([
                ("fuzzy", ["find", "dbSample", "--limit", "10"]),
                ("prefix", ["find", "dbSample", "--mode", "prefix", "--limit", "10"]),
                ("suffix", ["find", "021", "--mode", "suffix", "--limit", "10"]),
                ("description", ["find", "additional", "--include-desc", "--limit", "10"]),
                ("regex", ["find", "^dbSample[0-9]+$", "--mode", "regex", "--limit", "10"]),
                ("rare", ["find", "42021", "--limit", "10"]),
            ])
        for label, args in cases:
            first = [run(idx, args) for idx in (0, 1)]
            if first[0][0] != first[1][0]:
                raise ValueError(f"{label} first output differs")
            print(label, "setup ms", [elapsed for _, elapsed in first])
            times = [[], []]
            for i in range(runs):
                if fresh:
                    caches = [home / f"{label}-{i}-{side}" for side in range(2)]
                results = []
                for idx in [i % 2, 1 - i % 2]:
                    out, elapsed = run(idx, args)
                    times[idx].append(elapsed)
                    results.append(out)
                if results[0] != results[1]:
                    raise ValueError(f"{label} output differs")
            if rebuild:
                current = warm.stat()
                if not os.path.samestat(current, original) or current.st_mtime_ns != original.st_mtime_ns:
                    raise RuntimeError("warm index was replaced or modified")
            print(label, "median ms", [statistics.median(t) for t in times],
                  "p95 ms", [sorted(t)[math.ceil(runs * .95) - 1] for t in times])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", help="release binary (alone for Unix rebuild vs warm)")
    parser.add_argument("candidate", nargs="?", help="second binary for revision comparison")
    parser.add_argument("--fresh", action="store_true",
                        help="use a fresh cache for each timed query with two binaries")
    options = parser.parse_args()
    if options.fresh and not options.candidate:
        parser.error("--fresh requires two binaries")
    measure(options.base, options.candidate, fresh=options.fresh)
