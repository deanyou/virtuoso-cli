"""One read-only Bridge snapshot of the active design and requested counts."""

import re
from collections.abc import Mapping

from .verifier_result import VerifierResult, VerifyStatus

FIELDS = ("instances", "nets", "terminals", "shapes")
_NAME = r'"([^"\\\x00-\x1f]+)"'


def valid_counts(expected):
    if not isinstance(expected, Mapping) or not expected:
        return False
    for field, value in expected.items():
        if field == "net_exists":
            if not isinstance(value, Mapping) or not 1 <= len(value) <= 16:
                return False
            if not all(isinstance(name, str) and re.fullmatch(r"[A-Za-z0-9_!<>.+:/-]{1,96}", name)
                       and type(flag) is bool for name, flag in value.items()):
                return False
        elif field not in FIELDS or type(value) is not int or value < 0:
            return False
    return True


def verify_counts(step, attempt, cellview, query):
    expected = step.verifier["expected"]
    if not valid_counts(expected):
        return VerifierResult("cellview_counts", VerifyStatus.UNAVAILABLE,
                              reason_code="invalid_counts", step_id=step.id, attempt=attempt)

    expected = dict(expected)
    names = sorted(expected.get("net_exists", {}))
    if names:
        expected["net_exists"] = dict(expected["net_exists"])

    def result(status, reason=None, counts=None):
        return VerifierResult("cellview_counts", status, expected=expected,
                              observed=counts, reason_code=reason,
                              step_id=step.id, attempt=attempt)

    fields = [key for key in FIELDS if key in expected]
    terms = [f"length(cv~>{key})" for key in fields]
    terms.extend(f'if(dbFindNetByName(cv "{name}") then 1 else 0)' for name in names)
    reads = " ".join(terms)
    expr = ("let((cv) cv = geGetEditCellView() when(cv "
            f"list(cv~>libName cv~>cellName cv~>viewName {reads})))")
    try:
        reply = query(expr)
    except Exception:
        return result(VerifyStatus.UNAVAILABLE, "bridge_unavailable")
    if not isinstance(reply, Mapping) or reply.get("status") != "success" or reply.get("errors"):
        return result(VerifyStatus.UNAVAILABLE, "bridge_error")
    output = reply.get("output")
    pattern = r"\(\s*" + r"\s+".join([_NAME] * 3 + [r"([0-9]{1,20})"] * len(fields) + [r"([01])"] * len(names)) + r"\s*\)"
    match = re.fullmatch(pattern, output.strip()) if isinstance(output, str) else None
    if not match:
        return result(VerifyStatus.UNAVAILABLE, "invalid_snapshot")
    values = match.groups()
    counts = dict(zip(fields, map(int, values[3:])))
    if names:
        flags = values[3 + len(fields):]
        counts["net_exists"] = dict(zip(names, (flag == "1" for flag in flags)))
    if values[:3] != (cellview.lib, cellview.cell, cellview.view):
        return result(VerifyStatus.FAILED, "cellview_mismatch", counts)
    if names and counts["net_exists"] != expected["net_exists"]:
        return result(VerifyStatus.FAILED, "net_mismatch", counts)
    if counts != expected:
        return result(VerifyStatus.FAILED, "count_mismatch", counts)
    return result(VerifyStatus.PASSED, counts=counts)
