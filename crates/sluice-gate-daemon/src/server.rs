//! Socket listener, protocol handling, subscribers, scheduling loop and
//! daemon lifecycle.
//!
//! Design: `kb/sluice/design/protocol.md` (wire protocol),
//! `kb/sluice/design/scheduler.md` (coalescing, admission, subscribers) and
//! `kb/sluice/design/executor.md` (lifecycle, executor, persistence) and
//! `kb/sluice/design/psi-admission.md` (load-aware admission).
//!
//! Concurrency model: one task per connection, one scheduling task, one
//! task per started job, one heartbeat task and (when PSI admission is on)
//! one PSI sampling task. Shared state lives in [`Shared`] behind
//! `std::sync::Mutex`es (scheduler state, then store; always taken in that
//! order and never held across an `.await`; the PSI admission mutex is
//! never held together with another one).
//! Each job has a `broadcast` channel of [`JobEvent`]s; every subscriber
//! rewrites them into [`ServerMessage`]s carrying its own request id.
//!
//! Extensions ([`Extension`], e.g. the merge queue) get one long-lived task
//! each and a [`DaemonHandle`]; `queue-*` requests are routed to them.

mod extension;
mod stalls;

pub use extension::{
    BoxFuture, DaemonHandle, Extension, ExtensionCtx, LeaseFence, RunSubscription, StoreError,
    Vouch,
};

use std::collections::{BTreeMap, HashMap};
use std::fs::{DirBuilder, File, OpenOptions};
use std::future::Future;
use std::hash::BuildHasher;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use sha2::{Digest, Sha256};
pub use sluice_gate_core::config::{AdmissionConfig, LastSubscriberGone, UserConfig};
use sluice_gate_core::dirs::{job_id as new_job_id, now_ms};
use sluice_gate_core::git::{self, RepoPaths};
use sluice_gate_core::key::{CacheKey, command_with_args, normalize_cmd};
use sluice_gate_core::marker::{Lookup, Marker, MarkerStore, MissRecord};
use sluice_gate_core::{CACHE_FORMAT_VERSION, JOB_ENV_VAR, tree};
use sluice_gate_proto::{
    self as proto, BudgetInfo, Caller, ClientEvent, ClientMessage, DaemonInfo, ErrorCode,
    ExecRequest, ExecSignal, FEATURE_EXEC, FEATURE_QUEUE_ONLY, JOB_KIND_EXEC, MAX_LINE_BYTES,
    Outcome, OutcomeStatus, PROTOCOL_VERSION, QueuedJob, RunRequest, RunningJob,
    STATUS_SCHEMA_VERSION, ServerMessage, StatusReport,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, broadcast, mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, interval_at, sleep, timeout};

use crate::ceiling::{self, CeilingJob};
use crate::containment::{self, Containment, ContainmentSetup};
use crate::executor::{
    self, ExecSpec, ExecStatus, Finished, IoPriority, Launch, ProcessInfo, RunningHandle, Sink,
};
use crate::guard::{self, Guard, GuardJob, Sample as GuardSample, Victim};
use crate::interventions::{self, InterventionRow};
use crate::memkill;
use crate::memory::{self, PeakCache, PeakSample, WorkingSet};
use crate::psi::{self, Admission};
use crate::reaper::Reaper;
pub use crate::reaper::ReaperCommand;
use crate::sampler::{self, JobUsage, Utilisation};
use crate::scheduler::{
    self as sched, Class, Enqueued, HeadReservation, JobSpec, Policy, Pressure, Scheduler,
};
use crate::settle;
use crate::stall::StallWatch;
use crate::store::{
    CpuAudit, FinishMeta, GateMemory, GateStat, JobPressure, JobRow, JobState, OutsideGrowth,
    QueuedMeta, RequestRow, Store,
};
use crate::telemetry;
use crate::unit::{JobUnit, UnitSpec};
use crate::{Error, Result};
use sluice_gate_core::config::{Fairness, QueueOrder, auto_ceiling};

/// Name of the lease row held by the running daemon.
pub const LEASE_NAME: &str = "daemon";
/// Lease validity, renewed by the heartbeat.
const LEASE_TTL_MS: u64 = 90_000;
/// Heartbeat period.
const HEARTBEAT: Duration = Duration::from_secs(15);
/// Period of `progress` events.
const PROGRESS_EVERY: Duration = Duration::from_secs(5);
/// Maximum time a client may take to send `hello` and its request.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Capacity of each job's event channel.
const CHANNEL_CAPACITY: usize = 64;
/// Fallback admission tick (head reservation depends on elapsed time).
const ADMIT_TICK: Duration = Duration::from_secs(1);
/// How often old logs are pruned while the daemon runs.
const PRUNE_EVERY_MS: u64 = 24 * 60 * 60 * 1000;
/// Time given to open connections to flush their last message on exit.
const CONNECTION_DRAIN: Duration = Duration::from_secs(2);
/// How long the daemon waits for extension tasks to return once stopping.
const EXTENSION_GRACE: Duration = Duration::from_secs(10);
/// Timeout used when a gate has `timeout_ms = 0` (no timeout): ten years.
const NO_TIMEOUT: Duration = Duration::from_hours(10 * 365 * 24);

/// Everything the daemon needs to run; built by the CLI from the user config.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    /// Unix socket to listen on.
    pub socket_path: PathBuf,
    /// Lock file held (`flock`) for the daemon's whole life.
    pub lock_path: PathBuf,
    /// SQLite database.
    pub db_path: PathBuf,
    /// Directory of job logs (`<job-id>.log`).
    pub logs_dir: PathBuf,
    /// Budget units.
    pub budget: u32,
    /// Head-of-line reservation threshold.
    pub head_reserve_after: Duration,
    /// Per-repository caps (`budget_share_max`), keyed by toplevel.
    pub repo_caps: BTreeMap<PathBuf, u32>,
    /// CPU niceness of gate processes.
    pub nice: u8,
    /// I/O priority of gate processes.
    pub ionice: Option<IoPriority>,
    /// What to do when the last subscriber of a job disconnects.
    pub last_subscriber_gone: LastSubscriberGone,
    /// Logs of finished jobs older than this are deleted.
    pub log_retention: Duration,
    /// Lines of log tail sent in `done` and by default in `logs`.
    pub tail_lines: usize,
    /// Marker time to live (double-check before start, prune after write).
    pub marker_ttl: Duration,
    /// Sluice version (welcome, status, markers).
    pub version: String,
    /// PSI admission settings (`[admission]`).
    pub admission: AdmissionConfig,
    /// Directory holding the PSI files `cpu` and `memory` (normally
    /// [`psi::DEFAULT_ROOT`]; tests point it at a temporary directory).
    pub psi_root: PathBuf,
    /// The proc filesystem read by the samplers (`stat`, `self/status`,
    /// `<pid>/task/<tid>/schedstat`); normally `/proc`, tests use a fake tree.
    pub proc_root: PathBuf,
    /// The loaded user config, exposed to extensions through
    /// [`DaemonHandle::config`] (the fields above are derived from it).
    pub user: UserConfig,
    /// Log level reporting and `daemon.log` rotation.
    pub log: LogSettings,
    /// Extensions plugged into the daemon (the merge queue); empty for a
    /// plain daemon.
    pub extensions: Vec<Arc<dyn Extension>>,
    /// The gate reaper to start ([`crate::reaper`]); `None` leaves gates of
    /// a daemon that dies to the next daemon's start-up reconciliation.
    pub reaper: Option<ReaperCommand>,
    /// Resource containment (cgroups through the systemd user manager,
    /// ADR-0017); `None` runs as 0.4.1 without detection. The CLI sets it
    /// when `[containment] enabled` is true; the daemon still falls back to
    /// no containment when the machine does not allow it.
    pub containment: Option<ContainmentSetup>,
    /// Timing of the stalled-job detection (ADR-0024); the default is the
    /// production setting, tests lower the floors and the cadence.
    pub stall: crate::stall::Tuning,
}

/// How many rotated generations of `daemon.log` are kept (`.1` to `.3`).
pub const DAEMON_LOG_KEEP: usize = 3;

/// Logging facts the daemon reports and acts on. The default (used by
/// tests and foreground runs) reports nothing and never rotates.
#[derive(Debug, Clone, Default)]
pub struct LogSettings {
    /// Active log filter, shown by `sluice status`.
    pub level: Option<String>,
    /// The `daemon.log` file that stdout and stderr were redirected to when
    /// the daemon detached; `None` when it logs to a terminal.
    pub file: Option<PathBuf>,
    /// Rotate `file` when it grows beyond this many bytes (0 = never).
    pub max_bytes: u64,
}

/// Extra time, after [`executor::KILL_GRACE`], that a job gets to exit
/// after a forwarded signal before its whole group is terminated.
const SIGNAL_ESCALATE_AFTER: Duration = Duration::from_secs(5);

/// Event of one job, broadcast to all its subscribers.
#[derive(Debug, Clone)]
enum JobEvent {
    Started {
        started_at: u64,
        spool: Option<PathBuf>,
    },
    Progress {
        elapsed_ms: u64,
        log_bytes: u64,
        /// How long the job has shown no progress, while it is stalled.
        stalled_ms: Option<u64>,
    },
    /// The outcome and the job's start time (each subscriber derives its
    /// own `queue_wait_ms` from it).
    Done(Box<Outcome>, Option<u64>),
}

/// Key of a gate's learned statistics: repository identity, gate name and
/// [`cmd_hash`].
type StatsKey = sched::LearnKey;

/// Recent measured runs of each gate (newest last, at most
/// [`sched::LEARN_WINDOW`]): `(demand_milli, wall_ms)`, without a demand when
/// it was probably not measured ([`GateStat::taught_demand`]).
#[derive(Debug, Default)]
struct StatsCache(HashMap<StatsKey, std::collections::VecDeque<(Option<u32>, u64)>>);

impl StatsCache {
    fn push(&mut self, key: StatsKey, demand_milli: Option<u32>, wall_ms: u64) {
        let runs = self.0.entry(key).or_default();
        runs.push_back((demand_milli, wall_ms));
        while runs.len() > sched::LEARN_WINDOW {
            runs.pop_front();
        }
    }

    /// `(demands, expected_ms)` of a key.
    fn history(&self, key: &StatsKey) -> (Vec<u32>, Option<u64>) {
        let Some(runs) = self.0.get(key) else {
            return (Vec::new(), None);
        };
        let demands: Vec<u32> = runs.iter().filter_map(|r| r.0).collect();
        let walls: Vec<u64> = runs.iter().map(|r| r.1).collect();
        (demands, sched::expected_ms(&walls))
    }
}

