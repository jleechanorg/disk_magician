# Disk Magician user stories

## Table of contents

- [Worker storage observations](#worker-storage-observations)

## Worker storage observations

**Priority:** v1-critical
**Source:** Disk Magician worker storage design, 2026-12-19

As an operator investigating disk pressure, I want to compare a worker's configured output directory with its live Scratch lease and separately measure temporary Git pack growth around the run, so I can decide whether to inspect worker placement, shared Git maintenance, or both.

The operator sees a before and after observation with `in_run`, `outside_run`, or an unknown placement. The report includes allocated bytes for recognized temporary pack files and an explicit gap when the observation is incomplete. A paired summary reports the net pack change only when both observations identify the same run and pack directory. A negative or zero delta remains visible. The report does not assign shared Git growth to the worker that happened to run concurrently.

When output is outside the leased run, the operator inspects the producer's output setting and confirms ownership before changing it. When pack growth is positive, the operator checks Git maintenance and other concurrent users. When either endpoint is incomplete, the result stays unknown and does not imply cleanup eligibility. Sampling must leave the producer's runtime and lease completion behavior intact.

**Nonvisual surface:** This command-line report has no rendered interface. Its contract is described in the worker storage design and operator playbook.
