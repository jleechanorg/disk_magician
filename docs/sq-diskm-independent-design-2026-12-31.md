# Disk Magician • independent runtime within 1,000 production lines

**Revised December 31, 2026.** This replaces the [earlier scope](https://github.com/jleechanorg/disk_magician/blob/4f95b7fea1a475e5d85c2624c85ee276248aff96/docs/sq-diskm-independent-design-2026-12-31.md). It describes a target. No working branch or installed binary is approved by this document.

## Binding decisions

**1,000 total active production LOC is a hard ceiling.** Count all languages, including every installer, script, wrapper, scheduled helper and embedded program. Keep the separate 250-line net non-Rust growth limit. CI must pass both before landing. The 1,001st line requires removing another production line or cutting scope. Keep readable, formatted source. Never move runtime logic into an excluded tree, a Markdown code block, generated payload, external private helper or old binary to evade the count.

The replacement must work on a clean host without any previous executable, receipt or archived source. The small launcher on the baseline branch forwards operations to an installed binary. That workaround fails the independence requirement even though its tracked source fits the budget. Do not deploy it. The release preflight checks known forwarding and archive references. Only E1 can prove actual runtime independence. Keep the oversized experimental branch as research. Start with the small inventory and port only the smallest independently justified operations.

## Allocation

| Active responsibility | Planning allocation |
|---|---:|
| CLI, exact inventory, unit identity and coverage gaps | 220 |
| Shared host admission and worker supervision | 300 |
| Routine cleanup, recovery verification and one removal path | 300 |
| Bounded scheduling, progress and receipts | 100 |
| Installation and required host adapters | 80 |
| **Total for the whole release** | **1,000** |

Allocations can trade within the ceiling. Include existing code in the total. Count tests separately and keep them independent of the release. The allocation is a feasibility question to answer early. If a capability does not fit safely, report the unsupported scope and do not replace a working service that relies on it.

## The small operating loop

1. **Admit work.** Global instructions direct agents to `diskm run`. Preserve the existing invocation and output environment. Verify the registered mount, real backing capacity, outstanding commitments, CPU idle, memory pressure and overlapping I/O before launch. Serialize the short reservation decision across callers. Measure outside the lock and revalidate the generation inside it. One positive budget covers workers, descendants, retries and auxiliary outputs. Verify actual parent identity for nested work. Hold the outstanding commitment until surviving writers and failed measurements are reconciled.
2. **Discover.** Walk disjoint roots directly. Measure apparent and allocated bytes, hard links, symlink leaves, Git markers, changed membership, working content and administrative changes separately. Expose every inaccessible path and unfinished class. Reuse observations only while scope, generation and coverage are trustworthy. Prefer one measurement delivered to multiple readers over building a persistent cache. Recheck the exact unit before action.
3. **Decide.** Rust handles known units whose producer declaration and current contents agree. Use an existing authorized agent only for ambiguous boundaries and recovery choices. An unavailable agent leaves those cases visible. It cannot block qualified siblings. Names, owner status, environment switches and a missing completion record cannot establish deletion authority.
4. **Recover and reclaim.** Apply the two rules in AGENTS.md. Keep nested builds and worktrees whole. Use newest meaningful change and the four-hour floor. From four through 48 hours inclusive verify private recovery before removing nonempty units. Afterward only disposable material expires directly. Preserve required code, evidence, KEEP and protected stores. Verify actual Git coverage or private generation-pinned bytes and retention. Use one transaction for every irreversible operation. Record exact identity, recovery and outcome. Verify absence and net free space independently.
5. **Continue.** Use the host scheduler and one low-priority maintenance worker. Under pressure run successive cooperative slices, yield between them and resume the frontier. Do not stop at one small slice per hour. Avoid competing full walks. Prefer large, independently recoverable units without starving the remainder. Recheck the actual 200 GiB host objective and report why it remains unmet.

## What stays outside the implementation

Reuse Git, private storage clients, native capacity and allocation controls, platform schedulers and package verification. Use skills for investigation, explaining results and handling unusual cases. Keep operational code in counted source. Drop custom dashboards, historical report engines, bespoke quota or filesystem implementations, duplicate planners, compatibility dispatchers and speculative commands. Do not reimplement every old command. Check current callers of Scratch allocation, worktree creation, evidence handoff and scheduled maintenance. Migrate required consumers to the small interface or retain their required operation within the same budget. Treat an unmigrated caller as an explicit cutover gap.

## Protection and operating limits

- **CPU and memory.** Use measured idle. Below 10% start no heavy work. Below 25% allow at most two heavy jobs and one test suite. Share capacity and pressure measurements across agents. Account for effective memory limits. Defer optional analysis first. A lightweight essential slice can still progress. Admission works offline.
- **Disk.** Preserve the 10 GiB safety reserve in admission. Subtract verified unconsumed commitments from each backing constraint. Do not add Mac APFS free-space views or a Linux loop image to its own backing volume. Monitor actual usage, including misdirected writes. When a probe fails, record it, preserve outstanding charges and contain the affected job. Distinguish measured supervision from a kernel-enforced cap. Require a demonstrated aggregate native limit for a hard guarantee. Reject unsupported hard-limit requests explicitly. Never claim a polling interval can protect against a faster writer.
- **Concurrent writes.** Do not wait for owner permission or process exit. Stage reversibly with stable identities and a durable intent. Before irreversible action, verify current contents, membership and recovery through the commit interval. Use a proven native mechanism where available. A stat, a backup snapshot or an advisory lock alone cannot exclude late writes. If protection is unavailable, restore safely or preserve a recoverable pending unit. Never overwrite a replacement, claim deletion or credit space for staging. Refresh proof after an actual change. Resume interrupted work without duplicate log entries.
- **Cutover.** Verify independently built release artifacts, signatures, target architecture and both aliases. Never invoke an installed predecessor, including for bootstrap, failure recovery or rollback. Prevent duplicate schedules. An upgrade needs an independent verified rollback release or an explicit inactive state on failure. Never authorize a live operation through a test fixture.

## Expected evidence and exit criteria

| ID | Prove before claiming the outcome |
|---|---|
| E0 | Under the real CI counter, 999 and 1,000 combined lines pass, 1,001 fails. Include scripts-only overflow, mixed sources, policy drift and the 250/251 non-Rust delta. Test the actual Git tree rather than a declared estimate. |
| E1 | Install on clean Mac and Linux fixtures. Recording stubs at all legacy paths must see zero calls across setup, run, timer, failure and rollback. Verify actual binary identities and exactly one intended job. |
| E2 | Race requests for the last shared capacity. Admit only what fits. Verify no worker on refusal, nested limits, interrupted accounting, stale PID reuse, a surviving grandchild and a failed probe. |
| E3 | Measure CPU, memory, worker concurrency and affected pools independently. Check both sides of 10% and 25%, critical pressure, constrained Linux memory, and real Cargo and Godot output placement. |
| E4 / M7 | With 5% idle and no agent, advance across multiple slices before the next hourly trigger. Test 1, 129, 257 and 300 entries, a deep tree and a multi-gigabyte backlog. Observe actual walks, bytes, elapsed time and completed recoveries, including after restart. Zero eligible removals must have a demonstrated reason. |
| E5 / M8 | Exercise a real verified recovery and one logged removal. Then write through an existing descriptor, mapping and hard link between the last check and removal. An acknowledged change must survive. Unsupported protection must preserve the unit with zero credited bytes. A pending result cannot pass the success case. |
| E6 / M9 | Test a controlled backing store with 11 GiB usable, the actual 10 GiB reserve and a 1 GiB combined request. Race 2 GiB of non-sparse writes across children and auxiliary paths. Require allocator evidence for a claimed hard limit, including an ignored write failure. On reset, 1 GiB plus one byte must be refused before spawn. Test probe failure before, during and after execution. |

Use the [earlier fixtures](https://github.com/jleechanorg/disk_magician/blob/4f95b7fea1a475e5d85c2624c85ee276248aff96/docs/sq-diskm-independent-design-2026-12-31.md) as test data, including the M1 arithmetic and M5a recovery trace. This revision supersedes the earlier line target, blanket command parity and one-slice-per-trigger interpretation. Unsupported protection or a failed hard-limit proof blocks the corresponding deployment claim. Report each host separately. Design approval is not implementation evidence.

https://gist.github.com/jleechan2015/7ef16edbdeea87847a6126a396f24a5d
