# Cross-Host Reclaim Inventory — Mac & Linux (`2026-12-28`)

Recorded `2026-12-28 8:31 PM PST` (`2026-12-29T04:31Z`) across `jeffreys-macbook-pro` (macOS) and `jeff-ubuntu` (Linux).
Mirrored into each host's per-host disk-ledger state repo:
- Mac: `~/.disk_magician_backup/reclaim/reclaim-audit-2026-12-28.md` (`jleechanorg/disk_backup`)
- Linux: `~/.local/state/disk-magician/reclaim/reclaim-audit-2026-12-28.md` (`jleechanorg/disk-magician-state-jeff-ubuntu`)

## Baseline Free Space Before This Pass (`8:12 PM PST`)

| Host | Mount | Used | Free | Capacity |
| --- | --- | ---: | ---: | ---: |
| Mac | `/System/Volumes/Data` | `691.53 GiB` | `98.59 GiB` | `88%` |
| Mac | `/Volumes/diskm-scratch` | `99.63 GiB` | `98.59 GiB` | `51%` |
| Linux (`jeff-ubuntu`) | `/` (`/dev/nvme0n1p5`) | `718.75 GiB` | `128.59 GiB` | `85%` |
| Linux (`jeff-ubuntu`) | `/home/jleechan/Scratch` (`/dev/loop19`) | `150.22 GiB` | `45.56 GiB` | `77%` |

## 1. Completed Reclaims Today (`2026-12-28`)

- **Mac `PID 71845` (`four-sprite-pilot-*`):** `+100.49 GiB` net `df` (`99.59 GiB` freed receipt `18f59590b47e6df8-71845-18f595cc94932740.json`).
- **Mac `/private/tmp` expired sweep:** `+8.57 GiB` (`vis13193r2`, `visualseat`).
- **Mac 3 merged-PR Shutdown iOS proof simulators (`xcrun simctl delete`):** `-7.74 GiB` `du` / `+6.41 GiB` net `df` (`fe1371-shots`, `WorldAI-Staging-44fc53e7-Proof`, `WorldAI-Staging-44fc53e7-iPad-Proof`).
- **Mac canonical caches (`npm`, `brew`, `pip3`):** `+1.43 GiB` net `df` (`uv` skipped while in use; `tmutil listlocalsnapshots` = 0).
- **Linux 25 non-battler completed Scratch builds (`diskm scratch-sweep --release-build "DELETION APPROVED" --clean`):** `2.044 GiB` removed (`+1.81 GiB` net `df`).
- **Linux Battle Coord self-cleanup (`7:42 PM PST`):** `~47 GiB` freed on `/home/jleechan/Scratch` (88 evidence files archived to `gs://wa-test-evidence/agent-evidence-7d/worldai_2d/` first).
- **Linux canonical caches (`npm`, `uv`, `pip3`, `pre-commit`):** `~4.6 GiB` removed (`+6.09 GiB` net `df` on `/`).

## 2. Battle Coord Verified Clearances (`surface:1000510340`, `7:51 PM PST`, `~106+ GiB`)

Cleared under operator `DELETION APPROVED` + Battle Coord (`surface:1000510340`) verification against `~/.local/state/mairon-orch/dispatches/disk-to-battle-coord-20261228.md`.
*Note: Installed `diskm` currently lacks native subcommands for these paths (`home-godot-cache` only matches `~/scratch/wyrm-*/.godot/imported`, and Linux `diskm` lacks `--release-evidence`), so automated execution awaits either `diskm` support or direct operator execution.*

