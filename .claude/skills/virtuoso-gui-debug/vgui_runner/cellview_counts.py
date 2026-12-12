"""One read-only Bridge snapshot of the active design and requested counts."""

import re
from collections.abc import Mapping

from .verifier_result import VerifierResult, VerifyStatus

FIELDS = ("instances", "nets", "terminals", "shapes")
_NAME = r'"([^"\\\x00-\x1f]+)"'


def valid_counts(expected):
    return (isinstance(expected, Mapping) and bool(expected)
            and all(k in FIELDS and type(n) is int and n >= 0 for k, n in expected.items()))


def verify_counts(step, attempt, cellview, query):
    expected = step.verifier["expected"]
    if not valid_counts(expected):
        return VerifierResult("cellview_counts", VerifyStatus.UNAVAILABLE,
                              reason_code="invalid_counts", step_id=step.id, attempt=attempt)

    def result(status, reason=None, counts=None):
        return VerifierResult("cellview_counts", status, expected=dict(expected),
                              observed=counts, reason_code=reason,
                              step_id=step.id, attempt=attempt)

    fields = [key for key in FIELDS if key in expected]
    reads = " ".join(f"length(cv~>{key})" for key in fields)
    expr = ("let((cv) cv = geGetEditCellView() when(cv "
            f"list(cv~>libName cv~>cellName cv~>viewName {reads})))")
    try:
        reply = query(expr)
    except Exception:
        return result(VerifyStatus.UNAVAILABLE, "bridge_unavailable")
    if reply.get("status") != "success" or reply.get("errors"):
        return result(VerifyStatus.UNAVAILABLE, "bridge_error")
    output = reply.get("output")
    pattern = r"\(\s*" + r"\s+".join([_NAME] * 3 + [r"([0-9]{1,20})"] * len(fields)) + r"\s*\)"
    match = re.fullmatch(pattern, output.strip()) if isinstance(output, str) else None
    if not match:
        return result(VerifyStatus.UNAVAILABLE, "invalid_snapshot")
    values = match.groups()
    if values[:3] != (cellview.lib, cellview.cell, cellview.view):
        return result(VerifyStatus.FAILED, "cellview_mismatch")
    counts = dict(zip(fields, map(int, values[3:])))
    if counts != expected:
        return result(VerifyStatus.FAILED, "count_mismatch", counts)
    return result(VerifyStatus.PASSED, counts=counts)
