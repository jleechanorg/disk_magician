# Mac & Linux 100 GiB Reclaim & Disk Ledger Notes (2026-12-28)

Date: 2026-12-28 (17:35–18:01 PST / 2026-12-29T01:35–02:01Z)
Scope: Read-only cross-host attribution on Mac (`jeffreys-macbook-pro`) and Linux (`jeff-ubuntu`) plus verified completion of the sole operator-approved Scratch release (`PID 71845`). No additional targets deleted.

## 1. Verified Release Reconciliation (`PID 71845`, Mac)

- **Target:** `/Volumes/diskm-scratch/runs/20261227/battler-graphics/four-sprite-pilot-78340-1798337376600775000`
- **Receipt:** `~/.disk_magician_state/receipts/scratch_sweep/18f59590b47e6df8-71845-18f595cc94932740.json` (`outcome=success`, `clean=true`, `duration=257.16s`, `2026-12-29T01:34:34Z` → `01:38:52Z`, `recovery_receipt=70e01a0c11784e4481391681a2e44da6aa68533a`).
- **Bytes reconciled:**
  - Unit scan: `109,593,841,664 B` (`102.07 GiB` across `647,232` files)
  - Allocated removed (receipt & canonical log `~/Library/Logs/disk-magician-deletions.log`): `111,633,268,736 B` (`103.97 GiB` / `109,016,864 KiB`, token `71845-1798508122959698000`)
  - Scratch volume used before → after: `183,636,770,816 B` → `76,705,505,280 B` (`freed_bytes=106,931,265,536 B` / `99.59 GiB`)
  - `df -kP . /Volumes/diskm-scratch` free: `23,861,816 KiB` → `129,236,792 KiB` (**`+105,374,976 KiB` / `+100.49 GiB`** net container `disk3` free gain).
- **Operational invariant verified:** Moving a directory into `/Volumes/diskm-scratch/.diskm-expired/<pid>-<ts>` does not prove deletion. The `.intent` file transitions `staged` → `deleting`; completion requires verifying PID exit, empty `.diskm-expired/`, terminal receipt JSON, canonical deletion-log row, target absence, and `df -kP`.

## 2. Per-Host Disk Ledger Locations & Staleness Finding

- **Mac state repo / ledger:** `~/.disk_magician_backup/reclaim/known-reclaim-dirs.md` (NOT `~/.disk_magician_state`).
  - `diskm reclaim-ledger --read-existing --state-dir ~/.disk_magician_backup` reads it.
  - Current status: **stale since `2026-12-17 22:34 UTC`** (full-disk sections B1/B2 stale since `2026-10-20`, `published_age_hours=1400`).
- **Linux state repo / ledger:** `~/.local/state/disk-magician/reclaim/known-reclaim-dirs.md`.
  - Current status: **stale since `2026-12-17 22:34 UTC`** (`status=stale reason=frontier_report_stale`).
- Both hosts' ledgers stopped regenerating on `2026-12-17`; the installed native `diskm` CLI currently exposes `diskm reclaim-ledger --read-existing [--state-dir DIR]` only.

## 3. Cross-Host 100 GiB Reclaim Inventory (Read-Only, Unmodified)

### Mac (`disk3`: `123.09 GiB` free; Data `698.13 GiB` @ `86%`; Scratch `71.53 GiB` @ `37%`)
- **Immediately `diskm`-eligible (`/private/tmp`, `8.56 GiB`):**
  - `/private/tmp/diskm-temp-vis13193r2-64752-1798490719140937000.d` (`6.98 GiB`, `22,087` files)
  - `/private/tmp/diskm-temp-visualseat-91791-1798487372340844000.d` (`1.57 GiB`, `3,211` files)
- **Zero-loss compaction / shutdown proof simulators / clean worktrees (`~37–39 GiB`):**
  - `~/projects/worldarchitect.ai/.git`: `14.45 GiB` (`11,379` packfiles = `12.52 GiB` + `88,208` loose objects = `1.93 GiB`, vs `2.62 GiB` on Linux) → `~10–12 GiB` via safe `git gc --prune=now`.
  - `~/Library/Developer/CoreSimulator/Devices`: `12.52 GiB` across 4 shutdown proof simulators (`ios-watchdog-1817`, `WorldAI-Staging-44fc53e7-Proof`, `WorldAI-Staging-44fc53e7-iPad-Proof`, `fe1371-shots`).
  - `48` clean `diskm worktree-archive` dry-run candidates (`~/.worktrees/`): `14.55 GiB` (requires per-worktree active-owner & remote-push verification).