/// 16 hex of SHA-256 over the normalised command, NUL, and the extra
/// arguments joined by NUL (ADR-0011 M2: a new command or filter starts a
/// new history).
fn cmd_hash(cmd: &str, extra: &[String]) -> String {
    let mut h = Sha256::new();
    h.update(normalize_cmd(cmd).as_bytes());
    h.update(b"\0");
    h.update(extra.join("\0").as_bytes());
    h.finalize()
        .iter()
        .take(8)
        .fold(String::with_capacity(16), |mut s, b| {
            use std::fmt::Write as _;
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// What a job runs: a gate (`run`) or an arbitrary command (`exec`).
#[derive(Debug, Clone)]
enum JobRequest {
    Gate(Arc<RunRequest>),
    Exec(Arc<ExecRequest>),
}

impl JobRequest {
    /// Gate name, or `exec:<label>` for exec jobs (what v0.2 clients show).
    fn name(&self) -> String {
        match self {
            Self::Gate(r) => r.gate.name.clone(),
            Self::Exec(r) => format!("exec:{}", r.label),
        }
    }

    fn caller(&self) -> Caller {
        match self {
            Self::Gate(r) => r.caller,
            Self::Exec(r) => r.caller,
        }
    }

    fn is_exec(&self) -> bool {
        matches!(self, Self::Exec(_))
    }

    /// `(kind, label)` for `status`: `None` for gates.
    fn kind_label(&self) -> (Option<String>, Option<String>) {
        match self {
            Self::Gate(_) => (None, None),
            Self::Exec(r) => (Some(JOB_KIND_EXEC.to_owned()), Some(r.label.clone())),
        }
    }
}

/// A job known to the daemon (queued or running).
#[derive(Debug)]
struct JobEntry {
    request: JobRequest,
    queued_at: u64,
    events: broadcast::Sender<JobEvent>,
    coalesced: u32,
    cancelled: bool,
    handle: Option<RunningHandle>,
    /// Start time (unix ms) once `started` was broadcast; late coalescers get
    /// a `started` of their own from it.
    started_at: Option<u64>,
    /// Spool of an exec job once started (sent to late coalescers too).
    spool: Option<PathBuf>,
    /// The spawned leader, once started (signal forwarding).
    process: Option<ProcessInfo>,
    /// Exec coalescing identity, removed from [`State::exec_inflight`] on finish.
    exec_identity: Option<String>,
    /// Learned-statistics key (gates and `exec` jobs).
    stats_key: Option<StatsKey>,
    /// CPU demand sampled while running.
    usage: JobUsage,
    /// Why the job was killed, when Sluice killed it.
    killed_by: Option<&'static str>,
    /// The message of a job the memory guard cancelled (replaces the generic
    /// "was killed" text when the job ends).
    guard_message: Option<String>,
    /// Progress record of the stalled-job detection, from the first read.
    stall: Option<StallWatch>,
    /// Memory outside gate jobs while it runs (ADR-0026).
    outside: memory::OutsideTrack,
    /// Memory pressure, swap and escaped processes of the job (ADR-0028).
    telemetry: telemetry::JobTelemetry,
}

/// What [`register`] hands to the connection handler.
struct Registered {
    job_id: String,
    coalesced: bool,
    position: usize,
    weight: u32,
    /// Configured weight after the clamp.
    weight_cfg: u32,
    /// Expected run time from history.
    expected_ms: Option<u64>,
    /// When this request reached the scheduler.
    attached_at: u64,
    /// `job_requests` row of this request.
    request_row: Option<i64>,
    /// `Some` when the request joined a job that has already started.
    started_at: Option<u64>,
    /// Spool of an exec job that has already started.
    spool: Option<PathBuf>,
    events: broadcast::Receiver<JobEvent>,
}

/// Mutable scheduling state.
#[derive(Debug)]
struct State {
    sched: Scheduler,
    jobs: HashMap<String, JobEntry>,
    /// Exec coalescing identity (`--coalesce-key`, cwd, argv) to job id.
    exec_inflight: HashMap<String, String>,
    accepting: bool,
    refusal: &'static str,
}

/// State shared by every task of one daemon run.
#[derive(Debug)]
struct Shared {
    config: DaemonConfig,
    instance: String,
    pid: u32,
    started_at: String,
    state: Mutex<State>,
    store: Mutex<Store>,
    psi: Mutex<Admission>,
    /// Admission settling after a memory kill (ADR-0026; never held
    /// together with another mutex).
    settle: Mutex<settle::Settle>,
    /// Utilisation sampler (never held together with another mutex).
    util: Mutex<Utilisation>,
    /// Learned gate statistics (never held together with another mutex).
    stats: Mutex<StatsCache>,
    /// Recent working sets of each gate, for the expected peak of memory-aware
    /// admission (never held together with another mutex).
    peaks: Mutex<PeakCache>,
    /// Growth outside gates during the newest heavy jobs, newest first
    /// (ADR-0026; never held together with another mutex).
    growth: Mutex<std::collections::VecDeque<u64>>,
    /// The opt-in memory guard (never held together with another mutex).
    guard: Mutex<Guard>,
    /// Writes the kernel ceiling of every job leaf (ADR-0027).
    ceiling: ceiling::Writer,
    /// Writes the swap ceiling of every job leaf (ADR-0028).
    swap_ceiling: ceiling::Writer,
    /// Jobs whose ceiling already fell below their usage, logged once (never
    /// held together with another mutex).
    ceiling_cut: Mutex<std::collections::HashSet<String>>,
    /// The cgroup standing for the user's desktop session (ADR-0028), read
    /// only; `None` when the daemon runs under no user manager.
    session_dir: Option<PathBuf>,
    /// The session's last memory pressure and its warning state (never held
    /// together with another mutex).
    session: Mutex<(Option<telemetry::Pressure>, telemetry::SessionWatch)>,
    /// CPUs of the daemon's affinity mask (`None`: every CPU of `/proc/stat`).
    allowed_cpus: Option<std::collections::BTreeSet<u32>>,
    /// CPUs available to the daemon, for `status`.
    cpus: u32,
    wake: Notify,
    idle: Notify,
    stop: watch::Sender<Option<bool>>,
    /// Lease token (fencing value of [`LeaseFence`]).
    token: String,
    /// Cleared when a heartbeat finds the lease lost.
    lease_held: AtomicBool,
    /// Turns `true` when the daemon starts stopping.
    shutting_down: watch::Sender<bool>,
    /// The daemon's environment sanitised for gate processes.
    sanitised_env: BTreeMap<String, String>,
    /// Extensions whose `on_start` succeeded; set before the socket is bound.
    extensions: OnceLock<Extensions>,
    /// Connection id counter.
    next_conn: AtomicU64,
    /// The gate reaper, when it could be started.
    reaper: Option<Reaper>,
    /// The daemon's cgroups, when containment is on and available.
    containment: Option<Containment>,
    /// Why containment is off, when it was configured but is not running
    /// (shown by `status`; `None` when it runs or was never set up).
    containment_off: Option<String>,
    /// Monotonic time of the last stall read ([`stalls::due`]).
    stall_last: AtomicU64,
}

/// Extensions after start-up.
#[derive(Debug, Default)]
struct Extensions {
    active: Vec<Arc<dyn Extension>>,
    /// `on_start` errors of disabled extensions.
    failures: Vec<String>,
    /// Concatenated features of the active extensions.
    features: Vec<String>,
}

/// The admission policy of a daemon: budget and caps from `config`, the
/// ADR-0011 switches from `[scheduler]` and `[admission]`.
fn policy(config: &DaemonConfig) -> Policy {
    let budget = config.budget.max(1);
    let s = &config.user.scheduler;
    let a = &config.admission;
    Policy {
        budget,
        cap: Policy::cap_for(budget, a.overcommit),
        head_reserve_after_ms: duration_ms(config.head_reserve_after),
        overcommit_interval_ms: duration_ms(a.overcommit_interval),
        sample_tick_ms: duration_ms(a.psi_poll_interval),
        order: match s.order {
            QueueOrder::Fifo => sched::Order::Fifo,
            QueueOrder::Sjf => sched::Order::Sjf,
        },
        fairness: s.fairness == Fairness::Lane,
        human_first: s.human_first,
        learned_weights: s.learned_weights,
        repo_caps: config.repo_caps.clone(),
        reservation: HeadReservation::backfill(s.backfill),
    }
}

impl State {
    fn new(config: &DaemonConfig) -> Self {
        Self {
            sched: Scheduler::with_policy(policy(config)),
            jobs: HashMap::new(),
            exec_inflight: HashMap::new(),
            accepting: true,
            refusal: "",
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    /// Runs one synchronous store operation, logging failures.
    fn store<R>(&self, what: &str, f: impl FnOnce(&Store) -> Result<R>) -> Option<R> {
        match f(&lock(&self.store)) {
            Ok(r) => Some(r),
            Err(e) => {
                tracing::warn!("store: {what}: {e}");
                None
            }
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn extensions(&self) -> &Extensions {
        static EMPTY: Extensions = Extensions {
            active: Vec::new(),
            failures: Vec::new(),
            features: Vec::new(),
        };
        self.extensions.get().unwrap_or(&EMPTY)
    }
}

/// The daemon's own environment made neutral (`env::daemon_env`, the
/// allowlist of ADR-0030, so a daemon started by hand or by an older client
/// matches an autostarted one) and sanitised like a client's
/// `child_env`; falls back to dropping `GIT_*` and `CLAUDE*` when git cannot
/// list its local variables.
fn sanitised_env() -> BTreeMap<String, String> {
    let env: BTreeMap<String, String> = sluice_gate_core::config::process_env();
    let (detection, pass) = sluice_gate_core::config::UserConfig::load(&env)
        .map_or_default(|u| (u.agent_detection, u.daemon.pass_env));
    let env = sluice_gate_core::env::daemon_env(&env, &detection, &pass);
    git::child_env(&env).unwrap_or_else(|e| {
        tracing::warn!("cannot sanitise the environment through git: {e}");
        env.into_iter()
            .filter(|(k, _)| !k.starts_with("GIT_") && !k.starts_with("CLAUDE"))
            .collect()
    })
}

/// Runs every extension's `on_start`; failed ones are disabled.
async fn start_extensions(shared: &Arc<Shared>) {
    let handle = DaemonHandle {
        shared: Arc::clone(shared),
    };
    let mut ext = Extensions::default();
    for e in &shared.config.extensions {
        match e.on_start(&handle).await {
            Ok(()) => {
                ext.features
                    .extend(e.features().iter().map(|f| (*f).to_owned()));
                ext.active.push(Arc::clone(e));
            }
            Err(err) => {
                tracing::error!(extension = ?e, "extension failed to start: {err:#}");
                ext.failures.push(format!("{err:#}"));
            }
        }
    }
    let _ = shared.extensions.set(ext);
}

fn rfc3339(ms: u64) -> String {
    humantime::format_rfc3339_seconds(UNIX_EPOCH + Duration::from_millis(ms)).to_string()
}

fn io_err(context: impl Into<String>) -> impl FnOnce(std::io::Error) -> Error {
    let context = context.into();
    move |source| Error::Io { context, source }
}

/// Takes the daemon lease, reclaiming first one left by a dead daemon.
fn take_lease(store: &Store, owner: &str, token: &str, now: u64) -> Result<bool> {
    reclaim_dead_lease(store, owner)?;
    store.acquire_lease(LEASE_NAME, owner, token, now, LEASE_TTL_MS)
}

/// Frees the lease of a previous daemon of this user that died without
/// releasing it (SIGKILL, OOM, power loss of the process): its `uid:pid`
/// owner no longer exists or is a zombie. Without this a restart after a
/// crash was refused for the whole lease TTL (90 s). The caller holds the
/// daemon `flock`, and a live owner (or one of another user, or an owner
/// string that does not parse) is never touched, so an unexpired lease of a
/// running daemon is still never stolen.
fn reclaim_dead_lease(store: &Store, owner: &str) -> Result<()> {
    let Some((cur_owner, cur_token, _, _)) = store.lease(LEASE_NAME)? else {
        return Ok(());
    };
    if cur_owner == owner {
        return Ok(());
    }
    let Some((uid, pid)) = cur_owner
        .split_once(':')
        .and_then(|(u, p)| Some((u.parse::<u32>().ok()?, p.parse::<u32>().ok()?)))
    else {
        return Ok(());
    };
    if uid == current_uid() && process_is_gone(pid) {
        tracing::warn!(
            previous = %cur_owner,
            "the previous daemon died without releasing its lease; reclaiming it"
        );
        store.release_lease(LEASE_NAME, &cur_token)?;
    }
    Ok(())
}

/// True when `pid` does not exist or is a zombie.
fn process_is_gone(pid: u32) -> bool {
    if pid <= 1 || pid == std::process::id() {
        return false;
    }
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // "<pid> (<comm>) <state> ...": the state follows the last ')'.
        Ok(stat) => stat
            .rfind(')')
            .and_then(|i| stat[i + 1..].split_whitespace().next())
            .is_some_and(|state| state == "Z" || state == "X"),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

fn current_uid() -> u32 {
    std::fs::metadata("/proc/self").map_or(0, |m| m.uid())
}

fn random_token(pid: u32) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let a = std::collections::hash_map::RandomState::new().hash_one((nanos, pid));
    let b = std::collections::hash_map::RandomState::new().hash_one(a);
    format!("{a:016x}{b:016x}")
}

fn ensure_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(io_err(format!("creating {}", parent.display())))?;
    }
    Ok(())
}

fn take_lock(path: &Path) -> Result<Flock<File>> {
    ensure_parent(path)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(io_err(format!("opening {}", path.display())))?;
    Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, errno)| {
        if errno == Errno::EWOULDBLOCK {
            Error::AlreadyRunning(path.to_path_buf())
        } else {
            Error::Io {
                context: format!("locking {}", path.display()),
                source: errno.into(),
            }
        }
    })
}

/// Reconciles every job row a previous instance left `running` (it died
/// without finishing them: SIGKILL, OOM, crash): what is left of them, in
/// their process group or in their cgroup leaf (ADR-0031), is ended (SIGTERM,
/// 5 s, SIGKILL; never a reused pid), then the rows are closed as `killed`
/// (queued rows as `orphaned`). Only the leaves of these jobs: one of a job
/// that had finished may hold processes its user keeps on purpose
/// (`reclaim_escaped = false`).
async fn reconcile_orphans(
    store: &Mutex<Store>,
    instance: &str,
    containment: Option<&Containment>,
) -> Result<()> {
    let jobs = containment.map(|c| c.tree().layout.jobs_dir());
    let orphans = lock(store).orphans(instance)?;
    let units: Vec<JobUnit> = orphans
        .iter()
        .filter_map(|row| {
            let leaf = jobs.as_ref().map(|dir| dir.join(&row.id));
            let unit = orphan_unit(row, leaf.as_deref())?;
            if unit.is_left() {
                tracing::warn!(job = %row.id, gate = %row.gate, pgid = unit.leader(), "killing what is left of a job of a previous daemon");
                Some(unit)
            } else {
                tracing::info!(job = %row.id, gate = %row.gate, pgid = unit.leader(), "job of a previous daemon is no longer running");
                None
            }
        })
        .collect();
    end_orphans(units).await?;
    if let Some(c) = containment {
        for row in &orphans {
            c.release_job(&row.id);
        }
    }
    let (killed, orphaned) = lock(store).close_orphans(instance, now_ms())?;
    if killed + orphaned > 0 {
        tracing::info!(
            "closed {killed} running job(s) of previous daemons as killed and {orphaned} queued one(s) as orphaned"
        );
    }
    Ok(())
}

/// The unit of a job a previous daemon left running; `None` when its leader
/// was not recorded well enough to be told from another process.
fn orphan_unit(row: &JobRow, leaf: Option<&Path>) -> Option<JobUnit> {
    Some(JobUnit::new(&UnitSpec {
        leader: u32::try_from(row.pgid?).ok().filter(|&p| p > 1)?,
        leader_ticks: Some(row.proc_start_ticks?),
        leaf,
        ..UnitSpec::default()
    }))
}

async fn end_orphans(units: Vec<JobUnit>) -> Result<()> {
    if units.is_empty() {
        return Ok(());
    }
    let refused = tokio::task::spawn_blocking(move || {
        crate::unit::end_all_blocking(&units, executor::KILL_GRACE)
    })
    .await
    .map_err(|e| Error::Io {
        context: "ending orphaned jobs".to_owned(),
        source: std::io::Error::other(e),
    })?;
    crate::unit::report_refused(Path::new("a previous daemon's"), &refused);
    Ok(())
}

/// Starts the gate reaper of `config`, if any; a failure only costs the
/// prompt cleanup after a daemon death (reconciliation still runs).
fn start_reaper(config: &DaemonConfig) -> Option<Reaper> {
    let cmd = config.reaper.as_ref()?;
    match Reaper::spawn(cmd) {
        Ok(r) => {
            tracing::info!(pid = r.pid(), "gate reaper started");
            Some(r)
        }
        Err(e) => {
            tracing::warn!(
                "cannot start the gate reaper ({e}); if this daemon dies, its gates live on \
                 until the next daemon starts"
            );
            None
        }
    }
}

/// Lets the reaper exit (nothing is registered any more).
fn close_reaper(shared: &Shared) {
    if let Some(r) = &shared.reaper {
        r.close();
    }
}

/// Rotates `daemon.log` when it exceeds the cap, then points stdout and
/// stderr (which tracing writes to) at the fresh file with the safe
/// `dup2` wrappers, so nothing keeps appending to the renamed file.
fn rotate_daemon_log(settings: &LogSettings) {
    let Some(path) = &settings.file else { return };
    match sluice_gate_core::logfile::rotate_if_larger(path, settings.max_bytes, DAEMON_LOG_KEEP) {
        Ok(false) => {}
        Ok(true) => {
            let reopened = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|file| {
                    nix::unistd::dup2_stdout(&file)?;
                    nix::unistd::dup2_stderr(&file)?;
                    Ok(())
                });
            match reopened {
                Ok(()) => tracing::info!("rotated {}", path.display()),
                Err(e) => tracing::warn!("rotated {} but cannot reopen it: {e}", path.display()),
            }
        }
        Err(e) => tracing::warn!("cannot rotate {}: {e}", path.display()),
    }
}

/// Gate statistics of keys unseen this long are deleted by the daily prune.
const GATE_STATS_RETENTION_MS: u64 = 90 * 24 * 60 * 60 * 1000;

fn prune_gate_stats(shared: &Shared, now: u64) {
    let unseen_since = now.saturating_sub(GATE_STATS_RETENTION_MS);
    if let Some(n) = shared.store("pruning gate statistics", |s| {
        Ok(s.prune_gate_stats(unseen_since)? + s.prune_gate_memory(unseen_since)?)
    }) && n > 0
    {
        tracing::info!("deleted {n} gate statistics row(s) of commands unseen for 90 days");
    }
}

fn prune_logs(shared: &Shared) {
    rotate_daemon_log(&shared.config.log);
    prune_gate_stats(shared, now_ms());
    let cutoff = now_ms()
        .saturating_sub(u64::try_from(shared.config.log_retention.as_millis()).unwrap_or(u64::MAX));
    if let Some(n) = shared.store("pruning logs", |s| {
        s.prune_logs(&shared.config.logs_dir, cutoff)
    }) && n > 0
    {
        tracing::info!("deleted {n} old log file(s)");
    }
}

/// The learned statistics kept in the database (last runs of every key).
fn load_stats(store: &Store) -> StatsCache {
    let mut stats = StatsCache::default();
    match store.gate_stats_recent(sched::LEARN_WINDOW) {
        Ok(rows) => {
            for r in rows {
                let demand = r.taught_demand();
                stats.push((r.repo, r.gate, r.cmd_hash), demand, r.wall_ms);
            }
        }
        Err(e) => tracing::warn!("cannot load the gate statistics: {e}"),
    }
    stats
}

/// The working sets kept in the database (last runs of every key).
fn load_peaks(store: &Store) -> PeakCache {
    let mut peaks = PeakCache::default();
    match store.gate_memory_recent(memory::PEAK_WINDOW) {
        Ok(rows) => {
            for r in rows {
                peaks.push(
                    (r.repo, r.gate, r.cmd_hash),
                    PeakSample {
                        anon_peak_bytes: r.anon_peak_bytes,
                        killed: r.oom_killed,
                    },
                );
            }
        }
        Err(e) => tracing::warn!("cannot load the gate working sets: {e}"),
    }
    match store.gate_bounds_recent(memory::PEAK_WINDOW) {
        Ok(rows) => {
            for r in rows {
                peaks.push_bound((r.repo, r.gate, r.cmd_hash), r.anon_peak_bytes);
            }
        }
        Err(e) => tracing::warn!("cannot load the gate memory lower bounds: {e}"),
    }
    // Jobs rows can be pruned: a key without a known weight is no prior.
    match store.gate_memory_weights() {
        Ok(rows) => {
            for (repo, gate, cmd_hash, weight) in rows {
                peaks.set_weight((repo, gate, cmd_hash), weight);
            }
        }
        Err(e) => tracing::warn!("cannot load the weights of the gate working sets: {e}"),
    }
    peaks
}

/// The growth outside gates of the newest heavy jobs, newest first.
fn load_growth(store: &Store) -> std::collections::VecDeque<u64> {
    store
        .outside_growth_recent(memory::GROWTH_WINDOW)
        .unwrap_or_else(|e| {
            tracing::warn!("cannot load the memory growth outside gates: {e}");
            Vec::new()
        })
        .into()
}

/// The observed reserve of the next admission passes (ADR-0026).
fn observed_reserve(shared: &Shared) -> Option<u64> {
    let growth: Vec<u64> = lock(&shared.growth).iter().copied().collect();
    memory::observed_reserve(&growth)
}

/// A peak in bytes per stats key.
type KeyedPeaks = Vec<(StatsKey, u64)>;

/// Hands the learned peaks of every key, and the priors drawn from them, to
/// the scheduler (the stats mutex is never held with the state one).
fn seed_peaks(shared: &Shared) {
    let (known, bounds, priors): (KeyedPeaks, KeyedPeaks, _) = {
        let peaks = lock(&shared.peaks);
        (
            peaks.expectations().map(|(k, v)| (k.clone(), v)).collect(),
            peaks.lower_bounds().map(|(k, v)| (k.clone(), v)).collect(),
            peaks.priors(),
        )
    };
    let mut st = shared.state();
    for (key, bytes) in known {
        st.sched.set_learned_peak(key, Some(bytes));
    }
    for (key, bytes) in bounds {
        st.sched.set_lower_bound(key, Some(bytes));
    }
    st.sched.set_peak_priors(priors);
}

/// The utilisation sampler, bounded by the daemon's cgroup CPU limit.
fn utilisation(proc_root: &Path) -> Utilisation {
    Utilisation::with_cpu_limit(sampler::cgroup_cpu_limit(proc_root))
}

/// The daemon's affinity mask (`<proc>/self/status`) and its CPU count
/// (the mask, else the affinity and cgroup limits seen by the core).
fn daemon_cpus(proc_root: &Path) -> (Option<std::collections::BTreeSet<u32>>, u32) {
    let allowed = std::fs::read_to_string(proc_root.join("self/status"))
        .ok()
        .and_then(|s| sluice_gate_core::cpus::allowed_from_status(&s));
    let cpus = allowed
        .as_ref()
        .map_or_else(sluice_gate_core::cpus::available_cpus, |s| {
            u32::try_from(s.len()).unwrap_or(u32::MAX)
        });
    (allowed, cpus)
}

/// Runs the daemon until `shutdown` resolves or a `stop` request arrives.
///
/// Order of operations: exclusive `flock` on `lock_path`, store and lease,
/// orphan reconciliation, socket bind (mode `0600`), then the accept loop
/// with a scheduling task and a heartbeat task. On `stop` (or `shutdown`)
/// the socket file is removed, queued jobs are dropped with outcome
/// `killed`, running jobs are left to finish (`stop` without `force`) or
/// killed (`stop --force` and `shutdown`), and the lease is released.
///
/// # Errors
///
/// [`Error::AlreadyRunning`] when another daemon holds the lock or the
/// lease; store, schema and I/O errors during start-up.
#[allow(clippy::too_many_lines, reason = "the daemon lifecycle, in order")]
pub async fn run(config: DaemonConfig, shutdown: impl Future<Output = ()> + Send) -> Result<()> {
    let _lock = take_lock(&config.lock_path)?;
    let pid = std::process::id();
    let started_ms = now_ms();
    let instance = format!("{pid}-{started_ms}");
    let store = Store::open(&config.db_path)?;
    let token = random_token(pid);
    let owner = format!("{}:{pid}", current_uid());
    if !take_lease(&store, &owner, &token, started_ms)? {
        return Err(Error::AlreadyRunning(config.lock_path.clone()));
    }
    let stats = load_stats(&store);
    let peaks = load_peaks(&store);
    let growth = load_growth(&store);
    let (allowed_cpus, cpus) = daemon_cpus(&config.proc_root);
    let store = Mutex::new(store);
    // Containment first, so the reaper (and every job) is born in the
    // daemon's cgroup, and so that a daemon started from inside a job of the
    // previous one has left that job's cgroup before it is cleaned up. Detection and unit creation shell out to `systemctl`
    // and `busctl`: off the async threads.
    let (containment, containment_off) = match config.containment.clone() {
        Some(setup) => {
            let cfg = config.user.containment.clone();
            match tokio::task::spawn_blocking(move || Containment::start_reporting(&setup, &cfg))
                .await
            {
                Ok(Ok(c)) => (Some(c), None),
                Ok(Err(reason)) => (None, Some(reason)),
                Err(_) => (None, Some("containment start-up failed".to_owned())),
            }
        }
        // `enabled = false` leaves no setup at all.
        None if !config.user.containment.enabled => (
            None,
            Some("disabled by [containment] enabled = false".to_owned()),
        ),
        None => (None, None),
    };
    if let Err(e) = reconcile_orphans(&store, &instance, containment.as_ref()).await {
        tracing::warn!("orphan reconciliation failed: {e}");
    }
    let reaper = start_reaper(&config);
    if let (Some(c), Some(pid)) = (&containment, reaper.as_ref().and_then(Reaper::pid)) {
        c.adopt_reaper(pid);
    }

    let (stop, _) = watch::channel(None);
    let (shutting_down, _) = watch::channel(false);
    let sanitised_env = tokio::task::spawn_blocking(sanitised_env)
        .await
        .unwrap_or_default();
    let shared = Arc::new(Shared {
        state: Mutex::new(State::new(&config)),
        store,
        psi: Mutex::new(Admission::new(&config.admission)),
        settle: Mutex::new(settle::Settle::default()),
        util: Mutex::new(utilisation(&config.proc_root)),
        stats: Mutex::new(stats),
        peaks: Mutex::new(peaks),
        growth: Mutex::new(growth),
        guard: Mutex::new(Guard::new(config.admission.memory_guard)),
        ceiling: ceiling::Writer::spawn(),
        swap_ceiling: ceiling::Writer::spawn_for("memory.swap.max"),
        ceiling_cut: Mutex::new(std::collections::HashSet::new()),
        session_dir: telemetry::session_cgroup(
            &config.proc_root,
            Path::new(sluice_gate_core::cgroup::CGROUP_MOUNT),
        ),
        session: Mutex::new((None, telemetry::SessionWatch::default())),
        allowed_cpus,
        cpus,
        instance,
        pid,
        started_at: rfc3339(started_ms),
        wake: Notify::new(),
        idle: Notify::new(),
        stop,
        token: token.clone(),
        lease_held: AtomicBool::new(true),
        shutting_down,
        sanitised_env,
        extensions: OnceLock::new(),
        next_conn: AtomicU64::new(1),
        reaper,
        containment,
        containment_off,
        stall_last: AtomicU64::new(u64::MAX),
        config,
    });
    seed_peaks(&shared);
    prune_logs(&shared);
    start_extensions(&shared).await;

    let listener = match bind(&shared.config.socket_path) {
        Ok(l) => l,
        Err(e) => {
            release_lease(&shared, &token);
            return Err(e);
        }
    };
    tracing::info!(
        instance = %shared.instance,
        socket = %shared.config.socket_path.display(),
        budget = shared.config.budget,
        cpus = shared.cpus,
        "daemon started"
    );

    let scheduling = tokio::spawn(scheduling_loop(Arc::clone(&shared)));
    let heartbeat = tokio::spawn(heartbeat_loop(Arc::clone(&shared), token.clone()));
    let sampler = tokio::spawn(sampler_loop(Arc::clone(&shared)));
    let containment_task = shared
        .containment
        .is_some()
        .then(|| tokio::spawn(containment_loop(Arc::clone(&shared))));
    let mut runners = JoinSet::new();
    for e in &shared.extensions().active {
        let handle = DaemonHandle {
            shared: Arc::clone(&shared),
        };
        runners.spawn(Arc::clone(e).run(handle));
    }

    let mut conns = JoinSet::new();
    let force = accept_loop(&shared, &listener, &mut conns, shutdown).await;
    shared.shutting_down.send_replace(true);
    drop(listener);
    remove_socket(&shared.config.socket_path);

    drain(&shared, force).await;
    if timeout(EXTENSION_GRACE, async {
        while runners.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        tracing::warn!("extension tasks did not stop in time; aborting them");
    }
    runners.abort_all();
    scheduling.abort();
    heartbeat.abort();
    sampler.abort();
    if let Some(t) = &containment_task {
        t.abort();
    }
    release_lease(&shared, &token);
    let _ = timeout(CONNECTION_DRAIN, async {
        while conns.join_next().await.is_some() {}
    })
    .await;
    conns.abort_all();
    close_reaper(&shared);
    if let Some(c) = &shared.containment {
        // Bounded to one second; the holder exits as its pipe closes.
        c.shutdown();
    }
    tracing::info!(instance = %shared.instance, "daemon stopped");
    Ok(())
}

fn bind(socket: &Path) -> Result<UnixListener> {
    ensure_parent(socket)?;
    // We hold the lock, so any socket file left behind is stale.
    remove_socket(socket);
    let listener =
        UnixListener::bind(socket).map_err(io_err(format!("binding {}", socket.display())))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))
        .map_err(io_err(format!("chmod {}", socket.display())))?;
    Ok(listener)
}

fn remove_socket(socket: &Path) {
    match std::fs::remove_file(socket) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("cannot remove {}: {e}", socket.display()),
    }
}

fn release_lease(shared: &Shared, token: &str) {
    shared.store("releasing the lease", |s| {
        s.release_lease(LEASE_NAME, token)
    });
}

