# Bounded cancellation and memory check — Linux cloud, 2026-12-11

Base main: `b2c23ff2251bff4d317bc45c9626e1816f489452`, verified with
`git ls-remote origin refs/heads/main` before testing and before publication.
PR #2 is already merged: expired broker cache ownership is reclaimed, including
recovery after timer pressure. Open PRs #1 (architecture observation) and #3
(memory-boundary documentation) do not contain this scheduler change.

## New evidence and change

A single-worker library probe stalled while arming its next wave: 512 active
tasks, 479 queued, only 33 armed timers, no progress within the 3 s guard.
One of three instrumented independent baseline runs failed (wave 186); two
completed. An earlier exploratory run also failed its arming deadline after
four drained waves. This is a liveness failure, not evidence of an unbounded
allocation leak or the cause of the user's reported OOM.

External spawn previously coalesced a wake when either the shared queue or
relaxed `buffered`/`retained` worker-local hints reported existing work. A stale
local hint can suppress the publication's wake after its owner has parked.
Use only shared queue occupancy observed under its mutex for this decision.
Keep hints for backlog estimation, and keep existing task/timer capacities,
public APIs, cancellation semantics and worker routing.

The deterministic regression forces each stale hint after a worker parks,
then submits through the public spawn API and requires delivery within 1 s.
With the old decision it fails; with the new decision it passes both hint
variants. The injected hints isolate this specific wake-suppression path;
they do not prove the exact interleaving of the probabilistic baseline stall.
No throughput improvement is claimed; extra wake checks may affect throughput.

## Protocol and environment

Rust 1.100.0 (`0ef1bc386`), debug profile, locked repository dependencies,
x86_64 Linux 6.18.64, AMD EPYC 9V74, 5 available logical CPUs, 16 GiB cloud
cgroup memory limit. Toolchain and Cargo caches are cloud-local under
`/workspace`; this disposable host has no pre-existing shared Cargo target.
The sandbox permits `/workspace` and `/tmp`, so this host uses
`/workspace/cargo-target` with `.project-z-cargo-owner.lock` rather than the
other host's `/var/tmp` path in AGENTS.md. Cargo batches are serialized.
No user computer, deployment, release, merge, resource-policy change or
privileged cgroup operation is involved.

`examples/lifecycle_memory.rs` uses the public Pool API (the multiworker CLI
and embedded-consumer library path). Single-thread Runtime, process handling,
and CLI/MCP are additionally covered by the existing tests. Each wave admits
512 tasks, each owning a touched 8 KiB payload and a 24-hour Sleep. Wait until
all timers are armed; check explicit task and timer capacity rejection;
hold 20 ms; abort each task twice; await Cancelled; require active, queued and
timer counts all reach zero within 3 s; check exactly 512 payload drops per
wave. At exit check timer reuse, a successful new task and shutdown rejection.

Build before imposing runtime limits:

```sh
cargo build --locked --example lifecycle_memory
# Use the actual CARGO_TARGET_DIR path for the binary.
timeout --signal=KILL 25s prlimit --as=536870912 --core=0 -- \
  "$CARGO_TARGET_DIR/debug/examples/lifecycle_memory" 4 300 > pool.csv
# Extended probe: same cap; 3,000 waves and a 90 s outer deadline.
```

Run each 1/4/16-worker configuration in three independent processes,
sequentially: 300 waves, 153,600 cancellations per process, 1,382,400 total.
The first nine measurements used an external Cargo harness with the same
probe body and a path dependency on this checkout; the checked-in example
adds bounded wave selection for the extended runs. The external harness uses
Cargo default dev debug information; repository builds use the checked-in
`debug = 0` dev profile. No timing comparison is made between those groups. Guards are 512 MiB address
space and 25 s wall time (90 s for extended runs), not a claimed kernel RSS
or per-child cgroup enforcement test. The library probe spawns no children.
RSS comes from `/proc/self/status`; payload destruction and runtime counts
are separate correctness observations.

## Short-run results

All nine patched processes completed with all per-wave ownership/count
assertions and capacity recovery checks passing. Raw final drained RSS:

| Workers | Final drained RSS across 3 runs (KiB) | Mean post-warmup slope (KiB/wave), 95% CI |
| --- | --- | --- |
| 1 | 5988, 5984, 5976 | 0.029 [-0.034, 0.093] |
| 4 | 6312, 6352, 6384 | 0.350 [0.230, 0.470] |
| 16 | 6848, 6840, 6788 | 0.488 [0.130, 0.847] |

OLS uses drained samples from waves 49–299; intervals are Student-t intervals
of the mean of three independent process slopes (df=2), not per-sample
independence or a leak test. Multiworker RSS still rises slightly in this
short window despite zero retained task/timer counts. Do not describe it as
flat or extrapolate the slope to an indefinite soak.

## Actual command entry and validation

The existing `scripts/cache-memory.py` ran three times on unmodified main.
Each bounded Unix MCP daemon uses one worker, 120 unique reuse keys,
65,536-byte stdout and stderr, 10 s TTL and 11.2 s idle. All byte-exact output,
exit, truncation, TTL hit and expiry checks passed. Daemon peak RSS was
22,316 / 22,348 / 22,184 KiB, idle RSS 21,292 / 21,956 / 21,288 KiB;
command-child self peaks were 6,528 KiB. These are allocator-level observations,
not proof of cache retention or an OOM root cause. Its descendant sampling
can miss brief processes and is not an enforcement measurement.

Validation command:

```sh
cargo test --locked -p zrun -p zrun-time -p zrun-executor -p zrun-task \
  -p zrun-cli --features process
cargo clippy --locked -p zrun -p zrun-time -p zrun-executor -p zrun-task \
  -p zrun-cli --features process --all-targets -- -D warnings
cargo fmt --all -- --check
git diff --check
```

The test command passed 180 tests, with one explicitly ignored million-task
acceptance test. This includes 102 CLI tests and process/runtime/pool/timer
regressions. Strict Clippy passed. Miri, Loom, cross-platform validation,
real SSMCP consumer execution, prolonged sustained overload, full million-live-
task acceptance and 24-hour soak were not run. A 24-hour timer deadline is
cancelled early here; it is not 24 hours of elapsed testing.

Patched CLI Unix MCP reruns (3 independent processes) also passed all protocol
checks. Peak daemon RSS: 22,236 / 22,376 / 22,432 KiB; idle RSS:
21,340 / 21,352 / 22,176 KiB. These overlapping observations establish neither
an RSS improvement nor a new regression. This probe's one-worker CLI path
uses the current-thread executor; the changed Pool path is exercised by the
library probe and multiworker regressions, not by that one-worker daemon.

## Extended follow-up

One additional independent process each at 4 and 16 workers completed 3,000
waves, 1,536,000 cancellations per process (3,072,000 additional total), under
the same 512 MiB address-space limit and a 90 s wall guard. Each wave again
reached zero active/queued/timer counts and the exact payload drop count.
No guard fired. These runs have no repetition-based confidence interval.

| Workers | First / last drained RSS (KiB) | Last 1,000 waves min–max RSS (KiB) | Last 1,000-wave OLS (KiB/wave) |
| --- | --- | --- | --- |
| 4 | 6020 / 6472 | 6460–6472 | 0.00749 |
| 16 | 6336 / 6912 | 6904–6972 | 0.01210 |

The smaller late-window slopes are consistent with bounded allocator/queue
high-water retention over this workload, but do not rule out slower growth
or failure with other producers, larger capacities, real child processes,
or longer elapsed operation. There is no established OOM root cause.
