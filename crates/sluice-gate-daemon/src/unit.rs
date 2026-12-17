//! The unit of a job: every process that belongs to it, whatever process
//! group or session it put itself in (ADR-0031).
//!
//! A job used to be its process group. Any program can leave that group
//! (`setsid`, pnpm 12 for every script it runs), and what left was neither
//! measured nor killed, and could hold the job open through its output pipe.
//! A [`JobUnit`] is made of:
//! - the job's cgroup leaf, when it has one: nothing leaves it by changing
//!   group or session;
//! - the process group of the leader, as before;
//! - the processes that hold the write end of the job's output pipes. They
//!   are what can keep a job from ending, and the only way to find a process
//!   that left the group on a machine without cgroups.
//!
//! Nothing is killed on the word of a list alone: on 2026-11-11 a wrong
//! reading put a whole desktop session in a job's leaf. A process is only
//! signalled when it is no system root, neither the daemon nor one of its
//! ancestors, started after the job did, and is still the same process (a
//! pidfd pins it). `cgroup.kill` is only written when that holds for every
//! member of the leaf.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;

use crate::stall::{self, Readings};
use crate::telemetry::{cgroup_of, foreign_cgroup, is_system_root, signal_if_same};

/// Polling interval while waiting for a unit to disappear.
const POLL: Duration = Duration::from_millis(20);

/// Interval between two full readings of a unit while it ends. A process
/// seen orphaned in two of them in a row is told to end by itself.
const SCAN: Duration = Duration::from_millis(250);

/// How long a killed unit gets to disappear before its job is closed.
const EMPTY_WAIT: Duration = Duration::from_secs(1);

/// Rounds of the member by member kill (each catches what was forked during
/// the one before) and the pause between them.
const KILL_ROUNDS: u32 = 20;
const KILL_PAUSE: Duration = Duration::from_millis(5);

/// Depth of cgroups below a leaf that is read (a job may create its own).
const MAX_DEPTH: u32 = 8;

/// One process, as `/proc/<pid>/stat` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proc {
    /// Process id.
    pub pid: u32,
    /// Parent.
    pub ppid: u32,
    /// Process group.
    pub pgrp: i32,
    /// Start time, ticks since boot: with the pid, its identity.
    pub start: u64,
    /// It ended and nobody collected it yet.
    pub zombie: bool,
}

/// Reads one process; `None` when it is gone.
#[must_use]
pub fn read_proc(proc_root: &Path, pid: u32) -> Option<Proc> {
    let stat = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    let entry = crate::sampler::parse_proc_entry(pid, &stat)?;
    let state = crate::sampler::stat_fields(&stat)?.first().copied()?;
    Some(Proc {
        pid,
        ppid: entry.ppid,
        pgrp: entry.pgrp,
        start: entry.start,
        zombie: matches!(state, "Z" | "X"),
    })
}

/// `<program> (pid N)`, for messages. The program is the one it was started
/// as: some set their `comm` to a thread name (node says `MainThread`).
fn describe(proc_root: &Path, pid: u32) -> String {
    let dir = proc_root.join(pid.to_string());
    let argv = std::fs::read(dir.join("cmdline")).unwrap_or_default();
    let program = argv.split(|&b| b == 0).next().unwrap_or_default();
    let name = Path::new(&*String::from_utf8_lossy(program))
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .or_else(|| {
            Some(
                std::fs::read_to_string(dir.join("comm"))
                    .ok()?
                    .trim()
                    .to_owned(),
            )
        })
        .unwrap_or_else(|| "a process".to_owned());
    format!("{name} (pid {pid})")
}

/// The pids in `dir` and the cgroups below it. Pid 0, which the kernel
/// prints for a task it cannot translate (a dying one), names no process
/// and is left out.
#[must_use]
pub fn leaf_pids(dir: &Path) -> Vec<u32> {
    fn walk(dir: &Path, depth: u32, out: &mut Vec<u32>) {
        if let Ok(text) = std::fs::read_to_string(dir.join("cgroup.procs")) {
            out.extend(text.lines().filter_map(|l| l.trim().parse::<u32>().ok()));
        }
        if depth == 0 {
            return;
        }
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                walk(&entry.path(), depth - 1, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, MAX_DEPTH, &mut out);
    out.retain(|&p| p != 0);
    out.sort_unstable();
    out.dedup();
    out
}

/// `own` and its ancestors: never part of a job.
fn ancestry(proc_root: &Path, own: u32) -> HashSet<u32> {
    let mut out = HashSet::new();
    let mut pid = own;
    while out.insert(pid) && !is_system_root(pid) {
        match read_proc(proc_root, pid) {
            Some(p) => pid = p.ppid,
            None => break,
        }
    }
    out
}

/// Whether `p` may belong to a job that started at `since` (ticks): the
/// processes of a job all start after it does, the user's session and the
/// daemon before. An unknown `since` leaves the other checks.
fn may_belong(p: &Proc, since: Option<u64>, protected: &HashSet<u32>) -> bool {
    !is_system_root(p.pid) && !protected.contains(&p.pid) && since.is_none_or(|s| p.start >= s)
}

/// What [`kill_leaf`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LeafKill {
    /// Something was killed.
    pub killed: bool,
    /// Members that cannot be the job's and were left alone.
    pub refused: Vec<u32>,
}

