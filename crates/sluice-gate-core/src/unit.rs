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
//!
//! This is the only module of Sluice that signals a process it did not just
//! start itself: `clippy.toml` forbids `kill` and `killpg` elsewhere. It is
//! synchronous; [`Ending`] is advanced one step at a time, so the daemon can
//! drive it from async code and the reaper, the helpers and the runs without
//! a daemon from a plain loop.

use std::collections::{HashMap, HashSet};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;

/// Polling interval while waiting for a unit to disappear.
pub const POLL: Duration = Duration::from_millis(20);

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

/// Pid 0 (what `cgroup.procs` prints for a task whose pid the kernel cannot
/// translate, such as a dying one), 1 (init) and 2 (the kernel threads'
/// parent): never a job's process, and the roots under which every other
/// process descends.
#[must_use]
pub fn is_system_root(pid: u32) -> bool {
    pid <= 2
}

/// Parses the text of a `/proc/<pid>/stat`.
fn parse_stat(pid: u32, stat: &str) -> Option<Proc> {
    // The command name may hold spaces and parentheses: fields are counted
    // after the last one. Index 0 is the state, 19 the start time.
    let f: Vec<&str> = stat[stat.rfind(')')? + 1..].split_whitespace().collect();
    Some(Proc {
        pid,
        ppid: f.get(1)?.parse().unwrap_or(0),
        pgrp: f.get(2)?.parse().ok()?,
        start: f.get(19)?.parse().ok()?,
        zombie: matches!(*f.first()?, "Z" | "X"),
    })
}

/// Reads one process; `None` when it is gone.
#[must_use]
pub fn read_proc(proc_root: &Path, pid: u32) -> Option<Proc> {
    let stat = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    parse_stat(pid, &stat)
}

/// Every pid under `proc_root`.
fn all_pids(proc_root: &Path) -> impl Iterator<Item = u32> {
    std::fs::read_dir(proc_root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
}

/// True for a cgroup that no job process can have escaped to: outside the
/// user slice (the system, the root), the user manager's own `init.scope`
/// and the desktop session (`session.slice`). Chromium escapes into a scope
/// of `app.slice`.
#[must_use]
pub fn foreign_cgroup(cg: &str) -> bool {
    !cg.starts_with("/user.slice/")
        || cg.ends_with("/init.scope")
        || cg.contains("/session.slice/")
        || cg.ends_with("/session.slice")
}

/// The cgroup v2 path of `pid` (`/user.slice/...`, the `0::` line of
/// `/proc/<pid>/cgroup`); `None` when it is gone or has no v2 line.
#[must_use]
pub fn cgroup_of(proc_root: &Path, pid: u32) -> Option<String> {
    let text = std::fs::read_to_string(proc_root.join(pid.to_string()).join("cgroup")).ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix("0::"))
        .map(|p| p.trim().to_owned())
}

/// Sends `signal` to `pid` when it is still the process that started at
/// `start`: the pidfd pins the process, then its start time is checked.
#[allow(
    clippy::disallowed_methods,
    reason = "this module is the one that signals"
)]
pub fn signal_if_same(
    proc_root: &Path,
    pid: u32,
    start: u64,
    signal: nix::sys::signal::Signal,
) -> bool {
    use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
    let Some(signal) = Signal::from_named_raw(signal as i32) else {
        return false;
    };
    let Some(raw) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return false;
    };
    let Ok(fd) = pidfd_open(raw, PidfdFlags::empty()) else {
        return false;
    };
    let same = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat"))
        .ok()
        .and_then(|s| parse_stat(pid, &s))
        .is_some_and(|e| e.start == start);
    same && pidfd_send_signal(&fd, signal).is_ok()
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
    out
}

/// Ticks since boot now: the start time a process started now would show.
#[must_use]
pub fn boot_ticks() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/uptime").ok()?;
    let (secs, hundredths) = text.split_whitespace().next()?.split_once('.')?;
    let hundredths: u64 = hundredths.get(..2)?.parse().ok()?;
    Some(secs.parse::<u64>().ok()? * 100 + hundredths)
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

