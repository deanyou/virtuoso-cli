#!/usr/bin/env python3
"""compare_tail.py — compare two vcli builds on Maestro job logs.

The comparison this script exists for is "does the candidate produce the same
bytes as the baseline for every tail size". Comparing two JSON payloads is
not enough: if both builds fail the same way they produce the same bytes and
the comparison passes while nothing was read. So the order is fixed.

  1. Every invocation must exit 0.
  2. The full read of each log must yield the expected line count, on both
     builds, before any payload is compared.
  3. Each tail size must yield min(tail, expected line count) lines on both
     builds; an empty answer from both is still a failed read.
  4. Only then are the payloads compared byte for byte.

Usage:

    compare_tail.py --candidate PATH --baseline PATH --cache-dir DIR
                    --log LABEL:JOB_ID:EXPECTED_LINES [--log ...]
                    [--tail N ...]

The cache dir is handed to vcli as VB_CACHE_DIR, so the caller owns the job
store and this script never writes to it.

Exit code: 0 when every check passed, 1 otherwise.
"""

import argparse
import json
import os
import subprocess
import sys


class CheckFailed(Exception):
    pass


def read_log(binary, job_id, tail, cache_dir):
    env = dict(os.environ)
    env["VB_CACHE_DIR"] = cache_dir
    argv = [
        binary,
        "--format",
        "json",
        "maestro",
        "job",
        "logs",
        "--job-id",
        job_id,
        "--tail",
        str(tail),
    ]
    proc = subprocess.run(argv, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env)
    return proc.returncode, proc.stdout, proc.stderr


def read_checked(binary, job_id, tail, cache_dir, expected_lines=None):
    """One read, with every precondition a byte comparison depends on."""
    code, out, err = read_log(binary, job_id, tail, cache_dir)
    if code != 0:
        raise CheckFailed(
            "%s exited %d for job %s tail %d: %s"
            % (binary, code, job_id, tail, err.decode("utf-8", "replace").strip())
        )
    try:
        payload = json.loads(out)
    except ValueError as exc:
        raise CheckFailed("%s produced non-JSON output: %s" % (binary, exc))
    lines = payload.get("tail_lines")
    if not isinstance(lines, list):
        raise CheckFailed("%s produced no tail_lines array" % binary)
    count = payload.get("count")
    if count != len(lines):
        raise CheckFailed(
            "%s reported count %r for %d lines" % (binary, count, len(lines))
        )
    if expected_lines is not None and len(lines) != expected_lines:
        raise CheckFailed(
            "%s read %d lines for job %s tail %d, expected %d"
            % (binary, len(lines), job_id, tail, expected_lines)
        )
    return out


def parse_log_spec(spec):
    parts = spec.split(":")
    if len(parts) != 3:
        raise argparse.ArgumentTypeError(
            "--log wants LABEL:JOB_ID:EXPECTED_LINES, got %r" % spec
        )
    label, job_id, expected = parts
    try:
        expected = int(expected)
    except ValueError:
        raise argparse.ArgumentTypeError(
            "--log wants an integer line count, got %r" % expected
        )
    return label, job_id, expected


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", required=True, help="vcli build under test")
    parser.add_argument("--baseline", required=True, help="vcli build to compare against")
    parser.add_argument(
        "--cache-dir", required=True, help="VB_CACHE_DIR holding the job store"
    )
    parser.add_argument(
        "--log",
        action="append",
        required=True,
        type=parse_log_spec,
        metavar="LABEL:JOB_ID:EXPECTED_LINES",
    )
    parser.add_argument(
        "--tail",
        action="append",
        type=int,
        default=None,
        help="tail size to compare; repeatable",
    )
    parser.add_argument(
        "--full-tail",
        type=int,
        default=1_000_000,
        help="tail size used to read a whole log",
    )
    args = parser.parse_args(argv)

    if os.path.realpath(args.candidate) == os.path.realpath(args.baseline):
        print(
            "FAIL: --candidate and --baseline resolve to the same file: %s"
            % args.candidate
        )
        return 1

    tails = args.tail if args.tail else [0, 1, 16, 17, 100]

    for label, job_id, expected in args.log:
        print("== %s (job %s, %d lines)" % (label, job_id, expected))
        try:
            baseline_full = read_checked(
                args.baseline, job_id, args.full_tail, args.cache_dir, expected
            )
            candidate_full = read_checked(
                args.candidate, job_id, args.full_tail, args.cache_dir, expected
            )
            if baseline_full != candidate_full:
                raise CheckFailed("%s full output differs from baseline" % args.candidate)
            print("   full read: %d lines on both builds" % expected)

            for tail in tails:
                want = min(tail, expected)
                baseline = read_checked(
                    args.baseline, job_id, tail, args.cache_dir, want
                )
                candidate = read_checked(
                    args.candidate, job_id, tail, args.cache_dir, want
                )
                if baseline != candidate:
                    raise CheckFailed(
                        "%s tail %d differs from baseline" % (args.candidate, tail)
                    )
                count = json.loads(candidate)["count"]
                print("   tail %-6d identical (%d lines)" % (tail, count))
        except CheckFailed as exc:
            print("   FAIL: %s" % exc)
            return 1
    print("OK: every checked read exited 0 and matched the baseline byte for byte.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