/// Accepts connections until shutdown or `stop`; returns whether running
/// jobs must be killed.
async fn accept_loop(
    shared: &Arc<Shared>,
    listener: &UnixListener,
    conns: &mut JoinSet<()>,
    shutdown: impl Future<Output = ()> + Send,
) -> bool {
    let mut stop_rx = shared.stop.subscribe();
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        tokio::select! {
            () = &mut shutdown => {
                tracing::info!("shutdown requested");
                return true;
            }
            changed = stop_rx.changed() => {
                if changed.is_err() {
                    return false;
                }
                let requested = *stop_rx.borrow_and_update();
                if let Some(force) = requested {
                    return force;
                }
            }
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    conns.spawn(handle_connection(Arc::clone(shared), stream));
                }
                Err(e) => {
                    tracing::warn!("accept failed: {e}");
                    sleep(Duration::from_millis(100)).await;
                }
            },
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }
}

/// Stops accepting work, drops queued jobs, optionally kills running ones
/// and waits until no job is left.
async fn drain(shared: &Arc<Shared>, force: bool) {
    let dropped: Vec<(String, Closed)> = {
        let mut st = shared.state();
        st.accepting = false;
        st.refusal = "the daemon is stopping";
        let ids: Vec<String> = st.jobs.keys().cloned().collect();
        let mut dropped = Vec::new();
        for id in ids {
            if st.sched.is_queued(&id) {
                // Dropped under the lock of the check (see `close_job`).
                let gate = match st.jobs.get_mut(&id) {
                    Some(entry) => {
                        entry.killed_by = Some("stop");
                        entry.request.name()
                    }
                    None => String::new(),
                };
                let outcome = Outcome {
                    status: OutcomeStatus::Killed,
                    message: format!("{gate}: dropped from the queue, the daemon is stopping"),
                    ..Outcome::default()
                };
                let closed = close_job(shared, &mut st, &id, outcome, None, false);
                dropped.push((id, closed));
            } else if force && let Some(entry) = st.jobs.get_mut(&id) {
                entry.cancelled = true;
                note_killed_by(&mut entry.killed_by, "stop");
                if let Some(h) = &entry.handle {
                    h.cancel();
                }
            }
        }
        dropped
    };
    for (id, closed) in dropped {
        announce_closed(shared, &id, closed);
    }
    tracing::info!(force, "waiting for running jobs");
    loop {
        let notified = shared.idle.notified();
        if shared.state().jobs.is_empty() {
            break;
        }
        tokio::select! {
            () = notified => {}
            () = sleep(Duration::from_millis(100)) => {}
        }
    }
}

async fn heartbeat_loop(shared: Arc<Shared>, token: String) {
    let mut last_prune = now_ms();
    loop {
        sleep(HEARTBEAT).await;
        let now = now_ms();
        let held = shared.store("heartbeat", |s| {
            s.heartbeat(LEASE_NAME, &token, now, LEASE_TTL_MS)
        });
        if held == Some(false) {
            tracing::error!("the daemon lease was lost; no new work is accepted");
            shared.lease_held.store(false, Ordering::SeqCst);
            let mut st = shared.state();
            st.accepting = false;
            st.refusal = "the daemon lost its lease; run `sluice daemon stop`";
            return;
        }
        if now.saturating_sub(last_prune) >= PRUNE_EVERY_MS {
            last_prune = now;
            prune_logs(&shared);
        }
    }
}

// ---------------------------------------------------------------------------
// Scheduling and job execution
// ---------------------------------------------------------------------------

/// One tick of the samplers (blocking: reads `/proc`). PSI (while enabled),
/// CPU utilisation of the daemon's CPUs, and the tasks of every running
/// gate. Returns whether the PSI blocking state changed.
fn sample_tick(shared: &Shared) -> bool {
    let now = now_ms();
    let changed = {
        let enabled = lock(&shared.psi).enabled;
        if enabled {
            let sample = psi::read_sample(&shared.config.psi_root);
            let mut adm = lock(&shared.psi);
            let before = adm.blocking();
            before != adm.observe(sample, now)
        } else {
            false
        }
    };
    let proc_root = &shared.config.proc_root;
    let times = sampler::read_proc_stat(proc_root, shared.allowed_cpus.as_ref());
    let (queued, gates): (bool, Vec<SampledJob>) = {
        let st = shared.state();
        let gates = st
            .jobs
            .iter()
            .filter(|(_, e)| e.stats_key.is_some())
            .filter_map(|(id, e)| {
                Some(SampledJob {
                    id: id.clone(),
                    process: e.process.clone()?,
                    escapees: e.telemetry.known_escapees(),
                })
            })
            .collect();
        (st.sched.has_queued(), gates)
    };
    lock(&shared.util).observe(times, now, queued);
    let session = session_tick(shared);
    if !gates.is_empty() {
        let table = sampler::scan_processes(proc_root);
        telemetry_tick(shared, &table, session);
        let samples = read_job_samples(shared, &table, gates);
        let info = memory::read_meminfo(proc_root);
        let mut st = shared.state();
        for s in samples {
            if let Some(entry) = st.jobs.get_mut(&s.id) {
                entry
                    .usage
                    .update(&s.tasks, &s.outside, s.leader_ticks, s.born);
                entry.usage.observe_leaf_cpu(s.leaf_cpu_us);
                entry.usage.observe_memory(s.working_set);
            }
        }
        // Memory outside gates, the same reading for every running job.
        if let Some(info) = info {
            let gates: u64 = st.jobs.values().filter_map(|e| e.usage.memory_now()).sum();
            let outside = memory::outside_gates(info, gates);
            for entry in st.jobs.values_mut().filter(|e| e.process.is_some()) {
                entry.outside.observe(outside);
            }
        }
    }
    guard_tick(shared, now);
    ceiling_tick(shared);
    let mono = crate::stall::mono_ms();
    let stalls = stalls::due(shared, mono) && stalls::tick(shared, mono);
    changed || stalls
}

/// Reads the session's memory pressure (ADR-0028), keeps it for `status`
/// and logs when the desktop becomes degraded or recovers.
fn session_tick(shared: &Shared) -> Option<telemetry::Pressure> {
    let pressure = shared
        .session_dir
        .as_deref()
        .and_then(telemetry::read_pressure);
    let change = {
        let mut session = lock(&shared.session);
        session.0 = pressure;
        session.1.observe(pressure)
    };
    if let (Some(change), Some(p)) = (change, pressure) {
        let jobs: Vec<String> = {
            let st = shared.state();
            st.jobs
                .iter()
                .filter(|(_, e)| e.process.is_some())
                .map(|(id, e)| {
                    let mem = e
                        .usage
                        .memory_now()
                        .map_or_else(String::new, |b| format!(" {}", proto::gib_text(b)));
                    format!("{id} ({}{mem})", e.request.name())
                })
                .collect()
        };
        match change {
            telemetry::SessionChange::Degraded => tracing::warn!(
                some_avg10 = p.some_avg10,
                full_avg10 = p.full_avg10,
                running = %jobs.join(", "),
                "the desktop session is under memory pressure"
            ),
            telemetry::SessionChange::Recovered => tracing::info!(
                some_avg10 = p.some_avg10,
                running = %jobs.join(", "),
                "the desktop session's memory pressure is back to normal"
            ),
        }
    }
    pressure
}

/// `dir` as `/proc/<pid>/cgroup` prints it (`/user.slice/...`), or `None`
/// when it is not below `mount`.
fn cgroup_rel(dir: &Path, mount: &Path) -> Option<String> {
    dir.strip_prefix(mount)
        .ok()
        .map(|rel| format!("/{}", rel.display()))
}

/// The memory telemetry's second (ADR-0028): for every running job with a
/// cgroup leaf, reads the leaf's pressure, swap and page cache and finds the
/// job's processes that live outside the leaf; logs each new escape and the
/// first memory stall of a job.
fn telemetry_tick(
    shared: &Shared,
    table: &[sampler::ProcEntry],
    session: Option<telemetry::Pressure>,
) {
    let Some(c) = shared.containment.as_ref() else {
        return;
    };
    let jobs_dir = c.tree().layout.jobs_dir();
    let mount = Path::new(sluice_gate_core::cgroup::CGROUP_MOUNT);
    // Processes in Sluice's own slice were placed there by Sluice (a session
    // leaf, or the tree of a nested instance such as the test suite's).
    let slice_rel = cgroup_rel(&c.tree().layout.slice_dir(), mount);
    let jobs: Vec<(String, Vec<(u32, u64)>)> = {
        let st = shared.state();
        st.jobs
            .iter()
            .filter(|(_, e)| e.process.is_some())
            .map(|(id, e)| (id.clone(), e.telemetry.known_escapees()))
            .collect()
    };
    let protected = telemetry::protected_pids(table, std::process::id());
    let readings: Vec<_> = jobs
        .into_iter()
        .map(|(id, known)| {
            let leaf = jobs_dir.join(&id);
            let reading = telemetry::read_leaf(&leaf);
            let mut escapees = leaf.strip_prefix(mount).map_or_else(
                |_| Vec::new(),
                |rel| {
                    let rel = format!("/{}", rel.display());
                    let procs = telemetry::leaf_procs(&leaf);
                    telemetry::find_escapees(
                        &shared.config.proc_root,
                        table,
                        &procs,
                        &rel,
                        &known,
                        &protected,
                        slice_rel.as_deref(),
                    )
                },
            );
            if escapees.len() > telemetry::MAX_ESCAPEES {
                // A detection error, never a real escape: acting on it once
                // moved a whole desktop session into a job (2026-11-11).
                tracing::error!(
                    job = %id,
                    found = escapees.len(),
                    max = telemetry::MAX_ESCAPEES,
                    "the escape detection found more processes than a job can have moved out; \
                     ignoring this reading (nothing moved, recorded or killed)"
                );
                escapees.clear();
            }
            (id, reading, escapees)
        })
        .collect();
    let reclaim = shared.config.user.containment.reclaim_escaped;
    let mut st = shared.state();
    for (id, reading, escapees) in readings {
        let Some(entry) = st.jobs.get_mut(&id) else {
            continue;
        };
        let mut notes = entry.telemetry.observe(reading, session, escapees.clone());
        if reclaim {
            let leaf = jobs_dir.join(&id);
            for e in escapees {
                let result = telemetry::reclaim(&leaf, e.pid);
                notes.push(entry.telemetry.reclaimed(e, result));
            }
        }
        for note in notes {
            match note {
                telemetry::Note::Escaped(e) => tracing::warn!(
                    job = %id,
                    pid = e.pid,
                    comm = %e.comm,
                    cgroup = %e.cgroup,
                    rss = %proto::gib_text(e.rss_bytes),
                    "a process of the job left its cgroup: its memory escapes the job's accounting, ceiling and kill"
                ),
                telemetry::Note::Reclaimed(e) => tracing::info!(
                    job = %id,
                    pid = e.pid,
                    comm = %e.comm,
                    from = %e.cgroup,
                    "moved a process of the job back into its cgroup"
                ),
                telemetry::Note::ReclaimFailed(e, why) => tracing::warn!(
                    job = %id,
                    pid = e.pid,
                    comm = %e.comm,
                    cgroup = %e.cgroup,
                    "could not move a process of the job back into its cgroup: {why}"
                ),
                telemetry::Note::Stalled {
                    full_avg10,
                    swap_bytes,
                } => tracing::warn!(
                    job = %id,
                    full_avg10,
                    swap = %proto::gib_text(swap_bytes),
                    "the job is stalled on memory"
                ),
            }
        }
    }
}

/// The memory the gates may use: the machine's `meminfo`, capped by the
/// limited cgroups above the daemon and by the gates' own ceiling on
/// `jobs/` (ADR-0019; a container or a unit with `MemoryMax=` has far less
/// than the machine's `MemAvailable`). `None` when `meminfo` is unreadable.
fn gates_memory(shared: &Shared) -> Option<memory::MemInfo> {
    let info = memory::read_meminfo(&shared.config.proc_root)?;
    let jobs = shared
        .containment
        .as_ref()
        .map(|c| c.tree().layout.jobs_dir());
    let extra: Vec<&Path> = jobs.iter().map(PathBuf::as_path).collect();
    Some(memory::cap_by_cgroups(
        info,
        &shared.config.proc_root,
        Path::new(sluice_gate_core::cgroup::CGROUP_MOUNT),
        &extra,
    ))
}

/// The memory guard's second (ADR-0019 piece 7): reads `meminfo`, the
/// pressure and the running jobs' latest working sets, asks [`Guard`] and
/// cancels the job it chooses. A no-op unless `[admission] memory_guard`.
fn guard_tick(shared: &Shared, now: u64) {
    let a = &shared.config.admission;
    if !a.memory_guard {
        return;
    }
    let Some(info) = gates_memory(shared) else {
        return;
    };
    let jobs: Vec<GuardJob> = {
        let st = shared.state();
        st.jobs
            .iter()
            .filter(|(_, e)| e.stats_key.is_some() && e.process.is_some() && !e.cancelled)
            .filter_map(|(id, e)| {
                Some(GuardJob {
                    id: id.clone(),
                    working_set: e.usage.memory_now()?,
                })
            })
            .collect()
    };
    let sample = GuardSample {
        available: info.available_bytes,
        reserve: a.memory_reserve_bytes(info.total_bytes),
        full_avg10: guard_pressure(shared),
    };
    let victim = lock(&shared.guard).observe(now, sample, &jobs);
    if let Some(victim) = victim {
        cancel_for_memory(shared, now, &victim, sample.full_avg10);
    }
}

/// The kernel ceiling's second (ADR-0027): writes each running job leaf's
/// `memory.max` so that the jobs together never take the machine below the
/// floor. A no-op without job leaves or with `[admission] memory_ceiling =
/// false`.
fn ceiling_tick(shared: &Shared) {
    let a = &shared.config.admission;
    let Some(c) = shared.containment.as_ref().filter(|_| a.memory_ceiling) else {
        return;
    };
    let jobs_dir = c.tree().layout.jobs_dir();
    let ids: Vec<String> = {
        let st = shared.state();
        st.jobs
            .iter()
            .filter(|(_, e)| e.process.is_some())
            .map(|(id, _)| id.clone())
            .collect()
    };
    let jobs: Vec<CeilingJob> = ids
        .into_iter()
        .filter_map(|id| {
            let anon = memory::read_anon(&jobs_dir.join(&id))?;
            Some(CeilingJob { id, anon })
        })
        .collect();
    let live: Vec<PathBuf> = jobs.iter().map(|j| jobs_dir.join(&j.id)).collect();
    shared.ceiling.retain(&live);
    shared.swap_ceiling.retain(&live);
    swap_ceiling_tick(shared, &jobs_dir, &jobs);
    lock(&shared.ceiling_cut).retain(|id| jobs.iter().any(|j| &j.id == id));
    if jobs.is_empty() {
        return;
    }
    let Some(info) = gates_memory(shared) else {
        return;
    };
    // While the desktop is under memory pressure the jobs keep the whole
    // reserve free, not only the floor (ADR-0028).
    let floor = if desktop_degraded(shared) {
        a.memory_floor_bytes(info.total_bytes)
            .max(a.memory_reserve_bytes(info.total_bytes))
    } else {
        a.memory_floor_bytes(info.total_bytes)
    };
    let ceilings = ceiling::ceilings(info.available_bytes, floor, &jobs);
    for ((id, bytes), job) in ceilings.into_iter().zip(&jobs) {
        if bytes < job.anon && lock(&shared.ceiling_cut).insert(id.clone()) {
            tracing::warn!(
                job = %id,
                ceiling = %proto::gib_text(bytes),
                anon = %proto::gib_text(job.anon),
                available = %proto::gib_text(info.available_bytes),
                floor = %proto::gib_text(floor),
                "the machine is below the memory floor: the kernel ceiling of this job falls below its usage, the kernel reclaims or kills it"
            );
        }
        shared.ceiling.set(&jobs_dir.join(&id), Some(bytes));
    }
}

/// The swap ceiling's second (ADR-0028): writes each running job leaf's
/// `memory.swap.max` so that the jobs together never take the machine's free
/// swap below the swap floor. A no-op without swap or with `[admission]
/// swap_ceiling = false`.
fn swap_ceiling_tick(shared: &Shared, jobs_dir: &Path, jobs: &[CeilingJob]) {
    let a = &shared.config.admission;
    if !a.swap_ceiling || jobs.is_empty() {
        return;
    }
    let Some((total, free)) = memory::read_swap(&shared.config.proc_root) else {
        return;
    };
    let swap: Vec<ceiling::SwapJob> = jobs
        .iter()
        .map(|j| ceiling::SwapJob {
            id: j.id.clone(),
            swap: telemetry::read_leaf(&jobs_dir.join(&j.id))
                .swap_bytes
                .unwrap_or(0),
        })
        .collect();
    for (id, bytes) in ceiling::swap_ceilings(free, a.swap_floor_bytes(total), &swap) {
        shared.swap_ceiling.set(&jobs_dir.join(&id), Some(bytes));
    }
}

/// Whether the desktop guard holds (ADR-0028): `[admission] desktop_guard`
/// and the session's memory pressure is above the warning level (until it
/// falls under the clear level).
fn desktop_degraded(shared: &Shared) -> bool {
    shared.config.admission.desktop_guard && lock(&shared.session).1.degraded()
}

/// Whether admission settles after a memory kill at `now` (ADR-0026): logs
/// the end of a settling once.
fn settling(shared: &Shared, now: u64) -> bool {
    let low = shared.config.admission.memory_some_avg10_low;
    let pressure = gates_some_avg10(shared);
    let verdict = lock(&shared.settle).check(now, pressure, low);
    match verdict {
        settle::Verdict::Open => false,
        settle::Verdict::Holds => true,
        settle::Verdict::Resumed => {
            tracing::info!(
                memory_some_avg10 = ?pressure,
                "admission resumes: the memory pressure of the killed gate has decayed"
            );
            false
        }
    }
}

/// Memory used outside gate jobs now (ADR-0026), `None` when `meminfo` is
/// unreadable.
fn outside_now(shared: &Shared) -> Option<u64> {
    let info = memory::read_meminfo(&shared.config.proc_root)?;
    let gates: u64 = shared
        .state()
        .jobs
        .values()
        .filter_map(|e| e.usage.memory_now())
        .sum();
    Some(memory::outside_gates(info, gates))
}

/// `(this run's working-set peak, the expected peak of the same gate with
/// other arguments)` of job `id`, when both are known (ADR-0026).
fn other_arguments(shared: &Shared, id: &str) -> Option<(u64, u64)> {
    let (key, run) = {
        let st = shared.state();
        let e = st.jobs.get(id)?;
        (e.stats_key.clone()?, e.usage.memory_peak()?)
    };
    let other = lock(&shared.peaks).family_expected(&key)?;
    Some((run, other))
}

/// A gate job was killed for lack of memory: admission settles (ADR-0026).
fn note_memory_kill(shared: &Shared, now: u64) {
    let fresh = {
        let mut s = lock(&shared.settle);
        let fresh = s.since().is_none();
        s.kill(now);
        fresh
    };
    if fresh {
        tracing::info!(
            settle_ms = settle::SETTLE_MIN_MS,
            "admission settles after a memory kill: no job starts until the memory pressure of the gates decays"
        );
    }
}

/// `some avg10` of the daemon scope's `memory.pressure`, else the system's.
fn gates_some_avg10(shared: &Shared) -> Option<f64> {
    let read = |p: &Path| {
        std::fs::read_to_string(p)
            .ok()
            .and_then(|t| psi::parse_some_avg10(&t))
    };
    shared
        .containment
        .as_ref()
        .and_then(|c| read(&c.tree().layout.daemon_scope_dir().join("memory.pressure")))
        .or_else(|| read(&shared.config.psi_root.join("memory")))
}

/// `full avg10` of the daemon scope's `memory.pressure`; the system's memory
/// pressure when the machine has no such scope (no containment, or a
/// scope without the memory controller).
fn guard_pressure(shared: &Shared) -> Option<f64> {
    shared
        .containment
        .as_ref()
        .and_then(|c| {
            guard::read_full_avg10(&c.tree().layout.daemon_scope_dir().join("memory.pressure"))
        })
        .or_else(|| guard::read_full_avg10(&shared.config.psi_root.join("memory")))
}