/// What a [`JobUnit`] is made of.
#[derive(Debug, Default, Clone)]
pub struct UnitSpec<'a> {
    /// Pid of the first process.
    pub leader: u32,
    /// Its start time, ticks.
    pub leader_ticks: Option<u64>,
    /// [`boot_ticks`] right before it was started, for when its own start
    /// time could not be read.
    pub spawned_at: Option<u64>,
    /// The leader shares the group of the process that started it: it has no
    /// group of its own to signal.
    pub shares_group: bool,
    /// The cgroup it was put in.
    pub leaf: Option<&'a Path>,
    /// Inodes of its output pipes ([`pipe_inode`]). Only pipes made for it:
    /// whoever holds the other end is taken for one of its processes.
    pub pipes: Vec<u64>,
    /// Also end processes that live outside the group and the leaf.
    pub end_escaped: bool,
}

/// The inode of a pipe; both of its ends share it.
pub fn pipe_inode(fd: impl AsFd) -> Option<u64> {
    nix::sys::stat::fstat(fd).ok().map(|s| s.st_ino)
}

/// The processes of one running job.
#[derive(Debug)]
pub struct JobUnit {
    proc_root: PathBuf,
    leader: u32,
    /// The leader's own group, named after it. When it has none, no process
    /// is in a group of this number unless it is the leader's.
    pgid: i32,
    shares_group: bool,
    leader_ticks: Option<u64>,
    /// No process of the job started before this.
    since: Option<u64>,
    leaf: Option<LeafId>,
    /// `pipe:[<inode>]` of the output pipes.
    pipes: Vec<u64>,
    end_escaped: bool,
}

impl JobUnit {
    /// The unit of a job that was just started.
    #[must_use]
    pub fn new(spec: &UnitSpec<'_>) -> Self {
        let leaf = spec.leaf.and_then(|dir| {
            let plain = dir.is_absolute()
                && dir
                    .components()
                    .all(|c| !matches!(c, std::path::Component::ParentDir));
            if !plain {
                return None;
            }
            let meta = std::fs::metadata(dir).ok()?;
            Some(LeafId {
                dir: dir.to_path_buf(),
                dev: meta.dev(),
                ino: meta.ino(),
            })
        });
        Self {
            proc_root: PathBuf::from("/proc"),
            leader: spec.leader,
            pgid: i32::try_from(spec.leader).unwrap_or(i32::MAX),
            shares_group: spec.shares_group,
            leader_ticks: spec.leader_ticks,
            since: spec.leader_ticks.or(spec.spawned_at),
            leaf,
            pipes: spec.pipes.clone(),
            end_escaped: spec.end_escaped,
        }
    }

    /// The unit of `child`, which was started at `spawned_at` with piped
    /// output and, unless `shares_group`, as the leader of its own group.
    /// Call it before taking the pipes.
    #[must_use]
    pub fn of_child(
        child: &Child,
        spawned_at: Option<u64>,
        shares_group: bool,
        end_escaped: bool,
    ) -> Self {
        let out = child.stdout.as_ref().and_then(pipe_inode);
        let err = child.stderr.as_ref().and_then(pipe_inode);
        Self::new(&UnitSpec {
            leader: child.id(),
            leader_ticks: read_proc(Path::new("/proc"), child.id()).map(|p| p.start),
            spawned_at,
            shares_group,
            leaf: None,
            pipes: out.into_iter().chain(err).collect(),
            end_escaped,
        })
    }

    /// The unit as one line of text, for a process that has to end it when
    /// this one is gone: `<leader> <ticks> <inode,inode|-> <0|1> [<leaf>]`.
    /// `None` when the leader's start time is unknown: it could not be told
    /// from another process later.
    #[must_use]
    pub fn to_line(&self) -> Option<String> {
        let pipes: Vec<String> = self.pipes.iter().map(u64::to_string).collect();
        let pipes = if pipes.is_empty() {
            "-".to_owned()
        } else {
            pipes.join(",")
        };
        let leaf = self
            .leaf
            .as_ref()
            .and_then(|l| l.dir.to_str())
            .filter(|l| !l.contains('\n'))
            .unwrap_or_default();
        Some(format!(
            "{} {} {pipes} {} {leaf}",
            self.leader,
            self.leader_ticks?,
            u8::from(self.end_escaped)
        ))
    }

    /// Reads [`JobUnit::to_line`]; the fields after the first two may be
    /// missing.
    #[must_use]
    pub fn from_line(line: &str) -> Option<Self> {
        let mut f = line.trim_end().splitn(5, ' ');
        let leader = f.next()?.parse().ok()?;
        let leader_ticks = Some(f.next()?.parse().ok()?);
        let pipes = f.next().unwrap_or("-");
        let end_escaped = f.next() == Some("1");
        let leaf = f.next().filter(|l| l.starts_with('/')).map(Path::new);
        Some(Self::new(&UnitSpec {
            leader,
            leader_ticks,
            leaf,
            pipes: pipes.split(',').filter_map(|p| p.parse().ok()).collect(),
            end_escaped,
            ..UnitSpec::default()
        }))
    }