| Host | Path | Est. GiB | Verdict & Exact Scope |
| --- | --- | ---: | --- |
| Linux | `/home/jleechan/.worktrees/project_worldai_2d/*/worldai_2d/isobattler/.godot` (19 idle worktrees) | `~55.00` | **CLEAR** — strictly KEEP 4 active specialist worktrees: `battler-ui-queue`, `painted-map`, `spell-mods-rebased`, `foe-scale` |
| Linux | `/home/jleechan/Scratch/instinct-battler-dec24-1615` (`9.13G`) + `instinct-battler-nextsteps-1224` (`2.19G`) | `11.32` | **CLEAR** — SIGTERM 2 orphan Dec 24 PPID=1 `Xvfb` procs (`1511823 :132`, `1540999 :134`) first; `diskm` currently holds as `protected-data` |
| Linux | `/home/jleechan/.worktrees/{critic-hd2d-ro-*,critic-uxclone-*,ro-critic-r5-*,critic-*-20261220}` | `~8.50` | **CLEAR** — 8d-old Dec 20 non-git dirs, zero owners |
| Linux | `/home/jleechan/project_worldai_2d/.git/worldai-assets/{a070b26c9510fa1affe03e900716dc2956bd9596,ce5f30d1201e1fdfb8408a8d05a45867d1502e47}` | `8.34` | **CLEAR** — independently verified `lock_refs=0, symlinks=0`; **KEEP `7fea532dd9ad676a55a436c1ba0378063fdc6546`** (`lock_refs=2`) |
| Linux | `/home/jleechan/Scratch/runs/20261227/project_worldai_2d/realgame-mf-1354318-1798372145807942368` | `5.88` | **CLEAR** — `completed`, exited, `4f0026db` on `origin/main`; blocked on Linux `diskm` missing `--release-evidence` |
| Linux | `/home/jleechan/.cache/battler-r10-20261225T0452Z` | `2.21` | **CLEAR** — 3.9d rebuildable cache |
| Linux | `/home/jleechan/.worktrees/worldai_2d/lr-fr-overflow` | `1.05` | **CLEAR** — 13.1d, remote `[gone]`, broken alternate; verify zero unpushed commits before removal |
| Mac | `/Users/jleechan/project_worldai_2d/.git/worldai-assets/{7fea532dd9ad676a55a436c1ba0378063fdc6546,a070b26c9510fa1affe03e900716dc2956bd9596,ce5f30d1201e1fdfb8408a8d05a45867d1502e47}` | `12.60` | **CLEAR** — independently verified `lock_refs=0, symlinks=0` |
| Mac | `/Users/jleechan/Downloads/{IsoCore-Adult-Preview-77fa2d19,IsoRPG-R1-40e70f01,IsoRPG-R1-4a7a5943}` | `1.58` | **CLEAR** — **KEEP** `painted-maps-review` (3 live cmux browser tabs) and `battler-sprites-review-2026-12-27` |

## 3. Eligible Canonical Cleanups & Remaining Candidates

### Eligible Zero-Loss Canonical Operations
- **Mac `git -C /Users/jleechan/projects/worldarchitect.ai gc --prune=now`:** `.git` is `14.45 GiB` (`11,379` fragmented packfiles + `1.93 GiB` loose objects; no `maintenance.lock` / `gc.pid`); expected `~10–12 GiB` reclaim when CPU idle `>= 25%`.
- **Mac `git -C /Users/jleechan/roadmap gc --prune=now`:** `.git/objects` is `7.01 GiB` vs `4.39 GiB` total on Linux.
- **Mac `rustup toolchain uninstall 1.85.0-aarch64-apple-darwin` (`0.41 GiB`):** verified zero `rust-toolchain*` pins (`1.89.0` and `1.101.0` ARE pinned by `codex-rs` and `genesis-init` — keep those).

