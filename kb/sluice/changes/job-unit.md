---
title: "Jobs are measured and ended as a unit (ADR-0031, issue #12)"
tags: [sluice, changes, daemon, executor, accounting, containment]
---

# Jobs are measured and ended as a unit (ADR-0031, issue #12)

Decision, evidence and alternatives:
[[sluice/design/adr/0031-a-job-is-its-unit-not-its-process-group.md]].

## What changed

- `crates/sluice-gate-core/src/unit.rs` (new): `JobUnit`, `UnitSpec`, `Ending` (the end of a
  job, one step at a time), `end_all_blocking`, `wait_deadline`, `kill_leaf` (the guarded
  kill of a leaf), `signal_if_same`, `leaf_pids` (recursive), `boot_ticks`, `read_proc`.
  `is_system_root`, `foreign_cgroup` and `cgroup_of` moved here from `telemetry.rs`.
- `crates/sluice-gate-daemon/src/unit.rs` (new): the async side (`terminate`,
  `release_output`) and the readings (`readings`, `cpu_us`).
- `reaper.rs`: the protocol carries units (`JobUnit::to_line`); `server.rs`:
  `reconcile_orphans` ends whole units and runs after the containment start. `executor.rs` lost `kill_group`,
  `terminate_group`, `group_is_ours` and `terminate_groups_*`.
- `sluice-gate-queue/src/push.rs`, `sluice-gate-core/src/{git,env}.rs` and `forge/exec.rs`,
  `sluice-gate/src/{exec,run}.rs`: end what they start through the unit. `run.rs` lost
  `kill_tree` and bounds the wait for the output with `DrainWatch`.
- `clippy.toml` (new): `kill`, `killpg` and `pidfd_send_signal` are forbidden elsewhere.
  It is in the `paths` of the repository's gates (`.sluice.toml`) since the change after
  0.13.0: until then an edit of it alone kept the cached passes. Found by `sluice doctor`.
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
- One test per converted path, each with a process in a session of its own: the reaper
  (`reaper::tests`, `chaos.rs`), a restarted daemon (`containment_daemon.rs`), the push, the
  `git` deadline, and `sluice run` and `sluice exec` without a daemon.
- `fmt`, `clippy` and `test` through `verify`.
