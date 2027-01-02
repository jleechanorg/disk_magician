# Exact-Directory Retirement Receipt Contract (`exact-directory-v1`)

Status: Active contract for `DISK-EXACT-1443` and lossless `bc236-1409` interoperability (branch `verify/exact-1443-integrated`, base `048712bcc695855d4bd266839b4fc65aa9ca2564`).

## Scope

Exact-directory retirement targets **existing verified multi-part private backups** only. Single-artifact disposable builds continue to use the existing build-claim path. Any directory that is neither a declared disposable single-artifact build nor a valid `exact-directory-v1` entry is **unsupported and preserved untouched**.

All checks fail closed when required proof, identity, open-writer visibility, real GCS readback, or immutable write protection cannot be demonstrated on the host filesystem.

## Root Selection

Passed via `diskm cleanup --root <ROOT> --manifest <PATH>`:

- `<SCRATCH>/runs-v2`: allowed for both single-artifact builds and `exact-directory-v1`; must be canonical and private (`0700`, owned by the current UID).
- `<SCRATCH>/runs/20270101/<repo>` (or any canonical Scratch subdirectory strictly below `<SCRATCH>` and outside `<SCRATCH>/.diskm-retired`, on the same device and owned by the current UID): allowed when `--manifest` uses `schema: "exact-directory-v1"`.

## Manifest Schema

```json
{
  "schema": "exact-directory-v1",
  "entries": {
    "<unit_dir_name>": {
      "source": "/canonical/path/to/runs/20270101/<repo>/<unit_dir_name>",
      "identity": [66306, 123456, 16877, 4096, 1735680000000000000, 1735680000000000000, 2, 1000],
      "min_age_secs": 14400,
      "members": 2,
      "parts": [
        {
          "source": "/canonical/path/to/runs/20270101/<repo>/<unit_dir_name>",
          "proof": {
            "uri": "gs://private-backup-bucket/diskm/unit/part-0.tar.zst#1735700000000000",
            "size": 512,
            "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "members": 2
          },
          "members": {
            "sub": {
              "type": "5",
              "mode": 493,
              "stat": [66306, 123457, 16877, 4096, 1735680000000000000, 1735680000000000000, 2, 1000],
              "link": ""
            },
            "sub/a.bin": {
              "type": "0",
              "mode": 420,
              "stat": [66306, 123458, 33188, 1024, 1735680000000000000, 1735680000000000000, 1, 1000],
              "link": "",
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
- `entries.<unit_dir_name>.identity`: either:
  - 2-tuple `[dev, ino]` matching `lstat(source)`, OR
  - 8-tuple `[dev, ino, mode, len, mtime_ns, ctime_ns, nlink, uid]` matching `lstat(source)` (after staging rename, `ctime_ns` on the moved root directory itself may advance because `..` changes; all other 7 fields and all member 8-tuples remain strictly verified).
- `entries.<unit_dir_name>.min_age_secs`: optional integer (or null), MUST be `>= 14400` (4 hours).
- `entries.<unit_dir_name>.members`: optional integer; when present, MUST equal the total unique member count across all parts.
- `entries.<unit_dir_name>.archives`: optional array; when present, MUST equal the ordered array of `parts[*].proof`.
- `parts`: non-empty array of part objects. Every part's `source` MUST equal the entry `source`. Relative paths across parts MUST be disjoint.
- `proof`:
  - `uri`: `gs://<bucket>/<object>#<generation>` with non-empty private bucket name (rejects `wa-test-evidence`, invalid chars) and numeric generation `> 0`.
  - `size`: integer byte size `>= 0` equal to the **compressed GCS archive object size** (verified against both `gcloud storage objects describe` metadata when present and the streamed byte count returned by `gcloud storage cat`).
  - `sha256`: 64-character lowercase hexadecimal SHA-256 of the **GCS object bytes** (verified via real readback through `gcloud storage cat <uri>`).
  - `members`: either an integer matching `members.len()` (lossless `bc236-1409` format) or an array of relative paths matching the unique keys of `members`.
