# Battler asset-cache review and isolated recovery

This is a report and recovery-proof tool, not a cleaner. The existing
`~/project_worldai_2d/.git/worldai-assets` KEEP remains absolute. These commands
never release, delete, rename or modify the live store, its bare repository,
index files, LFS storage, setup lock, holds or schedules. No remote transfer is
performed. Use disposable fixtures for this assignment.

## What a report knows

Run on the owning host with explicitly authorized, disjoint physical roots that
cover every relevant repository mount, standalone checkout, linked worktree,
Scratch and CI checkout. A Git registration alone is not discovery.

```sh
diskm asset-cache-report CACHE GAME_REPO CONSUMER_EVIDENCE_JSON EVIDENCE_HOLDS_JSON SCAN_ROOT ...
```

The report records all cache directories named by full 40-character pins, and
pins seen even if their version directory is missing. It observes the real Git
worktree list, checked-out commit and working-tree lock for every discovered
Battler checkout, local and fetched main pins, tracked `.worldai-assets` and
ignored `.assets/<pin>` links, dangling or disagreeing pointers, edit-checkout
HEADs and the current `WORLDAI_ASSET_EDIT` override. It does not follow arbitrary
directory symlinks during discovery. Missing roots, non-UTF8/unreadable entries,
mount boundaries, invalid locks and unresolved links produce explicit gaps.
Scan every separate mount; a report cannot prove that omitted roots were scanned. The recheck binds exact canonical root paths and device/inode identities, canonical game root, holds and external evidence source path and parent directory identity from the original report. Fresh evidence content is read again; omitting a root, changing input source, or discovering unknown cache markers holds the result.

The external evidence file is a fresh operator-supplied input, not authority.
Use one timestamp from the actual check, and list all exact pins from current CI
jobs, designated rollback checkpoints and any additional open-use observation.
No secret/token/URL is needed. If an external check is incomplete, set
`complete:false`; never enter an empty list as proof without checking.

```json
{
  "schema": "asset-consumer-evidence/v1",
  "checked_at_unix_seconds": 1798750000,
  "ci": {"complete": false, "pins": []},
  "rollback": {"complete": false, "pins": []},
  "open_use": {"complete": false, "pins": []}
}
```

A bounded local `lsof` probe of the cache supplies independent open-path
observations, and the canonical setup lock is probed before and after
discovery. An unreadable/unavailable/truncated probe is incomplete. The cold
setup lock does **not** serialize warm-path link creation: this is one reason a
future live release needs additional coordination, not just a successful scan.

Existing `evidence-holds.json` is read as a path-to-reason map; ancestors and
descendants protect the whole version. No manual or automatic hold is edited.
The canonical inventory walker measures apparent and allocated bytes with
hardlink deduplication. Per-version observed shared hardlink bytes are lower
bounds, and the combined version total deduplicates known hardlinks. APFS clone
extents are not measured by inode/block counts; macOS candidates remain held.
Never infer reclaimable space from these totals. Content age is based on the
newest regular-file modification, including the immutable publication marker.
Four-hour floor, unsealed/writable/unsafe versions, missing setup sidecars,
partial stage directories, setup activity, open references and every gap hold
the version. A partial report prints JSON and exits nonzero.

## Prove exact restoration without touching the source

Use a verified private Git/LFS mirror already available locally. A Git commit
that resolves is not proof that all LFS content exists. If the private LFS
objects live outside the default `GIT_DIR/lfs/objects`, the effective local `lfs.storage` is resolved. An explicit verified object root may be used in an isolated fixture. Default, configured and explicit storage paths are protected after canonicalizing existing ancestor links; a destination must not overlap any of them in either direction. The Git command is explicitly offline (no lazy fetch or allowed transport protocols, no replacement refs), and a missing object is a failure, not a hydration request.
This command never fetches, uploads, or changes the source or mirror.

```sh
diskm asset-cache-restore-check CACHE PIN PRIVATE_GIT_DIR EMPTY_DEST [PRIVATE_LFS_OBJECT_ROOT]
```

The destination must be an existing empty, separate owner-controlled directory
outside the cache and mirror. The proof checks exact commit identity, complete
Git tree paths and executable modes, every ordinary Git blob hash and size,
every canonical LFS pointer and SHA-256/size at the actual object path, and
byte-for-byte source/restored equality. Extra or missing paths, unsupported
entries, missing/corrupt payloads and destination collisions fail. A failed
partial reconstruction is retained for inspection; no cleanup is implied.
A successful proof contains exact path/mode/hash/size records, but its local
mirror does not establish remote durability (`durable_private_remote_verified:
false`). Durable private Git/LFS storage and verified readback remain required
before a separately authorized future live operation. Seven-day evidence
storage is not suitable for persistent asset versions.

## Recheck the decision, still without release

```sh
diskm asset-cache-recheck CACHE GAME_REPO CONSUMER_EVIDENCE_JSON EVIDENCE_HOLDS_JSON PRIOR_REPORT_JSON PIN PRIVATE_GIT_DIR EMPTY_DEST SCAN_ROOT ...
```

This re-reads the local sources, compares prior version identity and every hold,
reconstructs the candidate in a fresh isolated destination, and scans again.
A new pin, changed identity, setup, sharing, KEEP, age or missing coverage blocks
the decision. Existing absence is reported without restoring or acting again.
The only success state that discusses archival is
`restored_fixture_candidate`. It describes a restorable isolated fixture, not
permission to reclaim live data. All receipts have `live_release_allowed:false`.
There is no new deletion actuator. If a future live version is approved, an
existing canonical cleaner must support the exact whole-unit operation and its
logging. No supported operation for this explicitly protected shared store has
been established here.

## Isolated fixtures

```sh
cargo test --locked --manifest-path rust/Cargo.toml --test asset_cache
cargo test --locked --manifest-path rust/Cargo.toml whole_version_decision_rechecks_every_hold_and_never_releases_live_store
cargo test --locked --manifest-path rust/Cargo.toml
```

Fixtures require Git, Git LFS, lsof and a writable disposable temp root. They
create no real assets or remote refs. They cover missing links and disconnected
checkouts, registered/main/CI/rollback/open pins and KEEP, exact Git/LFS restore, missing promisor object/replacement ref refusal, configured and aliased LFS destination overlap, narrowed-root CLI recheck,
missing/corrupt payload and extra path rejection, and fresh decision rejection
for a new pin, actual setup lock, staging partial, incomplete coverage, hardlink,
KEEP, recent data and open file. The isolated Linux fixture moves its generated
whole version to its own archive path and verifies the second decision is
idempotent. On macOS the fixture explicitly proves an unmeasured clone extent
holds the version, rather than claiming exclusive blocks. Native host results
must be recorded separately; source fixtures do not establish live coverage.
