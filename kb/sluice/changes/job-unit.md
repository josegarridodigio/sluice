---
title: "Jobs are measured and ended as a unit (ADR-0031, issue #12)"
tags: [sluice, changes, daemon, executor, accounting, containment]
---

# Jobs are measured and ended as a unit (ADR-0031, issue #12)

Decision, evidence and alternatives:
[[sluice/design/adr/0031-a-job-is-its-unit-not-its-process-group.md]].

## What changed

- `crates/sluice-gate-daemon/src/unit.rs` (new): `JobUnit` (`terminate`, `release_output`,
  `readings`, `cpu_us`, `signal_group`, `output_holders`), `kill_leaf` (the guarded kill of
  a leaf), `leaf_pids` (recursive), `boot_ticks`, `read_proc`.
- `executor.rs`: `Running::wait` ends jobs through the unit and bounds every wait after the
  leader ended (`DrainLimits`, `Running::drain`, `PUMP_FLUSH`); `Finished::leftover` and
  `leader_cpu_us`; `RunningHandle::signal` and `cut_output`; `ExecSpec::leaf`,
  `end_escaped` and `drain`.
- `telemetry.rs`: `kill_leftovers` takes the start of the job and kills the leaf through
  `unit::kill_leaf`; `kill_if_same` became `signal_if_same`.
- `sampler.rs`: `JobUsage` takes the leaf's CPU (`observe_leaf_cpu`, `seal`), counts tasks
  outside the leaf apart and tasks older than the job from their first sample;
  `descendants`; `Demand` gains `wall_ms`, `sampled_ms` and `exact`.
- `server.rs`: `read_job_samples` reads the leaf's processes; `launch` takes the leaf's last
  CPU reading before removing it; `forward_signal` goes through the handle.
- `store.rs`, `migrate.rs`: `GateStat::audit` and `taught_demand`, table `gate_cpu_audit`
  (`containment_schema` 6).
- `sluice-gate-proto`: `Outcome::leftover` (additive). `sluice run`, `sluice exec` and MCP
  `verify` print it as a warning.

## Verification

- Unit tests: `unit::tests` (fake `/proc` and leaf: a member older than the job, the daemon,
  its ancestors and init are never killed and stop the kill as a whole; pid 0 does not;
  nested cgroups; a replaced leaf), `executor::tests` (real processes in their own session:
  timeout, SIGTERM ignored, a forwarded SIGTERM heard once, idle / working / failed
  leftovers), `sampler::tests`, `store::tests`.
- Integration test against the real user manager:
  `a_job_that_leaves_its_process_group_is_measured_and_ended` in
  `crates/sluice-gate/tests/containment_daemon.rs`. It skips where there is none.
- `fmt`, `clippy` and `test` through `verify`.
