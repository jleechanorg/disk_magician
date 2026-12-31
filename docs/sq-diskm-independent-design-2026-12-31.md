# Disk Magician independent runtime • design and acceptance specification

December 31, 2026 • Proposed behavior for macOS and Linux. This consolidates the independent runtime and resource admission decisions. It supersedes the earlier migration option that forwarded commands to a previous installation. The code baseline is c44d290024790d212d5d57921603e28bcb292f1e. This document grants no deletion or deployment authority.

## Expected Evidence (/es)

Retain the exact build revision, binary digests, OS, fixture inputs, recorded process identities and executable paths, stdout, stderr, status, before/after state and independent observations for each case. Use isolated authorized fixtures and private receipts. Never publish private paths, contents or credentials. These are proof requirements, not reported results.

| ID | Outcome | What would prove or disprove it |
|---|---|---|
| E1 | Independent install and upgrade | On each clean host with no previous state, install the verified release, run both aliases and every supported command. Repeat with recording failure stubs at old paths and hostile PATH entries. Trace process execution, build inputs, linked resources, helpers, timer targets, failed upgrade and rollback. Any old call, archive dependency or missing required function fails. |
| E2 | Capacity cannot be spent twice | Record the exact admission examples below, ledger generations and actual child markers. Race two 26 GiB requests against 26 GiB available. Exactly one starts. Repeat across backing pools, missing mounts, nested workers, stale measurements and restart. |
| E3 | CPU and memory are shared | Record time-separated idle counters, OS memory pressure, commitments, worker limits and observed child concurrency. Replay 9.99%, 10%, 24.99%, 25%, critical memory, constrained cgroups, missing probes and simultaneous launches. Confirm actual enforcement with competing processes. |
| E4 | Maintenance does less work | Count walks, opens, bytes read and hashed, CPU seconds, elapsed time and effective child priorities on a release build. Two compatible clients use one walk. Changed roots invalidate reuse. Contention delays optional work while foreground work and critical alerts continue. |
| E5 | Recovery precedes removal | Capture whole membership, latest meaningful change, verified GitHub refs or private object generations, exact authority, final checks, absence, canonical log and independent df samples. Inject content replacement, rename, nested changes, unreadable members, disconnection, stale proof and crashes. No stale or unverified removal. |
| E6 | Autonomous behavior is observable | On both hosts show scheduled release identity, exactly one trigger, measured inventory, agent decision or explicit gap, receipt, free-space change and remaining deficit. Repeat without the agent and separately without the network. Require routine progress under M7. Admission works offline. A successful timer alone never proves cleanup. |

## Operator journeys and terminal mock

**An agent launches a test suite.** It requests one budget for all workers and retries. It sees a concrete allowance or a refusal before any worker starts. It can continue lightweight work or measure and admit a portable job on a peer. Host-only work stays local. On restart the agent can inspect its private receipt and surviving reservation. A denied launch never silently retries or changes output location.

**An operator asks what can be reclaimed.** The agent measures the requested mounts, including unfamiliar directories and standalone repositories. The operator can inspect the unit boundary, evidence, proposed preservation route, uncertainty and reason for each hold. The agent resolves missing backups and continues independent units. The operator can correct the classification or mark KEEP. A plan is never authority.

**A returning maintainer upgrades the host.** Both command names, Scratch consumers and scheduled workflows must operate on a machine with no old binary. A failed first activation leaves affected jobs inactive with a repair instruction. A failed later activation restores only a verified independent version.

### M1 • CLI and stored-state fixture

All paths and IDs here are synthetic. Each line of JSON is a full stderr record followed by LF. Stdout is empty. Store exactly the emitted lines in the corresponding private per-request receipt. Logical active state is a map keyed by generated run ID. The fixture fixes IDs and times. No HTTP or graphical interface is involved.

Input A, with run ID r1, registered mount /scratch, generation 7, normal memory and no CPU contention:

```text
diskm run --repo /repo --purpose proof --kind build --budget-bytes 28991029248 -- /usr/bin/true
```

Observed fixture input for the limiting disk in bytes is 68719476736 free, 10737418240 reserve, and an existing 42949672960 commitment with 12884901888 physical bytes already consumed. Before and after A the active map is exactly:

```json
{"r0":{"generation":7,"pool":"p","budget":42949672960,"consumed":12884901888,"workers":1,"memory":0,"class":"build","owner":"41@800"}}
```

Expected stderr A, exit 75, no worker or output tree, r1 receipt previously absent:

```json
{"event":"deferred","id":"r1","resource":"disk","pool":"p","requested":28991029248,"free":68719476736,"reserve":10737418240,"committed":30064771072,"available":27917287424,"shortfall":1073741824,"workers":0}
```

Input B, independent run r2 on the same initial state:

```text
diskm run --repo /repo --purpose proof --kind build --budget-bytes 27917287424 -- /usr/bin/true
```

Expected stderr B, exit 0, r2 receipt previously absent:

```json
{"event":"admitted","id":"r2","root":"/scratch/runs/r2","budget":27917287424,"workers":1}
{"event":"finished","id":"r2","child_status":0,"peak":0,"reason":null}
```

During B add exactly this entry to the map, then return to the previous map after the owned group exits. The empty finished output directory remains under normal retention.

```json
{"r2":{"generation":7,"pool":"p","budget":27917287424,"consumed":0,"workers":1,"memory":0,"class":"build","owner":"42@801"}}
```

For other refusals use the same event, ID, resource and workers fields with the corresponding native measurement, commitments and limit. A failed probe reports which measurement is missing. A spawned child has a terminal record even if its own exit status is 75. An output overrun records output_budget_exceeded and exits 74. Propagate normal child status.

### M2 • Agent boundary fixture

The agent receives measured facts, no credentials or executable text. This is a complete example of the semantic input and a valid response. No active reservation, backup, hold or deletion state changes from this exchange. The private review record goes from absent to the input and response pair below.

```json
{"input":{"host":"h","generation":7,"path":"/scratch/runs/demo","device":4,"inode":93,"age_seconds":14400,"allocated_bytes":8192,"git_marker":"repository_directory","coverage":"complete","holds":[],"backup":"missing"},"response":{"unit":"/scratch/runs/demo","kind":"repository","reason":"Standalone Git root includes its build","action":"prepare_github","uncertain":[]}}
```

Explanations may vary. The agent can ask for more evidence, preserve a unit, or propose a route. Missing or invalid decisions leave that unit unresolved. Validate the response against the measured identity and current authority. Never interpret names, contents or responses as commands. A missing backup is actionable work. Show unresolved units to the operator and accept correction or a fresh inspection.

## Design

### Admission and supervision • E2–E3

The global policy requires diskm run for resource-intensive work. Keep existing build and evidence arguments and environment variables. The host owns a single reservation transaction. Bind each request to the actual mounted volumes, user, process start identity and output lease. Use measured CPU idle over an interval, native pressure on Mac and available memory, pressure stalls and effective cgroup limits on Linux. Before committing under the host lock, recheck identities, sample generation and concurrent promises. Refresh changed samples outside the lock. Never hold the lock over an external call, traversal, backup or worker lifetime.

For each physical or quota constraint subtract the 10 GiB reserve and unconsumed commitments from measured free space, floored at zero. Charge the entire outstanding ceiling if the allocation measurement is unreliable. Account for APFS sharing once and Linux loop and backing limits separately. Admit at equality against the smallest applicable capacity. Distinguish the 200 GiB cleanup goal from the admission reserve.

Use declared workload intent, never command-name matching. Existing unclassified builds consume a heavy slot and one worker by default. Treat unclassified builds as possible tests under contention. Below 10% idle start no heavy work. From 10% to below 25% allow two heavy jobs total and one test suite at most. At or above 25% bound new parallelism by whole idle logical cores. In all cases subtract promised but not yet reflected work. When idle permits a single heavy lane under the intermediate rule, allow one worker even on a small host. Never exceed logical cores. Record requested and granted worker counts. The supervisor shares the parent allowance with descendants and configures compatible worker pools. Verify actual consumption separately from requested concurrency. A tool ignoring its allowance must be reported and cannot be credited as enforced.

