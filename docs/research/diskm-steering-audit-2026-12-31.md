# Disk Magician retrospective • December 31, 2026

The existing cleaner can execute an exact operation. The operator repeatedly had to broaden discovery, correct the eligibility rules, arrange backups and restart work after a refusal. Those interventions explain why automation could look healthy while the disk filled.

This public record preserves the findings of the December 31 steering audit, the two independent Luna reviews, the verification of the other cleanup session and the policy review. Private conversation text, account identifiers, local project names, host paths, evidence links and recovery locations stay in the private roadmap. The evidence below is historical. It grants no cleanup authority.

## What actually worked

| Date | Execution evidence | Limit or intervention |
|---|---|---|
| November 17 | An agent used native previews and working-copy slimming. The command reported 6.401 GiB of working files removed while Git retained the content. | A separate worktree pass showed a 1.83 GiB improvement while removing zero worktrees. Changes in free space alone cannot identify the actor. Scheduled jobs covered different roots. |
| December 24 | An assisted pass archived eight Linux media runs totaling 57 GiB and removed seven copies. It also archived and removed 18 Mac worktrees. | Eleven root-owned paths kept one 4.4 GiB unit stuck. Another 111 archived runs stayed local. A separate deletion route lacked located backups for some conversation data. Preserve a single logged execution path. |
| December 27 | Mac hourly expiry removed eight units, 148,279,296 eligible bytes. Linux pressure removed seven of seven eligible files. | Mac Scratch usage still rose 312,066,048 bytes. Mac pressure timed out after 958 of 1,973 qualified files, leaving 5,559 unchecked. Linux had an unreadable directory and 102 unavailable lease checks. |
| December 28 | A growth investigation attributed about 72 GiB in 3h12m, including 26.1 GiB protected assets, 25 GiB Scratch and 7.8 GiB home caches. | A fresh render or protected asset can grow faster than old data can expire. A cleanup target cannot justify shortening the floor. |
| December 28 | Exact build previews and removal logged 3,766,784,000 Mac bytes and 3,028,582,400 Linux Scratch bytes. Absence and unique log entries were checked. | An agent selected the builds. Mac net free rose 2,273,444 KiB, Linux root 980,840 KiB. The assessment covered selected paths only. |
| December 30 | 58 removal paths were confirmed absent. History compression saved 5,485,875,200 Mac bytes and 2,238,984,192 Linux bytes. Sample decompressions matched. A sparse hardlink counted 4,096 allocated bytes once. A budget overrun returned 74. | Mac gained 1,030,848,512 host bytes during the measured pass. Both hosts remained below 200 GiB. These observations support keeping mechanical accounting and verification. |

## Where human steering changed the outcome

Times are Pacific standard time. A new request, a correction and a necessary confirmation count differently. The observations are selected episodes from the Disk Cleanup Codex session, compared with the published policy discussion and operational receipts. They do not establish a percentage of work attributable to the operator.

