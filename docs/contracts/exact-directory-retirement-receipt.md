# Exact-Directory Retirement Receipt Contract (`exact-directory-v1`)

Status: Active contract for `DISK-EXACT-1443` (branch `verify/exact-1443`, base `048712bcc695855d4bd266839b4fc65aa9ca2564`).

## Scope

Exact-directory retirement targets **existing verified multi-part private backups** only. Single-artifact disposable builds continue to use the existing build-claim path. Any directory that is neither a declared disposable single-artifact build nor a valid `exact-directory-v1` entry is **unsupported and preserved untouched**.

All checks fail closed when required proof, identity, open-writer visibility, or immutable write protection cannot be demonstrated on the host filesystem.

## Manifest Schema

Passed via `diskm cleanup --root <SCRATCH/runs-v2> --manifest <PATH>`:

```json
{
  "schema": "exact-directory-v1",
  "entries": {
    "<unit_dir_name>": {
      "source": "/canonical/path/to/runs-v2/<unit_dir_name>",
      "identity": [66306, 123456],
      "min_age_secs": 14400,
      "parts": [
        {
          "source": "/canonical/path/to/runs-v2/<unit_dir_name>",
          "proof": {
            "uri": "gs://private-backup-bucket/diskm/unit/part-0.tar.zst#1735700000000000",
            "size": 1024,
            "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "members": ["sub", "sub/a.bin"]
          },
          "members": {
            "sub": {
              "type": "dir",
              "mode": 16877,
              "stat": [66306, 123457, 4096, 1735680000],
              "link": null,
              "sha256": null
            },
            "sub/a.bin": {
              "type": "file",
              "mode": 33188,
              "stat": [66306, 123458, 1024, 1735680000],
              "link": null,
              "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            }
          }
        }
      ]
    }
  }
}
```

### Field Requirements

- `schema`: MUST equal `"exact-directory-v1"`.
- `entries.<unit_dir_name>.source`: MUST be a canonical path matching `<root>/<unit_dir_name>` and a real directory (not a symlink).
- `entries.<unit_dir_name>.identity`: `[device, inode]` matching `lstat(source)`.
- `entries.<unit_dir_name>.min_age_secs`: optional integer, MUST be `>= 14400` (4 hours).
- `parts`: non-empty array of part objects. Every part's `source` MUST equal the entry `source`. Relative paths across parts MUST be disjoint.
- `proof`:
  - `uri`: `gs://<bucket>/<object>#<generation>` with non-empty private bucket name (rejects `wa-test-evidence`, invalid chars) and numeric generation `> 0`.
  - `size`: integer byte size `>= 0`; MUST equal the sum of `stat[2]` across regular `"file"` members in that part.
  - `sha256`: 64-character lowercase hexadecimal string.
  - `members`: either an integer matching `members.len()` or an array of relative paths matching the sorted unique keys of `members`.
- `members`: object keyed by relative path (non-empty, no leading `/`, no `.` or `..` components, no NUL):
  - `type`: `"file"`, `"dir"`, or `"symlink"` (anything else is unsupported and fails closed).
  - `mode`: integer POSIX `st_mode` matching live `lstat`.
  - `stat`: `[dev, ino, size, mtime_unix_secs]` matching live `lstat`.
  - `link`: `null` for `file`/`dir`; exact `read_link` target string for `symlink`.
  - `sha256`: 64-character lowercase hex SHA-256 of file contents for `file`; `null` for `dir`/`symlink`.

## Required Verification Gates

1. **Completeness**: All parts are present, disjoint, and their union matches the exact live recursive directory walk (no missing, extra, or unreadable entries).
2. **Identity**: Directory `source` is canonical, non-symlink, matches pinned `[dev, ino]`, and every member matches `type`, `mode`, `stat`, `link`, and `sha256`.
3. **Recoverability**: Every part has a valid private `gs://` URI with positive generation, 64-hex `sha256`, matching `proof.size`, and matching `proof.members`.
4. **Dependencies**: Rejects mount boundaries (`dev != root_dev`), multi-link regular files (`nlink > 1`), special files (FIFO/socket/device), and `.git` markers.
5. **Age**: Directory and all member mtimes satisfy `elapsed >= min_age_secs` (minimum 14,400 seconds).
6. **Holds**: Rejects any unit overlapping an ancestor or descendant key in `evidence-holds.json`, checked under `evidence-holds.lock`.
7. **Open writers**: On Linux, scans `/proc/*/fd` and `/proc/*/cwd` for references inside the target or staged directory; fails closed if `/proc` is unavailable or any reference matches.
8. **Canonical locks**: Acquires non-blocking `traversal.lock` and blocking `evidence-holds.lock` through staging and commit.
9. **Write protection (fail closed)**: On Linux requires `FS_IOC_MEASURE_VERITY` (`sealed()`) on every regular file; if unavailable (e.g., overlayfs, tmpfs, non-verity ext4, macOS), fails closed and preserves the unit untouched.
10. **Safe staging**: Moves the unit atomically with `renameat_with(..., RenameFlags::NOREPLACE)` into a private `0700` staging directory on the same device.
11. **Interruption, replacement, and late writes through commit**: Records durable `pending.json` (`intent` -> `committing`), re-verifies identity, full member tree walk, hashes, open writers, and write protection after staging and immediately before bottom-up removal. Any mismatch aborts without deletion.
12. **Durable canonical deletion log (exactly once)**: Appends a single tab-delimited record ending in `\ttx=<id>` to `DISK_MAGICIAN_DELETION_LOG`, calls `sync_all()`, and deduplicates on `tx=<id>` in the log tail.

## Receipt Output

Each retired unit writes `tx-<id>` in the cleanup state directory and emits a JSON receipt row containing:
- `id`, `unit`, `staged`, `identity`, `recovery` (array of part proofs for exact-directory units), `before`, `after`, `state: "removed"`.
- Slice report includes `result` (`completed` or `partial`), `entries_this_slice`, `entries_total`, `workers: 1`, `held`, `reasons`, `retired`, `pending_recovery`, `physical_deletion`, and `credited_bytes: 0`.
