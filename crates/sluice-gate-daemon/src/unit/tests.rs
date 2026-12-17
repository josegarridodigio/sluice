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
    let unit = JobUnit::new(A, Some(100), None, Some(&f.leaf()), &[], true);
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
