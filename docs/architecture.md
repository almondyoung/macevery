# MacEvery Architecture

MacEvery is split into a Rust search core and a native macOS GUI.

```text
MacEvery.app
  Contents/MacOS/MacEveryApp   SwiftUI/AppKit GUI
  Contents/MacOS/macevery      Rust CLI/search/watch/service core

~/.local/share/macevery/index.sqlite
```

## Core Principles

- Search reads the local index, never live-scans the disk.
- Full rebuilds are explicit; incremental updates are handled by the macOS
  FSEvents watcher.
- The GUI is a presentation layer and process supervisor, not the search engine.
- SQLite is used for correctness and durability first; in-memory posting lists
  can be layered on top later without changing the user-facing commands.
- Raw `path` and `basename` values preserve exact filesystem bytes for OS open/reveal,
  while `path_lower`, `basename_lower`, `ext_lower`, query/filter tokens, exclude
  rules, and FSEvents path comparisons normalize canonical NFC/NFD spellings.

## Search Flow

1. The GUI starts `macevery serve` on `127.0.0.1:17649`.
2. The service loads a packed snapshot for Fastest and Balanced. Low Memory
   shares one read-only SQLite connection and opens temporary readers on
   contention. A temporary reader must verify the loaded database identity and
   revision. Auto selects a backend using the row count and memory budget.
3. After 40 ms without a new edit, the GUI calls `/search?q=...&limit=...`.
   The service allows two searches and 64 HTTP connections by default. Busy
   searches wait up to 25 ms outside the snapshot lock. Replies up to 256 KiB
   release their search slot before socket I/O. Larger replies retain the slot
   to bound the number of large buffers.
4. On a new file revision the service refreshes the selected backend before
   searching. A replaced database must finish search-key migration first.
5. Rust ranks candidates using deterministic rules:
   basename exact, basename prefix, basename substring, case-insensitive glob,
   and path substring. Fuzzy matching is opt-in with `~query` or `--fuzzy`.
6. The GUI accepts only the current search generation and identifies rows by
   the original UTF-8 path bytes. A new search immediately clears the selection.

Each 64-slot packed group has a live bitmap, 16 bitmaps for the first two
lowered basename bytes and 64 hashed bitmap columns for three-byte substrings
of the lowered path and basename. Updates publish together with the records.
Missing required substrings exclude rows. Collisions still go through normal
ranking. A plain single term can finish after the prefix pass only when the
worst retained score is strictly below 250. Missing literal bytes never rule
out a fuzzy subsequence on their own.

SQLite prefix and literal searches collect up to 16,384 IDs in a read snapshot
and fetch them in row order. A larger match set switches to a table scan with
the same predicate before emitting any rows. No result limit is applied here.
For SQLite, a continuous journal of up to 4,096 same-ID updates with no
replacement victims proves that the previous row count is still valid.
`sqlite_updates` advances the stamp while searches keep reading SQLite.
Other changes trigger a recount and Auto reevaluates the backend.

Packed refreshes read one pinned snapshot, deduplicate IDs and fetch their
final values before publishing once. The service allows 16,384 events, 8,192
distinct IDs and 32 MiB of text, with a cooperative one-second read budget.
Larger retained windows report `journal_catchup`. A history gap can use a
bounded snapshot comparison. An exceeded budget or unsafe delta falls back
to a full reload. The read budget does not bound the full reload or apply time.

The CLI `macevery search` path remains available and is used as a GUI fallback.

## Watch Flow

Rebuilds capture the FSEvents ID before the scan. Rows, settings and the
replay boundary commit together. Partial scans store zero to request a full
recovery at the next watch startup. Scan and watch share protected exclusions.

1. `macevery watch` reads indexed roots and excludes from SQLite.
2. A CoreServices `FSEventStream` watches those roots with file-level events.
3. Events are batched for a short interval and de-duplicated by path.
4. The worker groups up to 128 existing leaf paths per transaction. Directories,
   missing paths and failed batches use per-path recovery. Pending retries
   block checkpoint advancement.
5. Removed paths delete the exact path and child path prefix.
6. Dropped, must-scan, or root-changed events trigger a roots rescan.
7. The GUI starts the watcher automatically once status reports indexed roots.

## Future Hardening

- In-memory trigram/posting-list index loaded on launch.
- Full Disk Access onboarding and permission diagnostics.
- External volume and network volume policy.
- Local database encryption or file protection.
- Signed and notarized release packaging.
