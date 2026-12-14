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

VCLI streams the local file once, hashing the bytes as it writes a private
snapshot. On a miss it uploads the snapshot,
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
files follow the existing remote temporary directory lifecycle. Failed
uploads and verification errors trigger best-effort cleanup of the current
staging file and its empty directory. A lost connection can prevent cleanup.

To opt in to retention, run this on the trusted remote host during an
idle maintenance window. This example removes only regular SHA-256 blobs
more than 30 days old by publication time, even if recently reused. Preview
the matches first by omitting `-delete`. GNU find does not follow symlinks
by default.

```sh
find "$HOME/.vcli-skill-cache-v1" -maxdepth 1 -regextype posix-extended \
  -type f -regex '.*/[0-9a-f]{64}' -mmin +43200 -print -delete
```

On cache errors check the remote tools, permissions and disk space.
An incomplete or missing receipt is an error. Inspect execution state
before manually repeating any load with side effects.