/// Cancels the job the guard chose through the normal cancel path (the
/// executor kills its process group), marks it `killed_by = "memory"` with
/// the guard's message and records an intervention.
fn cancel_for_memory(shared: &Shared, now: u64, victim: &Victim, full_avg10: Option<f64>) {
    let message = {
        let mut st = shared.state();
        let Some(entry) = st.jobs.get_mut(&victim.id) else {
            return;
        };
        let Some(handle) = entry.handle.as_ref().filter(|_| !entry.cancelled) else {
            return;
        };
        let message = guard::cancel_message(&entry.request.name(), victim);
        handle.cancel();
        entry.cancelled = true;
        entry.killed_by = Some(memkill::KILLED_BY_MEMORY);
        entry.guard_message = Some(message.clone());
        message
    };
    tracing::warn!(
        job = %victim.id,
        working_set = victim.working_set,
        available = victim.available,
        reserve = victim.reserve,
        full_avg10,
        "memory guard: cancelling the running job with the largest working set"
    );
    record_interventions(
        shared,
        &[InterventionRow {
            at_ms: now,
            session: None,
            leaf: format!("jobs/{}", victim.id),
            cause: interventions::CAUSE_SLUICE_MEMORY_GUARD.to_owned(),
            detail: Some(message),
        }],
    );
}

/// A running job to sample.
struct SampledJob {
    id: String,
    process: ProcessInfo,
    /// Processes seen outside the job's leaf, by pid and start time.
    escapees: Vec<(u32, u64)>,
}

/// One running job's readings of a tick.
struct JobSample {
    id: String,
    tasks: Vec<sampler::TaskReading>,
    /// Tasks of the job that live outside its leaf.
    outside: Vec<sampler::TaskReading>,
    leader_ticks: Option<u64>,
    leaf_cpu_us: Option<u64>,
    /// Start of the job, ticks.
    born: Option<u64>,
    working_set: WorkingSet,
}

/// Reads the CPU and the memory of every running job. Its processes are those
/// of its leaf; where the machine gives none, its process group and the
/// descendants of its leader, whatever group they put themselves in. The
/// working set is `anon` + swap of the leaf or their summed resident set.
fn read_job_samples(
    shared: &Shared,
    table: &[sampler::ProcEntry],
    jobs: Vec<SampledJob>,
) -> Vec<JobSample> {
    let proc_root = &shared.config.proc_root;
    let groups: std::collections::HashSet<i32> = jobs.iter().map(|j| j.process.pgid).collect();
    let members = sampler::members_of(table, &groups);
    let tasks_of = |pids: &[u32]| -> Vec<sampler::TaskReading> {
        pids.iter()
            .flat_map(|&pid| sampler::read_tasks(proc_root, pid))
            .collect()
    };
    jobs.into_iter()
        .map(|job| {
            let leaf = shared
                .containment
                .as_ref()
                .map(|c| c.tree().layout.jobs_dir().join(&job.id));
            let mut pids = leaf.as_deref().map_or_default(crate::unit::leaf_pids);
            // Empty also when the job could not be moved into its leaf.
            let placed = !pids.is_empty();
            let mut outside = Vec::new();
            if placed {
                outside.extend(
                    table
                        .iter()
                        .filter(|p| job.escapees.contains(&(p.pid, p.start)))
                        .map(|p| p.pid)
                        .filter(|pid| !pids.contains(pid)),
                );
            } else {
                pids = sampler::descendants(table, job.process.pid);
                pids.extend(members.get(&job.process.pgid).into_iter().flatten());
                pids.sort_unstable();
                pids.dedup();
            }
            JobSample {
                tasks: tasks_of(&pids),
                outside: tasks_of(&outside),
                leader_ticks: sampler::leader_ticks(proc_root, job.process.pid),
                leaf_cpu_us: leaf
                    .as_deref()
                    .filter(|_| placed)
                    .and_then(crate::stall::read_leaf)
                    .map(|r| r.cpu_us),
                born: job.process.proc_start_ticks,
                working_set: leaf
                    .as_deref()
                    .and_then(memory::read_cgroup)
                    .unwrap_or_else(|| memory::read_rss(proc_root, &pids)),
                id: job.id,
            }
        })
        .collect()
}

/// Samples PSI, utilisation and job demand every `psi_poll_interval` (1 s
/// by default, also with PSI off) and wakes the scheduling loop when the
/// PSI blocking state changes.
async fn sampler_loop(shared: Arc<Shared>) {
    let period = shared.config.admission.psi_poll_interval;
    let mut tick = tokio::time::interval(period);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let s = Arc::clone(&shared);
        let changed = tokio::task::spawn_blocking(move || sample_tick(&s))
            .await
            .unwrap_or(false);
        if changed {
            shared.wake.notify_one();
        }
    }
}

/// How often the daemon looks for interventions on its cgroups.
const CONTAINMENT_EVERY: Duration = Duration::from_secs(10);
/// Every this many ticks of [`CONTAINMENT_EVERY`] the empty session and job
/// cgroups are pruned (once a minute).
const PRUNE_EVERY_TICKS: u64 = 6;
/// Interventions older than this are not shown by `status`.
const INTERVENTION_WINDOW_MS: u64 = 24 * 3600 * 1000;
/// Most interventions a `status` reply carries.
const INTERVENTIONS_SHOWN: usize = 20;

/// Containment housekeeping: pruning and recording of kills.
async fn containment_loop(shared: Arc<Shared>) {
    let mut tick = tokio::time::interval(CONTAINMENT_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut n = 0_u64;
    loop {
        // The first tick is immediate: it takes the baseline of the counters.
        tick.tick().await;
        let prune = n > 0 && n.is_multiple_of(PRUNE_EVERY_TICKS);
        n += 1;
        let s = Arc::clone(&shared);
        let _ = tokio::task::spawn_blocking(move || containment_tick(&s, prune)).await;
    }
}

/// One pass of [`containment_loop`] (blocking: cgroupfs, `journalctl`).
fn containment_tick(shared: &Shared, prune: bool) {
    let Some(c) = &shared.containment else { return };
    if prune {
        let report = c.prune();
        if report.sessions + report.jobs > 0 {
            tracing::debug!(
                sessions = report.sessions,
                jobs = report.jobs,
                "pruned empty cgroups"
            );
        }
    }
    c.sample(shared.cpus);
    record_interventions(shared, &c.collect_interventions(now_ms()));
}

/// Stores new interventions, tells the agent through the explain log and logs them.
fn record_interventions(shared: &Shared, rows: &[InterventionRow]) {
    for row in rows {
        let new = shared.store("recording an intervention", |s| s.record_intervention(row));
        if new == Some(true) && is_gate_memory_kill(row) {
            note_memory_kill(shared, now_ms());
        }
        if new == Some(true) {
            // The file the guard and the MCP server read to tell the agent
            // (they never ask the daemon, and the guard may not).
            if let Some(dir) = shared.config.db_path.parent() {
                let event = sluice_gate_core::cgroup::explain::Event {
                    at: rfc3339(row.at_ms),
                    session: row.session.clone(),
                    leaf: row.leaf.clone(),
                    cause: row.cause.clone(),
                    detail: row.detail.clone(),
                };
                sluice_gate_core::cgroup::explain::append_event(
                    &dir.join(sluice_gate_core::cgroup::explain::LOG_FILE),
                    &event,
                );
            }
            tracing::warn!(
                session = row.session.as_deref().unwrap_or("-"),
                leaf = %row.leaf,
                cause = %row.cause,
                "intervention on a Sluice cgroup: {}",
                row.detail.as_deref().unwrap_or("")
            );
        }
    }
}

/// A kernel or systemd-oomd kill of a gate job's leaf.
fn is_gate_memory_kill(row: &InterventionRow) -> bool {
    row.leaf.starts_with("jobs")
        && matches!(
            row.cause.as_str(),
            interventions::CAUSE_OOMD_PRESSURE
                | interventions::CAUSE_OOM_KILL
                | interventions::CAUSE_OOM_GROUP_KILL
                | interventions::CAUSE_SLUICE_MEMORY_GUARD
        )
}

/// Recent interventions for the `status` reply; `None` when there is none.
fn recent_interventions(shared: &Shared) -> Option<Vec<proto::Intervention>> {
    let since = now_ms().saturating_sub(INTERVENTION_WINDOW_MS);
    let rows = shared.store("reading interventions", |s| {
        s.recent_interventions(since, INTERVENTIONS_SHOWN)
    })?;
    if rows.is_empty() {
        return None;
    }
    Some(
        rows.into_iter()
            .map(|r| proto::Intervention {
                at: rfc3339(r.at_ms),
                session: r.session,
                leaf: r.leaf,
                cause: r.cause,
                detail: r.detail,
            })
            .collect(),
    )
}

/// CPU `some avg10` below 10 % (the learned-weight fallback needs it at both
/// ends of a run without `schedstat`).
fn cpu_calm(shared: &Shared) -> bool {
    lock(&shared.psi)
        .info()
        .cpu_some_avg10
        .is_some_and(|v| v < 10.0)
}

/// One admission pass: [`sched::plan`] over the current pressure (PSI
/// blocking and the starvation guard, the over-admission conditions and the
/// idle CPUs of the utilisation sampler) and over the machine's memory
/// (`meminfo`) and the working set of the running jobs (ADR-0019).
fn admit(shared: &Shared, now: u64) -> Vec<(String, sched::Admission)> {
    let a = &shared.config.admission;
    let (blocking, calm) = {
        let adm = lock(&shared.psi);
        (
            adm.blocking(),
            adm.calm_for_overcommit(
                now,
                a.cpu_some_avg10_low,
                a.memory_some_avg10_low,
                duration_ms(a.overcommit_interval),
            ),
        )
    };
    // After a memory kill nothing starts, and the starvation guard does not
    // override it (ADR-0026 decision 4).
    let settling = settling(shared, now);
    // While the desktop is under memory pressure nothing starts, not even a
    // job alone on the machine; the starvation guard still applies.
    let blocking = blocking || settling || desktop_degraded(shared);
    let head = if blocking {
        shared.state().sched.head(now)
    } else {
        None
    };
    let guard_due = !settling
        && head
            .as_ref()
            .is_some_and(|(_, queued_at)| lock(&shared.psi).starvation_override(*queued_at, now));
    let (idle_cpus, sampled_at) = {
        let u = lock(&shared.util);
        (u.idle_cpus(), u.sampled_at())
    };
    let facts = memory::facts(a, gates_memory(shared), observed_reserve(shared));
    let (started, notes, backfills) = {
        let mut st = shared.state();
        // The working set each running job had at its last sample.
        let currents = st
            .jobs
            .iter()
            .filter_map(|(id, e)| Some((id.clone(), e.usage.memory_now()?)))
            .collect();
        st.sched.set_memory(facts, currents);
        let stalled = stalls::stalled_ids(&st);
        st.sched.set_stalled(stalled);
        let started = st.sched.admit_with(
            now,
            Pressure {
                blocking,
                guard_due,
                calm,
                idle_cpus,
                sampled_at,
            },
        );
        let notes = st.sched.take_memory_notes();
        (started, notes, st.sched.take_backfill_notes())
    };
    // Memory waits are folded into the budget column and reason: the log is
    // where they show.
    for note in &notes {
        tracing::info!("{}", sched::memory_note_line(note));
    }
    for note in &backfills {
        tracing::info!("{}", sched::backfill_line(note));
    }
    for (id, admission) in &started {
        match admission {
            sched::Admission::Guard => {
                lock(&shared.psi).record_override(now);
                tracing::info!(
                    job = %id,
                    waited_ms = head.as_ref().map_or(0, |(_, q)| now.saturating_sub(*q)),
                    "PSI starvation guard: starting the queue head despite system pressure"
                );
            }
            sched::Admission::Over => {
                tracing::info!(job = %id, ?idle_cpus, "over-admitted: the machine is calm with idle CPUs");
            }
            sched::Admission::Nominal => {}
        }
    }
    started
}

async fn scheduling_loop(shared: Arc<Shared>) {
    loop {
        tokio::select! {
            () = shared.wake.notified() => {}
            () = sleep(ADMIT_TICK) => {}
        }
        let now = now_ms();
        let started = admit(&shared, now);
        for (id, admission) in started {
            // The weight resolved by this pass, held until the job finishes.
            let weight = shared.state().sched.spec(&id).map(|s| s.weight);
            tracing::debug!(job = %id, admission = admission.as_str(), ?weight, "admitted");
            shared.store("recording the admission", |s| {
                if let Some(weight) = weight {
                    s.set_weight(&id, weight)?;
                }
                s.set_admitted(&id, now, admission.as_str())
            });
            tokio::spawn(start_job(Arc::clone(&shared), id));
        }
    }
}

/// Whether a finished run teaches its gate's demand and expected time:
/// passing runs only. A failing run often stops early (a compile error, the
/// first failed test) and would teach a weight far below what the suite
/// needs once it passes again; leaving failures out keeps the learned
/// weight at the demand of the recent passing runs.
fn learns_from(status: OutcomeStatus) -> bool {
    status == OutcomeStatus::Pass
}

/// Completes a job: records it, removes it from the scheduler and the job
/// map, broadcasts `done` and wakes the scheduling loop.
fn finish_job(shared: &Shared, id: &str, outcome: Outcome, exit_code: Option<i32>) {
    let calm_end = cpu_calm(shared);
    let closed = {
        let mut st = shared.state();
        close_job(shared, &mut st, id, outcome, exit_code, calm_end)
    };
    announce_closed(shared, id, closed);
}

/// The `killed_by` an outcome is stored with: only `killed` outcomes have
/// one; Sluice's own cancel reason (`entry`) wins, otherwise the one the
/// classifier set (`memory`) survives.
fn merged_killed_by(
    status: OutcomeStatus,
    entry: Option<&'static str>,
    classified: Option<String>,
) -> Option<String> {
    if status != OutcomeStatus::Killed {
        return None;
    }
    entry.map(str::to_owned).or(classified)
}

/// The memory guard's own words for a job it cancelled, in place of the
/// generic "was killed" (only while the job ends `killed`).
fn guard_message(status: OutcomeStatus, entry: Option<&JobEntry>) -> Option<String> {
    entry
        .filter(|_| status == OutcomeStatus::Killed)
        .and_then(|e| e.guard_message.clone())
}

/// What [`close_job`] leaves to do once the state lock is released.
struct Closed {
    label: &'static str,
    outcome: Outcome,
    events: Option<broadcast::Sender<JobEvent>>,
    started_at: Option<u64>,
    learned: Option<(StatsKey, GateStat)>,
    memory: Option<(StatsKey, GateMemory)>,
    /// Effective weight the job ran with (the prior of its key).
    weight: Option<u32>,
}

/// The part of [`finish_job`] done under the state lock: the job leaves the
/// scheduler and the job map and its outcome is recorded. Callers that
/// decide to finish a job from what they read under the same lock (a queued
/// job dropped by `detach` or `drain`) call it without releasing the lock in
/// between, so the scheduling loop cannot admit the job meanwhile; they then
/// call [`announce_closed`].
fn close_job(
    shared: &Shared,
    st: &mut State,
    id: &str,
    outcome: Outcome,
    exit_code: Option<i32>,
    calm_end: bool,
) -> Closed {
    let label = match outcome.status {
        OutcomeStatus::Pass => "pass",
        OutcomeStatus::Fail => "fail",
        OutcomeStatus::Timeout => "timeout",
        OutcomeStatus::Killed => "killed",
        OutcomeStatus::Cached => "cached",
        OutcomeStatus::Error => "error",
        OutcomeStatus::Unknown => "unknown",
    };
    let mut outcome = outcome;
    let now = now_ms();
    let (events, started_at, learned, memory, weight) = {
        let max = st.sched.subscribers_max(id).unwrap_or(1);
        let record = st.sched.record(id, now);
        let weight = record.as_ref().map(|r| r.weight);
        if st.sched.finish(id).is_none() {
            st.sched.remove_queued(id);
        }
        let entry = st.jobs.remove(id);
        if let Some(identity) = entry.as_ref().and_then(|e| e.exec_identity.as_ref())
            && st.exec_inflight.get(identity).is_some_and(|j| j == id)
        {
            st.exec_inflight.remove(identity);
        }
        let coalesced = entry.as_ref().map_or(0, |e| e.coalesced);
        let started_at = entry.as_ref().and_then(|e| e.started_at);
        if let Some(entry) = &entry {
            stalls::log_finished(id, label, entry);
        }
        if let Some(r) = &record {
            outcome.wait_reason = r.dominant().map(|c| c.as_str().to_owned());
            outcome.admission = r.admission.map(|a| a.as_str().to_owned());
        }
        outcome.killed_by = merged_killed_by(
            outcome.status,
            entry.as_ref().and_then(|e| e.killed_by),
            outcome.killed_by.take(),
        );
        if let Some(message) = guard_message(outcome.status, entry.as_ref()) {
            outcome.message = message;
        }
        let wall_ms = started_at.map(|s| now.saturating_sub(s));
        let demand = entry
            .as_ref()
            .zip(wall_ms)
            .and_then(|(e, wall)| e.usage.finish(wall, calm_end));
        let learned = entry
            .as_ref()
            .zip(demand)
            .and_then(|(e, d)| learned_stat(e, &outcome, label, id, now, d));
        let memory = entry
            .as_ref()
            .and_then(|e| learned_memory(e.stats_key.as_ref()?, &e.usage, &outcome, id, now));
        let growth = entry.as_ref().and_then(|e| outside_growth(e, id, now));
        let pressure = entry.as_ref().and_then(|e| job_pressure(e, id, now));
        let finish = FinishMeta {
            waits: record.as_ref().map_or([0; 5], |r| r.waits),
            cpu_ms: demand.map(|d| d.cpu_ms),
            run_delay_ms: demand.and_then(|d| d.run_delay_ms),
            demand_milli: demand.map(|d| d.demand_milli),
            killed_by: outcome.killed_by.clone(),
        };
        shared.store("recording the outcome", |s| {
            s.set_subscribers(id, u32::try_from(max).unwrap_or(u32::MAX), coalesced)?;
            s.mark_done(
                id,
                &shared.instance,
                now,
                label,
                exit_code,
                outcome.marker_written,
            )?;
            s.set_finish_meta(id, &finish)?;
            if let Some((_, stat)) = &learned {
                s.insert_gate_stat(stat)?;
            }
            if let Some((_, working_set)) = &memory {
                if working_set.is_lower_bound() {
                    s.insert_gate_bound(working_set)?;
                } else {
                    s.insert_gate_memory(working_set)?;
                }
            }
            record_memory_rows(s, growth.as_ref(), pressure.as_ref())
        });
        remember_growth(shared, growth.as_ref());
        (entry.map(|e| e.events), started_at, learned, memory, weight)
    };
    Closed {
        label,
        outcome,
        events,
        started_at,
        learned,
        memory,
        weight,
    }
}

/// The rows of a finished job's memory outside gates (ADR-0026) and of its
/// memory telemetry (ADR-0028).
fn record_memory_rows(
    s: &Store,
    growth: Option<&OutsideGrowth>,
    pressure: Option<&JobPressure>,
) -> crate::Result<()> {
    if let Some(g) = growth {
        s.insert_outside_growth(g)?;
    }
    if let Some(p) = pressure {
        s.insert_job_pressure(p)?;
    }
    Ok(())
}

/// What a finished job teaches the learned weight and expected time of its
/// key: passing runs only ([`learns_from`]), with a measured demand.
fn learned_stat(
    entry: &JobEntry,
    outcome: &Outcome,
    label: &str,
    id: &str,
    now: u64,
    demand: sampler::Demand,
) -> Option<(StatsKey, GateStat)> {
    let key = entry
        .stats_key
        .as_ref()
        .filter(|_| learns_from(outcome.status))?;
    Some((
        key.clone(),
        GateStat {
            repo: key.0.clone(),
            gate: key.1.clone(),
            cmd_hash: key.2.clone(),
            job_id: id.to_owned(),
            finished_at: now,
            outcome: label.to_owned(),
            wall_ms: demand.wall_ms,
            cpu_ms: demand.cpu_ms,
            run_delay_ms: demand.run_delay_ms,
            demand_milli: demand.demand_milli,
            audit: Some(CpuAudit {
                exact: demand.exact,
                sampled_ms: demand.sampled_ms,
            }),
        },
    ))
}

/// Adds a heavy job's growth outside gates to the observed reserve.
fn remember_growth(shared: &Shared, growth: Option<&OutsideGrowth>) {
    if let Some(g) = growth {
        let mut recent = lock(&shared.growth);
        recent.push_front(g.growth_bytes);
        recent.truncate(memory::GROWTH_WINDOW);
    }
}

/// The memory telemetry of a finished job (ADR-0028), `None` when it was
/// never sampled with a leaf; logs one summary line when the job swapped,
/// stalled on memory or had processes outside its cgroup.
fn job_pressure(entry: &JobEntry, id: &str, now: u64) -> Option<JobPressure> {
    let summary = entry.telemetry.summary()?;
    if summary.notable() {
        tracing::info!(
            job = %id,
            some_avg10_max = summary.some_avg10_max,
            full_avg10_max = summary.full_avg10_max,
            swap_peak = %proto::gib_text(summary.swap_peak_bytes),
            session_some_avg10_max = summary.session_some_avg10_max,
            escaped = summary.escaped_processes,
            escaped_rss_peak = %proto::gib_text(summary.escaped_rss_peak_bytes),
            escaped_names = %summary.escaped_names.join(" "),
            "job memory telemetry"
        );
    }
    Some(JobPressure {
        job_id: id.to_owned(),
        finished_at: now,
        repo: entry
            .stats_key
            .as_ref()
            .map_or_else(PathBuf::new, |k| k.0.clone()),
        gate: entry
            .stats_key
            .as_ref()
            .map_or_else(|| entry.request.name(), |k| k.1.clone()),
        summary,
    })
}

/// How much the memory outside gates grew while a heavy job ran (ADR-0026);
/// `None` for a job whose own peak stayed under
/// [`memory::HEAVY_JOB_BYTES`] or that was never sampled.
fn outside_growth(entry: &JobEntry, id: &str, now: u64) -> Option<OutsideGrowth> {
    let peak = entry.usage.memory_peak()?;
    if peak < memory::HEAVY_JOB_BYTES {
        return None;
    }
    Some(OutsideGrowth {
        job_id: id.to_owned(),
        finished_at: now,
        gate_peak_bytes: peak,
        growth_bytes: entry.outside.growth()?,
    })
}

/// What a finished job teaches the expected peak of its key (ADR-0019,
/// ADR-0022): passing runs and runs killed for lack of memory (they would
/// otherwise leave a gate that keeps dying at "unknown" forever) are samples;
/// a run that ended `fail` or `timeout` stopped early or stalled, so its peak
/// is stored as a lower bound only. A cancelled or early-verdict kill, a
/// cached or errored run teaches nothing. Needs a sampled working set.
fn learned_memory(
    key: &StatsKey,
    usage: &JobUsage,
    outcome: &Outcome,
    id: &str,
    now: u64,
) -> Option<(StatsKey, GateMemory)> {
    let killed = outcome.status == OutcomeStatus::Killed
        && outcome.killed_by.as_deref() == Some(memkill::KILLED_BY_MEMORY);
    let bound = matches!(outcome.status, OutcomeStatus::Fail | OutcomeStatus::Timeout);
    if !killed && !bound && !learns_from(outcome.status) {
        return None;
    }
    Some((
        key.clone(),
        GateMemory {
            repo: key.0.clone(),
            gate: key.1.clone(),
            cmd_hash: key.2.clone(),
            job_id: id.to_owned(),
            finished_at: now,
            outcome: if killed {
                "killed"
            } else if outcome.status == OutcomeStatus::Timeout {
                "timeout"
            } else if bound {
                "fail"
            } else {
                "pass"
            }
            .to_owned(),
            anon_peak_bytes: usage.memory_peak()?,
            peak_bytes: outcome.memory_peak_bytes.or(usage.cgroup_peak()),
            oom_killed: killed,
        },
    ))
}

/// The part of [`finish_job`] done without the state lock: learned weights,
/// `done` to the subscribers, wake-ups.
fn announce_closed(shared: &Shared, id: &str, closed: Closed) {
    let Closed {
        label,
        outcome,
        events,
        started_at,
        learned,
        memory,
        weight,
    } = closed;
    if let Some((key, working_set)) = memory {
        // Never held with the state mutex; queued and running jobs of this
        // key use the new expected peak (and the priors drawn from every
        // key) at the next admission pass.
        let (expected, bound, priors) = {
            let mut peaks = lock(&shared.peaks);
            if working_set.is_lower_bound() {
                peaks.push_bound(key.clone(), working_set.anon_peak_bytes);
            } else {
                peaks.push(
                    key.clone(),
                    PeakSample {
                        anon_peak_bytes: working_set.anon_peak_bytes,
                        killed: working_set.oom_killed,
                    },
                );
                if let Some(weight) = weight {
                    peaks.set_weight(key.clone(), weight);
                }
            }
            (
                peaks.expected(&key),
                peaks.lower_bound(&key),
                peaks.priors(),
            )
        };
        let mut st = shared.state();
        st.sched.set_lower_bound(key.clone(), bound);
        st.sched.set_learned_peak(key, expected);
        st.sched.set_peak_priors(priors);
    }
    if let Some((key, stat)) = learned {
        // The stats mutex is never held with the state one: queued jobs of
        // this key take the new learned weight at the next admission pass.
        let demands = {
            let mut stats = lock(&shared.stats);
            stats.push(key.clone(), stat.taught_demand(), stat.wall_ms);
            stats.history(&key).0
        };
        shared.state().sched.set_learned(key, &demands);
    }
    tracing::info!(job = %id, outcome = label, "job done");
    if let Some(events) = events {
        let _ = events.send(JobEvent::Done(Box::new(outcome), started_at));
    }
    shared.wake.notify_one();
    shared.idle.notify_waiters();
}

fn repo_paths(request: &RunRequest) -> RepoPaths {
    RepoPaths {
        toplevel: request.repo.toplevel.clone(),
        git_dir: request.repo.git_dir.clone(),
        common_dir: request.repo.common_dir.clone(),
        index_file: request.repo.git_dir.join("index"),
        objects_dir: request.repo.common_dir.join("objects"),
    }
}

fn duration_ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Re-checks the marker store right before a start; `Some` on a fresh hit.
async fn marker_hit(shared: &Shared, request: &RunRequest) -> Option<Marker> {
    let key = request.key.clone()?;
    let common = request.repo.common_dir.clone();
    let ttl = shared.config.marker_ttl;
    match tokio::task::spawn_blocking(move || MarkerStore::new(&common).lookup(&key, ttl)).await {
        Ok(Ok(Lookup::Hit(marker))) => Some(marker),
        _ => None,
    }
}

fn timeout_of(ms: u64) -> Duration {
    if ms == 0 {
        NO_TIMEOUT
    } else {
        Duration::from_millis(ms)
    }
}

fn exec_spec(shared: &Shared, request: &RunRequest, id: &str, log_path: &Path) -> ExecSpec {
    let mut env = request.child_env.clone();
    env.extend(request.gate.env.iter().map(|(k, v)| (k.clone(), v.clone())));
    env.insert(JOB_ENV_VAR.to_owned(), id.to_owned());
    ExecSpec {
        job_id: id.to_owned(),
        gate: request.gate.name.clone(),
        launch: Launch::Shell {
            cmd: request.cmd.clone(),
            extra: request.extra.clone(),
        },
        sink: Sink::Log,
        cwd: request.cwd.clone(),
        env,
        timeout: timeout_of(request.gate.timeout_ms),
        nice: shared.config.nice,
        ionice: shared.config.ionice,
        log_path: log_path.to_path_buf(),
        wrapper: Vec::new(),
        leaf: None,
        end_escaped: true,
        drain: executor::DrainLimits::default(),
    }
}

async fn start_job(shared: Arc<Shared>, id: String) {
    let Some(request) = shared.state().jobs.get(&id).map(|e| e.request.clone()) else {
        return;
    };
    match request {
        JobRequest::Gate(request) => start_gate(shared, id, request).await,
        JobRequest::Exec(request) => start_exec(shared, id, request).await,
    }
}

/// A job that ran: how it ended and, when the kernel or `systemd-oomd`
/// killed it for lack of memory, the proof ([`memkill`]).
struct Launched {
    finished: Finished,
    memory_kill: Option<MemoryKill>,
}

/// A job classified as killed for lack of memory.
struct MemoryKill {
    /// The outcome message.
    message: String,
    /// `memory.peak` of the job's leaf.
    peak_bytes: Option<u64>,
}

/// Spawns a job, records its start, broadcasts `started` and waits for it
/// with periodic `progress`. `None` when it could not start (the job is
/// then already finished with an `error` outcome).
async fn launch(shared: &Arc<Shared>, id: &str, mut spec: ExecSpec) -> Option<Launched> {
    let gate = spec.gate.clone();
    // Containment: the job starts through `sluice cg-exec <leaf> --` in its
    // own leaf of the daemon scope, and the leaf goes away with the job.
    // Without a leaf the helper still raises the job's `oom_score_adj`.
    (spec.wrapper, spec.leaf) = job_wrapper(shared, id);
    spec.end_escaped = shared.config.user.containment.reclaim_escaped;
    let finished = launch_placed(shared, id, spec).await;
    let memory_kill = match &finished {
        Some(f) if shared.containment.is_some() => job_memory_end(shared, id, &gate, f).await,
        _ => None,
    };
    if let Some(c) = &shared.containment {
        if shared.config.user.containment.reclaim_escaped {
            let (shared, id) = (Arc::clone(shared), id.to_owned());
            let _ = tokio::task::spawn_blocking(move || kill_leftovers(&shared, &id)).await;
        }
        // The leaf goes away with its counters: its last word on the CPU.
        let leaf = c.tree().layout.jobs_dir().join(id);
        let cpu = crate::stall::read_leaf(&leaf).map(|r| r.cpu_us);
        if let Some(entry) = shared.state().jobs.get_mut(id) {
            entry.usage.observe_leaf_cpu(cpu.filter(|&us| us > 0));
        }
        c.release_job(id);
    }
    finished.map(|finished| Launched {
        finished,
        memory_kill,
    })
}

/// Kills what is left of a job once it ended (ADR-0028): every process still
/// in its leaf and every process seen outside it that is still alive.
fn kill_leftovers(shared: &Shared, id: &str) {
    let Some(c) = shared.containment.as_ref() else {
        return;
    };
    let (known, since) = shared.state().jobs.get(id).map_or_default(|e| {
        let since = e.process.as_ref().and_then(|p| p.proc_start_ticks);
        (e.telemetry.known_escapees(), since)
    });
    let leaf = c.tree().layout.jobs_dir().join(id);
    let (signalled, leaf_killed) =
        telemetry::kill_leftovers(&shared.config.proc_root, &leaf, since, &known);
    if signalled > 0 || leaf_killed {
        tracing::info!(
            job = %id,
            escaped_killed = signalled,
            leaf_killed,
            "killed what was left of the job after it ended"
        );
    }
}

/// The `cg-exec` argv prefix of a job: placed in its leaf when containment
/// is running, only raising the `oom_score_adj` when it is configured but
/// the machine does not allow it (no cgroup v2, no user manager), empty
/// with `[containment] enabled = false`. The second value is the leaf.
fn job_wrapper(shared: &Shared, id: &str) -> (Vec<std::ffi::OsString>, Option<PathBuf>) {
    if let Some(c) = &shared.containment {
        let prefix = c.job_prefix(id);
        if !prefix.is_empty() {
            return (prefix, Some(c.tree().layout.jobs_dir().join(id)));
        }
    }
    let prefix = match &shared.config.containment {
        Some(setup) => containment::cg_exec_prefix(
            &setup.exe,
            std::ffi::OsStr::new(containment::NO_LEAF),
            shared.config.user.containment.gates_oom_score_adj.resolve(),
        ),
        None => Vec::new(),
    };
    (prefix, None)
}

/// Reads the ended job's leaf (still there), records the kills it holds and
/// decides whether the job died of memory. Runs on a blocking thread.
async fn job_memory_end(
    shared: &Arc<Shared>,
    id: &str,
    gate: &str,
    finished: &Finished,
) -> Option<MemoryKill> {
    let shared = Arc::clone(shared);
    let (id, gate) = (id.to_owned(), gate.to_owned());
    let (status, duration) = (finished.status, finished.duration);
    tokio::task::spawn_blocking(move || memory_end(&shared, &id, &gate, status, duration))
        .await
        .ok()
        .flatten()
}

/// Journal lines are searched from this long before the job started.
const JOURNAL_SLACK: Duration = Duration::from_secs(5);

fn memory_end(
    shared: &Shared,
    id: &str,
    gate: &str,
    status: ExecStatus,
    duration: Duration,
) -> Option<MemoryKill> {
    let c = shared.containment.as_ref()?;
    let now = now_ms();
    let end = c.read_job_end(id, now);
    let mut rows = end.rows;
    let mut journal_hit = false;
    if memkill::needs_journal(status, end.oom_kill, end.oom_group_kill) {
        let since = (now / 1000).saturating_sub((duration + JOURNAL_SLACK).as_secs());
        if let Some(row) = c.oomd_killed_job(id, since) {
            journal_hit = true;
            rows.push(row);
        }
    }
    record_interventions(shared, &rows);
    let evidence = memkill::MemoryEvidence {
        gate,
        status,
        oom_kill: end.oom_kill,
        oom_group_kill: end.oom_group_kill,
        journal_hit,
        peak_bytes: end.peak_bytes,
        available_bytes: memkill::mem_available(&shared.config.proc_root),
        outside_bytes: outside_now(shared),
        other_arguments: other_arguments(shared, id),
        duration,
    };
    let kill = memkill::memory_kill_message(&evidence).map(|message| MemoryKill {
        message,
        peak_bytes: end.peak_bytes,
    });
    if kill.is_some() {
        note_memory_kill(shared, now);
    }
    kill
}

async fn launch_placed(shared: &Shared, id: &str, spec: ExecSpec) -> Option<Finished> {
    let name = spec.gate.clone();
    let log_path = spec.log_path.clone();
    let spool = (spec.sink == Sink::Spool).then(|| log_path.clone());
    let running = match executor::spawn(spec).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(job = %id, "cannot start the job: {e}");
            let outcome = Outcome {
                status: OutcomeStatus::Error,
                log_path: Some(log_path),
                message: format!("{name}: cannot start: {e}"),
                ..Outcome::default()
            };
            finish_job(shared, id, outcome, None);
            return None;
        }
    };
    let info = running.info().clone();
    let handle = running.handle();
    if let Some(r) = &shared.reaper {
        r.track(handle.unit());
    }
    shared.store("recording the start", |s| {
        s.mark_started(
            id,
            &shared.instance,
            info.started_at,
            Some(info.pgid),
            info.proc_start_ticks,
            &log_path,
        )
    });
    let calm = cpu_calm(shared);
    let events = {
        let mut st = shared.state();
        match st.jobs.get_mut(id) {
            None => None,
            Some(entry) => {
                entry.usage.calm_at_start = calm;
                entry.handle = Some(handle.clone());
                if entry.cancelled {
                    handle.cancel();
                }
                entry.started_at = Some(info.started_at);
                entry.spool.clone_from(&spool);
                entry.process = Some(info.clone());
                let _ = entry.events.send(JobEvent::Started {
                    started_at: info.started_at,
                    spool,
                });
                Some(entry.events.clone())
            }
        }
    };
    let Some(events) = events else {
        // The job was finished while it was being spawned: nobody follows
        // it any more. Kill its whole group, wait for it and stop tracking
        // it, so nothing keeps running unsupervised.
        tracing::warn!(job = %id, pgid = info.pgid, "job finished while starting; killing it");
        handle.cancel();
        let _ = running.wait().await;
        if let Some(r) = &shared.reaper {
            r.untrack(handle.unit());
        }
        return None;
    };
    tracing::info!(job = %id, name = %name, pgid = info.pgid, "job started");

    let mut wait = std::pin::pin!(running.wait());
    let mut tick = interval_at(Instant::now() + PROGRESS_EVERY, PROGRESS_EVERY);
    let finished = loop {
        tokio::select! {
            f = &mut wait => break f,
            _ = tick.tick() => {
                let _ = events.send(JobEvent::Progress {
                    elapsed_ms: now_ms().saturating_sub(info.started_at),
                    log_bytes: handle.log_bytes(),
                    stalled_ms: stalls::stalled_for(shared, id),
                });
            }
        }
    };
    if let Some(r) = &shared.reaper {
        r.untrack(handle.unit());
    }
    if let Some(entry) = shared.state().jobs.get_mut(id) {
        entry
            .usage
            .seal(finished.leader_cpu_us, duration_ms(finished.duration));
    }
    if let Some(text) = &finished.leftover {
        tracing::warn!(job = %id, name = %name, "{text}");
    }
    Some(finished)
}