Critical memory pressure or insufficient available bytes after outstanding memory commitments defers heavy work. Compare requested peak to remaining headroom for declared memory budgets. Unspecified memory is pressure-controlled with no invented byte reservation. Incomplete essential measurements defer affected launches. Publish all claims atomically before spawning or none. A nested invocation shares its parent's allocation. A parent cannot release reservations while live writers survive. On restart reconcile PID plus start time, group and output identity. Release only remaining promises. Handle spawn failure and budget overrun without signaling unrelated processes or deleting output.

### Maintenance and recovery • E4–E6

Launch operational helpers only from verified release builds. Run optional maintenance at reduced CPU and I/O priority, report OS limitations and verify the effective settings. Defer expensive optional work such as trend reporting when idle falls below 25%, memory is under pressure or the backing pool is busy. Reconsider on the normal trigger. The essential M7 slice continues. Never suppress critical warnings, interrupted transaction recovery or admission accounting.

Share one in-progress traversal per backing pool for compatible scope, options and mount generation. Serialize incompatible full walks on that pool. Independent pools can proceed. Cancel a shared walk only when no consumers remain. Record partial coverage and invalidations. Reuse a completed observation only while continuity is known. Invalidate after writes, remounts, missed events or uncertainty. Inventory includes every requested root, standalone clones, linked worktrees, all real directories at least 100 MiB, symlink leaves, large files, incomplete paths and measured growth outside registered roots. Never add overlapping roots, hard links or shared extents as independent gains.

Rust executes established whole-unit rules and recovery actions. Only ambiguous units go to the model in bounded batches with explicit continuation. Prefer larger independently recoverable allocations among qualified units. A nested build belongs to its worktree, a capture to its build and independent loose files use their own timestamps. Investigate directory changes and changed Git refs separately from metadata-only writes. Four hours since newest meaningful change is the ordinary floor. For nonempty units from four through 48 hours inclusive verify private recovery before removal. Beyond 48 hours only disposable material can expire directly. Preserve GitHub coverage of unpushed, ignored source, LFS, submodules and refs. Keep needed media and evidence privately for seven days from upload. Keep protected stores, explicit KEEP, manual override authority and independent history retention intact. Owner sign-off and low disk space never change the age calculation.

Stream the digest during recovery. Reuse proof only within the transaction for the same device, inode, size, high-resolution timestamps, manifest and verified remote version. Re-enumerate membership, identity, open writers, authorization, protections and age before commit. Independently verify final integrity. Rehash unless content stability is proven through a reliable immutable snapshot or equivalent guarantee. Recheck actual staged identity after the last external operation. If a change, uncertain membership or concurrent writer prevents a safe commit, restore without overwriting a replacement and refresh proof. Persist intent before staging and reconcile interrupted operations idempotently. A successful removal needs one canonical log entry, independent absence proof and measured free-space change. Concurrent producers can mask real removals.

The scheduler invokes the same new executable, with one owner per trigger. Without a model finish routine cleanup. Without a network continue local actions with valid proof and report just the affected gaps. Never guess a deletion. Scope private records to the operator. Keep existing retention and evidence rules.

### Installation and cutover • E1

Build the first signed release in isolated CI from current source without archive or a prior launcher. Verify an authenticated release manifest, digest, architecture and platform identity before installation. Reject a checksum supplied solely by the downloaded artifact. Provision verified mount configuration and create new private state on first install. Use an absolute release path to admit subsequent builds. Remove DISKM_HOST_OPERATIONS and all receipt-selected executables. Both names address the same build. Unknown commands exit 2. Migrate callers of run, Scratch lifecycle, volume checks, evidence handoff, worktree operations, recovery, retention, state, alerts, logs and timers before retiring each previous path. Never reactivate a legacy service.

Inventory existing jobs and writers directly. Fence new legacy launches, let existing writers drain and preserve their work. Stage and verify new aliases and job definitions before switching. Reconcile crash points from a durable cutover journal. On failure restore only a verified independent generation or leave affected jobs inactive with a clear repair instruction. Verify effective binary identity and exactly one loaded job per intended trigger on both hosts.

## Assumptions and Recommended Defaults

- Keep one native executor and one agent skill. A shell-only replacement cannot safely arbitrate concurrent promises. A compatibility shim fails the independent-install requirement.
- Preserve the current command interface and measure active code honestly. Roughly 1,000 lines is a simplification target, never a reason to drop safety or hide a dependency.
- Use the existing authorized agent and no new paid service. A small-model replay is useful evidence of capability, not a reliability guarantee.
- The terminal is the only new user surface. M1 and M2 are exact examples, not production captures. No GUI or HTTP endpoint is proposed.

