# Disk Magician redesign

This design records the operator and writer outcomes accepted in the
December 28, 2026 roadmap bundle. It is a policy target, not a claim that every
behavior is implemented or deployed. The [published design bundle](https://github.com/jleechanorg/roadmap/tree/661db63bc98038f82c78bf319026d5c92f5bc507/diskm-redesign-2026-12-28)
is the durable source for its baseline, cases, design, discussion, plan,
review, source, specification, trace, and verification.

## Outcomes

- **Measure before acting.** Account for each relevant physical and constrained
  volume, include unmanaged growth, and state incomplete or stale coverage.
- **Find the owning unit first.** A worktree contains nested builds; a finished
  build contains its children. Judge an atomic unit by its newest meaningful
  content. Only independent disposable files age individually. Never remove a
  child from a held unit.
- **Use a four-hour minimum.** At exactly four hours, an otherwise eligible
  unit may qualify. Younger content remains, including during pressure.
- **Preserve recovery.** Before removing a released worktree, verify necessary
  local work, refs, dependencies, and ignored source can be recovered from
  GitHub. If that cannot be proved, retain it through 48 hours after its last
  meaningful edit; after that, require a verified private seven-day backup.
  Independent disposable evidence aged four through 48 hours also needs a
  verified private seven-day copy. Holds always win.
- **Keep conversation history private.** After four inactive hours, compress
  only formats that the client can resume losslessly. Keep ordinary history
  locally for 30 days. At expiration, verify private archival before local removal
  in that same pass. Retain the GCS copy for 60 days from upload. Preserve
  active and protected sessions. Unsupported compression leaves the format unchanged.
- **Keep history and deletion evidence.** Retain capacity, directory,
  reclaim-report, and removal records by their original references across
  upgrades and rollback. Report removals separately from measured free-space
  change.

## Pressure response

Measure all constraints a writer affects. The accepted thresholds are 70% for
hourly cleanup, 80% for deferring new large disposable work and notifying
owners, and 90% for also notifying the operator and pausing positively
attributed runaway disposable work. Never relocate or terminate automatically.
Resume only jobs paused by that incident after every affected constraint is
strictly below 75%. Unknown growth counts toward pressure, while uncertain
ownership leaves the writer running and visible as a gap.

These thresholds and transitions remain requirements until current native
implementation and deployment evidence proves them. See the
[operator playbook](docs/operator-playbook.md) for current deployment and
verification boundaries.

https://gist.github.com/jleechan2015/87e9d320227dee2a34a02da75653fe6b
