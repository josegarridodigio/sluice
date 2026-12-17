//! Once-per-tick measurements (ADR-0011 L1 and M2): CPU utilisation of the
//! daemon's CPUs from `/proc/stat` (the `idle_while_waiting_ms` integral and
//! the idle CPUs of over-admission), and the CPU demand of running gate jobs
//! from `/proc/<pid>/task/<tid>/schedstat`.
//!
//! Readers take the proc root (normally `/proc`) so tests use a fake tree;
//! the accumulators are pure (callers pass the samples and `now`). Design:
//! `kb/sluice/design/scheduler-throughput.md` sections 4 and 7.1.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;

use crate::memory::WorkingSet;

/// Clock ticks per second of `/proc/<pid>/stat` times (`USER_HZ`, 100 on
/// every Linux architecture Sluice supports).
pub const USER_HZ: u64 = 100;

/// Cumulative idle and total time of one CPU (`/proc/stat`, in ticks).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuTimes {
    /// `idle + iowait`.
    pub idle: u64,
    /// `user + nice + system + idle + iowait + irq + softirq + steal`
    /// (`guest` and `guest_nice` are already inside `user` and `nice`).
    pub total: u64,
}

/// Parses the per-CPU lines (`cpuN ...`) of `/proc/stat`, keeping the CPUs
/// in `allowed` (all when `None` or when none of them is listed).
pub fn parse_proc_stat(text: &str, allowed: Option<&BTreeSet<u32>>) -> BTreeMap<u32, CpuTimes> {
    let mut all = BTreeMap::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(n) = fields
            .next()
            .and_then(|f| f.strip_prefix("cpu"))
            .filter(|n| !n.is_empty())
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let v: Vec<u64> = fields.take(8).filter_map(|f| f.parse().ok()).collect();
        if v.len() < 5 {
            continue;
        }
        all.insert(
            n,
            CpuTimes {
                idle: v[3] + v[4],
                total: v.iter().sum(),
            },
        );
    }
    match allowed {
        Some(set) if all.keys().any(|k| set.contains(k)) => {
            all.retain(|k, _| set.contains(k));
            all
        }
        _ => all,
    }
}

/// Reads `<proc>/stat` for the CPUs in `allowed`.
pub fn read_proc_stat(
    proc_root: &Path,
    allowed: Option<&BTreeSet<u32>>,
) -> Option<BTreeMap<u32, CpuTimes>> {
    let text = std::fs::read_to_string(proc_root.join("stat")).ok()?;
    let times = parse_proc_stat(&text, allowed);
    (!times.is_empty()).then_some(times)
}

/// The cgroup CPU limit of the daemon (cgroup v2 `cpu.max`, v1 CFS quota),
/// read under the parent of `proc_root` (`/proc` -> `/`, so a fake tree
/// `<root>/proc` reads `<root>/proc/self/cgroup` and `<root>/sys/fs/cgroup`).
pub fn cgroup_cpu_limit(proc_root: &Path) -> Option<u32> {
    sluice_gate_core::cpus::cgroup_cpu_limit_in(proc_root.parent()?)
}

/// The utilisation sampler: idle CPUs and the `idle_while_waiting_ms`
/// integral (ADR-0011 section 7.1).
///
/// Under a cgroup CPU quota below the number of sampled CPUs, an idle CPU
/// of the mask is not necessarily usable: the idle capacity is then the
/// limit minus the busy CPUs of the mask (never below zero), and the idle
/// fraction is taken over the limit.
#[derive(Debug, Clone, Default)]
pub struct Utilisation {
    /// The cgroup CPU limit, when one applies.
    limit: Option<u32>,
    /// Time of the newest reading that produced a rate.
    sampled_at: Option<u64>,
    prev: Option<(BTreeMap<u32, CpuTimes>, u64)>,
    /// Whether the queue was non-empty at the previous sample.
    queue_was_nonempty: bool,
    /// Idle CPUs of the last two samples.
    recent: VecDeque<f64>,
    idle_while_waiting: f64,
    waiting_wall_ms: u64,
    cpus: usize,
}

impl Utilisation {
    /// A sampler bounded by a cgroup CPU limit (`None`: no limit).
    pub fn with_cpu_limit(limit: Option<u32>) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    /// Time of the newest sample behind [`Self::idle_cpus`]; `None` before
    /// two readings.
    pub fn sampled_at(&self) -> Option<u64> {
        self.sampled_at
    }

