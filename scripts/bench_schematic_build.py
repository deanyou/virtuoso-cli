"""Measure one build in a fresh disposable cell. Never retries or deletes it.

Supply a JSON spec with instances and optionally connections. Its target is
replaced entirely. Run once per binary per sample with the same fixture and
scratch library. Compare saved connectivity and parameters in Virtuoso before
accepting timings. Without --write-scratch-cell only print the generated spec.
"""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile
import time
import uuid


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default="vcli")
    parser.add_argument("--session", required=True)
    parser.add_argument("--scratch-lib", required=True)
    parser.add_argument("--spec", required=True, type=Path)
    parser.add_argument("--write-scratch-cell", action="store_true")
    args = parser.parse_args()
    spec = json.loads(args.spec.read_text(encoding="utf-8"))
    if not isinstance(spec, dict) or not isinstance(spec.get("instances"), list) or not spec["instances"]:
        parser.error("provide a nonempty instances array")
    cell = "vcli_bench_" + uuid.uuid4().hex
    spec["target"] = {"lib": args.scratch_lib, "cell": cell, "view": "schematic"}
    if not args.write_scratch_cell:
        print(json.dumps(spec))
        return
    target = f"{args.scratch_lib}/{cell}/schematic"
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / "build.json"
        path.write_text(json.dumps(spec), encoding="utf-8")
        cmd = [args.binary, "--session", args.session, "--format", "json",
               "schematic", "build", "--spec", str(path)]
        start = time.perf_counter_ns()
        try:
            run = subprocess.run(cmd, capture_output=True, timeout=180, check=True)
            ms = (time.perf_counter_ns() - start) / 1e6
            data = json.loads(run.stdout)
            if (not isinstance(data, dict) or data.get("status") != "success"
                    or data.get("target") != target or data.get("instances") != len(spec["instances"])
                    or data.get("check") in (None, "", "nil")):
                raise ValueError("unexpected build result")
        except (OSError, ValueError, subprocess.SubprocessError) as exc:
            raise SystemExit(f"{exc}. Inspect {target} for partial edits. No retry.") from exc
    print(json.dumps({"binary": args.binary, "ms": ms, "build": data}))


if __name__ == "__main__":
    main()