    /// Pid of the leader.
    #[must_use]
    pub fn leader(&self) -> u32 {
        self.leader
    }

    /// Where the processes are read.
    #[must_use]
    pub fn proc_root(&self) -> &Path {
        &self.proc_root
    }

    /// The job's leaf while it is still the directory the job was put in.
    #[must_use]
    pub fn leaf(&self) -> Option<&Path> {
        let id = self.leaf.as_ref()?;
        let meta = std::fs::metadata(&id.dir).ok()?;
        (meta.dev() == id.dev && meta.ino() == id.ino).then_some(id.dir.as_path())
    }

    /// The pids in the leaf.
    #[must_use]
    pub fn leaf_members(&self) -> Vec<u32> {
        self.leaf().map_or_default(leaf_pids)
    }

    /// The leader, when its pid still names it.
    fn live_leader(&self) -> Option<Proc> {
        read_proc(&self.proc_root, self.leader)
            .filter(|p| self.leader_ticks.is_none_or(|t| p.start == t))
    }

    /// Whether the group still names processes of this job: a group id can
    /// only be reused once the group is empty, and then its leader is
    /// another process. A job without a group of its own has its leader.
    #[allow(
        clippy::disallowed_methods,
        reason = "this module is the one that signals"
    )]
    fn group_alive(&self) -> bool {
        if self.shares_group {
            return self.live_leader().is_some_and(|p| !p.zombie);
        }
        if self.pgid <= 1 || killpg(Pid::from_raw(self.pgid), None).is_err() {
            return false;
        }
        match (read_proc(&self.proc_root, self.leader), self.leader_ticks) {
            (Some(p), Some(ticks)) => p.start == ticks,
            _ => true,
        }
    }

    /// Whether anything of the job is left.
    #[must_use]
    pub fn is_left(&self) -> bool {
        self.group_alive() || !self.leaf_members().is_empty() || !self.output_holders().is_empty()
    }

    /// Sends `signal` to the job's process group (to the leader alone when
    /// it has no group of its own).
    #[allow(
        clippy::disallowed_methods,
        reason = "this module is the one that signals"
    )]
    pub fn signal_group(&self, signal: Signal) {
        if self.shares_group {
            if let Some(p) = self.live_leader() {
                signal_if_same(&self.proc_root, p.pid, p.start, signal);
            }
        } else if self.group_alive() {
            let _ = killpg(Pid::from_raw(self.pgid), signal);
        }
    }

    /// The processes that hold the job's output open. The process that reads
    /// it is this one; a direct child of this one other than the leader is
    /// another job between `fork` and `exec`, not a holder.
    #[must_use]
    pub fn output_holders(&self) -> Vec<Proc> {
        if self.pipes.is_empty() {
            return Vec::new();
        }
        let names: Vec<String> = self.pipes.iter().map(|i| format!("pipe:[{i}]")).collect();
        let own = std::process::id();
        let protected = ancestry(&self.proc_root, own);
        all_pids(&self.proc_root)
            .filter(|pid| {
                // Only the user's own processes can be read, and only they
                // can have inherited the pipe.
                std::fs::read_dir(self.proc_root.join(pid.to_string()).join("fd"))
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter_map(|fd| std::fs::read_link(fd.path()).ok())
                    .any(|target| names.iter().any(|n| target.as_os_str() == n.as_str()))
            })
            .filter_map(|pid| read_proc(&self.proc_root, pid))
            .filter(|p| may_belong(p, self.since, &protected))
            .filter(|p| p.ppid != own || p.pid == self.leader)
            .collect()
    }

    /// The processes that descend from the leader or from one of `known`
    /// (pid and start time), without the leader.
    fn descendants(&self, known: &HashMap<u32, u64>) -> HashMap<u32, u64> {
        let protected = ancestry(&self.proc_root, std::process::id());
        let table: HashMap<u32, Proc> = all_pids(&self.proc_root)
            .filter_map(|pid| Some((pid, read_proc(&self.proc_root, pid)?)))
            .collect();
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for p in table.values() {
            children.entry(p.ppid).or_default().push(p.pid);
        }
        let mut stack: Vec<u32> = known
            .iter()
            .filter(|&(pid, start)| table.get(pid).is_some_and(|p| p.start == *start))
            .map(|(&pid, _)| pid)
            .chain(self.live_leader().map(|p| p.pid))
            .collect();
        let mut out = HashMap::new();
        while let Some(pid) = stack.pop() {
            if let Some(p) = table.get(&pid).filter(|p| p.pid != self.leader)
                && (!may_belong(p, self.since, &protected) || out.insert(pid, p.start).is_some())
            {
                continue;
            }
            stack.extend(children.get(&pid).into_iter().flatten());
        }
        out
    }

    /// The members outside the process group that no live member can tell to
    /// end: their parent is gone, or was never part of the job. A parent
    /// that is alive got the signal and may forward it (pnpm, npm); telling
    /// the child too would reach it twice, which many programs take as
    /// "exit now".
    fn orphans(&self, members: &[Proc]) -> Vec<Proc> {
        members
            .iter()
            .filter(|p| p.pgrp != self.pgid && p.pid != self.leader)
            .filter(|p| {
                !read_proc(&self.proc_root, p.ppid).is_some_and(|parent| {
                    !parent.zombie
                        && (parent.pgrp == self.pgid
                            || parent.pid == self.leader
                            || members.iter().any(|m| m.pid == parent.pid))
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
        if p.pgrp == self.pgid || p.pid == self.leader || members.contains(&p.pid) {
            return true;
        }
        self.end_escaped
            && (self.leaf.is_none()
                || cgroup_of(&self.proc_root, p.pid).is_some_and(|cg| !foreign_cgroup(&cg)))
    }

    /// Who holds the output now, in words, and whether the job may end them.
    #[must_use]
    pub fn describe_holders(&self) -> Holders {
        let members: HashSet<u32> = self.leaf_members().into_iter().collect();
        let mut out = Holders::default();
        for p in self.output_holders() {
            let name = describe(&self.proc_root, p.pid);
            if self.may_end(&p, &members) {
                out.ended.push(name);
            } else {
                out.left.push(name);
            }
        }
        out
    }

    /// Ends the job from a plain loop: [`Ending`] to its end. `reap` is
    /// called at every step, to collect a leader that is a child of this
    /// process (a dead leader nobody collected keeps its group alive).
    /// Returns what was in the leaf and is not the job's.
    pub fn end_blocking(&self, grace: Duration, whole: bool, mut reap: impl FnMut()) -> Vec<u32> {
        let mut ending = Ending::begin(self, grace, whole);
        loop {
            reap();
            if ending.step(self) {
                return ending.refused;
            }
            std::thread::sleep(POLL);
        }
    }
}

/// Ends several jobs at the same time; returns the processes that were left
/// alone because they cannot be the jobs'.
pub fn end_all_blocking(units: &[JobUnit], grace: Duration) -> Vec<u32> {
    let mut running: Vec<(&JobUnit, Ending)> = units
        .iter()
        .map(|u| (u, Ending::begin(u, grace, true)))
        .collect();
    let mut refused = Vec::new();
    while !running.is_empty() {
        running.retain_mut(|(unit, ending)| {
            let done = ending.step(unit);
            if done {
                refused.append(&mut ending.refused);
            }
            !done
        });
        std::thread::sleep(POLL);
    }
    refused
}

/// Waits for `child` until `deadline`, then ends its unit. `None` when it had
/// to be ended; it has been collected then.
pub fn wait_deadline(
    child: &mut Child,
    unit: &JobUnit,
    deadline: Instant,
    grace: Duration,
) -> Option<ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL),
            Ok(None) | Err(_) => break,
        }
    }
    unit.end_blocking(grace, true, || {
        let _ = child.try_wait();
    });
    let _ = child.wait();
    None
}

