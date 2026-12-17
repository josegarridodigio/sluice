use super::*;

/// A fake `/proc` and a fake leaf in a temporary directory: nothing here can
/// reach a real process (the pids are above the kernel's limit).
struct Fake {
    dir: tempfile::TempDir,
}

const A: u32 = 5_000_001;
const B: u32 = 5_000_002;

impl Fake {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("leaf")).unwrap();
        Self { dir }
    }

    fn proc_root(&self) -> PathBuf {
        self.dir.path().join("proc")
    }

    fn leaf(&self) -> PathBuf {
        self.dir.path().join("leaf")
    }

    fn proc(&self, pid: u32, parent: u32, start: u64) {
        let d = self.proc_root().join(pid.to_string());
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("stat"),
            format!("{pid} (x) S {parent} {pid} 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0 0\n"),
        )
        .unwrap();
    }

    fn members(&self, pids: &[u32]) {
        let text = pids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(self.leaf().join("cgroup.procs"), text).unwrap();
        std::fs::write(self.leaf().join("cgroup.kill"), "").unwrap();
    }

    fn killed_whole(&self) -> bool {
        std::fs::read_to_string(self.leaf().join("cgroup.kill")).unwrap() == "1"
    }
}

#[test]
fn a_leaf_with_only_the_jobs_processes_is_killed_whole() {
    let f = Fake::new();
    f.proc(A, 1, 100);
    f.proc(B, A, 150);
    // Pid 0 is a dying task the kernel cannot name, as after an OOM kill: it
    // must not keep the job from being killed.
    f.members(&[0, A, B]);
    let done = kill_leaf(&f.proc_root(), &f.leaf(), Some(100));
    assert!(done.killed && done.refused.is_empty());
    assert!(f.killed_whole());
}

/// 2026-11-11: a wrong reading had put the desktop session in a job's leaf.
#[test]
fn a_leaf_with_a_process_older_than_the_job_is_never_killed_whole() {
    let f = Fake::new();
    f.proc(A, 1, 100);
    f.proc(B, 1, 99);
    f.members(&[A, B]);
    let done = kill_leaf(&f.proc_root(), &f.leaf(), Some(100));
    assert_eq!(done.refused, [B]);
    assert!(!f.killed_whole());
}

#[test]
fn a_leaf_with_the_daemon_its_ancestors_or_init_is_never_killed_whole() {
    let me = std::process::id();
    for foreign in [me, A, 1, 2] {
        let f = Fake::new();
        // The daemon descends from A here.
        f.proc(me, A, 500);
        f.proc(A, 1, 400);
        f.proc(B, 1, 600);
        f.members(&[foreign, B]);
        let done = kill_leaf(&f.proc_root(), &f.leaf(), None);
        assert_eq!(done.refused, [foreign]);
        assert!(!f.killed_whole());
    }
}

#[test]
fn an_empty_leaf_is_left_alone_and_nested_cgroups_are_read() {
    let f = Fake::new();
    f.members(&[]);
    assert_eq!(
        kill_leaf(&f.proc_root(), &f.leaf(), Some(1)),
        LeafKill::default()
    );
    assert!(!f.killed_whole());
    let nested = f.leaf().join("a/b");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("cgroup.procs"), format!("{B}\n")).unwrap();
    f.proc(B, 1, 50);
    let done = kill_leaf(&f.proc_root(), &f.leaf(), Some(100));
    assert_eq!(done.refused, [B], "found below the leaf");
    assert!(!f.killed_whole());
}

#[test]
fn a_leaf_that_was_replaced_is_not_the_jobs() {
    let f = Fake::new();
    let unit = JobUnit::new(&UnitSpec {
        leader: A,
        leader_ticks: Some(100),
        leaf: Some(&f.leaf()),
        ..UnitSpec::default()
    });
    assert!(unit.leaf().is_some());
    // Keep the old directory alive so that its inode is not reused.
    std::fs::rename(f.leaf(), f.dir.path().join("old")).unwrap();
    std::fs::create_dir(f.leaf()).unwrap();
    assert!(unit.leaf().is_none());
}

#[test]
fn boot_ticks_are_the_clock_of_start_times() {
    let before = boot_ticks().unwrap();
    let mut child = std::process::Command::new("sleep")
        .arg("5")
        .spawn()
        .unwrap();
    let started = read_proc(Path::new("/proc"), child.id()).unwrap().start;
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        started >= before && started <= before + 500,
        "{before} {started}"
    );
}