/// SIGKILL to the processes of the leaf `dir` of a job that started at
/// `since`. All at once through `cgroup.kill` (Linux 5.14, which also
/// catches what forks meanwhile) when every member can be the job's;
/// otherwise one by one, leaving alone those that cannot.
#[must_use]
pub fn kill_leaf(proc_root: &Path, dir: &Path, since: Option<u64>) -> LeafKill {
    let protected = ancestry(proc_root, std::process::id());
    let mut out = LeafKill::default();
    for round in 0..KILL_ROUNDS {
        let pids = leaf_pids(dir);
        let (ours, foreign): (Vec<u32>, Vec<u32>) = pids.into_iter().partition(|&pid| {
            !is_system_root(pid)
                && !protected.contains(&pid)
                && read_proc(proc_root, pid).is_none_or(|p| may_belong(&p, since, &protected))
        });
        out.refused = foreign;
        if ours.is_empty() {
            break;
        }
        let switch = dir.join("cgroup.kill");
        if out.refused.is_empty() && switch.exists() && std::fs::write(&switch, "1").is_ok() {
            out.killed = true;
            break;
        }
        for pid in ours {
            if let Some(p) = read_proc(proc_root, pid) {
                out.killed |= signal_if_same(proc_root, pid, p.start, Signal::SIGKILL);
            }
        }
        if round + 1 < KILL_ROUNDS {
            std::thread::sleep(KILL_PAUSE);
        }
    }
    if !out.refused.is_empty() {
        tracing::error!(
            leaf = %dir.display(),
            pids = ?out.refused,
            "the job's cgroup holds processes that cannot be the job's; they were left alone \
             and the cgroup was not killed as a whole"
        );
    }
    out
}

/// Ticks since boot now: the start time a process started now would show.
#[must_use]
pub fn boot_ticks() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/uptime").ok()?;
    let (secs, hundredths) = text.split_whitespace().next()?.split_once('.')?;
    let hundredths: u64 = hundredths.get(..2)?.parse().ok()?;
    Some(secs.parse::<u64>().ok()? * crate::sampler::USER_HZ + hundredths)
}

/// A leaf, identified by more than its path.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LeafId {
    dir: PathBuf,
    dev: u64,
    ino: u64,
}

/// The processes that held the output of a job when it was released, in
/// words.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Holders {
    /// Ended.
    pub ended: Vec<String>,
    /// Not the job's to end (`[containment] reclaim_escaped = false`).
    pub left: Vec<String>,
}

/// The processes of one running job.
#[derive(Debug)]
pub struct JobUnit {
    proc_root: PathBuf,
    leader: u32,
    pgid: i32,
    leader_ticks: Option<u64>,
    /// No process of the job started before this.
    since: Option<u64>,
    leaf: Option<LeafId>,
    /// `pipe:[<inode>]` of the output pipes.
    pipes: Vec<String>,
    /// Also end processes that live outside the group and the leaf
    /// (`[containment] reclaim_escaped`).
    end_escaped: bool,
}

impl JobUnit {
    /// The unit of the job led by `leader`, which leads its own process
    /// group. `spawned_at` is [`boot_ticks`] right before the spawn.
    #[must_use]
    pub fn new(
        leader: u32,
        leader_ticks: Option<u64>,
        spawned_at: Option<u64>,
        leaf: Option<&Path>,
        pipe_inodes: &[u64],
        end_escaped: bool,
    ) -> Self {
        let leaf = leaf.and_then(|dir| {
            let meta = std::fs::metadata(dir).ok()?;
            Some(LeafId {
                dir: dir.to_path_buf(),
                dev: meta.dev(),
                ino: meta.ino(),
            })
        });
        Self {
            proc_root: PathBuf::from("/proc"),
            leader,
            pgid: i32::try_from(leader).unwrap_or(i32::MAX),
            leader_ticks,
            since: leader_ticks.or(spawned_at),
            leaf,
            pipes: pipe_inodes.iter().map(|i| format!("pipe:[{i}]")).collect(),
            end_escaped,
        }
    }