- `members`: object keyed by relative path (non-empty, no leading `/`, no `.` or `..` components, no NUL). A single entry must not mix tar-code and named formats:
  - **Tar-code (`bc236-1409`) format**:
    - `type`: `"0"` (file), `"5"` (dir), or `"2"` (symlink).
    - `mode`: POSIX permission bits `st_mode & 0o7777`.
    - `stat`: 8-tuple `[dev, ino, mode, len, mtime_ns, ctime_ns, nlink, uid]`.
    - `link`: `""` for `"0"`/`"5"`; exact `read_link` target string for `"2"`.
    - `sha256`: 64-hex SHA-256 for `"0"`; omitted or `null` for `"5"`/`"2"`.
  - **Named format**:
    - `type`: `"file"`, `"dir"`, or `"symlink"`.
    - `mode`: full POSIX `st_mode`.
    - `stat`: 4-tuple `[dev, ino, len, mtime_unix_secs]`.
    - `link`: `null` for `"file"`/`"dir"`; exact `read_link` target string for `"symlink"`.
    - `sha256`: 64-hex SHA-256 for `"file"`; omitted or `null` for `"dir"`/`"symlink"`.

## Required Verification Gates

1. **Completeness**: All parts are present, disjoint, and their union matches the exact live recursive directory walk (no missing, extra, or unreadable entries).
2. **Identity**: Directory `source` is canonical, non-symlink, matches pinned `[dev, ino]` or 8-tuple stat, and every member matches `type`, `mode`, `stat`, `link`, and `sha256`.
3. **Recoverability (real GCS readback)**: Every part has a valid private `gs://` URI with positive generation, 64-hex `sha256`, matching compressed `proof.size`, and matching `proof.members`. Before staging, `diskm` verifies private bucket retention (`publicAccessPrevention == "enforced"`, `uniformBucketLevelAccess.enabled == true`, locked retention `>= 604800`s), object generation and size via `gcloud storage objects describe`, and full pinned-generation bytes/SHA-256 via `gcloud storage cat <uri>`.
4. **Dependencies**: Rejects mount boundaries (`dev != root_dev`), multi-link regular files (`nlink > 1`), special files (FIFO/socket/device), and `.git` markers.
5. **Age**: Directory and all member mtimes satisfy `elapsed >= min_age_secs` (minimum 14,400 seconds).
6. **Holds**: Rejects any unit overlapping an ancestor or descendant key in `evidence-holds.json`, checked under `evidence-holds.lock`.
7. **Open writers**: On Linux, scans `/proc/*/fd` and `/proc/*/cwd` for references inside the target or staged directory; fails closed if `/proc` is unavailable or any reference matches.
8. **Canonical locks**: Acquires non-blocking `traversal.lock` and blocking `evidence-holds.lock` through staging and commit.
9. **Write protection (fail closed)**: On Linux requires `FS_IOC_MEASURE_VERITY` (`sealed()`) on every regular file; if unavailable (e.g., overlayfs, tmpfs, non-verity ext4, macOS), fails closed and preserves the unit untouched.
10. **Safe staging**: Moves the unit atomically with `renameat_with(..., RenameFlags::NOREPLACE)` into a private `0700` staging directory on the same device.
11. **Interruption, replacement, and late writes through commit**: Records durable `pending.json` (`intent` -> `committing`), re-verifies identity, full member tree walk, hashes, open writers, and write protection after staging and immediately before removal. Any mismatch aborts without deletion.
12. **Durable canonical deletion log (exactly once)**: Derives a collision-free transaction ID for `exact-directory-v1` units binding `(canonical_path, dev, ino)` (`<name_prefix>-<sha256(path \0 dev \0 ino)[..16]>`, prefix capped at 48 chars so `tx-<id>` stays well under 255 bytes), appends a single tab-delimited record ending in `\ttx=<id>` to `DISK_MAGICIAN_DELETION_LOG`, calls `sync_all()`, and deduplicates on `tx=<id>` by scanning the entire log file from start.

## Receipt Output

Each retired unit writes `tx-<id>` in the cleanup state directory and emits a JSON receipt row containing:
- `id`, `unit`, `staged`, `identity`, `recovery` (array of part proofs for exact-directory units), `before`, `after`, `state: "removed"`.
- Slice report includes `result` (`completed` or `partial`), `entries_this_slice`, `entries_total`, `workers: 1`, `held`, `reasons`, `retired`, `pending_recovery`, `physical_deletion`, and `credited_bytes: 0`.