    /// Feeds one `/proc/stat` reading taken at `now_ms` and whether jobs
    /// are queued now. The queue state before the sample decides whether the
    /// elapsed interval counts as waiting time.
    #[allow(clippy::cast_precision_loss, reason = "tick and ms counts")]
    pub fn observe(
        &mut self,
        times: Option<BTreeMap<u32, CpuTimes>>,
        now_ms: u64,
        queue_nonempty: bool,
    ) {
        let Some(times) = times else {
            self.queue_was_nonempty = queue_nonempty;
            return;
        };
        if let Some((prev, at)) = &self.prev {
            let dt = now_ms.saturating_sub(*at);
            let (mut d_idle, mut d_total) = (0u64, 0u64);
            for (cpu, t) in &times {
                if let Some(p) = prev.get(cpu) {
                    d_idle += t.idle.saturating_sub(p.idle);
                    d_total += t.total.saturating_sub(p.total);
                }
            }
            let mask = times.len() as f64;
            let usable = self.limit.map_or(mask, |l| f64::from(l).min(mask));
            // Idle CPUs usable by the daemon's gates, and their fraction.
            let idle = (d_total > 0).then(|| {
                let idle_mask = (d_idle as f64 / d_total as f64).clamp(0.0, 1.0) * mask;
                (usable - (mask - idle_mask)).max(0.0)
            });
            let idle_frac = idle.map(|i| if usable > 0.0 { i / usable } else { 0.0 });
            if let Some(i) = idle {
                self.recent.push_back(i);
                while self.recent.len() > 2 {
                    self.recent.pop_front();
                }
                self.sampled_at = Some(now_ms);
            }
            if self.queue_was_nonempty {
                self.waiting_wall_ms += dt;
                self.idle_while_waiting += dt as f64 * idle_frac.unwrap_or(0.0);
            }
        }
        self.cpus = times.len();
        self.prev = Some((times, now_ms));
        self.queue_was_nonempty = queue_nonempty;
    }

    /// Mean idle CPUs over the last two samples; `None` before two readings.
    #[allow(clippy::cast_precision_loss, reason = "at most two samples")]
    pub fn idle_cpus(&self) -> Option<f64> {
        (!self.recent.is_empty())
            .then(|| self.recent.iter().sum::<f64>() / self.recent.len() as f64)
    }

    /// CPUs sampled (the daemon's affinity mask); 0 before the first sample.
    pub fn cpus(&self) -> usize {
        self.cpus
    }

    /// Integral of the idle fraction while jobs were queued, milliseconds.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "non-negative, far below u64::MAX"
    )]
    pub fn idle_while_waiting_ms(&self) -> u64 {
        self.idle_while_waiting.round() as u64
    }

    /// Wall time with at least one job queued, milliseconds.
    pub fn waiting_wall_ms(&self) -> u64 {
        self.waiting_wall_ms
    }
}

/// One task (thread) of a process in a gate's process group: thread id,
/// start time (ticks since boot, against tid reuse) and the cumulative CPU
/// time and run-queue wait in nanoseconds (`schedstat` fields 1 and 2;
/// `None` without `CONFIG_SCHED_INFO`).
pub type TaskReading = (u32, u64, Option<(u64, u64)>);

/// Fields after the `(comm)` of a `/proc/<pid>/stat` line (field 3 is
/// index 0).
pub(crate) fn stat_fields(stat: &str) -> Option<Vec<&str>> {
    let rest = &stat[stat.rfind(')')? + 1..];
    Some(rest.split_whitespace().collect())
}

/// One process of the machine, from its `/proc/<pid>/stat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcEntry {
    /// Process id.
    pub pid: u32,
    /// Parent process id (field 4).
    pub ppid: u32,
    /// Process group (field 5).
    pub pgrp: i32,
    /// Start time in clock ticks since boot (field 22): with the pid, the
    /// identity of a process across samples (pids are reused).
    pub start: u64,
}

/// Parses one `/proc/<pid>/stat`; `None` without a process group (the one
/// field the CPU sampler needs). A missing parent or start time reads 0.
#[must_use]
pub fn parse_proc_entry(pid: u32, stat: &str) -> Option<ProcEntry> {
    let f = stat_fields(stat)?;
    // Indices after the comm: 0 state, 1 ppid, 2 pgrp, ..., 19 starttime.
    let field = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok());
    Some(ProcEntry {
        pid,
        ppid: field(1).and_then(|v| u32::try_from(v).ok()).unwrap_or(0),
        pgrp: f.get(2)?.parse().ok()?,
        start: field(19).unwrap_or(0),
    })
}

