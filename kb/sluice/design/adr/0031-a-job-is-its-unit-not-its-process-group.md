---
title: "ADR-0031: A job is its unit, not its process group"
tags: [sluice, adr, daemon, executor, containment, accounting, safety]
---

# ADR-0031: A job is its unit, not its process group

Status: accepted (2026-12-17). Related: [[sluice/design/adr/0011-scheduler-throughput.md]]
(learned weights), [[sluice/design/adr/0024-stalled-jobs-are-reported-never-killed.md]]
(activity signals), [[sluice/design/adr/0028-gate-jobs-do-not-degrade-the-desktop.md]]
(escapees). Change: [[sluice/changes/job-unit.md]]. Issue #12.

## Context

The daemon identified a job by the process group it started. Any program can leave it:
`setsid` does, and pnpm 12 starts every script in a group of its own, on purpose (its
changelog, 12.7.0 and 12.9.0). What left was still in the job's cgroup, but:

- **its CPU was not measured.** 6 s of one core: 5967 ms run directly, 5 ms through
  `setsid -w`, 23 ms through pnpm 12. Learned weights fell to their floor. On one machine
  1230 of 1251 jobs that went through pnpm looked idle and 1149 were admitted below their
  configured weight.
- **it was not ended.** With `timeout = "3s"`, `setsid -w` held a job for 40 s: the group was
  killed, and then the daemon waited without limit for the end of the output, which the
  survivor held. pnpm 12 itself ended in time only because it runs a watchdog of its own.
- **a job could wait long after its command ended.** Over about 10,200 jobs of three
  machines whose log survives, a job that passed never waited more than 1.6 s for its
  output. Jobs that failed waited up to 227 s: one package's tests failed, pnpm ended, and
  another package's tests ran on. On one machine 16 such jobs held their slot for 782 s.

On 2026-11-11 a wrong reading had moved a whole desktop session into a job's leaf
([[sluice/fixes/escape-detection-reclaimed-the-session.md]]), so "kill whatever is in the
leaf" is not a safe replacement on its own.

The design was reviewed by four independent reviewers (process containment, job lifecycle,
measurement, adversarial safety) in two rounds.

## Decision

1. **A job is a `JobUnit`** (`sluice-gate-core/src/unit.rs`): its cgroup leaf, its process
   group, and the processes that hold the write end of its output pipes. The last are what
   can keep a job from ending, and the only way to find a process that left the group where
   there is no cgroup. They are found by the pipe's inode in `/proc/<pid>/fd` (about 12 ms
   for 600 processes, read only while a job is ending).
2. **Ending a job** (timeout, cancel, memory guard, stop): SIGTERM to the group, as before.
   During the same 5 s grace, a member outside the group gets one SIGTERM, only once it was
   seen twice in a row (250 ms apart) without a live parent in the unit. A live parent got
   the signal and may forward it, and many programs take a second SIGTERM as "exit now".
   Then SIGKILL to everything. The grace ends early only when the whole unit is empty.
3. **Nothing is killed on the word of a list alone.** A process is signalled only when it is
   not pid 1 or 2, not the daemon or an ancestor of it, started no earlier than the job's
   leader, and is still the same process (pidfd and start time). `cgroup.kill` is written
   only when that holds for every member of the leaf and of the cgroups below it; otherwise
   members are killed one by one, the others are left alone and an error is logged. Pid 0
   (a dying task) is ignored: refusing on it would refuse exactly after an OOM kill. The
   leaf is identified by device and inode, not only by path. The kill at the end of every
   job (ADR-0028) goes through the same check.
4. **No wait is unbounded once the command has ended.** While something holds the output:
   - the command failed: at most 5 s, since more output cannot change the result;
   - it succeeded and what is left is idle (the signals of ADR-0024): 5 s;
   - it succeeded and what is left is working: at most 30 s;
   - the job's timeout, if sooner.

   Then the holders get SIGTERM, by the rule of point 2, and SIGKILL 2 s later. The result stays the command's. The log, the daemon log and
   the caller (`outcome.leftover`) say what was stopped and whether it was working.