/// Runs an `exec` job: its argv with the caller's environment plus
/// `SLUICE_JOB`, output framed into `<logs>/<job>.exec`.
async fn start_exec(shared: Arc<Shared>, id: String, request: Arc<ExecRequest>) {
    let name = format!("exec '{}'", request.label);
    if shared.state().jobs.get(&id).is_none_or(|e| e.cancelled) {
        finish_job(&shared, &id, killed_outcome(&name), None);
        return;
    }
    let Some((program, args)) = request.argv.split_first() else {
        let outcome = Outcome {
            status: OutcomeStatus::Error,
            message: format!("{name}: empty argv"),
            ..Outcome::default()
        };
        finish_job(&shared, &id, outcome, None);
        return;
    };
    let mut env = request.env.clone();
    env.insert(JOB_ENV_VAR.to_owned(), id.clone());
    let spec = ExecSpec {
        job_id: id.clone(),
        gate: name.clone(),
        launch: Launch::Argv {
            program: program.clone(),
            args: args.to_vec(),
        },
        sink: Sink::Spool,
        cwd: request.cwd.clone(),
        env,
        timeout: timeout_of(request.timeout_ms),
        nice: shared.config.nice,
        ionice: shared.config.ionice,
        log_path: shared.config.logs_dir.join(format!("{id}.exec")),
        wrapper: Vec::new(),
        leaf: None,
        end_escaped: true,
        drain: executor::DrainLimits::default(),
    };
    let Some(Launched {
        finished,
        memory_kill,
    }) = launch(&shared, &id, spec).await
    else {
        return;
    };
    let secs = finished.duration.as_secs_f64();
    let mut outcome = Outcome {
        duration_ms: duration_ms(finished.duration),
        log_path: Some(finished.log_path.clone()),
        leftover: finished.leftover.clone(),
        ..Outcome::default()
    };
    (outcome.status, outcome.message) = match finished.status {
        ExecStatus::Exited(0) => (
            OutcomeStatus::Pass,
            format!("{name} exited 0 in {secs:.1}s"),
        ),
        ExecStatus::Exited(n) => (
            OutcomeStatus::Fail,
            format!("{name} exited {n} after {secs:.1}s"),
        ),
        ExecStatus::Signaled(s) => (
            OutcomeStatus::Fail,
            format!("{name} was killed by signal {s} after {secs:.1}s"),
        ),
        ExecStatus::Timeout => (
            OutcomeStatus::Timeout,
            format!(
                "{name} timed out after {}",
                humantime::format_duration(Duration::from_millis(request.timeout_ms))
            ),
        ),
        ExecStatus::Killed => (
            OutcomeStatus::Killed,
            format!("{name} was killed after {secs:.1}s"),
        ),
    };
    match finished.status {
        ExecStatus::Exited(n) => outcome.exit_code = Some(n),
        ExecStatus::Signaled(s) => outcome.signal = Some(s),
        ExecStatus::Timeout | ExecStatus::Killed => {}
    }
    if let Some(kill) = memory_kill {
        outcome.status = OutcomeStatus::Killed;
        outcome.message = kill.message;
        outcome.killed_by = Some(memkill::KILLED_BY_MEMORY.to_owned());
        outcome.memory_peak_bytes = kill.peak_bytes;
    }
    let tail = shared.config.tail_lines;
    let log = finished.log_path;
    outcome.tail = tokio::task::spawn_blocking(move || executor::tail_lines(&log, tail))
        .await
        .unwrap_or_default();
    let exit_code = outcome.exit_code;
    finish_job(&shared, &id, outcome, exit_code);
}

async fn start_gate(shared: Arc<Shared>, id: String, request: Arc<RunRequest>) {
    let gate = request.gate.name.clone();

    let marker = if request.no_marker {
        None
    } else {
        marker_hit(&shared, &request).await
    };
    if let Some(marker) = marker {
        log_hook_run(hook_run_tag(&request).as_deref(), "hit by the double-check");
        let outcome = Outcome {
            status: OutcomeStatus::Cached,
            exit_code: Some(0),
            duration_ms: marker.duration_ms,
            message: format!(
                "{gate}: a pass for this tree appeared while queued (job {})",
                marker.job_id
            ),
            ..Outcome::default()
        };
        finish_job(&shared, &id, outcome, Some(0));
        return;
    }
    if shared.state().jobs.get(&id).is_none_or(|e| e.cancelled) {
        finish_job(&shared, &id, killed_outcome(&gate), None);
        return;
    }

    let log_path = shared.config.logs_dir.join(format!("{id}.log"));
    let Some(launched) = launch(&shared, &id, exec_spec(&shared, &request, &id, &log_path)).await
    else {
        return;
    };
    let (outcome, exit_code) = conclude(&shared, &request, &id, launched).await;
    finish_job(&shared, &id, outcome, exit_code);
}

fn killed_outcome(gate: &str) -> Outcome {
    Outcome {
        status: OutcomeStatus::Killed,
        message: format!("{gate} was killed"),
        ..Outcome::default()
    }
}