/// Every process under `proc_root` whose `stat` could be read: one pass over
/// `/proc` that the CPU sampler and the escape detection share (ADR-0028).
#[must_use]
pub fn scan_processes(proc_root: &Path) -> Vec<ProcEntry> {
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse::<u32>().ok()?;
            let stat = std::fs::read_to_string(entry.path().join("stat")).ok()?;
            parse_proc_entry(pid, &stat)
        })
        .collect()
}

/// The members of each process group in `pgids`, from a [`scan_processes`]
/// table: `pgid -> pids`.
#[must_use]
pub fn members_of<S: std::hash::BuildHasher>(
    table: &[ProcEntry],
    pgids: &HashSet<i32, S>,
) -> HashMap<i32, Vec<u32>> {
    let mut out: HashMap<i32, Vec<u32>> = HashMap::new();
    for p in table.iter().filter(|p| pgids.contains(&p.pgrp)) {
        out.entry(p.pgrp).or_default().push(p.pid);
    }
    out
}

/// The process group of each process under `proc_root` whose group is in
/// `pgids`: `pgid -> pids`.
pub fn group_members<S: std::hash::BuildHasher>(
    proc_root: &Path,
    pgids: &HashSet<i32, S>,
) -> HashMap<i32, Vec<u32>> {
    if pgids.is_empty() {
        return HashMap::new();
    }
    members_of(&scan_processes(proc_root), pgids)
}

/// `root` and every process that descends from it in `table`, whatever
/// process group or session each is in.
#[must_use]
pub fn descendants(table: &[ProcEntry], root: u32) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for p in table {
        children.entry(p.ppid).or_default().push(p.pid);
    }
    let mut out = vec![root];
    let mut seen = HashSet::from([root]);
    let mut at = 0;
    while let Some(&pid) = out.get(at) {
        at += 1;
        for &child in children.get(&pid).map_or(&[][..], Vec::as_slice) {
            if seen.insert(child) {
                out.push(child);
            }
        }
    }
    out
}

/// The tasks of `pid` with their `schedstat`; `None` for a task whose
/// `schedstat` is missing (kernels without `CONFIG_SCHED_INFO`).
pub fn read_tasks(proc_root: &Path, pid: u32) -> Vec<TaskReading> {
    let dir = proc_root.join(pid.to_string()).join("task");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Some(tid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        // Field 22 is the start time (index 19 after the comm).
        let start = std::fs::read_to_string(entry.path().join("stat"))
            .ok()
            .and_then(|s| stat_fields(&s).and_then(|f| f.get(19).and_then(|v| v.parse().ok())))
            .unwrap_or(0);
        let sched = std::fs::read_to_string(entry.path().join("schedstat"))
            .ok()
            .and_then(|s| {
                let mut f = s.split_whitespace();
                Some((f.next()?.parse().ok()?, f.next()?.parse().ok()?))
            });
        out.push((tid, start, sched));
    }
    out
}

/// `utime + stime + cutime + cstime` of `pid` (fields 14–17), in ticks.
pub fn leader_ticks(proc_root: &Path, pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    let f = stat_fields(&stat)?;
    // Fields 14..=17 are indices 11..=14 after the comm.
    (11..=14).try_fold(0u64, |acc, i| {
        let v: i64 = f.get(i)?.parse().ok()?;
        Some(acc + v.unsigned_abs())
    })
}

/// Measured demand of one finished job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Demand {
    /// CPU time of the whole job, milliseconds: what its cgroup leaf counted
    /// (everything that ever ran in it) plus what was sampled outside it.
    /// Without a leaf, the larger of the sampled tasks and the leader's
    /// cumulative ticks, both lower bounds.
    pub cpu_ms: u64,
    /// Run-queue wait, milliseconds; `None` without `schedstat`.
    pub run_delay_ms: Option<u64>,
    /// `(cpu + delay) / wall` until the leader ended, in milli-CPUs.
    pub demand_milli: u32,
    /// The wall time `demand_milli` is over: the leader's, without the wait
    /// for its output.
    pub wall_ms: u64,
    /// The sampled CPU alone, milliseconds, to audit `cpu_ms`.
    pub sampled_ms: u64,
    /// `cpu_ms` comes from the leaf: complete, not a lower bound.
    pub exact: bool,
}