### Operator-Decision / Sudo / Battle-Coord-Pending Candidates
- **Mac:** `/Library/Developer/CoreSimulator/Caches` (`6.56 GiB`, sudo/simctl), `~/Library/Developer/CoreSimulator/Devices/BFDAEFF8-...` (`ios-watchdog-1817`, `4.78 GiB`), `~/.disk_magician_state/receipts/` (`7.74 GiB`), `~/Library/Caches/Aside` (`3.15 GiB`, quit Aside first), `~/Library/Caches/{com.cmuxterm.app,instinct-worldai-pr1238-dec18,@granoladesktop-updater}` (`1.73 GiB`), `~/.nvm/versions/node/v22.22.0/lib/node_modules/n8n` (`2.38 GiB`), `~/project_worldai_frontend` (`5.37 GiB`), `~/actions-runner` (`5.15 GiB`), `~/instinct_ios_repro` (`3.23 GiB`), `~/projects/worktree_*` (9 clean HEAD-on-origin checkouts, `3.53 GiB`, currently skipped by `diskm worktree-archive` due to ignored `__pycache__`/`.pytest_cache`).
- **Linux:** `/home/jleechan/.ollama/models` (`8.64 GiB`, Dec 11), `/var/log/syslog.1` (`5.6G`) + `/var/log/journal` (`2.04 GiB`, sudo), `/home/jleechan/Android` (`3.43 GiB`) + `~/.android` (`5.73 GiB`), `~/.cache/ezgha` (`5.16 GiB`), `~/scratch/` (`3.88 GiB`, Dec 1–13 `worldarchitect.ai`), `~/.disk_magician_state/{receipts,sweeps}` (`3.68 GiB`), `~/.config/gcloud/logs` (`2.28 GiB`, >7d CLI logs), `~/agent-sim-lane` (`3.64 GiB`, Nov 24 non-git), `~/R149-linux-2215` (`2.98 GiB`, Dec 16 non-git), `~/project_worldai_frontend` (`2.59 GiB`, Oct 27 non-git), `~/projects/{orch_*,arcanum-*}` (`~5.98 GiB` non-git), disabled Snap revisions (`gnome-46-2404` rev 184, `google-cloud-cli` rev 533, sudo).
- **Linux Battler (NOT yet cleared by Battle Coord):** `/tmp/battler-integrated-7821c5383.fqj1w3hB` (`5.29 GiB`), `/tmp/battler-imports.JCYyLlus` (`4.61 GiB`), `~/.disk_magician_backup/backup/iso19-stage-1425205-1797740728611659535.20261220.tar.zst` (`5.59 GiB`), `~/.cache/bg-perf-100x-test` (`5.46 GiB`), `~/project_worldai_2d/.git/objects` (`27.22 GiB`), 24 completed battler Scratch builds (`1.95 GiB`).

## 4. Protected / Non-Reclaimable (Do Not Chase or Delete)

- **GCS destination split (`2026-12-28 10:14 PM PST`, `phonemsg-01MB06ZPRRWANM9VBY36RND5FY`):**
  - **Unsure if safe to delete:** MUST go to non-expiring `gs://worldarchitecture-ai-disk-recovery-20261217/unsure-archive-20261228/<host>/<label>/` (`public_access_prevention=enforced`, zero lifecycle Delete rule outside `diskm/reviewed-*`). NEVER place unsure files under `agent-evidence-7d/` (7d Delete) or `agent-evidence/` (30d Delete).
  - **Disposable PR evidence only:** `gs://wa-test-evidence/agent-evidence-7d/<repo>/<unique-run>/`.

- **Mac `code_sign_clone` (`74.93 GiB` `du`, 51 Chrome dirs) & Aside (`2.45 GiB`, 2 dirs):** `~0 GiB` real APFS private blocks (`nlink=52`, shared with `/Applications`).
- **Mac `~/projects_reference` (`6.33 GiB`):** listed under `never_delete: ~/projects_reference` in `known-reclaim-dirs.md`.
- **Mac `~/.cache/lw402.Tjbs18` (`4.26 GiB`) & `~/.cache/er13200.mcji4f` (`3.63 GiB`):** PR `#402` and `#13200` evidence bundles — hold until PRs verified merged.
- **Linux `/tmp/jest_rs` (`0.91 GiB`):** `kept:fresh` by `diskm` (live Jest run).
- **Standing protected:** Linux `~/backups/four-sprite-134-20261228T1657-78340-ydqzqy5` (`9.20 GiB`), `four-sprite-pilot-3372903` (`33.12 GiB`, live bash PID), `~/.claude/projects`, `~/.codex/sessions`, `*.sqlite*`, `~/.gemini/antigravity-cli/conversations`, `~/Library/Application Support/{Google,Aside}`, Battle Coord `KEEP` items (`bg-critic`, `lane-test-1120199`, Mac `spell-mods`, Mac `painted-map-swarm`, 4 active `.godot` caches, Linux `worldai-assets/7fea532…`).