5. **CPU comes from the leaf's `cpu.stat`**, which counts everything that ever ran in it,
   processes shorter than a sampling tick included. Run delay is still sampled, now over the
   leaf's processes. Processes outside the leaf are added from the samples. Demand is
   measured until the command ends, over the command's own time; what runs on after it
   counts in the job's CPU, not in the demand. Without a leaf, the sampled
   processes are the group and the descendants of the leader.
6. **A measurement that was probably lost teaches no weight**: over 5 s long, below 0.15
   cores, and not read from a leaf. This covers the rows of earlier releases. Its duration
   still counts. Where each row's CPU came from is kept in `gate_cpu_audit`
   (`containment_schema` 6), a table of its own because a column in `gate_stats` would make
   released binaries refuse the file.

7. **Every path ends jobs the same way.** `Ending` is one state machine, advanced a step at
   a time: the daemon drives it from async code, everything else from a loop.
   - The reaper gets each unit as a line (leader, start time, pipes, leaf) and ends what is
     left of it when the daemon dies.
   - A new daemon ends what is left of the jobs its predecessor was running, group and leaf,
     after it has moved to its own cgroup. Not the leaves of jobs that had finished: with
     `reclaim_escaped = false` those may hold processes the user keeps.
   - The queue's push with its `pre-push` hook, the calls of `git` and of the forge tools
     with a deadline, and `sluice run` and `sluice exec` without a daemon. The limits of
     point 4 hold for `sluice run` without a daemon too; `sluice exec` hands its own output to
     the command and has nothing to wait for.
   - The login shell of ADR-0020 ends as a group only: rc files start agents on purpose.
8. **A lint guards it.** `clippy.toml` forbids `kill`, `killpg` and `pidfd_send_signal`
   outside `unit.rs`, and clippy is a gate. `Child::kill` of the standard library stays
   allowed: it can only reach an uncollected child of the caller, but it ends that process
   alone, so it is not a way to end a job. Tests that signal processes they started say so.

The limits of point 4 are constants, not configuration: a new key is one-way for older
binaries, and no measured job that passed comes near them.

## Consequences

- Gates that run through pnpm 12 get their real weight back, so fewer of them run at once
  where the machine was being over-committed.
- Background work that a *successful* command does not wait for is cut at 30 s, and the gate
  still passes, with a warning. The fix is a `wait` in the gate's command.
- After a failure, output that other processes would still have written is lost.
- Without a cgroup, CPU stays a lower bound, and a process that left the group, lost its
  parent and released the output is neither seen nor ended (as before). One that still has
  its parent is found through it when a job is ended.
- A `git` or forge call that hits its deadline also ends an `ssh` connection master or a
  credential helper it was still starting. One that had detached is only ended if it holds
  the call's output.
- With `reclaim_escaped = false`, a process outside the group and the leaf is not signalled;
  the job stops reading its output, says so and ends. What is in the leaf is ended on a
  timeout or a cancel with the switch off too: it never left the job.
- With a leaf, a process in the desktop session, the user manager's `init.scope` or the
  system's cgroups is never ended, even when it holds the output (`foreign_cgroup`,
  ADR-0028).
- Without a cgroup, a gate that really is idle for over 5 s keeps its configured weight for
  good: it cannot be told from one whose work was not seen.

## Alternatives considered

- **Bound the wait and nothing else.** Frees the slot while the survivor still uses the
  machine. Rejected as a step of its own.
- **Find processes by the `SLUICE_JOB` variable.** A terminal multiplexer or an editor
  started from a job carries it too, and `env -i` loses it. Rejected for killing.
- **A resident supervisor per job, as child subreaper.** Changes the job's pid, group and
  exit status. Rejected. Setting the flag and then `exec`ing would keep them, but without a
  leaf only; left open.
- **Always wait until the timeout** (30 min by default), or **always cut after a few
  seconds.** The first is the 227 s above, the second can cut real work that only happens to
  be silent. Rejected for the rule of point 4.
- **SIGTERM to every process of the leaf.** Reaches a forwarding tool's children twice.
  Rejected.

## Not done yet

- Learned weights shared between the argument variants of one gate.