/// `sh -c <script>` with piped output, in its own group unless `shared`.
fn start(script: &str, shared: bool) -> (Child, JobUnit) {
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};
    let mut c = Command::new("sh");
    c.args(["-c", script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if !shared {
        c.process_group(0);
    }
    let at = boot_ticks();
    let child = c.spawn().unwrap();
    let unit = JobUnit::of_child(&child, at, shared, true);
    (child, unit)
}

/// Reads the pid a script prints as its first line.
fn first_pid(child: &mut Child) -> u32 {
    use std::io::{BufRead as _, BufReader};
    let mut line = String::new();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    out.read_line(&mut line).unwrap();
    // Keep the reading end open: closing it is not what ends the process.
    std::mem::forget(out);
    line.trim().parse().unwrap()
}

fn is_gone(pid: u32) -> bool {
    (0..150).any(|_| {
        let gone = read_proc(Path::new("/proc"), pid).is_none_or(|p| p.zombie);
        if !gone {
            std::thread::sleep(POLL);
        }
        gone
    })
}

/// Without a cgroup: a process in a session of its own that let go of the
/// output is still found through its parent, with or without a group.
#[test]
fn a_deadline_ends_a_descendant_that_left_the_group_and_the_output() {
    for shared in [false, true] {
        let script = "setsid sh -c 'echo $$; exec sleep 41.25 >/dev/null 2>&1'; true";
        let (mut child, unit) = start(script, shared);
        let pid = first_pid(&mut child);
        let begun = Instant::now();
        let end = wait_deadline(&mut child, &unit, begun, Duration::from_secs(5));
        assert_eq!(end, None);
        assert!(is_gone(pid), "shared group: {shared}");
        assert!(
            begun.elapsed() < Duration::from_secs(4),
            "SIGTERM is enough"
        );
        assert!(!unit.is_left());
    }
}

/// The user's shell may start an agent from its rc files: with `end_escaped`
/// off only the group ends.
#[test]
fn without_end_escaped_only_the_group_ends() {
    let script = "setsid sh -c 'echo $$; exec sleep 2.25' & sleep 41.5";
    let (mut child, unit) = start(script, false);
    let unit = JobUnit {
        end_escaped: false,
        ..unit
    };
    let pid = first_pid(&mut child);
    let end = wait_deadline(&mut child, &unit, Instant::now(), Duration::from_secs(1));
    assert_eq!(end, None);
    assert!(read_proc(Path::new("/proc"), pid).is_some(), "left alone");
    assert!(is_gone(pid), "it ends by itself");
}

#[test]
fn a_command_that_ends_in_time_is_not_touched() {
    let (mut child, unit) = start("exit 3", false);
    let limit = Instant::now() + Duration::from_secs(20);
    let end = wait_deadline(&mut child, &unit, limit, Duration::from_secs(1));
    assert_eq!(end.and_then(|s| s.code()), Some(3));
}

#[test]
fn a_unit_survives_the_trip_through_a_line() {
    let f = Fake::new();
    let unit = JobUnit::new(&UnitSpec {
        leader: A,
        leader_ticks: Some(100),
        leaf: Some(&f.leaf()),
        pipes: vec![11, 12],
        end_escaped: true,
        ..UnitSpec::default()
    });
    let back = JobUnit::from_line(&unit.to_line().unwrap()).unwrap();
    assert_eq!(format!("{back:?}"), format!("{unit:?}"));
    // Without a leaf or pipes, and as earlier releases wrote it.
    for line in [format!("{A} 100 - 0 "), format!("{A} 100")] {
        let back = JobUnit::from_line(&line).unwrap();
        assert_eq!((back.leader, back.since), (A, Some(100)));
        assert!(back.leaf.is_none() && back.pipes.is_empty() && !back.end_escaped);
    }
    assert!(JobUnit::from_line("nonsense").is_none());
    // A leader that could not be told from another process is not written.
    let unknown = JobUnit::new(&UnitSpec {
        leader: A,
        ..UnitSpec::default()
    });
    assert_eq!(unknown.to_line(), None);
}

/// Without a group of its own there is no one signal for all: a child hears
/// the SIGTERM even when its parent stays and forwards nothing.
#[test]
fn without_a_group_every_descendant_is_told_at_once() {
    let script = "trap : TERM; sh -c 'echo $$; trap \"exit 0\" TERM; \
                  while :; do sleep 0.1; done' & while :; do sleep 0.1; done";
    let (mut child, unit) = start(script, true);
    let pid = first_pid(&mut child);
    let begun = Instant::now();
    let told = std::thread::spawn(move || (is_gone(pid), begun.elapsed()));
    let end = wait_deadline(&mut child, &unit, begun, Duration::from_secs(3));
    assert_eq!(end, None);
    let (gone, after) = told.join().unwrap();
    assert!(gone && after < Duration::from_secs(2), "{after:?}");
}

#[test]
fn a_leaf_path_that_climbs_is_not_taken() {
    let f = Fake::new();
    for dir in [f.leaf().join("../leaf"), PathBuf::from("leaf")] {
        let unit = JobUnit::new(&UnitSpec {
            leader: A,
            leaf: Some(&dir),
            ..UnitSpec::default()
        });
        assert!(unit.leaf().is_none(), "{}", dir.display());
    }
}
