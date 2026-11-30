# Pilot on a shared host

This directory holds the raw results of a partial pilot run of W1 and W3
on a shared 64-core lab workstation with a consumer NVMe SSD, whose one
root filesystem about 50 other users read and wrote during the run.
`noise.log` records the host's load around every cell.

These are not results. The disk's fsync latency ranges from 2.3 ms to
4.5 ms within 15 minutes with other users' load, the load average from 7
to 25, and the same W3 cell runs about four times faster on a quiet
machine. Two observations from the pilot carry over to the EC2 method:

- BasisDB at commit 7e9000d, which syncs every WAL record on its own,
  loses W3 throughput as connections grow, with the node at 5% CPU waiting
  on fsync. Group commit (PR #30) is in every build the EC2 results use.
- A 3-node BasisDB cluster under W3 at 16 connections loses its leader two
  seconds into a run with no fault injected. kvload resolves a write whose
  outcome is unknown with a linearizable read and counts it, so such a run
  completes and reports the failed writes.