/// Status, exit code, message and miss reason of a finished run.
fn classify(
    request: &RunRequest,
    finished: &Finished,
) -> (OutcomeStatus, Option<i32>, String, Option<&'static str>) {
    let gate = &request.gate.name;
    let secs = finished.duration.as_secs_f64();
    match finished.status {
        ExecStatus::Exited(0) => (
            OutcomeStatus::Pass,
            Some(0),
            format!("{gate} passed in {secs:.1}s"),
            None,
        ),
        ExecStatus::Exited(n) => (
            OutcomeStatus::Fail,
            Some(n),
            format!("{gate} failed with exit code {n} after {secs:.1}s"),
            Some("gate failed"),
        ),
        ExecStatus::Signaled(_) => (
            OutcomeStatus::Fail,
            None,
            format!("{gate} was terminated by a signal after {secs:.1}s"),
            Some("gate failed"),
        ),
        ExecStatus::Timeout => (
            OutcomeStatus::Timeout,
            None,
            format!(
                "{gate} timed out after {}",
                humantime::format_duration(Duration::from_millis(request.gate.timeout_ms))
            ),
            Some("timed out"),
        ),
        ExecStatus::Killed => (
            OutcomeStatus::Killed,
            None,
            format!("{gate} was killed after {secs:.1}s"),
            Some("killed"),
        ),
    }
}

/// Inputs of the post-run cache bookkeeping (runs on a blocking thread).
struct CacheWrite {
    request: Arc<RunRequest>,
    key: CacheKey,
    job_id: String,
    version: String,
    ttl: Duration,
    log_path: PathBuf,
    duration_ms: u64,
    exit_code: Option<i32>,
    miss_reason: Option<&'static str>,
}

impl CacheWrite {
    fn miss(&self, store: &MarkerStore, exit_code: Option<i32>, reason: &str) {
        let record = MissRecord {
            format: CACHE_FORMAT_VERSION,
            key: self.key.clone(),
            gate: self.request.gate.name.clone(),
            exit_code,
            reason: reason.to_owned(),
            job_id: self.job_id.clone(),
            log_path: Some(self.log_path.clone()),
            recorded_at: sluice_gate_core::dirs::now_rfc3339(),
        };
        if let Err(e) = store.write_miss(&record) {
            tracing::warn!("cannot record the miss: {e}");
        }
    }

    /// Writes the marker (pass on an unchanged tree) or a miss record;
    /// returns `(marker_written, not_cached_reason)`.
    fn apply(self) -> (bool, Option<String>) {
        let store = MarkerStore::new(&self.request.repo.common_dir);
        if let Some(reason) = self.miss_reason {
            self.miss(&store, self.exit_code, reason);
            return (false, None);
        }
        let Some(tree_before) = self.request.tree.clone() else {
            return (false, Some("the tree is unknown".to_owned()));
        };
        let env: BTreeMap<String, String> = sluice_gate_core::config::process_env();
        let after = tree::scratch_root(&env).and_then(|root| {
            tree::snapshot(&repo_paths(&self.request), &self.request.probe_env, &root)
        });
        match after {
            Ok(snap) if snap.tree() == Some(&tree_before) => {
                let marker = Marker {
                    format: CACHE_FORMAT_VERSION,
                    key: self.key.clone(),
                    tree: tree_before,
                    gate: self.request.gate.name.clone(),
                    cmd: command_with_args(
                        &normalize_cmd(&self.request.gate.cmd),
                        &self.request.extra,
                    ),
                    passed_at: sluice_gate_core::dirs::now_rfc3339(),
                    duration_ms: self.duration_ms,
                    exit_code: 0,
                    job_id: self.job_id.clone(),
                    sluice_version: self.version.clone(),
                    committed_tree: self.request.committed_tree.clone(),
                };
                match store.write(&marker) {
                    Ok(()) => {
                        let _ = store.prune(self.ttl);
                        (true, None)
                    }
                    Err(e) => (false, Some(format!("cannot write the marker: {e}"))),
                }
            }
            Ok(_) => {
                self.miss(&store, Some(0), "the gate modified the tree");
                (
                    false,
                    Some("the gate modified the tree; verify the new tree again".to_owned()),
                )
            }
            Err(e) => (false, Some(format!("cannot snapshot the tree: {e}"))),
        }
    }
}

/// Maps a finished run to its outcome and writes the marker or miss record.
async fn conclude(
    shared: &Arc<Shared>,
    request: &Arc<RunRequest>,
    id: &str,
    launched: Launched,
) -> (Outcome, Option<i32>) {
    let Launched {
        finished,
        memory_kill,
    } = launched;
    let (mut status, mut exit_code, mut message, mut miss_reason) = classify(request, &finished);
    let mut killed_by = None;
    let mut memory_peak_bytes = None;
    if let Some(kill) = memory_kill {
        (status, exit_code, message) = (OutcomeStatus::Killed, None, kill.message);
        miss_reason = Some("killed for memory");
        killed_by = Some(memkill::KILLED_BY_MEMORY.to_owned());
        memory_peak_bytes = kill.peak_bytes;
    }
    let mut outcome = Outcome {
        status,
        exit_code,
        duration_ms: duration_ms(finished.duration),
        log_path: Some(finished.log_path.clone()),
        message,
        log_error: finished
            .log_error
            .as_ref()
            .map(|e| format!("{e}; the output was kept in memory for the tail only")),
        killed_by,
        memory_peak_bytes,
        leftover: finished.leftover.clone(),
        ..Outcome::default()
    };
    // Queue-only gates (`no_marker`) never write a marker or a miss record.
    if let Some(key) = request.key.clone().filter(|_| !request.no_marker) {
        let write = CacheWrite {
            request: Arc::clone(request),
            key,
            job_id: id.to_owned(),
            version: shared.config.version.clone(),
            ttl: shared.config.marker_ttl,
            log_path: finished.log_path.clone(),
            duration_ms: outcome.duration_ms,
            exit_code,
            miss_reason,
        };
        match tokio::task::spawn_blocking(move || write.apply()).await {
            Ok((written, reason)) => {
                outcome.marker_written = written;
                outcome.not_cached_reason = reason;
            }
            Err(e) => outcome.not_cached_reason = Some(format!("marker task failed: {e}")),
        }
    }
    let tail = shared.config.tail_lines;
    outcome.tail = tokio::task::spawn_blocking(move || finished.tail(tail))
        .await
        .unwrap_or_default();
    (outcome, exit_code)
}

// ---------------------------------------------------------------------------
// Connections
// ---------------------------------------------------------------------------

/// Why a line could not be read.
#[derive(Debug)]
enum LineError {
    TooLong,
    NotUtf8,
    Io,
}

/// Reads one line of at most [`MAX_LINE_BYTES`] bytes; `Ok(None)` on EOF.
async fn read_line(
    rd: &mut BufReader<OwnedReadHalf>,
) -> std::result::Result<Option<String>, LineError> {
    let mut buf = Vec::new();
    let limit = u64::try_from(MAX_LINE_BYTES).unwrap_or(u64::MAX) + 2;
    let n = (&mut *rd)
        .take(limit)
        .read_until(b'\n', &mut buf)
        .await
        .map_err(|_| LineError::Io)?;
    if n == 0 {
        return Ok(None);
    }
    while matches!(buf.last(), Some(b'\n' | b'\r')) {
        buf.pop();
    }
    if buf.len() > MAX_LINE_BYTES {
        return Err(LineError::TooLong);
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| LineError::NotUtf8)
}

async fn send(wr: &mut OwnedWriteHalf, msg: &ServerMessage) -> bool {
    tracing::debug!(?msg, "send");
    let Ok(line) = proto::encode(msg) else {
        return false;
    };
    wr.write_all(line.as_bytes()).await.is_ok()
}

async fn send_error(wr: &mut OwnedWriteHalf, id: u64, code: ErrorCode, message: impl Into<String>) {
    let _ = send(
        wr,
        &ServerMessage::Error {
            id,
            code,
            message: message.into(),
        },
    )
    .await;
}

fn line_error_message(e: &LineError) -> &'static str {
    match e {
        LineError::TooLong => "line longer than 1 MiB",
        LineError::NotUtf8 => "line is not valid UTF-8",
        LineError::Io => "read error",
    }
}

/// Reads one request line with the handshake timeout. Replies with an
/// error and returns `None` when the line is unusable.
async fn read_message(
    rd: &mut BufReader<OwnedReadHalf>,
    wr: &mut OwnedWriteHalf,
) -> Option<std::result::Result<ClientMessage, serde_json::Error>> {
    match timeout(HANDSHAKE_TIMEOUT, read_line(rd)).await {
        Ok(Ok(Some(line))) => {
            tracing::debug!(line = %line, "recv");
            Some(proto::decode_client(&line))
        }
        Ok(Err(e @ (LineError::TooLong | LineError::NotUtf8))) => {
            send_error(wr, 0, ErrorCode::BadRequest, line_error_message(&e)).await;
            None
        }
        Ok(Ok(None) | Err(LineError::Io)) | Err(_) => None,
    }
}

/// Reads `hello` and answers `welcome`; returns the client name, `None`
/// when the connection must close.
async fn handshake(
    shared: &Shared,
    rd: &mut BufReader<OwnedReadHalf>,
    wr: &mut OwnedWriteHalf,
) -> Option<String> {
    let client = match read_message(rd, wr).await {
        None => return None,
        Some(Ok(ClientMessage::Hello {
            protocol, client, ..
        })) if protocol == PROTOCOL_VERSION => {
            tracing::debug!(client = %client, "hello");
            client
        }
        Some(Ok(ClientMessage::Hello { protocol, .. })) => {
            let msg = format!(
                "this daemon speaks protocol {PROTOCOL_VERSION}, the client speaks {protocol}; run `sluice daemon stop`"
            );
            send_error(wr, 0, ErrorCode::Protocol, msg).await;
            return None;
        }
        Some(Ok(_)) => {
            send_error(wr, 0, ErrorCode::Protocol, "expected hello").await;
            return None;
        }
        Some(Err(e)) => {
            send_error(
                wr,
                0,
                ErrorCode::BadRequest,
                format!("malformed hello: {e}"),
            )
            .await;
            return None;
        }
    };
    let mut features = vec![FEATURE_EXEC.to_owned(), FEATURE_QUEUE_ONLY.to_owned()];
    features.extend(shared.extensions().features.iter().cloned());
    let welcome = ServerMessage::Welcome {
        protocol: PROTOCOL_VERSION,
        daemon: format!("sluice-gate {}", shared.config.version),
        instance: shared.instance.clone(),
        pid: shared.pid,
        started_at: shared.started_at.clone(),
        features,
    };
    send(wr, &welcome).await.then_some(client)
}

/// Message of the `not-supported` error for `queue-*` requests.
const QUEUE_NOT_SUPPORTED: &str =
    "the running daemon does not support the merge queue; run 'sluice daemon stop' and retry";

/// Routes a `queue-*` request to the first extension that answers.
async fn dispatch_extension(
    shared: &Shared,
    wr: &mut OwnedWriteHalf,
    id: u64,
    msg: ClientMessage,
    ctx: ExtensionCtx,
) {
    let ext = shared.extensions();
    for e in &ext.active {
        if let Some(reply) = e.handle(msg.clone(), &ctx).await {
            let _ = send(wr, &reply).await;
            return;
        }
    }
    if let Some(failure) = ext.failures.first() {
        let message = format!("the merge queue failed to start: {failure}");
        send_error(wr, id, ErrorCode::Internal, message).await;
    } else {
        send_error(wr, id, ErrorCode::NotSupported, QUEUE_NOT_SUPPORTED).await;
    }
}

/// The status report with the queue summary of the first active extension
/// that has one.
async fn status_with_queue(shared: &Shared) -> StatusReport {
    let mut status = status_report(shared);
    for e in &shared.extensions().active {
        if let Some(summary) = e.status_summary().await {
            status.queue = Some(summary);
            break;
        }
    }
    status
}

async fn handle_connection(shared: Arc<Shared>, stream: UnixStream) {
    let conn_id = shared.next_conn.fetch_add(1, Ordering::Relaxed);
    let peer_pid = stream.peer_cred().ok().and_then(|c| c.pid());
    let (rd, mut wr) = stream.into_split();
    let mut rd = BufReader::new(rd);

    let Some(client) = handshake(&shared, &mut rd, &mut wr).await else {
        return;
    };

    let request = match read_message(&mut rd, &mut wr).await {
        None => return,
        Some(Ok(m)) => m,
        Some(Err(e)) => {
            send_error(
                &mut wr,
                0,
                ErrorCode::BadRequest,
                format!("malformed request: {e}"),
            )
            .await;
            return;
        }
    };
    match request {
        ClientMessage::Run { id, request } => {
            let via = run_via(&client, &request);
            handle_run(&shared, rd, wr, id, request, via, peer_pid).await;
        }
        ClientMessage::Exec { id, request } => handle_exec(&shared, rd, wr, id, request).await,
        ClientMessage::Status { id } => {
            let status = Box::new(status_with_queue(&shared).await);
            let _ = send(&mut wr, &ServerMessage::Status { id, status }).await;
        }
        msg @ (ClientMessage::QueueEnqueue { id, .. }
        | ClientMessage::QueueStatus { id, .. }
        | ClientMessage::QueueApprove { id, .. }
        | ClientMessage::QueueRetry { id, .. }
        | ClientMessage::QueueCancel { id, .. }
        | ClientMessage::QueueReconcile { id, .. }
        | ClientMessage::QueuePrFacts { id, .. }) => {
            let ctx = ExtensionCtx {
                conn_id,
                client,
                peer_pid,
            };
            dispatch_extension(&shared, &mut wr, id, msg, ctx).await;
        }
        ClientMessage::Logs { id, job_id, tail } => {
            handle_logs(&shared, &mut wr, id, job_id, tail).await;
        }
        ClientMessage::Event {
            event:
                ClientEvent::Hit {
                    repo,
                    gate,
                    saved_ms,
                },
            ..
        } => {
            shared.store("recording a hit", |s| {
                s.record_hit(now_ms(), &repo, &gate, saved_ms)
            });
        }
        ClientMessage::Stop { id, force } => {
            let running = {
                let st = shared.state();
                st.jobs.keys().filter(|j| st.sched.is_running(j)).count()
            };
            tracing::info!(force, running, "stop requested");
            let _ = send(&mut wr, &ServerMessage::Stopping { id, running }).await;
            remove_socket(&shared.config.socket_path);
            shared.stop.send_replace(Some(force));
        }
        ClientMessage::Cancel { id, .. } => {
            send_error(
                &mut wr,
                id,
                ErrorCode::BadRequest,
                "cancel outside a run connection",
            )
            .await;
        }
        ClientMessage::Signal { id, .. } => {
            send_error(
                &mut wr,
                id,
                ErrorCode::BadRequest,
                "signal outside an exec connection",
            )
            .await;
        }
        ClientMessage::Hello { .. } => {
            send_error(&mut wr, 0, ErrorCode::Protocol, "duplicate hello").await;
        }
    }
}

/// The kernel ceiling last written to job `id`'s leaf (ADR-0027).
fn ceiling_of(shared: &Shared, id: &str) -> Option<u64> {
    let c = shared.containment.as_ref()?;
    shared.ceiling.written(&c.tree().layout.jobs_dir().join(id))
}

#[allow(clippy::too_many_lines, reason = "one report, field by field")]
fn status_report(shared: &Shared) -> StatusReport {
    let now = now_ms();
    let (psi, psi_blocked_ms_total, psi_blocking) = {
        let adm = lock(&shared.psi);
        (adm.info(), adm.blocked_ms_total(), adm.blocking())
    };
    let session = lock(&shared.session).0;
    let (running, queued, total, used, cap, over_admissions, backfill, memory) = {
        let st = shared.state();
        let (running, queued) = st.sched.snapshot(now, psi_blocking);
        let caller = |id: &str| {
            st.jobs
                .get(id)
                .map_or(Caller::default(), |e| e.request.caller())
        };
        let kind_label = |id: &str| {
            st.jobs
                .get(id)
                .map_or((None, None), |e| e.request.kind_label())
        };
        let running: Vec<RunningJob> = running
            .into_iter()
            .map(|v| {
                let (kind, label) = kind_label(&v.id);
                let elapsed_ms = now.saturating_sub(v.started_at);
                let demand = st
                    .jobs
                    .get(&v.id)
                    .and_then(|e| e.usage.demand_so_far(elapsed_ms))
                    .map(|d| (d * 10.0).round() / 10.0);
                let stall_view = stalls::view(st.jobs.get(&v.id));
                let ceiling = ceiling_of(shared, &v.id);
                let tele = st.jobs.get(&v.id).map(|e| &e.telemetry);
                let leaf = tele
                    .filter(|t| t.samples() > 0)
                    .map(telemetry::JobTelemetry::now);
                let escaped = tele.map(telemetry::JobTelemetry::escaped_now);
                RunningJob {
                    caller: caller(&v.id),
                    kind,
                    label,
                    job_id: v.id,
                    repo: v.repo,
                    gate: v.gate,
                    weight: v.weight,
                    weight_effective: Some(v.weight),
                    weight_auto: v.weight_auto.then_some(true),
                    started_at: rfc3339(v.started_at),
                    elapsed_ms,
                    subscribers: v.subscribers,
                    weight_cfg: Some(v.weight_cfg),
                    waited_ms: Some(v.started_at.saturating_sub(v.queued_at)),
                    admission: Some(v.admission.as_str().to_owned()),
                    demand,
                    memory_bytes: v.memory_current,
                    memory_expected_bytes: v.memory_expected.map(|e| e.bytes),
                    memory_expected_learned: v
                        .memory_expected
                        .map(super::scheduler::Expected::learned),
                    memory_expected_basis: v.memory_expected.map(|e| e.basis.as_str().to_owned()),
                    memory_beyond_estimate: v.beyond_estimate.then_some(true),
                    memory_ceiling_bytes: ceiling,
                    memory_swap_bytes: leaf.and_then(|l| l.swap_bytes),
                    memory_pressure_some: leaf.and_then(|l| l.pressure).map(|p| p.some_avg10),
                    memory_pressure_full: leaf.and_then(|l| l.pressure).map(|p| p.full_avg10),
                    escaped_processes: escaped.map(|e| e.0).filter(|&n| n > 0),
                    escaped_bytes: escaped.filter(|e| e.0 > 0).map(|e| e.1),
                    stalled: stall_view,
                }
            })
            .collect();
        let queued: Vec<QueuedJob> = queued
            .into_iter()
            .map(|v| {
                let (kind, label) = kind_label(&v.id);
                QueuedJob {
                    kind,
                    label,
                    job_id: v.id,
                    repo: v.repo,
                    gate: v.gate,
                    weight: v.weight,
                    weight_effective: Some(v.weight),
                    weight_auto: v.weight_auto.then_some(true),
                    queued_at: rfc3339(v.queued_at),
                    waiting_ms: now.saturating_sub(v.queued_at),
                    subscribers: v.subscribers,
                    reason: v.reason,
                    lane: Some(v.lane),
                    rank: Some(v.rank),
                    expected_ms: v.expected_ms,
                    weight_cfg: Some(v.weight_cfg),
                    wait_detail: v.detail.map(str::to_owned),
                    memory_expected_bytes: v.memory_expected.map(|e| e.bytes),
                    memory_expected_learned: v
                        .memory_expected
                        .map(super::scheduler::Expected::learned),
                    memory_expected_basis: v.memory_expected.map(|e| e.basis.as_str().to_owned()),
                    reserved_eta_ms: v.shadow_at.map(|at| at.saturating_sub(now)),
                }
            })
            .collect();
        (
            running,
            queued,
            st.sched.budget(),
            st.sched.used(),
            st.sched.cap(),
            st.sched.over_admissions(),
            st.sched.backfill_stats(),
            st.sched
                .memory_facts()
                .zip(st.sched.memory_headroom())
                .map(|(f, headroom_bytes)| proto::MemoryBudget {
                    available_bytes: f.available_bytes,
                    reserve_bytes: f.reserve_bytes,
                    reserve_basis: Some(
                        if f.reserve_observed {
                            "observed"
                        } else {
                            "configured"
                        }
                        .to_owned(),
                    ),
                    headroom_bytes,
                    session_some_avg10: session.map(|p| p.some_avg10),
                    session_full_avg10: session.map(|p| p.full_avg10),
                }),
        )
    };
    let (idle_cpus, idle_while_waiting_ms, waiting_wall_ms) = {
        let u = lock(&shared.util);
        (
            u.idle_cpus().map(|v| (v * 10.0).round() / 10.0),
            u.idle_while_waiting_ms(),
            u.waiting_wall_ms(),
        )
    };
    let (containment, sessions) = match (&shared.containment, &shared.containment_off) {
        (Some(c), _) => {
            let (info, sessions) = c.status();
            (Some(info), Some(sessions))
        }
        (None, Some(reason)) => (
            Some(proto::ContainmentInfo {
                level: "off".to_owned(),
                detail: Some(reason.clone()).filter(|r| !r.is_empty()),
                ..proto::ContainmentInfo::default()
            }),
            None,
        ),
        (None, None) => (None, None),
    };
    let mut totals = shared
        .store("reading totals", |s| s.totals(None))
        .unwrap_or_default();
    // Kept in memory: covers this daemon instance only.
    totals.psi_blocked_ms_total = psi_blocked_ms_total;
    totals.idle_while_waiting_ms = Some(idle_while_waiting_ms);
    totals.waiting_wall_ms = Some(waiting_wall_ms);
    totals.over_admissions = Some(over_admissions);
    totals.backfilled = Some(backfill.backfilled);
    totals.backfill_head_delay_ms = Some(backfill.head_delay_ms);
    StatusReport {
        schema: STATUS_SCHEMA_VERSION,
        daemon: DaemonInfo {
            instance: shared.instance.clone(),
            pid: shared.pid,
            started_at: shared.started_at.clone(),
            version: shared.config.version.clone(),
            socket: shared.config.socket_path.clone(),
            log_level: shared.config.log.level.clone(),
        },
        budget: BudgetInfo {
            total,
            used,
            psi,
            cap: Some(cap),
            cpus: Some(shared.cpus),
            idle_cpus,
            memory,
        },
        running,
        queued,
        totals,
        queue: None,
        interventions: recent_interventions(shared),
        containment,
        sessions,
    }
}

