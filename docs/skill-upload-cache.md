# Reusing SSH uploads for SKILL loads

On a trusted Linux host with a private home directory and GNU coreutils,
enable caching for a single invocation with

```sh
VB_SKILL_UPLOAD_CACHE=1 vcli skill load ./my_tool.il
```

Set the variable on the machine running VCLI. Unset is the default.
The setting affects SSH-backed SKILL loads in this process, including RPC.
Local loads are unchanged. The remote shell must provide sh, sha256sum,
stat, mktemp, cp and mv with GNU options.

VCLI snapshots and hashes the local file. On a miss it uploads the snapshot,
checks its SHA-256 on the host, and atomically publishes a copy. On a hit
the host copies the blob into a new private staging directory, preserving
the effective filename and suffix, then verifies that copy. A damaged blob
requires a fresh upload. Each successful invocation still evaluates load
once. Only the upload is reused. A changed file needs a complete transfer.

Cold requests add a verification round trip. Measure repeated loads of
large stable files before enabling this for a project. Each distinct file
content persists as plaintext in the remote account's
`$HOME/.vcli-skill-cache-v1` directory (mode 0700) until removed. There is
no automatic eviction. Keep caching off for confidential files or shared
accounts. Remove that dedicated cache only while loads are idle. Staging
files follow the existing remote temporary directory lifecycle.

On cache errors check the remote tools, permissions and disk space.
An incomplete or missing receipt is an error. Inspect execution state
before manually repeating any load with side effects.