    /// The job's leaf while it is still the directory the job was put in.
    fn leaf(&self) -> Option<&Path> {
        let id = self.leaf.as_ref()?;
        let meta = std::fs::metadata(&id.dir).ok()?;
        (meta.dev() == id.dev && meta.ino() == id.ino).then_some(id.dir.as_path())
    }

    fn leaf_members(&self) -> Vec<u32> {
        self.leaf().map_or_default(leaf_pids)
    }

    /// CPU time of everything that ever ran in the leaf, microseconds.
    #[must_use]
    pub fn cpu_us(&self) -> Option<u64> {
        // A leaf nothing ran in is one the job was never moved into.
        stall::read_leaf(self.leaf()?)
            .map(|r| r.cpu_us)
            .filter(|&us| us > 0)
    }

    /// Whether the group still names processes of this job: a group id can
    /// only be reused once the group is empty, and then its leader is
    /// another process.
    fn group_alive(&self) -> bool {
        if self.pgid <= 1 || killpg(Pid::from_raw(self.pgid), None).is_err() {
            return false;
        }
        match (read_proc(&self.proc_root, self.leader), self.leader_ticks) {
            (Some(p), Some(ticks)) => p.start == ticks,
            _ => true,
        }
    }

    /// Sends `signal` to the job's process group.
    pub fn signal_group(&self, signal: Signal) {
        if self.group_alive() {
            let _ = killpg(Pid::from_raw(self.pgid), signal);
        }
    }