/// The end of a job, one step at a time: SIGTERM to the group at once and,
/// once each, to the members outside it that were left without a live
/// parent; SIGKILL to everything after the grace.
#[derive(Debug)]
pub struct Ending {
    /// The whole unit, or only the group and the holders of the output.
    whole: bool,
    deadline: Instant,
    next_scan: Instant,
    /// Members already told to end.
    told: HashSet<(u32, u64)>,
    /// Members without a live parent at the last reading.
    orphaned: HashSet<(u32, u64)>,
    /// Descendants seen, when they are followed (a job without a leaf): one
    /// that loses its parent stays known.
    known: Option<HashMap<u32, u64>>,
    /// The group was seen empty: its number may name another one by now, so
    /// it is never signalled again.
    group_gone: bool,
    /// The group is gone: no need to look more often than every [`SCAN`].
    outside_only: bool,
    /// Everything was killed; when to stop waiting for it to disappear.
    killed: Option<Instant>,
    /// Processes in the leaf that cannot be the job's and were left alone.
    pub refused: Vec<u32>,
}

impl Ending {
    /// Starts ending `unit`: its group is told now. With `whole`, everything
    /// in the leaf ends too (without a leaf, every descendant that can be
    /// found); without it, only the group and the holders of the output.
    #[must_use]
    pub fn begin(unit: &JobUnit, grace: Duration, whole: bool) -> Self {
        let follow = whole && unit.end_escaped && unit.leaf_members().is_empty();
        // Before the signal: a child is only found through its parent.
        let known = follow.then(|| unit.descendants(&HashMap::new()));
        unit.signal_group(Signal::SIGTERM);
        let mut told = HashSet::new();
        if unit.shares_group {
            // No group to tell them all at once: one by one, as a group would.
            for (&pid, &start) in known.iter().flatten() {
                signal_if_same(&unit.proc_root, pid, start, Signal::SIGTERM);
                told.insert((pid, start));
            }
        }
        let now = Instant::now();
        Self {
            whole,
            deadline: now + grace,
            next_scan: now,
            told,
            orphaned: HashSet::new(),
            known,
            group_gone: false,
            outside_only: false,
            killed: None,
            refused: Vec::new(),
        }
    }