## Reproducible exit checks and failure fixtures

Run these exact commands from the repository root in the authorized fixture environment. These are required new acceptance targets. Missing harnesses, missing or skipped cases, unreadable traces and zero selected tests mean unverified. Each command must return 0 with all listed cases actually exercised. Any contrary observation fails that criterion even on exit 0. The implementation plan owns construction of the harnesses. All evidence must identify the tested revision and host.

| ID | Required command | Binary predicate and independent anchor |
|---|---|---|
| E1 | `bash scripts/tests/independent-install.sh` | Platform administrator compares package manifest, OS execution trace and loaded definitions. Both platforms must satisfy every E1 scenario including M6, zero legacy invocations and no missing consumers. |
| E2 | `cargo test --locked --manifest-path rust/Cargo.toml --test admission --test supervision` and `bash scripts/tests/reserve-boundary.sh` | Require every M9 physical limit and failed-probe result. Independent process observer counts exactly one winner held at a barrier until the other decision, one losing exit 75 and no loser marker. No leaked or double charges after failure. Replayed active ID gets no second grant. Match M1 exactly. |
| E3 | `cargo test --locked --manifest-path rust/Cargo.toml --test resources` | Compare raw OS counter deltas and actual simultaneous worker markers against M3 and all E3 boundaries. No launch on critical pressure or oversubscribed reservation. |
| E4 | `cargo test --locked --manifest-path rust/Cargo.toml --test inventory --test maintenance` and `bash scripts/tests/scheduled-cycle.sh` | Require every M7 case including cursor progress under sustained contention. The same pinned scheduled run may satisfy E4 and E6 if it contains all observations for both. An independent OS observer verifies the M4 traversal count and priorities. Release benchmark counters must show no duplicate unchanged intermediate pass. |
| E5 | `cargo test --locked --manifest-path rust/Cargo.toml --test review --test recovery` | Require every M8 case, both protected live-descriptor, mapping, alias and interruption tests and deliberately unavailable protection. For the latter prove the pending or restored inode preserves acknowledged writes with no credited removal or deletion entry. Failure of either branch fails E5. Compare private object readback, directory identities and log with M2, M5, M5a and all E5 faults. No wrong identity removed, no overwritten replacement and exactly one log entry per completed removal. |
| E6 | `bash scripts/tests/scheduled-cycle.sh` | A second operator correlates OS trigger IDs, executed paths and receipts on both platforms. Require every M7 offline-progress result, one run per trigger, M5 failure records and M6 generation consistency. Online controlled recovery must match its fixture log and actual free-space observations. |

### M3 • Worker allowance

Use `--intent heavy|test|scan|maintenance`, `--workers N` and `--memory-bytes N` as optional positive requests where numeric. Sample two monotonic CPU counters one second apart. At 25% or higher use floor(logical cores × idle fraction), less unobserved worker claims. Below 25% but at least 10% use the smaller of remaining heavy slots and available whole cores, allowing one core on a small idle host before subtracting promised work. Apply the suite limit independently. Mac critical means native critical pressure. Linux critical means a cgroup OOM event in the interval or exhausted effective headroom. Include memory PSI deltas in the receipt and defer optional maintenance during full stalls. Unsupported probes are explicit gaps.

With eight logical CPUs at exactly 25% idle and no commitments, run this isolated producer, once in each mode. Both requests start from an empty ledger and finish with an empty ledger. M1 receipt semantics apply, with requested_workers=4, workers=2 and the recorded enforcement result. The producer prints the exact single line shown for each mode to stdout, with LF. Supervisor records go to stderr. The empty stdout in M1 applies only to its true command. At exactly 10% idle the one-suite limit applies.

```text
diskm run --repo /repo --purpose workers --kind build --budget-bytes 1048576 --intent test --workers 4 --memory-bytes 1048576 -- /fixtures/producer compatible
{"allowance":2,"peak_workers":2,"nested_extra_grants":0}
diskm run --repo /repo --purpose workers --kind build --budget-bytes 1048576 --intent test --workers 4 --memory-bytes 1048576 -- /fixtures/producer ignores-limit
{"allowance":2,"peak_workers":3,"nested_extra_grants":0}
```

