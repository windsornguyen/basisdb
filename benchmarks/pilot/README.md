# Pilot on a shared host

These are the raw results of a first, partial run of W1 and W3 on a shared
workstation: an AMD Ryzen Threadripper 9980X with a consumer Samsung SSD
9100 PRO, holding one root filesystem that about 50 other users read and
wrote while the pilot ran. `host.txt` and `noise.log` record the host and
its load around every cell.

They are not results. The disk's fsync latency moved between 2.3 ms and
4.5 ms within 15 minutes with other users' load, the load average moved
between 7 and 25, and the same W3 cell ran about four times faster on a
quiet machine. They were kept because they found two things the EC2 run
then measured properly:

- BasisDB built before group commit (PR #30) synced every WAL record on
  its own, so its W3 throughput fell as connections grew, with the node
  at 5% CPU waiting on fsync.
- A 3-node BasisDB cluster under W3 at 16 connections lost its leader two
  seconds into a run with no fault injected, which ended that first
  attempt. kvload has resolved such writes, and counted them, since.

BasisDB here is built from commit 7e9000d, before PR #30. The results that
count are in the directory above.
