"""Measure one read-only CLI workload per invocation, including process startup.

python scripts/bench_vcli.py --binary target/release/vcli --session USER-PORT
python scripts/bench_vcli.py --binary target/release/vcli --job-id UUID
Use identical fixtures and separate output files for base and candidate.
"""
import argparse
import json
import math
import subprocess
import time


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--binary", default="vcli")
    p.add_argument("--runs", type=int, default=30)
    choice = p.add_mutually_exclusive_group(required=True)
    choice.add_argument("--session")
    choice.add_argument("--job-id")
    a = p.parse_args()
    if a.runs < 1:
        p.error("runs must be positive")
    args = (["--session", a.session, "skill", "exec", "--readonly", "1+1"]
            if a.session is not None else
            ["maestro", "job", "logs", "--job-id", a.job_id, "--tail", "100"])
    samples, failures = [], []
    for i in range(a.runs):
        start = time.perf_counter_ns()
        try:
            r = subprocess.run([a.binary, *args], capture_output=True, timeout=45, check=True)
            ms = (time.perf_counter_ns() - start) / 1e6
            data = json.loads(r.stdout)
            if not isinstance(data, dict):
                raise ValueError("unexpected response")
            if a.session is not None:
                valid = data.get("status") == "success" and str(data.get("output")).strip() == "2"
            else:
                lines = data.get("tail_lines")
                valid = (data.get("job_id") == a.job_id and isinstance(lines, list)
                         and data.get("count") == len(lines) and 0 < len(lines) <= 100)
            if not valid:
                raise ValueError("invalid result or empty fixture")
            samples.append(ms)
        except (OSError, ValueError, subprocess.SubprocessError) as e:
            failures.append([i, type(e).__name__])
    ordered = sorted(samples)

    def percentile(q):
        return ordered[math.ceil(len(ordered) * q) - 1] if ordered else None

    print(json.dumps(dict(workload="skill" if a.session is not None else "logs",
                          calls=a.runs, failures=failures, samples_ms=samples,
                          p50_ms=percentile(.5), p95_ms=percentile(.95))))
    return int(bool(failures))


if __name__ == "__main__":
    raise SystemExit(main())
