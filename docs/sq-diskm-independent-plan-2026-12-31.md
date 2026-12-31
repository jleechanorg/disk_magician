# Disk Magician • implementation plan within 1,000 production lines

**Goal** • Deliver the smallest independent runtime that can admit work, measure storage, recover qualified units and verify the result. Keep every active production language and script inside one 1,000-line ceiling.

**Architecture** • Reuse the small inventory on main. Build one launcher and one recovery transaction. Use existing host schedulers and standard tools. Let the agent resolve ambiguity. No forwarding, new command catalog, hidden production scripts or archive imports.

**Status** • Revised December 31, 2026. The [design](sq-diskm-independent-design-2026-12-31.md) governs. This replaces the [earlier plan](https://github.com/jleechanorg/disk_magician/blob/4f95b7fea1a475e5d85c2624c85ee276248aff96/docs/sq-diskm-independent-plan-2026-12-31.md). Its historical reviews and the experimental branch do not approve the new release.

## Budget before implementation

Start from the small mainline, not the oversized rewrite branch. At 4f95b7fea the checker convention yields 256 Rust lines and 111 deployment script lines. That leaves 633 lines before replacing the compatibility shim. The old binary dependency disqualifies that baseline from deployment as the independent runtime.

1. List the functions actually needed by producer launches, Scratch leases, worktree creation, private evidence recovery and host jobs. Check both hosts and the shared instructions. Map each real caller to a retained or migrated operation. Remove unused compatibility commands. No previous-generation binary may execute during installation, normal use, error handling or rollback.
2. Allocate 220 lines for CLI and inventory, 300 for admission and supervision, 300 for recovery and removal, 100 for scheduling and receipts, and 80 for installation and adapters. Rebalance within 1,000. Count the whole tree after each change. Keep the secondary 250-line net non-Rust limit.
3. If a required capability cannot fit, cut optional work and simplify. If it still cannot fit safely, leave that capability explicitly unsupported and report which consumer cannot migrate. Never inflate the budget, substitute a test stub, compress unreadable code or switch over an affected host.

## TDD plan check

For each behavior step, add the named test, run it to demonstrate the specific failure, implement the minimum change, rerun the test and regressions, inspect the staged diff and commit. Run each command from the repo root. Use isolated CI for first builds with no legacy binary or archive available. Use only an admitted independent release for subsequent managed local builds. Keep disposable fixtures on the assigned storage. Missing facilities, skipped tests, compiler errors and refused launches do not count as behavioral evidence.

| Step and source | Red case | Green proof |
|---|---|---|
| E0 • AGENTS.md, .github/scripts/check_loc_budget.js and .github/workflows/loc-budget.yml | A 1,001-line mixed program or weakened policy passes the old gate. | Run `node .github/scripts/test_loc_budget.js` and `node .github/scripts/check_loc_budget.js BASE HEAD` with actual commit IDs. Exactly 1,000 passes, 1,001 fails. Verify scripts alone can fail, policy drift fails and non-Rust growth of 251 fails. Repeat on a rewrite branch. Run the same checker with `--release` to reject known predecessor references. |
| E1 • rust/src/main.rs and scripts/deploy_native.sh | A clean installation requires an old executable or state. | Add `scripts/tests/independent-install.sh` and run `bash scripts/tests/independent-install.sh`. Verify both aliases and required consumers, zero legacy stub calls, signed packages, safe revert and exactly one scheduled job per trigger. |
| E2–E3 • rust/src/run.rs | Two jobs spend the same allowance, or a surviving child loses its claim. | Add `rust/tests/admission.rs`. Run `cargo test --locked --manifest-path rust/Cargo.toml --test admission`. Verify the last-capacity race, mount failures, parent identity, live descendants and CPU and memory limits using actual competing processes. |
| E6 / M9 • rust/src/run.rs | A fast writer exceeds the reserve before a poll or fails without a receipt. | Add and run `bash scripts/tests/reserve-boundary.sh`. Use the actual reserve and combined output locations from E6. Separate a measured soft limit from proven physical enforcement. |
| E4 / M7 • rust/src/inventory.rs and rust/src/maintenance.rs | Unknown paths disappear or sustained low idle prevents cleanup. | Extend `rust/tests/inventory.rs` and run `cargo test --locked --manifest-path rust/Cargo.toml --test inventory`. Add and run `bash scripts/tests/scheduled-cycle.sh`. Verify actual coverage, no duplicate walk, resumed progress, useful throughput and completed routine recovery without a model. |
| E5 / M8 • rust/src/recovery.rs | A forged receipt or late write permits unsafe removal. | Add `rust/tests/recovery.rs`. Run `cargo test --locked --manifest-path rust/Cargo.toml --test recovery`. Test every destructive entry point through the same transaction. Require real object readback, an unchanged successful case, preserved late writes, no false credits and safe restart. |

Use platform-native capabilities first. Prove E5 and E6 feasibility on representative storage before investing in more commands. Keep the 10 GiB reserve, four-hour floor, backup window and explicit protections independent of line pressure. Run the full Rust suite, formatting and lint on both platforms before release.

## Review and cutover

TDD: N/A for documentation and review records. Verify the command list against real callers and the size breakdown against tracked blobs. Link the launch, recovery and installation journeys in docs/USER_STORIES.md when implemented. Record the actual host capability matrix, excluded features and proof gaps. Recheck scope, CI, the exact diff and two independent approvals before a normal fast-forward. Keep deployment separate from document publication. Do not replace either installed cleaner until the independent release has passed the applicable host checks.