    /// The processes that hold the job's output open. The daemon itself
    /// holds the read end; a direct child of the daemon other than the
    /// leader is another job between `fork` and `exec`, not a holder.
    #[must_use]
    pub fn output_holders(&self) -> Vec<Proc> {
        let own = std::process::id();
        let protected = ancestry(&self.proc_root, own);
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&self.proc_root)
            .into_iter()
            .flatten()
            .flatten()
        {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            // Only the user's own processes can be read, and only they can
            // have inherited the pipe.
            let holds = std::fs::read_dir(entry.path().join("fd"))
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|fd| std::fs::read_link(fd.path()).ok())
                .any(|target| self.pipes.iter().any(|p| target.as_os_str() == p.as_str()));
            if !holds {
                continue;
            }
            if let Some(p) = read_proc(&self.proc_root, pid)
                && may_belong(&p, self.since, &protected)
                && (p.ppid != own || p.pid == self.leader)
            {
                out.push(p);
            }
        }
        out
    }

    /// The members known outside the process group: the leaf's and the
    /// holders of the output.
    fn snapshot(&self) -> Vec<Proc> {
        let mut out = self.output_holders();
        for pid in self.leaf_members() {
            if out.iter().all(|p| p.pid != pid) {
                out.extend(read_proc(&self.proc_root, pid));
            }
        }
        out
    }

    /// The members outside the process group that no live member can tell to
    /// end: their parent is gone, or was never part of the job. A parent
    /// that is alive got the signal and may forward it (pnpm, npm); telling
    /// the child too would reach it twice, which many programs take as
    /// "exit now".
    fn orphans(&self, members: &[Proc]) -> Vec<Proc> {
        let protected = ancestry(&self.proc_root, std::process::id());
        members
            .iter()
            .filter(|p| p.pgrp != self.pgid && !p.zombie)
            .filter(|p| may_belong(p, self.since, &protected))
            .filter(|p| {
                !read_proc(&self.proc_root, p.ppid).is_some_and(|parent| {
                    !parent.zombie
                        && (parent.pgrp == self.pgid || members.iter().any(|m| m.pid == parent.pid))
                })
            })
            .cloned()
            .collect()
    }

    /// Whether the job may end `p`, one of its processes: everything in its
    /// group or leaf (`members`). One that moved itself out of the leaf only
    /// with `[containment] reclaim_escaped`, and never in a cgroup no job
    /// process moves to (the desktop session, the user manager, the system).
    fn may_end(&self, p: &Proc, members: &HashSet<u32>) -> bool {
        if p.pgrp == self.pgid || members.contains(&p.pid) {
            return true;
        }
        self.end_escaped
            && (self.leaf.is_none()
                || cgroup_of(&self.proc_root, p.pid).is_some_and(|cg| !foreign_cgroup(&cg)))
    }

    /// SIGKILL to what is left: the group, the holders of the output and,
    /// with `whole`, every member of the leaf.
    fn kill(&self, whole: bool) {
        self.signal_group(Signal::SIGKILL);
        let members: HashSet<u32> = self.leaf_members().into_iter().collect();
        for p in self.output_holders() {
            if self.may_end(&p, &members) {
                signal_if_same(&self.proc_root, p.pid, p.start, Signal::SIGKILL);
            }
        }
        if whole && let Some(leaf) = self.leaf() {
            let _ = kill_leaf(&self.proc_root, leaf, self.since);
        }
    }

    /// Ends the job: SIGTERM to the group at once and, once each, to the
    /// members outside it that were left without a live parent; SIGKILL to
    /// everything after `grace`. Returns when the unit is empty, or shortly
    /// after the SIGKILL at the latest.
    pub async fn terminate(self: &Arc<Self>, grace: Duration) {
        self.end(grace, true).await;
        let limit = Instant::now() + EMPTY_WAIT;
        while Instant::now() < limit && !self.leaf_members().is_empty() {
            tokio::time::sleep(POLL).await;
        }
    }

    /// The members that may be ended, and those of them to tell so.
    fn to_end(&self, whole: bool) -> (Vec<Proc>, Vec<Proc>) {
        let inside: HashSet<u32> = self.leaf_members().into_iter().collect();
        let mut members = self.snapshot();
        members.retain(|p| self.may_end(p, &inside));
        let mut orphans = self.orphans(&members);
        if !whole {
            let holders = self.output_holders();
            members.retain(|p| holders.contains(p));
            orphans.retain(|p| holders.contains(p));
        }
        (members, orphans)
    }

    /// The sequence of [`JobUnit::terminate`] over the whole unit or, without
    /// `whole`, over the group and the holders of the output only.
    async fn end(self: &Arc<Self>, grace: Duration, whole: bool) {
        self.signal_group(Signal::SIGTERM);
        let deadline = Instant::now() + grace;
        let mut next_scan = Instant::now();
        let mut told: HashSet<(u32, u64)> = HashSet::new();
        let mut orphaned: HashSet<(u32, u64)> = HashSet::new();
        // Only holders of the output are left: no need to look more often.
        let mut holders_only = false;
        while Instant::now() < deadline {
            let alive = self.group_alive() || (whole && !self.leaf_members().is_empty());
            if Instant::now() >= next_scan || (!alive && !holders_only) {
                let unit = Arc::clone(self);
                let read = blocking(move || unit.to_end(whole)).await;
                let (members, orphans) = read.unwrap_or_default();
                if !alive && members.is_empty() {
                    return;
                }
                holders_only = !alive;
                for p in &orphans {
                    let key = (p.pid, p.start);
                    if orphaned.contains(&key) && told.insert(key) {
                        signal_if_same(&self.proc_root, p.pid, p.start, Signal::SIGTERM);
                    }
                }
                orphaned = orphans.iter().map(|p| (p.pid, p.start)).collect();
                next_scan = Instant::now() + SCAN;
            }
            tokio::time::sleep(POLL).await;
        }
        let unit = Arc::clone(self);
        blocking(move || unit.kill(whole)).await;
    }

    /// Ends what still holds the output of a job whose leader has ended, and
    /// the rest of its group: SIGTERM, then SIGKILL after `grace`.
    pub async fn release_output(self: &Arc<Self>, grace: Duration) -> Holders {
        let unit = Arc::clone(self);
        let holders = blocking(move || {
            let members: HashSet<u32> = unit.leaf_members().into_iter().collect();
            let mut out = Holders::default();
            for p in unit.output_holders() {
                let name = describe(&unit.proc_root, p.pid);
                if unit.may_end(&p, &members) {
                    out.ended.push(name);
                } else {
                    out.left.push(name);
                }
            }
            out
        })
        .await
        .unwrap_or_default();
        self.end(grace, false).await;
        holders
    }

    /// Counters that show whether what is left of the job is working: the
    /// leaf's, or those of the holders of the output.
    pub async fn readings(self: &Arc<Self>) -> Option<Readings> {
        let unit = Arc::clone(self);
        blocking(move || {
            if !unit.leaf_members().is_empty()
                && let Some(r) = unit.leaf().and_then(stall::read_leaf)
            {
                return Some(r);
            }
            let pids: Vec<u32> = unit.output_holders().iter().map(|p| p.pid).collect();
            stall::read_group(&unit.proc_root, &pids)
        })
        .await
        .flatten()
    }
}

/// Runs `f`, which reads `/proc` or cgroup files, off the async threads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}

#[cfg(test)]
mod tests;
