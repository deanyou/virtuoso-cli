# Upstream optimization matrix — 2026-12-02

This note records which recent changes from
[Arcadia-1/virtuoso-bridge-lite](https://github.com/Arcadia-1/virtuoso-bridge-lite)
are safe to adopt in `virtuoso-cli`. It is a decision record, not a claim that
the Python implementation can be copied into the Rust runtime.

| Upstream | Candidate | Decision | Reason |
|---|---|---|---|
| #301 | CI concurrency/cancel stale PR runs | Adopted in PR | Independent of Virtuoso semantics; preserves main evidence. |
| #295 | Opt-in compact Maestro results | Follow-up PR | Requires a stable VCLI result schema and compatibility tests; default output must remain unchanged. |
| #350 | Paramiko/tar/SFTP hardening | Defer | VCLI Rust SSH and transport layers differ; porting by analogy would be unsafe. |
| #352 | daemon busy/error and X11 helper hardening | Defer by component | Some protections overlap #137/#133; each needs a targeted diff and live/fake regression evidence. |
| #353 | named schematic connectivity | Defer | VCLI schematic API and ownership model must be compared before porting. |

## Rules for future ports

1. Split upstream bundles by subsystem: CI, transport, daemon, X11, Maestro,
   schematic/layout, and parser changes get separate PRs.
2. Preserve VCLI ownership: Python skills orchestrate and verify; Rust owns
   transport, session identity, and atomic X11 actions; SKILL owns Virtuoso
   database semantics.
3. Keep existing output shapes by default. New compact or alternate formats
   require an explicit opt-in flag and round-trip regression tests.
4. A fake or offline test proves protocol behavior only. Live Virtuoso, X11,
   and PDK claims require an isolated Tier-B run.
5. Do not port a bundled upstream PR wholesale when its base commit, runtime,
   or Python version differs from VCLI.

## Current execution order

- PR 1: CI stale-run cancellation (this change).
- PR 2: compact Maestro result contract and tests.
- PR 3+: only after mapping the relevant upstream files and adding a VCLI
  compatibility fixture.