async fn handle_logs(
    shared: &Shared,
    wr: &mut OwnedWriteHalf,
    id: u64,
    job_id: Option<String>,
    tail: usize,
) {
    let row = shared.store("reading a job", |s| match &job_id {
        Some(j) => s.job(j),
        None => s.newest_job(),
    });
    let Some(Some(row)) = row else {
        send_error(wr, id, ErrorCode::NotFound, "no such job").await;
        return;
    };
    let Some(path) = row.log_path else {
        send_error(
            wr,
            id,
            ErrorCode::NotFound,
            format!("job {} has no log yet", row.id),
        )
        .await;
        return;
    };
    let n = if tail == 0 {
        shared.config.tail_lines
    } else {
        tail
    };
    let p = path.clone();
    let lines = tokio::task::spawn_blocking(move || executor::tail_lines(&p, n))
        .await
        .unwrap_or_default();
    let _ = send(
        wr,
        &ServerMessage::Log {
            id,
            job_id: row.id,
            path,
            lines,
        },
    )
    .await;
}

fn caller_str(caller: Caller) -> &'static str {
    match caller {
        Caller::Agent => "agent",
        Caller::Human => "human",
        Caller::Unknown => "unknown",
    }
}

/// Repository identity used for the per-repository cap and `status`: the
/// parent of the git common dir when it is named `.git` (the main worktree),
/// else the common dir itself (bare repositories), so every worktree of one
/// repository shares it.
fn repo_identity(repo: &proto::RepoInfo) -> PathBuf {
    let common = &repo.common_dir;
    if common.file_name().is_some_and(|n| n == ".git")
        && let Some(parent) = common.parent()
    {
        return parent.to_path_buf();
    }
    common.clone()
}

/// How a `run` request reached the daemon (`job_requests.via`): the MCP
/// server, a git hook, or the CLI.
fn run_via(client: &str, request: &RunRequest) -> &'static str {
    if client.starts_with("sluice-gate-mcp") {
        "mcp"
    } else if request.hook.is_some() {
        "hook"
    } else {
        "cli"
    }
}

/// Priority class of a caller (ADR-0011 M6).
fn class_of(caller: Caller) -> Class {
    match caller {
        Caller::Human => Class::Human,
        Caller::Agent | Caller::Unknown => Class::Agent,
    }
}

/// A job about to be registered, gate or exec.
struct NewJob {
    request: JobRequest,
    /// Scheduler coalescing key (gates only).
    key: Option<CacheKey>,
    /// Exec coalescing identity (exec with `--coalesce-key` only).
    exec_identity: Option<String>,
    /// Repository identity for the per-repository cap and `status`.
    repo: PathBuf,
    /// Fairness lane (the worktree of the request).
    lane: PathBuf,
    weight: u32,
    /// The configured weight is `"auto"` (ADR-0015); `weight` is already the
    /// ceiling of this daemon's budget.
    weight_auto: bool,
    /// Learned-statistics key (gates and `exec` jobs).
    stats_key: Option<StatsKey>,
    /// Client send time.
    requested_at: Option<u64>,
    /// `job_requests.via`.
    via: &'static str,
    client_pid: Option<u32>,
    /// Database columns.
    row_key: Option<String>,
    row_tree: Option<String>,
    row_repo: PathBuf,
    cmd: String,
    session: Option<String>,
}

/// Registers a `run` request (new job or coalesced), or returns an error message.
fn register(
    shared: &Shared,
    request: RunRequest,
    via: &'static str,
) -> std::result::Result<Registered, String> {
    let repo = repo_identity(&request.repo);
    let stats_key = (
        repo.clone(),
        request.gate.name.clone(),
        cmd_hash(&request.cmd, &request.extra),
    );
    // `weight = "auto"` resolves against this daemon's budget, not the
    // client's view of it; an older client sends only the integer.
    let weight = if request.gate.weight_auto {
        auto_ceiling(shared.state().sched.budget())
    } else {
        request.gate.weight
    };
    register_job(
        shared,
        NewJob {
            key: request.key.clone(),
            exec_identity: None,
            lane: request.repo.toplevel.clone(),
            repo,
            weight,
            weight_auto: request.gate.weight_auto,
            stats_key: Some(stats_key),
            requested_at: request.requested_at,
            via,
            client_pid: Some(request.client_pid).filter(|p| *p != 0),
            row_key: request.key.as_ref().map(|k| k.as_str().to_owned()),
            row_tree: request.tree.as_ref().map(|t| t.as_str().to_owned()),
            row_repo: request.repo.toplevel.clone(),
            cmd: request.cmd.clone(),
            session: request.session.clone(),
            request: JobRequest::Gate(Arc::new(request)),
        },
    )
}

/// Identity of an exec request with `--coalesce-key K`: SHA-256 of
/// `"sluice-exec-v1\0" K "\0" cwd "\0" argv joined by NUL`. The environment
/// is deliberately not part of it.
fn exec_identity(request: &ExecRequest) -> Option<String> {
    let key = request.coalesce.as_ref()?;
    let mut h = Sha256::new();
    h.update(b"sluice-exec-v1\0");
    h.update(key.as_bytes());
    h.update(b"\0");
    h.update(request.cwd.as_os_str().as_encoded_bytes());
    h.update(b"\0");
    h.update(request.argv.join("\0").as_bytes());
    Some(
        h.finalize()
            .iter()
            .fold(String::with_capacity(64), |mut s, b| {
                use std::fmt::Write as _;
                let _ = write!(s, "{b:02x}");
                s
            }),
    )
}

/// `argv` quoted for display (the `cmd` column of exec jobs).
fn shell_quote(argv: &[String]) -> String {
    argv.iter()
        .map(|a| {
            let plain = !a.is_empty()
                && a.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c));
            if plain {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Registers an `exec` request (new job or coalesced), or returns an error message.
fn register_exec(shared: &Shared, request: ExecRequest) -> std::result::Result<Registered, String> {
    let repo = request.repo.clone().unwrap_or_else(|| request.cwd.clone());
    // Learned weights of `exec` jobs: the repository (the canonical cwd
    // outside one) and the label; no command hash (ADR-0015).
    let stats_repo = request
        .repo
        .clone()
        .unwrap_or_else(|| std::fs::canonicalize(&request.cwd).unwrap_or(request.cwd.clone()));
    let stats_key = (stats_repo, format!("exec:{}", request.label), String::new());
    register_job(
        shared,
        NewJob {
            key: None,
            exec_identity: exec_identity(&request),
            repo: repo.clone(),
            lane: request.cwd.clone(),
            // The ceiling: `--weight`, `[agent] exec_weight` or half the
            // budget, all resolved by the client. Learning only lowers it.
            weight: request.weight,
            weight_auto: false,
            stats_key: Some(stats_key),
            requested_at: None,
            via: "exec",
            client_pid: Some(request.client_pid).filter(|p| *p != 0),
            row_key: None,
            row_tree: None,
            row_repo: repo,
            cmd: shell_quote(&request.argv),
            session: request.session.clone(),
            request: JobRequest::Exec(Arc::new(request)),
        },
    )
}

/// The `job_requests` row of one request.
fn request_row(job: &NewJob, job_id: &str, attached_at: u64, coalesced: bool) -> RequestRow {
    RequestRow {
        job_id: job_id.to_owned(),
        caller: caller_str(job.request.caller()).to_owned(),
        session: job.session.clone(),
        client_pid: job.client_pid,
        via: job.via.to_owned(),
        requested_at: job.requested_at,
        attached_at,
        coalesced,
    }
}

/// Attaches one more subscriber (already counted by the scheduler) to `job_id`.
fn coalesce_into(
    shared: &Shared,
    st: &mut State,
    job: &NewJob,
    job_id: String,
    position: Option<usize>,
) -> std::result::Result<Registered, String> {
    let now = now_ms();
    let (weight, weight_cfg, expected_ms) = st
        .sched
        .spec(&job_id)
        .map_or((1, 1, None), |s| (s.weight, s.weight_cfg, s.expected_ms));
    let max = st.sched.subscribers_max(&job_id).unwrap_or(1);
    let Some(entry) = st.jobs.get_mut(&job_id) else {
        st.sched.unsubscribe(&job_id);
        return Err("internal error: coalesced into an unknown job".to_owned());
    };
    entry.coalesced += 1;
    let coalesced = entry.coalesced;
    let started_at = entry.started_at;
    let spool = entry.spool.clone();
    let rx = entry.events.subscribe();
    let row = request_row(job, &job_id, now, true);
    let request_row = shared
        .store("updating subscribers", |s| {
            s.set_subscribers(&job_id, u32::try_from(max).unwrap_or(u32::MAX), coalesced)?;
            s.insert_request(&row)
        })
        .flatten();
    Ok(Registered {
        job_id,
        coalesced: true,
        position: position.unwrap_or(0),
        weight,
        weight_cfg,
        expected_ms,
        attached_at: now,
        request_row,
        started_at,
        spool,
        events: rx,
    })
}

/// Registers a new job or attaches the request to an identical one.
#[allow(
    clippy::too_many_lines,
    reason = "scheduler, database row and job entry of one job"
)]
fn register_job(shared: &Shared, job: NewJob) -> std::result::Result<Registered, String> {
    let now = now_ms();
    // Learned history first: the stats mutex is never held with another.
    let (demands_milli, expected_ms) = job
        .stats_key
        .as_ref()
        .map_or_default(|k| lock(&shared.stats).history(k));
    let mut st = shared.state();
    if !st.accepting {
        return Err(st.refusal.to_owned());
    }
    if let Some(identity) = &job.exec_identity
        && let Some(existing) = st.exec_inflight.get(identity).cloned()
        && st.sched.subscribe(&existing).is_some()
    {
        let position = st.sched.position(&existing);
        return coalesce_into(shared, &mut st, &job, existing, position);
    }
    let id = new_job_id();
    let spec = JobSpec {
        id: id.clone(),
        key: job.key.clone(),
        repo: job.repo.clone(),
        lane: job.lane.clone(),
        gate: job.request.name(),
        weight: job.weight,
        weight_cfg: 0,
        weight_auto: job.weight_auto,
        class: class_of(job.request.caller()),
        queued_at: now,
        expected_ms,
        learn_key: job.stats_key.clone(),
        demands_milli,
    };
    match st.sched.enqueue(spec) {
        Enqueued::Created { position } => {
            let (weight, weight_cfg) = st
                .sched
                .spec(&id)
                .map_or((1, 1), |s| (s.weight, s.weight_cfg));
            let row = JobRow {
                id: id.clone(),
                key: job.row_key.clone(),
                tree: job.row_tree.clone(),
                repo: job.row_repo.clone(),
                gate: job.request.name(),
                cmd: job.cmd.clone(),
                weight,
                caller: caller_str(job.request.caller()).to_owned(),
                session: job.session.clone(),
                state: JobState::Queued,
                outcome: None,
                exit_code: None,
                queued_at: now,
                started_at: None,
                finished_at: None,
                log_path: None,
                pgid: None,
                proc_start_ticks: None,
                daemon_instance: shared.instance.clone(),
                subscribers_max: 1,
                coalesced: 0,
                marker_written: false,
            };
            let req = request_row(&job, &id, now, false);
            let request_row = shared
                .store("inserting a job", |s| {
                    s.insert_job(&row)?;
                    s.set_queued_meta(
                        &id,
                        QueuedMeta {
                            requested_at: job.requested_at,
                            weight_cfg,
                            expected_ms,
                        },
                    )?;
                    s.insert_request(&req)
                })
                .flatten();
            let (events, rx) = broadcast::channel(CHANNEL_CAPACITY);
            if let Some(identity) = &job.exec_identity {
                st.exec_inflight.insert(identity.clone(), id.clone());
            }
            st.jobs.insert(
                id.clone(),
                JobEntry {
                    request: job.request,
                    queued_at: now,
                    events,
                    coalesced: 0,
                    cancelled: false,
                    handle: None,
                    started_at: None,
                    spool: None,
                    process: None,
                    exec_identity: job.exec_identity,
                    stats_key: job.stats_key,
                    usage: JobUsage::default(),
                    killed_by: None,
                    guard_message: None,
                    stall: None,
                    outside: memory::OutsideTrack::default(),
                    telemetry: telemetry::JobTelemetry::default(),
                },
            );
            Ok(Registered {
                job_id: id,
                coalesced: false,
                position,
                weight,
                weight_cfg,
                expected_ms,
                attached_at: now,
                request_row,
                started_at: None,
                spool: None,
                events: rx,
            })
        }
        Enqueued::Coalesced { job_id, position } => {
            coalesce_into(shared, &mut st, &job, job_id, position)
        }
    }
}

/// Closes the `job_requests` row of a subscriber.
fn close_request(shared: &Shared, row: Option<i64>, detached: bool) {
    if let Some(row) = row {
        shared.store("closing a request", |s| {
            s.close_request(row, now_ms(), detached)
        });
    }
}

/// Removes one subscriber and applies `last_subscriber_gone` when it was the last.
fn detach(shared: &Shared, job_id: &str) {
    detach_because(shared, job_id, None);
}

/// Records why Sluice cancelled a job, unless an earlier cancel already did:
/// the first cause stays (a guard cancel's `memory` must not become
/// `last-subscriber` when the client drops its connection next).
fn note_killed_by(slot: &mut Option<&'static str>, cause: &'static str) {
    slot.get_or_insert(cause);
}

/// [`detach`] with the client's reason (`cancel.reason`), recorded as the
/// job's `killed_by` when this subscriber was the last one (default
/// `last-subscriber`).
fn detach_because(shared: &Shared, job_id: &str, reason: Option<&str>) {
    detach_with(shared, job_id, reason, false);
}

/// [`detach_because`]; `force` kills the job when its last subscriber goes
/// even under `last_subscriber_gone = "finish"` (a run whose owner is
/// removing its working directory).
fn detach_with(shared: &Shared, job_id: &str, reason: Option<&str>, force: bool) {
    let killed_by = match reason {
        Some(proto::CANCEL_EARLY_VERDICT) => "early-verdict",
        _ => "last-subscriber",
    };
    let drop_queued = {
        let mut st = shared.state();
        let Some(remaining) = st.sched.unsubscribe(job_id) else {
            return;
        };
        tracing::debug!(job = %job_id, remaining, ?reason, "subscriber detached");
        // `finish` keeps a gate running to cache its result; an exec job
        // has nothing to cache, so losing its last subscriber always kills it.
        let is_exec = st.jobs.get(job_id).is_some_and(|e| e.request.is_exec());
        if remaining > 0
            || (shared.config.last_subscriber_gone == LastSubscriberGone::Finish
                && !is_exec
                && !force)
        {
            return;
        }
        if let Some(entry) = st.jobs.get_mut(job_id) {
            // A cancel that already named its cause (the memory guard) keeps it.
            note_killed_by(&mut entry.killed_by, killed_by);
        }
        if st.sched.is_queued(job_id) {
            // Dropped under the lock of the check: the scheduling loop
            // cannot admit it in between.
            let gate = st.jobs.get(job_id).map_or_default(|e| e.request.name());
            tracing::info!(job = %job_id, killed_by, "last subscriber gone, dropping the queued job");
            Some(close_job(
                shared,
                &mut st,
                job_id,
                killed_outcome(&gate),
                None,
                false,
            ))
        } else {
            if let Some(entry) = st.jobs.get_mut(job_id) {
                tracing::info!(job = %job_id, killed_by, "last subscriber gone, cancelling");
                entry.cancelled = true;
                if let Some(h) = &entry.handle {
                    h.cancel();
                }
            }
            None
        }
    };
    if let Some(closed) = drop_queued {
        announce_closed(shared, job_id, closed);
    }
}

/// Reads the client side of a `run` connection in its own task (`read_line`
/// is not cancel-safe); `None` on the channel means EOF or a read error.
fn spawn_reader(
    mut rd: BufReader<OwnedReadHalf>,
) -> (tokio::task::JoinHandle<()>, mpsc::Receiver<Option<String>>) {
    let (tx, rx) = mpsc::channel::<Option<String>>(4);
    let task = tokio::spawn(async move {
        loop {
            let line = read_line(&mut rd).await.ok().flatten();
            let eof = line.is_none();
            if tx.send(line).await.is_err() || eof {
                return;
            }
        }
    });
    (task, rx)
}

/// One subscriber of a job: its request id and how it joined.
struct Subscriber<'a> {
    shared: &'a Shared,
    id: u64,
    job_id: String,
    coalesced: bool,
    /// When this request reached the scheduler (`queue_wait_ms`).
    attached_at: u64,
}

impl Subscriber<'_> {
    /// Translates a job event; the bool is true for the final message.
    fn message(
        &self,
        event: std::result::Result<JobEvent, broadcast::error::RecvError>,
    ) -> Option<(ServerMessage, bool)> {
        let (id, job_id) = (self.id, self.job_id.clone());
        match event {
            Ok(JobEvent::Started { started_at, spool }) => Some((
                ServerMessage::Started {
                    id,
                    job_id,
                    started_at: rfc3339(started_at),
                    spool,
                },
                false,
            )),
            Ok(JobEvent::Progress {
                elapsed_ms,
                log_bytes,
                stalled_ms,
            }) => Some((
                ServerMessage::Progress {
                    id,
                    job_id,
                    elapsed_ms,
                    log_bytes,
                    position: None,
                    stalled_ms,
                },
                false,
            )),
            Ok(JobEvent::Done(outcome, started_at)) => {
                let mut outcome = *outcome;
                if self.coalesced {
                    outcome.coalesced_with = Some(job_id.clone());
                }
                outcome.queue_wait_ms = started_at.map(|s| s.saturating_sub(self.attached_at));
                Some((
                    ServerMessage::Done {
                        id,
                        job_id,
                        outcome,
                    },
                    true,
                ))
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                tracing::debug!(job = %job_id, "subscriber lagged by {n} events");
                None
            }
            Err(broadcast::error::RecvError::Closed) => Some((
                ServerMessage::Done {
                    id,
                    job_id,
                    outcome: Outcome {
                        status: OutcomeStatus::Error,
                        message: "the job vanished without an outcome".to_owned(),
                        ..Outcome::default()
                    },
                },
                true,
            )),
        }
    }

    /// `progress` with the queue position while the job is still queued.
    fn queued_progress(&self) -> Option<ServerMessage> {
        let st = self.shared.state();
        let position = st.sched.position(&self.job_id)?;
        let queued_at = st.jobs.get(&self.job_id)?.queued_at;
        Some(ServerMessage::Progress {
            id: self.id,
            job_id: self.job_id.clone(),
            elapsed_ms: now_ms().saturating_sub(queued_at),
            log_bytes: 0,
            position: Some(position),
            stalled_ms: None,
        })
    }
}

