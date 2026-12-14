"""Bounded, read-only queries against one active edit cellview."""

import argparse
import json
import re
import subprocess
import sys

_COUNTS = {"instances", "nets", "terminals", "shapes"}
_FIND = {"net": "dbFindNetByName", "instance": "dbFindAnyInstByName"}
_NAME = r'"([^"\\\x00-\x1f]+)"'


def _term(key):
    if key in _COUNTS:
        return f"length(cv~>{key})"
    kind, _, name = key.partition(":")
    if kind not in _FIND or not re.fullmatch(r"[A-Za-z0-9_!<>.+:/-]{1,96}", name):
        raise ValueError("invalid read query")
    return f'if({_FIND[kind]}(cv "{name}") then 1 else 0)'


def read_batch(session, cellview, queries, *, timeout=30):
    """Return ordered results, including duplicates. Reject ambiguous snapshots."""
    if not isinstance(queries, list) or not 1 <= len(queries) <= 32:
        raise ValueError("expected 1 to 32 queries")
    if not all(isinstance(key, str) for key in queries):
        raise ValueError("expected query strings")
    if not session or not 1 <= timeout <= 300:
        raise ValueError("session and timeout of 1 to 300 seconds required")
    terms = {key: _term(key) for key in queries}
    reads = " ".join(f"car(errset({term} nil))" for term in terms.values())
    code = ("let((cv) cv = geGetEditCellView() when(cv "
            f"list(cv~>libName cv~>cellName cv~>viewName {reads})))")
    proc = subprocess.run(
        ["vcli", "--session", session, "--format", "json", "skill", "exec",
         "-", "--readonly", "--timeout", str(timeout)],
        input=code, text=True, capture_output=True, timeout=timeout + 2, check=True,
    )
    reply = json.loads(proc.stdout)
    if not isinstance(reply, dict) or reply.get("status") != "success" or reply.get("errors"):
        raise ValueError("Bridge query failed")
    output = reply.get("output")
    tokens = [_NAME] * 3 + [
        r"(nil|[0-9]{1,20})" if key in _COUNTS else r"(nil|[01])" for key in terms
    ]
    pattern = r"\(\s*" + r"\s+".join(tokens) + r"\s*\)"
    match = re.fullmatch(pattern, output.strip()) if isinstance(output, str) else None
    if not match:
        raise ValueError("invalid Bridge snapshot")
    values = match.groups()
    if values[:3] != tuple(cellview):
        raise ValueError("active cellview mismatch")
    results = {}
    for key, raw in zip(terms, values[3:]):
        if raw == "nil":
            results[key] = {"query": key, "error": "read_failed"}
        else:
            value = int(raw) if key in _COUNTS else raw == "1"
            results[key] = {"query": key, "value": value}
    return [results[key].copy() for key in queries]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--session", required=True)
    parser.add_argument("--cellview", nargs=3, required=True, metavar=("LIB", "CELL", "VIEW"))
    parser.add_argument("--timeout", type=int, default=30)
    parser.add_argument("queries", nargs="+", help="instances, nets, terminals, shapes, net:NAME or instance:NAME")
    args = parser.parse_args()
    try:
        rows = read_batch(args.session, args.cellview, args.queries, timeout=args.timeout)
    except (ValueError, OSError, subprocess.SubprocessError) as exc:
        print(json.dumps({"status": "error", "error": str(exc)}))
        return 2
    partial = any("error" in row for row in rows)
    print(json.dumps({"status": "partial" if partial else "success", "results": rows}))
    return int(partial)


if __name__ == "__main__":
    sys.exit(main())