Expose DISKM_WORKERS=2 and configure supported pools including CARGO_BUILD_JOBS. The fixture holds concurrent CPU workers behind a barrier including one nested worker. A separate process-tree trace measures peak concurrent workers. The compatible case reports observed_within_limit. The ignoring fixture is a negative control and must report exceeded, never enforced. Arbitrary programs receive an allowance, not a promised OS hard cap. If concurrency cannot be observed record unknown. A second test request at 20% while one suite is active returns 75 with this stderr and identical receipt, no ledger change or child:

```json
{"event":"deferred","id":"r3","resource":"test_slots","idle_percent":20,"committed":1,"limit":1,"workers":0}
```

### M4 • Sharing and cost

Match on host, mount identity and generation, backing device, normalized root, options, access scope and coverage. Join a containing walk only if it covers the subtree with equivalent accounting. In a fixture with three directories and no mutations, block the first reader after opening the root. Start the second client before releasing the barrier. Both receive the same generation and complete rows. Count successful directory-enumeration opens by all workers using an independent operating-system trace. Require one per directory and three total. A changed generation starts another walk. A different scope or principal must never receive private rows from the first scan. Count bytes read for digesting by transaction phase. For an unchanged file require at most one preparation read plus independent final verification. An invalidation permits new reads and requires renewed proof.

### M5 • Failure and recovery records

Use M2's input for an ambiguous mixed repository with unresolved recovery scope. Replace response in turn with null, an object containing only action=delete, or its otherwise valid value after inode changes to 94 or authority is withdrawn. Reject unknown actions, missing mandatory fields, identity or generation mismatch, missing authority and boundaries inconsistent with measured scope. The scheduler emits one private terminal record per fixture below. The first two also cover a missing agent and a malformed answer. For the fifth fixture only remote recovery is offline. In each case the record is initially absent, the unit remains local, and backup, hold and deletion state remains unchanged. Continue unrelated work.

```json
{"unit":"/scratch/runs/demo","result":"unresolved","reason":"agent_unavailable"}
{"unit":"/scratch/runs/demo","result":"unresolved","reason":"invalid_response"}
{"unit":"/scratch/runs/demo","result":"unresolved","reason":"identity_changed"}
{"unit":"/scratch/runs/demo","result":"unresolved","reason":"authority_changed"}
{"unit":"/scratch/runs/demo","result":"unresolved","reason":"recovery_offline"}
```

For removal persist and sync a unique transaction ID, original parent and entry identities, protected same-volume staging name, manifest digest and recovery generation before rename. Use anchored no-follow operations and no-replace rename. Sync affected parents. Confirm staged identity before proceeding. Recheck membership, identity and final integrity at the staged boundary. Serialize the cleaner’s own transaction. Do not require owner release, producer exit or a cooperative writer lock for eligibility or staging. Apply M8 before irreversible removal. An observed content change invalidates the measurement and requires a fresh age and recovery check. If identity or integrity cannot be verified, report that specific gap. Before a durable commit decision a crash restores the unchanged staged entry only to a vacant original location with the same parent. If occupied, retain the staged entry and record a conflict. Never touch the replacement. After a durable commit decision finish only the identified staged unit, never a newly created original entry. Reconcile an interruption during removal from the journal and remaining manifest, hold unexpected members, and deduplicate the durable deletion log by transaction ID before marking complete. Inject faults at each transition, including after logging and before completion.

### M5a • Successful scheduled recovery

This no-writer example proves only the nominal transaction on a supported barrier. E5 and E6 require the separate live-writer M8 proof on the same platform as well. Pending or restored results are required for unsupported cases but never count as successful physical recovery. Use a synthetic isolated mount and an existing, authorized controlled trigger. Repeat independently on real test hosts with measured values and actual private readback. The input and private transaction record before the deterministic run are:

```json
{"trigger":"t7","tx":"tx7","pool":"p","path":"/scratch/media/a.bin","parent_inode":80,"device":4,"inode":93,"kind":"independent_evidence","age_seconds":14400,"size":3,"allocated_bytes":4096,"content_hex":"616263","holds":[],"writers":[],"authorized":true,"coverage":"complete"}
{"journal":[],"log":[],"remote":[],"original":"4:93","stage":null,"free_bytes":1073741824}
```

Rust selects private evidence recovery for this known unit. The executor uploads create-only, verifies a seven-day retention policy and reads back generation 19 byte for byte. A separate observer must read exactly 61 62 63 hex from that generation. The complete expected terminal record and resulting logical state follow. The log array models the single canonical entry independent of its on-disk encoding.

```json
{"trigger":"t7","tx":"tx7","result":"removed","path":"/scratch/media/a.bin","allocated_bytes":4096,"free_before":1073741824,"free_after":1073745920,"net_bytes":4096}
{"journal":["tx7:verified","tx7:intent","tx7:staged","tx7:commit","tx7:removed","tx7:logged","tx7:complete"],"log":[{"tx":"tx7","path":"/scratch/media/a.bin","identity":"4:93","allocated_bytes":4096,"generation":19}],"remote":[{"key":"tx7/a.bin","generation":19,"retention_days":7,"content_hex":"616263"}],"original":null,"stage":null,"free_bytes":1073745920}
```

At intent the original exists and staging is vacant. At staged and commit only the protected staging entry identifies 4:93. After removed neither entry exists. Require independent no-follow lookups returning ENOENT at both locations, one exact log match and no second removal or log entry on replay. For the deterministic fixture the observer reads the two specified free-byte counters. On real hosts capture the actual object generation, allocated blocks, independent df -kP observations and other writers. Require reported net to equal the measured delta, never a predetermined physical gain. Missing log, restore evidence after a failed check, or independent observation fails the corresponding proof.

### M6 • Operator revert

An authorized operator selects a release digest via `scripts/deploy_native.sh --revert DIGEST` using a known verified independent installer. Revalidate the signed manifest, independent-generation provenance, architecture, installed hash, matching job definitions and state-schema compatibility. Reject incompatible state before altering service registration. Preserve user data and the append-only ledger. In a separate upgrade fixture with independent generations A then B, selecting A changes both aliases and job definitions from B to A while retaining receipts. Never select a legacy generation. Journal the desired generation before disabling triggers. Drain current writers, stage one coherent set and switch under an activation lock. Reconcile interrupted activation to a single verified compatible generation before enabling any trigger. Inject crashes after disabling, staging, switching and re-enabling. Confirm one enabled definition per intended trigger, no duplicate execution, actual process paths and matching release digests via launchctl or systemctl and the deployment receipt.

## December 31 feedback • required before replacing either cleaner

M7–M9 extend E2, E4, E5 and E6. Each check below must pass on both platforms. An admission, a path rename and a successful timer exit do not establish physical reclamation.

### M7 • Progress without a model at sustained low idle

Rust executes ordinary rules under standing authority for units whose trusted declaration or verified classification still matches the current identity, whole-unit boundary, contents and recovery route. Check ancestry, protections and age every time. A suffix, directory name or model label is insufficient. Only ambiguity needs AI. Missing or contradictory membership, nested repositories or unexpected evidence trigger investigation rather than a guess. Without a network continue local work, including reproducible builds beyond the backup window and units with adequate, verifiable recovery already available.

Use one low-priority maintenance worker per host. Run an essential light slice at each trigger even below 10% idle. It never starts a heavy job or a competing full traversal. Under contention defer optional reports, not the slice. Stop starting items after 128 entries, 16 MiB of reads or two seconds of elapsed time, whichever comes first. These are initial scheduling defaults, not age gates or promises about blocking syscalls. Checkpoint a rotating directory frontier, file offset, digest progress, generation and transaction identity. Resume verified chunks only while inputs remain valid. Keep recovery-critical work consistent. Reserve the next available slice fairly for earlier blocked work. Use the largest proven units first without continually restarting discovery. Essential work needs no agent, network or full machine scan.