- **Major held / owner-approval buckets:**
  - `~/project_worldai_2d/.git/worldai-assets/`: `50.99 GiB` across 12 full per-SHA checkouts (`3` SHAs = `12.59 GiB` currently unreferenced by any `.worldai-assets` symlink; remaining `9` duplicate identical files). Held by `manual: Jeffrey via 252`.
  - `~/.worktrees/project_worldai_2d`: `42` worktrees = `35.11 GiB` (`battler-main` `6.67 GiB` incl. `2.18 GiB` `.godot`, etc.).
  - Held Scratch runs: `/Volumes/diskm-scratch/spell-mods` (`17.96 GiB`), `runs/20261227/painted-map/painted-map-swarm-28449-1798362058477914000` (`10.70 GiB`), `runs/20261228/verify-p067-1459-1228` (`9.60 GiB`).
  - `~/.cache/{lw402.Tjbs18,er13200.mcji4f}`: `7.89 GiB` (`<4h` old at observation time).
  - `~/.disk_magician_state/receipts/`: `7.74 GiB` (`receipts/scratch_sweep` `5.65 GiB`, `receipts/disk22-20261216` `1.40 GiB`).
- **Do-not-chase / non-targets:**
  - `/private/var/folders/j0/byd1z6px50v88lf679bgt0h00000gn/X/com.google.Chrome.code_sign_clone` (`74.93 GiB` `du`, `51` dirs) = phantom APFS clones (`nlink=52` matching Chrome `159.0.8154.113`); see [2026-12-28-code-sign-clone-growth-and-caches.md](2026-12-28-code-sign-clone-growth-and-caches.md).
  - Protected session/conversation stores: `~/.claude/projects` (`84.09 GiB`, `<30d`), `~/.gemini/antigravity-cli/conversations` (`29.14 GiB`), `~/.codex/sessions` (`19.63 GiB`, `<30d`) + `*.sqlite*` (`5.2 GiB`).

### Linux (`jeff-ubuntu`, `/dev/nvme0n1p5`: `118.74 GiB` free @ `86%`; `scratch.ext4`: `168.10 GiB` with `discard`)
- **Held `~/Scratch` runs (`166.43 GiB` total; `127.53 GiB` `>4h`; returns to `/` via `discard`):**
  - `runs/20261227/four-sprite-pilot-1226/four-sprite-pilot-3372903-1798337378817812650`: `33.12 GiB` (`kept:protected-data`)
  - `runs/20261228/coord-terrain-capture-1227/terrain-stair-gameplay-*` (`7` runs): `38.04 GiB` (`kept:pr-evidence`)
  - `runs/20261227/painted-map/painted-map-swarm-2580813-1798361983360593655`: `8.49 GiB` (`kept:private-backup-required`)
  - `instinct-battler-dec24-1615`: `7.53 GiB` (`kept:protected-data`)
  - `runs/20261227/project_worldai_2d/realgame-mf-1354318-1798372145807942368`: `5.88 GiB` (`kept:pr-evidence`)
- **Massive worktree & asset duplication outside Scratch:**
  - `~/.worktrees/project_worldai_2d`: **`154` worktrees = `93.50 GiB`** (`worldai_2d/isobattler` duplicated at `4.15–6.11 GiB` per top worktree).
  - `~/project_worldai_2d/.git/worldai-assets/`: `~53.5 GiB` (`12` SHA checkouts + `repository.git`; `2` SHAs = `8.34 GiB` currently unreferenced).
  - `~/.worktrees/critic-*` (`~15` Dec 20–24 dirs): `~8.5 GiB`.
  - `~/.cache/{bg-perf-100x-test,battler-r10-20261225T0452Z}`: `7.67 GiB`; legacy `~/projects/{worktree_*,orch_*,arcanum-*}`: `~10–14 GiB`.
- **Preserved / excluded:** `~/backups/four-sprite-134-20261228T1657-78340-ydqzqy5` (`9.20 GiB`).

## 4. Coverage Gaps
- Partial timeouts (`rc=124`) or root permission stops (`rc=1`): Linux `/var/lib/{docker,containerd}`, `/var/*`; Mac `/opt`, `/Library`, `/usr`, `/private/var/{folders,db,containers}` root subtrees; broad `diskm` deadline-bounded previews (top units individually re-verified with `timed_out=false`).