1. **December 30, 3:10 PM.** The operator requested a direct comparison with the cleaner. Reviewers found 30.87 GiB worth checking. Finder metadata, a creator lease and a manifest written outside the scheduled reader's directory explained discrepancies. This was a review queue.
2. **7:26–9:43 PM.** After a request for direct, whole-filesystem inspection, the agent reported 25.1 million files examined. A follow-up led to four reported removals, listed as 15.79, 15.91, 13.99 and 2.68 GiB. Shared space and concurrent changes prevent attribution of that sum as physical recovery.
3. **10:03–10:30 PM.** The agent added owner release to the rules. The operator corrected it, clarified four through 48 hours inclusive and requested configurable thresholds. [The configuration change](https://github.com/jleechanorg/disk_magician/commit/fcc0dc3706c25768db1929ade94c1e5b171c2d20) did not complete the backup workflow.
4. **December 31, 2:05 AM.** The agent admitted filtering for familiar build names before measuring. The wider Linux pass examined 9,950,658 files. Mac figures came from an earlier scan. Of 1,100 Linux directories, 726 accounted for 43.42 GiB in the backup window, 365 for 21.18 GiB beyond it and nine for 10.14 GiB of incomplete inspection. None of these age bins alone establishes eligibility.
5. **3:40 AM.** The operator had to direct the next action after missing recovery proof. Preparing the backup, verifying it and revisiting the same unit was often possible. Some other holds legitimately protected content.
6. **9:08–9:49 AM.** A counterexample to continuous supervision. One request led to about 41 minutes without a further direct prompt. The agent reported 35 worktrees removed, 14 evidence runs backed up and removed and 288 log compressions. Mac rose from 28.9 to 110.3 GiB free and Linux from 4.1 to 118.0 GiB. The Mac log showed 44 worktree removals across actors. Concurrent cleanup contributed.
7. **10:04 AM.** The operator divided projects between agents. A subsequent report listed 30 worktrees, 33 evidence runs and 954 verified files. Do not sum overlapping reports. A held run disappeared without a matching canonical record. An independent cleanup route complicated recovery and attribution.
8. **10:54–11:58 AM.** The operator requested a reusable backup skill and its use. After recovery, a hold and direct confirmation, the agent reported nine worktrees removed. The recovery table listed three Mac and six Linux paths, 17 changed files and eight test outputs. All three Mac paths matched exact removal times in the log and were absent. Each log entry credited zero KiB. The Linux paths and remote contents were not independently reverified in the audit.
9. **12:35–12:42 PM.** A challenge to the search exposed three asset clones with directory-form Git markers. Their reported allocations were 20.09, 11.39 and 10.69 GiB. One backup touched a Git log while working files were over 28 hours old. The operator pointed out another 31 unfinished Scratch inspections covering 33.8 GiB. Neither group was proven reclaimable.

## Mac timer receipts on December 31

Between 8:00 AM and 12:41 PM, 15 pressure timer receipts reported hourly expiry and zero removals. Nine succeeded and six reported unresolved pressure. The separate three hourly expiry receipts succeeded.

| End | Removed | Backup-required units | Host free-space change in bytes |
|---|---:|---:|---:|
| 9:40 AM | 9 entries totaling zero recorded bytes | 86 | −64,864,256 |
| 10:44 AM | 0 | 75 | −458,194,944 |
| 12:03 PM | 0 | 80 | −31,879,168 |

These are repeated observations. At 12:03 PM the 80 units represented 2,824,605,696 bytes. Even complete recovery of those units would have left most of the deficit. History compression also saved small amounts. No equivalent Linux timer census was performed for this interval. Mac Data and Scratch share physical capacity. Linux Scratch is backed by a file on root. Never sum either pair.

## Code evidence and independent reviews

All references use the [audited revision](https://github.com/jleechanorg/disk_magician/tree/ed614f4f60dc9fd59ec8d64232be122ce257e492). The timer receipts did not identify a binary revision. These code paths explain possible behavior without proving which executable handled every sample.

- [Discovery](https://github.com/jleechanorg/disk_magician/blob/ed614f4f60dc9fd59ec8d64232be122ce257e492/rust/src/worktree_hygiene.rs#L180-L212) stopped at either Git marker and emitted only file markers. A linked-worktree command could miss all three standalone clones.
- [Pressure](https://github.com/jleechanorg/disk_magician/blob/ed614f4f60dc9fd59ec8d64232be122ce257e492/rust/src/scratch_sweep.rs#L262-L308) could be due below the 200 GiB target but rely on hourly expiry above the [10 GiB reserve](https://github.com/jleechanorg/disk_magician/blob/ed614f4f60dc9fd59ec8d64232be122ce257e492/rust/src/run_admission.rs#L16). This avoided duplicate scans. Success did not mean the deficit was resolved.
- [Recovery and protection](https://github.com/jleechanorg/disk_magician/blob/ed614f4f60dc9fd59ec8d64232be122ce257e492/rust/src/scratch_expired.rs#L1252-L1305) already had some automated preparation. A missing backup indicates further work or an explicit unresolved exception. A remote Git ref alone misses ignored source, untracked files, submodules and LFS.
- The audit measured 16,908 production Rust lines. An earlier consolidation removed 15,059 lines across code and other files. The independent simplification review favored rewriting discovery and reporting first. The outcomes review warned that concurrent CI and Scratch growth can outrun a smaller cleaner too. Neither supported replacing integrity checks with model assertions.

## Lessons for the rewrite

The portable ZFC review was provisional. There was no project-specific companion or measured small-model trial. Give the model measured facts about ancestry, markers, age, recovery and dependencies. Let it identify the unit, interpret mixed contents, choose preservation and investigate gaps. Keep identity, mount checks, explicit protections, age arithmetic, backup verification and logged execution mechanical. Never treat file content as operator authority.

Replay the three standalone roots, a backup-touched Git log, a fresh build containing an old capture, independent evidence, a mixed dirty tree, shared assets, a KEEP path and incomplete runs. An incomplete run has no implied deletion verdict. First check whether model input contains the whole candidate set. A replay can disprove the approach quickly, but cannot certify unattended safety.

The previous 200-line instruction file mixed history, deployment and policy. Keep one canonical rule table and link operating details. Moving every old branch into prompts would preserve the maintenance problem.