    /// The members outside the group that may be ended now.
    fn members(&mut self, unit: &JobUnit) -> Vec<Proc> {
        let inside: HashSet<u32> = unit.leaf_members().into_iter().collect();
        if let Some(known) = &mut self.known {
            *known = unit.descendants(known);
        }
        let holders = unit.output_holders();
        let mut pids: HashSet<u32> = holders.iter().map(|p| p.pid).collect();
        if self.whole {
            pids.extend(&inside);
            pids.extend(self.known.iter().flatten().map(|(pid, _)| pid));
        }
        let protected = ancestry(&unit.proc_root, std::process::id());
        pids.into_iter()
            .filter_map(|pid| read_proc(&unit.proc_root, pid))
            .filter(|p| !p.zombie && may_belong(p, unit.since, &protected))
            .filter(|p| unit.may_end(p, &inside))
            .collect()
    }

    /// Advances; true once it is over. Call it about every [`POLL`]. It
    /// reads `/proc` and is never longer than a few tens of milliseconds
    /// unless it has to kill a leaf member by member.
    pub fn step(&mut self, unit: &JobUnit) -> bool {
        let now = Instant::now();
        self.group_gone |= !unit.group_alive();
        if let Some(limit) = self.killed {
            return now >= limit || !self.whole || unit.leaf_members().is_empty();
        }
        if now >= self.deadline {
            self.kill(unit);
            self.killed = Some(now + EMPTY_WAIT);
            return !self.whole;
        }
        let alive = !self.group_gone || (self.whole && !unit.leaf_members().is_empty());
        if now < self.next_scan && (alive || self.outside_only) {
            return false;
        }
        let members = self.members(unit);
        if !alive && members.is_empty() {
            return true;
        }
        self.outside_only = !alive;
        let orphans = unit.orphans(&members);
        for p in &orphans {
            let key = (p.pid, p.start);
            // Seen without a parent twice in a row: a parent that forwards
            // the signal and ends had its time.
            if self.orphaned.contains(&key) && self.told.insert(key) {
                signal_if_same(&unit.proc_root, p.pid, p.start, Signal::SIGTERM);
            }
        }
        self.orphaned = orphans.iter().map(|p| (p.pid, p.start)).collect();
        self.next_scan = now + SCAN;
        false
    }

    /// SIGKILL to everything that is left.
    fn kill(&mut self, unit: &JobUnit) {
        let members = self.members(unit);
        if !self.group_gone {
            unit.signal_group(Signal::SIGKILL);
        }
        for p in members {
            signal_if_same(&unit.proc_root, p.pid, p.start, Signal::SIGKILL);
        }
        if self.whole
            && let Some(leaf) = unit.leaf()
        {
            self.refused = kill_leaf(&unit.proc_root, leaf, unit.since).refused;
        }
    }
}

#[cfg(test)]
mod tests;