/// Per-job accumulator of the task sampler (ADR-0011 section 4).
#[derive(Debug, Clone, Default)]
pub struct JobUsage {
    tasks: HashMap<(u32, u64), (u64, u64)>,
    cpu_ns: u64,
    /// CPU of the job's tasks while they were outside its leaf.
    outside_ns: u64,
    delay_ns: u64,
    leader_ticks: u64,
    leader_seen: bool,
    /// `usage_usec` of the job's leaf at its last reading.
    leaf_us: Option<u64>,
    /// `(cpu_ns, outside_ns, delay_ns)` at the last tick that saw the leader
    /// alive: what runs on after it is not what the gate needs.
    at_exit: Option<(u64, u64, u64)>,
    /// When the leader ended: the leaf's CPU then (microseconds) and the
    /// leader's wall time (milliseconds).
    sealed: Option<(Option<u64>, u64)>,
    schedstat: bool,
    observed: u32,
    /// CPU `some avg10` below 10 when the job started (fallback check).
    pub calm_at_start: bool,
    /// Working set at the last memory sample, bytes.
    mem_now: u64,
    /// Largest sampled working set, bytes.
    mem_peak: u64,
    /// Largest `memory.peak` read (page cache included).
    cgroup_peak: Option<u64>,
    /// Memory samples taken.
    mem_samples: u32,
}

impl JobUsage {
    /// Adds one tick's samples (`(tid, start, schedstat)`) of the job's
    /// tasks, `outside` those that left its leaf, and the leader's cumulative
    /// ticks. A task that started before the job (`born`, ticks) is counted
    /// from its first sample on: what it did before is not the job's.
    pub fn update(
        &mut self,
        tasks: &[TaskReading],
        outside: &[TaskReading],
        leader: Option<u64>,
        born: Option<u64>,
    ) {
        self.observed += 1;
        // Read at every tick until the leader is gone.
        if leader.is_none() && self.leader_seen {
            self.at_exit
                .get_or_insert((self.cpu_ns, self.outside_ns, self.delay_ns));
        }
        self.leader_seen |= leader.is_some();
        let inside = tasks.iter().map(|t| (t, false));
        for (&(tid, start, sched), left) in inside.chain(outside.iter().map(|t| (t, true))) {
            let Some((cpu, delay)) = sched else { continue };
            self.schedstat = true;
            let first = if born.is_some_and(|b| start < b) {
                (cpu, delay)
            } else {
                (0, 0)
            };
            let prev = self
                .tasks
                .insert((tid, start), (cpu, delay))
                .unwrap_or(first);
            let used = cpu.saturating_sub(prev.0);
            if left {
                self.outside_ns += used;
            } else {
                self.cpu_ns += used;
            }
            self.delay_ns += delay.saturating_sub(prev.1);
        }
        if let Some(t) = leader {
            self.leader_ticks = self.leader_ticks.max(t);
        }
    }

    /// Records the CPU the job's leaf has counted so far, microseconds.
    pub fn observe_leaf_cpu(&mut self, us: Option<u64>) {
        self.leaf_us = self.leaf_us.max(us);
    }

    /// The leader ended after `wall_ms`, with `leaf_us` counted by the leaf:
    /// demand is measured up to here, so that CPU and time cover the same
    /// span and the wait for the output counts in neither.
    pub fn seal(&mut self, leaf_us: Option<u64>, wall_ms: u64) {
        self.observe_leaf_cpu(leaf_us);
        self.sealed = Some((leaf_us, wall_ms));
    }

    /// CPU of the job, milliseconds: what was sampled (inside and outside
    /// the leaf, nanoseconds) and what the leaf counted.
    fn cpu_ms(&self, cpu_ns: u64, outside_ns: u64, leaf_us: Option<u64>) -> u64 {
        (cpu_ns / 1_000_000)
            .max(self.leader_ticks * 1000 / USER_HZ)
            .max(leaf_us.unwrap_or(0) / 1000)
            + outside_ns / 1_000_000
    }

    /// Adds one tick's memory reading (ADR-0019): the last value and the
    /// running peak of the working set.
    pub fn observe_memory(&mut self, ws: WorkingSet) {
        self.mem_samples += 1;
        self.mem_now = ws.bytes;
        self.mem_peak = self.mem_peak.max(ws.bytes);
        self.cgroup_peak = self.cgroup_peak.max(ws.peak);
    }