Run `bash scripts/tests/scheduled-cycle.sh` with agent and network disabled, 5% idle, 257 small entries and a known whole disposable build aged 49 hours at the end, a fresh build and one ambiguous unit. With available I/O, stable generation, a fixed fixture clock and no byte limit reached, expect persisted positions 128, 256 and 257 across three triggers. Restart between triggers. Verify one worker, zero provider calls, one completed removal with log and absence proof, fresh retained and ambiguous unresolved. Separately inject slow I/O, a large file spanning slices, busy pools and generation changes. Require forward progress when available, selective invalidation and no stale purge. Use a supported barrier for the success fixture.

### M8 • Existing descriptors and late writes

A final stat, a hash, a rename, polling and advisory locks cannot exclude late writes. Distinguish reversible retirement from physical removal. Stage into the protected same-volume area under the existing journal. An idle handle never prevents qualification or backup. Never claim freed space or emit a removal entry merely for staging.

Require a platform-proven protected commit interval covering every member, hard-link aliases, writable mappings, directory changes and already-open descriptors from final revalidation through irreversible removal. For a managed filesystem, mediate writes at the filesystem boundary, drain in-flight changes and reject mutations to the retiring generation during that interval. Verify the actual staged bytes and membership against the recovery generation under that protection. A dirty generation cancels commit and forces remeasurement and recovery. An immutable backup snapshot alone cannot protect the live source.

If the host cannot establish protection, retain the recoverable inode in journaled retired_pending state or restore without overwriting a replacement. Record the specific missing capability and revisit it independently of owner acknowledgment. No physical purge without demonstrable protection. Never freeze a shared system volume. On interrupted commit, reacquire protection and verify remaining identities before continuing. A new change during an interruption stays recoverable. No host can claim this capability from advisory locks or a fixture that omits live writes.

Run `cargo test --locked --manifest-path rust/Cargo.toml --test recovery`. Open a writable descriptor before rename. First leave it idle. Under a working barrier require successful removal without owner permission. Then synchronize a child to issue an equal-length write after the final check but before unlink. Repeat through a mapping, hard link and after restart. Independent readback must show either a rejected write with correct recovery and removal, or a successful write preserved with no stale removal record. With unsupported protection require an explicit pending or restored result, zero credited removal and a recoverable path. Any lost acknowledged write fails E5.

### M9 • Physical runway for fast writers

A reservation accounts for promises. Sampling alone cannot bound allocations. Before launching managed writers, establish an enforceable aggregate allocation boundary such as a verified per-run quota or bounded volume. Charge workers, retries, auxiliary output, evidence and filesystem overhead together. Verify backing capacity and actual output placement. Apparent sparse image size does not reserve physical space. If hard enforcement is unavailable, return a specific unsupported result for work requiring that guarantee. Never silently substitute polling. Do not claim control over unrelated writers.

A failed capacity or usage probe must emit measurement_failed immediately. Stop affected grants, retain the full unverified commitment, contain only the owned group, keep the kernel limit in place and reconcile before releasing or resuming. A final measurement failure cannot report success. Surface storage-limit failures even when a child ignores the write error.

Run `bash scripts/tests/reserve-boundary.sh` on an isolated real backing filesystem with 11 GiB usable after overhead and no outside writers. Keep the actual 10 GiB reserve. Launch a child and grandchild with one 1 GiB budget, attempting 2 GiB of non-sparse writes faster than the next poll. Verify aggregate limit, filesystem denial and at least 10 GiB minimum physical headroom through allocator or quota counters plus before, during and after free-space measurements. A periodic sample alone is insufficient. Expect exit 74 and no unrelated signals. On a reset fixture request 1 GiB plus one byte and require exit 75 with no child. Inject failed probes before spawn, mid-write and during final accounting. Require visible failure, containment, no false success or double grant. Repeat with constrained backing under a quota view. Missing facilities are an explicit unverified capability, never a pass.

### Scope

Prioritize these four outcomes over optional diagnostics and historical aliases. Remove unnecessary functionality after checking and migrating real consumers. Record what was retired. Favor native primitives and one clear transaction path over compressing safety-critical code to fit a line target.

## Implementation Preconditions

Use authorized clean test hosts, signed packages and isolated recovery fixtures. Live service replacement, cleanup and provider access require their own applicable authority. Missing access leaves that proof unverified. It does not authorize any fallback to the old executable.

https://gist.github.com/jleechan2015/7ef16edbdeea87847a6126a396f24a5d
