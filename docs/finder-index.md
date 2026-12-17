# Exact SKILL Finder lookups

On Unix, the first `vcli skill info NAME` or `vcli skill find NAME --mode exact`
call builds a local index for the resolved .fnd directory. This also applies to
an existing local copy of a remote Finder database. A cold lookup parses the
full directory. A warm hit reads the index and parses only candidate files.
It compares the actual name before returning a signature. A miss uses the index
record count for the source total and a fuzzy search for suggestions.

The index lives in `finder-index-v1` under the VCLI cache directory, outside
the remote documentation mirror. Removing that directory forces a rebuild.
Each source directory gets one file. A 32-byte SHA-256 checksum covers a
32-byte manifest digest plus 12-byte records. Each record contains the first
eight bytes of SHA-256 of a function name and the little-endian 32-bit file
ordinal. Signatures, descriptions and function names are not stored as text.

The manifest covers discovery order, paths, device and inode, lengths, and
modification and change timestamps. A metadata change invalidates the index.
This assumes coherent filesystem metadata. Filesystems with delayed metadata
updates may delay discovery of additional duplicate definitions. The selected
entries are always read from source. Invalid cache files are rebuilt through a
temporary file and atomic rename. Cache write failures leave lookups usable.
Non-Unix platforms use the ordinary full scan.

## Reproduce

Build both revisions with the same toolchain and release options, then run

```sh
python3 scripts/bench_finder.py /path/to/base/vcli /path/to/candidate/vcli
```

The fixture generates 100 files with 500 entries each. It checks output
equality across 30 alternating pairs per query and reports medians and p95
including CLI startup. First-call times are single observations and depend on
filesystem cache state. Use production documentation on the target workstation
to estimate real savings.

To isolate index reuse on Unix, pass just one release binary.

```sh
python3 scripts/bench_finder.py target/release/vcli
```

Both modes use independent cache roots. With one binary, the first column
includes rebuilding and writing the index on every call. The second reuses
the index created during setup. The script checks index creation and verifies
that the warm file retains its identity and modification time. It removes
the first index outside the timer. This measures reuse versus rebuilding,
not speedup over an older release. OS filesystem caches remain warm.

## Non-exact searches

Fuzzy, prefix, suffix and regex searches scan one source file at a time.
They keep at most the requested number of results after each record,
ordered by name and then discovery order. Once the result set is full,
a name that sorts at or after the last retained name cannot improve it.
Equal names retain the original order even at the limit.

On Unix, searches with a limit up to 1024 reuse a list of source file
ordinals in `finder-search-v1`. A cold search scans all files. A warm
search reparses only files that supplied the first K entries and applies
the same filter and sort. An unchanged empty result needs no source reads.
The same coherent metadata assumption as the exact index applies.

The cache has 256 slots shared across directories. Each slot contains a
SHA-256 checksum, a digest covering the manifest, mode, limit, description
flag and query, then up to 1024 four-byte file ordinals in discovery order.
Slot collisions evict the old key. Invalid entries trigger a rescan.
Deleting this directory clears the cache. No source text is stored.

The two-binary benchmark also compares broad and rare matches with a
ten-result limit. The description query matches only description text.

Use `python3 scripts/bench_finder.py --fresh BASE CANDIDATE` to measure
each timed lookup with a new cache root, including initial index writes.
Without this option, one setup pair per query precedes the timed pairs.
The operating system may cache the fixture files in either mode.