    /// Working set at the last sample; `None` before the first.
    pub fn memory_now(&self) -> Option<u64> {
        (self.mem_samples > 0).then_some(self.mem_now)
    }

    /// Largest sampled working set; `None` when nothing was sampled or it
    /// never exceeded zero (nothing to learn from).
    pub fn memory_peak(&self) -> Option<u64> {
        (self.mem_peak > 0).then_some(self.mem_peak)
    }

    /// Largest `memory.peak` read from the job's cgroup.
    pub fn cgroup_peak(&self) -> Option<u64> {
        self.cgroup_peak
    }

    /// Mean runnable threads so far over `wall_ms`; `None` before a sample.
    #[allow(clippy::cast_precision_loss, reason = "ms counts")]
    pub fn demand_so_far(&self, wall_ms: u64) -> Option<f64> {
        if self.observed == 0 || wall_ms == 0 {
            return None;
        }
        let cpu_ms = self.cpu_ms(self.cpu_ns, self.outside_ns, self.leaf_us);
        Some((cpu_ms + self.delay_ns / 1_000_000) as f64 / wall_ms as f64)
    }

    /// The demand of the finished job over `wall_ms`, or over the leader's
    /// wall time once [`JobUsage::seal`]ed. `None` when the job
    /// was never sampled (shorter than a tick), or when only the CPU
    /// fallback is available and the machine was not calm at both ends
    /// (`calm_at_end`), because CPU over wall falls under contention.
    pub fn finish(&self, wall_ms: u64, calm_at_end: bool) -> Option<Demand> {
        if self.observed == 0 || wall_ms == 0 {
            return None;
        }
        let (leaf_us, wall_ms) = self
            .sealed
            .filter(|s| s.1 > 0)
            .unwrap_or((self.leaf_us, wall_ms));
        let delay_ms = self.schedstat.then_some(self.delay_ns / 1_000_000);
        if delay_ms.is_none() && !(self.calm_at_start && calm_at_end) {
            return None;
        }
        let (cpu_ns, outside_ns, waited_ns) =
            self.at_exit
                .unwrap_or((self.cpu_ns, self.outside_ns, self.delay_ns));
        let used = self.cpu_ms(cpu_ns, outside_ns, leaf_us)
            + delay_ms.map_or(0, |_| waited_ns / 1_000_000);
        let milli = used.saturating_mul(1000) / wall_ms;
        Some(Demand {
            cpu_ms: self.cpu_ms(self.cpu_ns, self.outside_ns, self.leaf_us),
            run_delay_ms: delay_ms,
            demand_milli: u32::try_from(milli).unwrap_or(u32::MAX),
            wall_ms,
            sampled_ms: (self.cpu_ns + self.outside_ns) / 1_000_000,
            exact: leaf_us.is_some(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAT: &str = "cpu  100 0 100 800 0 0 0 0 0 0\n\
                        cpu0 50 0 50 400 0 0 0 0 0 0\n\
                        cpu1 50 0 50 400 0 0 0 0 0 0\n\
                        intr 1 2 3\nctxt 4\n";

    fn stat(idle: [u64; 2], busy: [u64; 2]) -> BTreeMap<u32, CpuTimes> {
        let text = format!(
            "cpu  0 0 0 0 0 0 0 0 0 0\ncpu0 {} 0 0 {} 0 0 0 0 0 0\ncpu1 {} 0 0 {} 0 0 0 0 0 0\n",
            busy[0], idle[0], busy[1], idle[1]
        );
        parse_proc_stat(&text, None)
    }

    #[test]
    fn parses_per_cpu_lines_and_the_affinity_mask() {
        let all = parse_proc_stat(STAT, None);
        assert_eq!(all.len(), 2);
        assert_eq!(
            all[&0],
            CpuTimes {
                idle: 400,
                total: 500
            }
        );
        let only1 = parse_proc_stat(STAT, Some(&BTreeSet::from([1, 7])));
        assert_eq!(only1.keys().copied().collect::<Vec<_>>(), [1]);
        // A mask that names no listed CPU keeps them all.
        assert_eq!(parse_proc_stat(STAT, Some(&BTreeSet::from([9]))).len(), 2);
        // iowait counts as idle, guest fields are not added twice.
        let t = parse_proc_stat("cpu3 10 0 10 70 10 0 0 0 99 99\n", None);
        assert_eq!(
            t[&3],
            CpuTimes {
                idle: 80,
                total: 100
            }
        );
        let dir = tempfile::tempdir().unwrap();
        assert!(read_proc_stat(dir.path(), None).is_none());
        std::fs::write(dir.path().join("stat"), STAT).unwrap();
        assert_eq!(read_proc_stat(dir.path(), None).unwrap().len(), 2);
    }

    #[test]
    fn a_cgroup_quota_below_the_mask_bounds_the_idle_cpus() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let proc_root = root.join("proc");
        write(root, "proc/self/cgroup", "0::/user.slice/a.scope\n");
        write(
            root,
            "sys/fs/cgroup/user.slice/a.scope/cpu.max",
            "200000 100000\n",
        );
        // Four CPUs in the mask, a quota of two.
        let stat4 = |idle: u64, busy: u64| {
            (0..4).fold(String::new(), |mut out, n| {
                use std::fmt::Write as _;
                let _ = writeln!(out, "cpu{n} {busy} 0 0 {idle} 0 0 0 0 0 0");
                out
            })
        };
        write(root, "proc/stat", &format!("cpu  0 0 0 0\n{}", stat4(0, 0)));
        let limit = cgroup_cpu_limit(&proc_root);
        assert_eq!(limit, Some(2));
        let mut u = Utilisation::with_cpu_limit(limit);
        u.observe(read_proc_stat(&proc_root, None), 0, true);
        assert_eq!(u.sampled_at(), None);
        // Each CPU 75 % idle: 3 of 4 mask CPUs idle, 1 busy; the quota of 2
        // leaves one usable idle CPU, not three.
        write(
            root,
            "proc/stat",
            &format!("cpu  0 0 0 0\n{}", stat4(75, 25)),
        );
        u.observe(read_proc_stat(&proc_root, None), 1_000, true);
        assert_eq!(u.idle_cpus(), Some(1.0));
        assert_eq!(u.sampled_at(), Some(1_000));
        assert_eq!(u.idle_while_waiting_ms(), 500, "half of the quota idle");
        // Busier than the quota (2.4 busy CPUs): nothing idle, never negative.
        write(
            root,
            "proc/stat",
            &format!("cpu  0 0 0 0\n{}", stat4(115, 85)),
        );
        u.observe(read_proc_stat(&proc_root, None), 2_000, true);
        assert_eq!(u.recent.back().copied(), Some(0.0));
        // Without a limit the mask counts.
        let mut free = Utilisation::default();
        free.observe(Some(stat([0, 0], [0, 0])), 0, false);
        free.observe(Some(stat([75, 75], [25, 25])), 1_000, false);
        assert_eq!(free.idle_cpus(), Some(1.5));
        // No cgroup file under the parent of the proc root: no limit.
        assert_eq!(cgroup_cpu_limit(&root.join("elsewhere/proc")), None);
    }

    #[test]
    fn idle_while_waiting_integrates_the_idle_fraction_while_queued() {
        let mut u = Utilisation::default();
        u.observe(Some(stat([0, 0], [0, 0])), 0, true);
        assert_eq!(u.idle_cpus(), None, "one reading is not a rate");
        // 1 s later: CPU 0 fully idle, CPU 1 fully busy, queue was non-empty.
        u.observe(Some(stat([100, 0], [0, 100])), 1_000, true);
        assert_eq!(u.idle_cpus(), Some(1.0));
        assert_eq!(u.waiting_wall_ms(), 1_000);
        assert_eq!(u.idle_while_waiting_ms(), 500);
        // Queue empties at 2 s: the interval before it still counts.
        u.observe(Some(stat([200, 100], [0, 100])), 2_000, false);
        assert_eq!(u.idle_cpus(), Some(1.5), "mean of 1 and 2");
        assert_eq!(u.idle_while_waiting_ms(), 1_500);
        assert_eq!(u.waiting_wall_ms(), 2_000);
        // Empty queue before the sample: nothing accrues.
        u.observe(Some(stat([300, 200], [0, 100])), 3_000, false);
        assert_eq!(u.idle_while_waiting_ms(), 1_500);
        assert_eq!(u.waiting_wall_ms(), 2_000);
        assert_eq!(u.cpus(), 2);
        // A failed read keeps the totals and updates the queue state.
        u.observe(None, 4_000, true);
        assert_eq!(u.waiting_wall_ms(), 2_000);
        u.observe(Some(stat([300, 200], [100, 200])), 5_000, true);
        assert_eq!(u.waiting_wall_ms(), 4_000, "from the last reading at 3 s");
        assert_eq!(u.idle_while_waiting_ms(), 1_500, "both CPUs busy");
    }

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    /// A `/proc/<pid>/stat` line: pgrp, cumulative ticks and start time.
    fn pid_stat(pid: u32, pgrp: i32, ticks: [u64; 4], start: u64) -> String {
        format!(
            "{pid} (sh x) S 1 {pgrp} {pgrp} 0 -1 0 0 0 0 0 {} {} {} {} 20 0 1 0 {start} 0 0\n",
            ticks[0], ticks[1], ticks[2], ticks[3]
        )
    }

    #[test]
    fn task_sampler_reads_groups_tasks_and_leader_ticks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "100/stat", &pid_stat(100, 100, [10, 5, 3, 2], 7));
        write(root, "101/stat", &pid_stat(101, 100, [0; 4], 8));
        write(root, "200/stat", &pid_stat(200, 200, [0; 4], 9));
        write(root, "self/stat", "garbage");
        write(root, "100/task/100/stat", &pid_stat(100, 100, [0; 4], 7));
        write(root, "100/task/100/schedstat", "2000000000 500000000 10\n");
        write(root, "100/task/102/stat", &pid_stat(102, 100, [0; 4], 11));
        write(root, "100/task/102/schedstat", "1000000000 0 3\n");
        let groups = group_members(root, &HashSet::from([100]));
        let mut members = groups[&100].clone();
        members.sort_unstable();
        assert_eq!(members, [100, 101]);
        assert_eq!(group_members(root, &HashSet::<i32>::new()), HashMap::new());
        // A short stat line (no start time) still gives its group.
        assert_eq!(
            parse_proc_entry(7, "7 (sh) S 1 7 7 0 0\n"),
            Some(ProcEntry {
                pid: 7,
                ppid: 1,
                pgrp: 7,
                start: 0
            })
        );
        assert_eq!(parse_proc_entry(7, "7 (sh) S\n"), None);
        let mut tasks = read_tasks(root, 100);
        tasks.sort_unstable();
        assert_eq!(
            tasks,
            [
                (100, 7, Some((2_000_000_000, 500_000_000))),
                (102, 11, Some((1_000_000_000, 0)))
            ]
        );
        assert_eq!(read_tasks(root, 101), Vec::new());
        assert_eq!(leader_ticks(root, 100), Some(20));
        assert_eq!(leader_ticks(root, 999), None);
    }

    #[test]
    fn job_usage_accumulates_deltas_and_survives_tid_reuse() {
        let mut u = JobUsage::default();
        assert_eq!(u.finish(1_000, true), None, "never sampled");
        u.update(&[(1, 10, Some((1_000_000_000, 0)))], &[], Some(0), None);
        u.update(
            &[
                (1, 10, Some((3_000_000_000, 1_000_000_000))),
                (2, 11, Some((1_000_000_000, 0))),
            ],
            &[],
            Some(50),
            None,
        );
        // tid 1 reused by a new thread (new start time): counted from zero.
        u.update(&[(1, 99, Some((500_000_000, 0)))], &[], Some(50), None);
        // 3 + 1 + 0.5 s CPU, 1 s delay over 2 s wall: 2.75 CPUs.
        let d = u.finish(2_000, false).unwrap();
        assert_eq!(d.cpu_ms, 4_500);
        assert_eq!(d.run_delay_ms, Some(1_000));
        assert_eq!(d.demand_milli, 2_750);
        assert!((u.demand_so_far(2_000).unwrap() - 2.75).abs() < 1e-9);
    }

    #[test]
    fn job_usage_keeps_the_last_and_the_largest_working_set() {
        let ws = |bytes, peak| WorkingSet { bytes, peak };
        let mut u = JobUsage::default();
        assert_eq!(
            (u.memory_now(), u.memory_peak(), u.cgroup_peak()),
            (None, None, None)
        );
        u.observe_memory(ws(0, None));
        assert_eq!(u.memory_now(), Some(0), "sampled, and empty");
        assert_eq!(u.memory_peak(), None, "nothing to learn from zeros");
        u.observe_memory(ws(300, Some(900)));
        u.observe_memory(ws(700, Some(1_500)));
        u.observe_memory(ws(200, Some(1_400)));
        assert_eq!(u.memory_now(), Some(200), "the last sample");
        assert_eq!(u.memory_peak(), Some(700), "the running peak");
        assert_eq!(u.cgroup_peak(), Some(1_500), "memory.peak never goes down");
        // A job with no leaf has no memory.peak.
        let mut v = JobUsage::default();
        v.observe_memory(ws(5, None));
        assert_eq!(v.cgroup_peak(), None);
    }

    #[test]
    fn without_schedstat_cpu_over_wall_needs_calm_at_both_ends() {
        let mut u = JobUsage::default();
        u.update(&[(1, 10, None)], &[], Some(300), None); // 3 s of leader ticks
        assert_eq!(u.finish(1_000, true), None, "not calm at the start");
        u.calm_at_start = true;
        assert_eq!(u.finish(1_000, false), None, "not calm at the end");
        let d = u.finish(1_000, true).unwrap();
        assert_eq!(d.cpu_ms, 3_000);
        assert_eq!(d.run_delay_ms, None);
        assert_eq!(d.demand_milli, 3_000);
    }

    /// Issue #12: what the sampling cannot see, the job's cgroup counts.
    #[test]
    fn the_leaf_counts_what_the_sampling_missed() {
        let mut u = JobUsage::default();
        u.update(&[(1, 10, Some((15_000_000, 0)))], &[], Some(1), Some(10));
        u.observe_leaf_cpu(Some(5_900_000));
        // The leader ended after 6 s; its output was held 30 s more.
        u.seal(Some(6_000_000), 6_000);
        u.observe_leaf_cpu(Some(6_500_000));
        let d = u.finish(36_000, true).unwrap();
        assert_eq!(d.cpu_ms, 6_500, "the whole job");
        assert_eq!(d.demand_milli, 1_000, "until the leader ended");
        assert_eq!((d.wall_ms, d.sampled_ms, d.exact), (6_000, 15, true));
    }

    /// What is left working after the command ended is the job's CPU, but not
    /// what its gate needs while it runs.
    #[test]
    fn work_after_the_leader_ended_does_not_raise_the_demand() {
        let s = 1_000_000_000;
        for leaf in [Some(6_000_000), None] {
            let mut u = JobUsage::default();
            u.update(&[(1, 10, Some((6 * s, 0)))], &[], Some(1), Some(10));
            for n in 1..=5 {
                u.update(&[(2, 20, Some((6 * n * s, n * s)))], &[], None, Some(10));
            }
            u.seal(leaf, 6_000);
            u.observe_leaf_cpu(leaf.map(|_| 36_000_000));
            let d = u.finish(11_000, true).unwrap();
            assert_eq!((d.demand_milli, d.cpu_ms), (1_000, 36_000), "{leaf:?}");
        }
    }

    #[test]
    fn a_task_counts_from_when_it_joined_and_apart_while_outside_the_leaf() {
        let mut u = JobUsage::default();
        let s = 1_000_000_000;
        // Task 7 ran long before the job (started at 100); task 8 is the
        // job's and lives outside its leaf.
        u.update(
            &[(7, 50, Some((9 * s, 9 * s)))],
            &[(8, 120, Some((s, 0)))],
            None,
            Some(100),
        );
        u.update(
            &[(7, 50, Some((10 * s, 9 * s)))],
            &[(8, 120, Some((2 * s, 0)))],
            None,
            Some(100),
        );
        // Moved back: from here on the leaf counts it.
        u.update(&[(8, 120, Some((3 * s, 0)))], &[], None, Some(100));
        u.observe_leaf_cpu(Some(4_000_000));
        let d = u.finish(6_000, true).unwrap();
        assert_eq!(d.cpu_ms, 6_000, "4 s in the leaf and 2 s outside");
        assert_eq!(d.run_delay_ms, Some(0));
    }

    #[test]
    fn descendants_ignore_groups_and_sessions() {
        let p = |pid, ppid, pgrp| ProcEntry {
            pid,
            ppid,
            pgrp,
            start: 0,
        };
        let table = [
            p(1, 0, 1),
            p(10, 1, 10),
            p(11, 10, 11),
            p(12, 11, 12),
            p(20, 1, 20),
        ];
        assert_eq!(descendants(&table, 10), [10, 11, 12]);
    }
}