/// What identifies a `run` request that came from a git hook, for its log
/// line (`None` without a hook): gate, hook, the first 12 hex digits of the
/// tree and key (`-` when unknown) and the caller.
fn hook_run_tag(request: &RunRequest) -> Option<String> {
    let hook = request.hook.as_ref()?;
    let short =
        |h: Option<&str>| h.map_or_else(|| "-".to_owned(), |h| h.chars().take(12).collect());
    Some(format!(
        "gate={} hook={hook} tree={} key={} caller={}",
        request.gate.name,
        short(
            request
                .tree
                .as_ref()
                .map(sluice_gate_core::tree::TreeHash::as_str)
        ),
        short(request.key.as_ref().map(CacheKey::as_str)),
        caller_str(request.caller),
    ))
}

/// Logs, at `info`, what the daemon decided about a hook `run` request
/// (`queued`, `coalesced`, `hit by the double-check`), so a hook that missed
/// the cache can be explained from the daemon log alone.
fn log_hook_run(tag: Option<&str>, decision: &str) {
    if let Some(tag) = tag {
        tracing::info!("hook run request: {tag} decision={decision}");
    }
}

/// First answer of an extension to a hook `run` request (see
/// [`Extension::vouch_run`]); only hook runs are asked.
async fn ask_extensions(
    shared: &Shared,
    request: &RunRequest,
    peer_pid: Option<i32>,
) -> Option<Vouch> {
    let peer = peer_pid.and_then(|p| u32::try_from(p).ok());
    for e in &shared.extensions().active {
        if let Some(v) = e.vouch_run(request, peer).await {
            return Some(v);
        }
    }
    None
}

/// Replies to a vouched `run` with the `done` a normal run would end with:
/// `cached` (exit 0) for a verified gate, `error` for a refused one. No
/// `queued`/`started` precede it (the client reads until `done`), nothing is
/// registered and nothing runs.
async fn answer_vouch(wr: &mut OwnedWriteHalf, id: u64, request: &RunRequest, vouch: Vouch) {
    let gate = &request.gate.name;
    let (job_id, outcome) = match vouch {
        Vouch::Verified { train_id, job_id } => {
            let by = job_id.as_ref().map_or_else(
                || format!("merge train {train_id}"),
                |job| format!("merge train {train_id} (job {job})"),
            );
            tracing::info!("push hook vouched: train={train_id} gate={gate} verdict=verified");
            let outcome = Outcome {
                status: OutcomeStatus::Cached,
                exit_code: Some(0),
                message: format!("{gate}: verified by {by}"),
                ..Outcome::default()
            };
            (job_id.unwrap_or_default(), outcome)
        }
        Vouch::Refused { message } => {
            tracing::info!("push hook vouched: train=- gate={gate} verdict=refused: {message}");
            let outcome = Outcome {
                status: OutcomeStatus::Error,
                message,
                ..Outcome::default()
            };
            (String::new(), outcome)
        }
    };
    let done = ServerMessage::Done {
        id,
        job_id,
        outcome,
    };
    let _ = send(wr, &done).await;
}

#[allow(clippy::too_many_lines, reason = "one connection, in protocol order")]
async fn handle_run(
    shared: &Arc<Shared>,
    rd: BufReader<OwnedReadHalf>,
    mut wr: OwnedWriteHalf,
    id: u64,
    request: RunRequest,
    via: &'static str,
    peer_pid: Option<i32>,
) {
    let hook_tag = hook_run_tag(&request);
    if request.hook.is_some()
        && let Some(vouch) = ask_extensions(shared, &request, peer_pid).await
    {
        answer_vouch(&mut wr, id, &request, vouch).await;
        return;
    }
    let Registered {
        job_id,
        coalesced,
        position,
        weight,
        weight_cfg,
        expected_ms,
        attached_at,
        request_row,
        started_at,
        mut events,
        ..
    } = match register(shared, request, via) {
        Ok(r) => r,
        Err(message) => {
            send_error(&mut wr, id, ErrorCode::Internal, message).await;
            return;
        }
    };
    tracing::info!(job = %job_id, coalesced, position, "run request queued");
    log_hook_run(
        hook_tag.as_deref(),
        if coalesced { "coalesced" } else { "queued" },
    );
    if !coalesced {
        shared.wake.notify_one();
    }
    let sub = Subscriber {
        shared,
        id,
        job_id,
        coalesced,
        attached_at,
    };
    let queued = ServerMessage::Queued {
        id,
        job_id: sub.job_id.clone(),
        position,
        coalesced,
        weight,
        weight_cfg: Some(weight_cfg),
        expected_ms,
    };
    if !send(&mut wr, &queued).await {
        detach(shared, &sub.job_id);
        close_request(shared, request_row, true);
        return;
    }
    // A request that joins a running job never sees the broadcast `started`.
    if let Some(started_at) = started_at {
        let started = ServerMessage::Started {
            id,
            job_id: sub.job_id.clone(),
            started_at: rfc3339(started_at),
            spool: None,
        };
        if !send(&mut wr, &started).await {
            detach(shared, &sub.job_id);
            close_request(shared, request_row, true);
            return;
        }
    }

    let (reader, mut lines) = spawn_reader(rd);
    let mut tick = interval_at(Instant::now() + PROGRESS_EVERY, PROGRESS_EVERY);
    let mut detached = false;
    loop {
        let (msg, last) = tokio::select! {
            ev = events.recv() => match sub.message(ev) {
                Some(m) => m,
                None => continue,
            },
            _ = tick.tick() => match sub.queued_progress() {
                Some(m) => (m, false),
                None => continue,
            },
            line = lines.recv() => match line.flatten().map(|l| proto::decode_client(&l)) {
                None => {
                    tracing::debug!(job = %sub.job_id, "subscriber left");
                    detach(shared, &sub.job_id);
                    detached = true;
                    break;
                }
                Some(Ok(ClientMessage::Cancel { reason, .. })) => {
                    tracing::debug!(job = %sub.job_id, ?reason, "subscriber cancelled");
                    detach_because(shared, &sub.job_id, reason.as_deref());
                    detached = true;
                    break;
                }
                Some(Ok(_)) => {
                    send_error(&mut wr, id, ErrorCode::BadRequest, "only cancel is accepted during a run").await;
                    continue;
                }
                Some(Err(e)) => {
                    send_error(&mut wr, id, ErrorCode::BadRequest, format!("malformed message: {e}")).await;
                    continue;
                }
            },
        };
        if !send(&mut wr, &msg).await && !last {
            detach(shared, &sub.job_id);
            detached = true;
            break;
        }
        if last {
            break;
        }
    }
    close_request(shared, request_row, detached);
    reader.abort();
}

/// What a forwarded signal did.
enum SignalAction {
    /// Sent to the job's process group; keep serving the connection.
    Forwarded,
    /// The subscriber was detached (queued job, or other subscribers left
    /// running); close the connection.
    Detached,
}

/// Forwards `signal` from an exec client: `killpg(sig)` when the job is
/// running and this is its only subscriber (then, once the leader is gone,
/// SIGKILL to what is left of the group; after `KILL_GRACE` + 5 s with the
/// leader still alive, the cancel sequence). Otherwise the subscriber is
/// detached, which drops a queued job left without subscribers.
fn forward_signal(shared: &Arc<Shared>, job_id: &str, signal: ExecSignal) -> SignalAction {
    let target = {
        let st = shared.state();
        let alone = st.sched.subscribers(job_id) == Some(1);
        st.jobs
            .get(job_id)
            .and_then(|e| Some((e.process.clone()?, e.handle.clone()?)))
            .filter(|_| alone && st.sched.is_running(job_id))
    };
    let Some((info, handle)) = target else {
        detach(shared, job_id);
        return SignalAction::Detached;
    };
    let Ok(sig) = nix::sys::signal::Signal::try_from(signal.number()) else {
        detach(shared, job_id);
        return SignalAction::Detached;
    };
    tracing::info!(job = %job_id, ?signal, pgid = info.pgid, "forwarding a signal");
    handle.signal(sig);
    let shared = Arc::clone(shared);
    let job_id = job_id.to_owned();
    tokio::spawn(async move {
        let deadline = Instant::now() + executor::KILL_GRACE + SIGNAL_ESCALATE_AFTER;
        loop {
            sleep(Duration::from_millis(50)).await;
            let running = shared
                .state()
                .jobs
                .get(&job_id)
                .and_then(|e| e.process.as_ref().map(|p| p.pid));
            if running != Some(info.pid) {
                return;
            }
            let reused = info.proc_start_ticks.is_some()
                && !executor::process_matches(info.pid, info.proc_start_ticks);
            if reused || process_is_gone(info.pid) {
                // The leader is gone: kill whatever it left behind (background
                // children that ignore SIGINT and hold the output pipes), in
                // its group or out of it.
                handle.cut_output();
                return;
            }
            if Instant::now() >= deadline {
                tracing::info!(job = %job_id, "still running after a forwarded signal; terminating");
                handle.cancel();
                return;
            }
        }
    });
    SignalAction::Forwarded
}

#[allow(clippy::too_many_lines, reason = "one connection, in protocol order")]
async fn handle_exec(
    shared: &Arc<Shared>,
    rd: BufReader<OwnedReadHalf>,
    mut wr: OwnedWriteHalf,
    id: u64,
    request: ExecRequest,
) {
    if request.argv.is_empty() || request.argv[0].is_empty() {
        send_error(&mut wr, id, ErrorCode::BadRequest, "exec needs a command").await;
        return;
    }
    let Registered {
        job_id,
        coalesced,
        position,
        weight,
        weight_cfg,
        attached_at,
        request_row,
        started_at,
        spool,
        mut events,
        ..
    } = match register_exec(shared, request) {
        Ok(r) => r,
        Err(message) => {
            send_error(&mut wr, id, ErrorCode::Internal, message).await;
            return;
        }
    };
    tracing::info!(job = %job_id, coalesced, position, "exec request queued");
    if !coalesced {
        shared.wake.notify_one();
    }
    let sub = Subscriber {
        shared,
        id,
        job_id,
        coalesced,
        attached_at,
    };
    let queued = ServerMessage::Queued {
        id,
        job_id: sub.job_id.clone(),
        position,
        coalesced,
        weight,
        weight_cfg: Some(weight_cfg),
        expected_ms: None,
    };
    if !send(&mut wr, &queued).await {
        detach(shared, &sub.job_id);
        close_request(shared, request_row, true);
        return;
    }
    if let Some(started_at) = started_at {
        let started = ServerMessage::Started {
            id,
            job_id: sub.job_id.clone(),
            started_at: rfc3339(started_at),
            spool,
        };
        if !send(&mut wr, &started).await {
            detach(shared, &sub.job_id);
            close_request(shared, request_row, true);
            return;
        }
    }

    let (reader, mut lines) = spawn_reader(rd);
    let mut tick = interval_at(Instant::now() + PROGRESS_EVERY, PROGRESS_EVERY);
    let mut detached = false;
    loop {
        let (msg, last) = tokio::select! {
            ev = events.recv() => match sub.message(ev) {
                Some(m) => m,
                None => continue,
            },
            _ = tick.tick() => match sub.queued_progress() {
                Some(m) => (m, false),
                None => continue,
            },
            line = lines.recv() => match line.flatten().map(|l| proto::decode_client(&l)) {
                None | Some(Ok(ClientMessage::Cancel { .. })) => {
                    tracing::debug!(job = %sub.job_id, "exec subscriber left");
                    detach(shared, &sub.job_id);
                    detached = true;
                    break;
                }
                Some(Ok(ClientMessage::Signal { signal, .. })) => {
                    match forward_signal(shared, &sub.job_id, signal) {
                        SignalAction::Forwarded => continue,
                        SignalAction::Detached => {
                            detached = true;
                            break;
                        }
                    }
                }
                Some(Ok(_)) => {
                    send_error(&mut wr, id, ErrorCode::BadRequest, "only signal and cancel are accepted during an exec").await;
                    continue;
                }
                Some(Err(e)) => {
                    send_error(&mut wr, id, ErrorCode::BadRequest, format!("malformed message: {e}")).await;
                    continue;
                }
            },
        };
        if !send(&mut wr, &msg).await && !last {
            detach(shared, &sub.job_id);
            detached = true;
            break;
        }
        if last {
            break;
        }
    }
    close_request(shared, request_row, detached);
    reader.abort();
}

// ---------------------------------------------------------------------------
// Client helper
// ---------------------------------------------------------------------------

/// Connects to the daemon, performs the handshake and sends `request`.
///
/// Returns the write half (to send `cancel` or close) and the reply stream
/// as an async line reader (decode each line with
/// [`sluice_gate_proto::decode_server`]). Small on purpose: the CLI has its
/// own client.
///
/// # Errors
///
/// [`Error::Io`] when the socket cannot be reached or written, and
/// [`Error::Protocol`] when the daemon does not answer with a matching
/// `welcome`.
pub async fn connect(
    socket: &Path,
    request: &ClientMessage,
) -> Result<(OwnedWriteHalf, Lines<BufReader<OwnedReadHalf>>)> {
    let stream = UnixStream::connect(socket)
        .await
        .map_err(io_err(format!("connecting to {}", socket.display())))?;
    let (rd, mut wr) = stream.into_split();
    let mut lines = BufReader::new(rd).lines();
    let hello = ClientMessage::Hello {
        protocol: PROTOCOL_VERSION,
        client: format!("sluice-gate {}", env!("CARGO_PKG_VERSION")),
        pid: std::process::id(),
    };
    let write =
        |msg: &ClientMessage| proto::encode(msg).map_err(|e| Error::Protocol(e.to_string()));
    wr.write_all(write(&hello)?.as_bytes())
        .await
        .map_err(io_err("sending hello"))?;
    let line = lines
        .next_line()
        .await
        .map_err(io_err("reading welcome"))?
        .ok_or_else(|| Error::Protocol("the daemon closed the connection".to_owned()))?;
    match proto::decode_server(&line) {
        Ok(ServerMessage::Welcome { protocol, .. }) if protocol == PROTOCOL_VERSION => {}
        Ok(other) => {
            return Err(Error::Protocol(format!(
                "unexpected handshake reply: {other:?}"
            )));
        }
        Err(e) => return Err(Error::Protocol(format!("malformed handshake reply: {e}"))),
    }
    wr.write_all(write(request)?.as_bytes())
        .await
        .map_err(io_err("sending the request"))?;
    Ok((wr, lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_passing_runs_teach_the_demand() {
        assert!(learns_from(OutcomeStatus::Pass));
        for status in [
            OutcomeStatus::Fail,
            OutcomeStatus::Timeout,
            OutcomeStatus::Killed,
            OutcomeStatus::Cached,
            OutcomeStatus::Error,
            OutcomeStatus::Unknown,
        ] {
            assert!(!learns_from(status), "{status:?}");
        }
    }

    #[test]
    fn the_first_cancel_cause_is_kept() {
        let mut slot = None;
        note_killed_by(&mut slot, memkill::KILLED_BY_MEMORY);
        note_killed_by(&mut slot, "last-subscriber");
        note_killed_by(&mut slot, "stop");
        assert_eq!(slot, Some(memkill::KILLED_BY_MEMORY));
        let mut slot = None;
        note_killed_by(&mut slot, "last-subscriber");
        assert_eq!(slot, Some("last-subscriber"));
    }

    #[test]
    fn the_classifiers_killed_by_survives_close_job_unless_sluice_cancelled() {
        let memory = || Some(memkill::KILLED_BY_MEMORY.to_owned());
        assert_eq!(
            merged_killed_by(OutcomeStatus::Killed, None, memory()),
            memory()
        );
        // Sluice's own reason wins over the classifier's.
        assert_eq!(
            merged_killed_by(OutcomeStatus::Killed, Some("stop"), memory()),
            Some("stop".to_owned())
        );
        assert_eq!(merged_killed_by(OutcomeStatus::Killed, None, None), None);
        // Only killed outcomes carry one.
        for status in [
            OutcomeStatus::Fail,
            OutcomeStatus::Pass,
            OutcomeStatus::Error,
        ] {
            assert_eq!(merged_killed_by(status, Some("stop"), memory()), None);
        }
    }

    fn key() -> StatsKey {
        (PathBuf::from("/r"), "test".to_owned(), "c0ffee".to_owned())
    }

    fn sampled(peak: u64) -> JobUsage {
        let mut usage = JobUsage::default();
        usage.observe_memory(WorkingSet {
            bytes: peak / 2,
            peak: Some(peak + 7),
        });
        usage.observe_memory(WorkingSet {
            bytes: peak,
            peak: Some(peak + 9),
        });
        usage.observe_memory(WorkingSet {
            bytes: peak / 3,
            peak: Some(peak + 8),
        });
        usage
    }

    fn outcome(status: OutcomeStatus, killed_by: Option<&str>) -> Outcome {
        Outcome {
            status,
            killed_by: killed_by.map(str::to_owned),
            ..Outcome::default()
        }
    }

    /// ADR-0019: passing runs and runs killed for lack of memory teach the
    /// expected peak; failed and timed-out runs only leave a lower bound
    /// (ADR-0022); nothing else teaches; the weight still learns from
    /// passing runs only.
    #[test]
    fn memory_is_learned_from_passes_and_memory_kills_only() {
        let usage = sampled(1000);
        let pass = learned_memory(&key(), &usage, &outcome(OutcomeStatus::Pass, None), "j", 5)
            .expect("a pass teaches")
            .1;
        assert_eq!(pass.anon_peak_bytes, 1000, "the largest sample");
        assert_eq!(pass.peak_bytes, Some(1009), "memory.peak, shown only");
        assert_eq!((pass.outcome.as_str(), pass.oom_killed), ("pass", false));
        assert_eq!(
            (pass.gate.as_str(), pass.cmd_hash.as_str()),
            ("test", "c0ffee")
        );
        let mut killed = outcome(OutcomeStatus::Killed, Some(memkill::KILLED_BY_MEMORY));
        killed.memory_peak_bytes = Some(4242);
        let killed = learned_memory(&key(), &usage, &killed, "j", 5).unwrap().1;
        assert_eq!(
            (killed.outcome.as_str(), killed.oom_killed),
            ("killed", true)
        );
        assert_eq!(killed.peak_bytes, Some(4242), "the kernel's peak wins");
        for no in [
            outcome(OutcomeStatus::Error, None),
            outcome(OutcomeStatus::Cached, None),
            // Sluice's own cancel is not a memory kill.
            outcome(OutcomeStatus::Killed, Some("stop")),
            outcome(OutcomeStatus::Killed, None),
        ] {
            assert_eq!(learned_memory(&key(), &usage, &no, "j", 5), None, "{no:?}");
        }
        // Nothing sampled (or only zeros): nothing to learn.
        let none = JobUsage::default();
        let pass = outcome(OutcomeStatus::Pass, None);
        assert_eq!(learned_memory(&key(), &none, &pass, "j", 5), None);
        let mut zeros = JobUsage::default();
        zeros.observe_memory(WorkingSet::default());
        assert_eq!(learned_memory(&key(), &zeros, &pass, "j", 5), None);
        // The weight's rule is unchanged.
        assert!(learns_from(OutcomeStatus::Pass));
        assert!(!learns_from(OutcomeStatus::Killed));
    }

    /// ADR-0022: a run that ended `fail` or `timeout` records its peak as a
    /// lower bound; a pass, a memory kill and a cancel do not.
    #[test]
    fn failed_and_timed_out_runs_record_a_lower_bound() {
        let usage = sampled(1000);
        for (status, label) in [
            (OutcomeStatus::Fail, "fail"),
            (OutcomeStatus::Timeout, "timeout"),
        ] {
            let row = learned_memory(&key(), &usage, &outcome(status, None), "j", 5)
                .expect("a bound")
                .1;
            assert_eq!(row.outcome, label);
            assert_eq!((row.anon_peak_bytes, row.oom_killed), (1000, false));
            assert!(row.is_lower_bound());
        }
        let pass = learned_memory(&key(), &usage, &outcome(OutcomeStatus::Pass, None), "j", 5);
        assert!(!pass.unwrap().1.is_lower_bound());
        let killed = outcome(OutcomeStatus::Killed, Some(memkill::KILLED_BY_MEMORY));
        assert!(
            !learned_memory(&key(), &usage, &killed, "j", 5)
                .unwrap()
                .1
                .is_lower_bound()
        );
        // An early verdict or a cancel ends `killed` without the memory cause.
        for no in [Some("stop"), Some("early-verdict"), None] {
            let o = outcome(OutcomeStatus::Killed, no);
            assert_eq!(learned_memory(&key(), &usage, &o, "j", 5), None);
        }
        // No sampled working set, no bound.
        let fail = outcome(OutcomeStatus::Fail, None);
        assert_eq!(
            learned_memory(&key(), &JobUsage::default(), &fail, "j", 5),
            None
        );
        // Weights and durations still learn from passes only.
        assert!(!learns_from(OutcomeStatus::Fail));
        assert!(!learns_from(OutcomeStatus::Timeout));
    }
}
