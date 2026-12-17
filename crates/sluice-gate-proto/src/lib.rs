//! IPC protocol types between the Sluice daemon and its clients.
//!
//! # Framing
//!
//! Messages travel over a Unix stream socket as newline-delimited JSON: one
//! JSON object per line, UTF-8, compact (no pretty printing). Use [`encode`]
//! to produce a line (it appends the trailing `\n`) and [`decode_client`] /
//! [`decode_server`] to parse one. Lines longer than [`MAX_LINE_BYTES`] must
//! be rejected; [`line_too_long`] performs that check. This crate does no I/O.
//!
//! # Versioning
//!
//! The integer [`PROTOCOL_VERSION`] is exchanged in the `hello` / `welcome`
//! handshake; any incompatible change bumps it. Within a version, new optional
//! fields may be added to any message: every wire type tolerates unknown
//! fields (no `deny_unknown_fields`) and gives optional fields a
//! `#[serde(default)]`. [`STATUS_SCHEMA_VERSION`] versions the `status` reply
//! payload separately and is bumped when a field changes meaning.
//!
//! Both top-level enums are internally tagged with `type` and use kebab-case
//! spellings, for example `{"type":"run","id":1,...}`.
//!
//! # Client
//!
//! With the `client` feature, [`client`] provides the blocking daemon client
//! shared by the CLI and the MCP server (ADR-0008).

#[cfg(feature = "client")]
pub mod client;

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sluice_gate_core::forge::{AutoMerge, PrFact};
use sluice_gate_core::key::CacheKey;
use sluice_gate_core::tree::TreeHash;

/// Version of the daemon <-> client protocol.
pub const PROTOCOL_VERSION: u32 = 1;

/// Version of the `status` reply schema ([`StatusReport::schema`]).
pub const STATUS_SCHEMA_VERSION: u32 = 1;

/// Version of the `queue-status` reply schema ([`QueueStatusReport::schema`]).
pub const QUEUE_STATUS_SCHEMA_VERSION: u32 = 1;

/// Feature announced in [`ServerMessage::Welcome::features`] by a daemon
/// that serves the merge-queue messages (`queue-*`).
pub const FEATURE_QUEUE: &str = "queue";

/// Feature announced by a daemon that serves `exec` and `signal`
/// (`sluice exec`, ADR-0010). Clients send `exec` only to a daemon listing it.
pub const FEATURE_EXEC: &str = "exec";

/// Feature announced by a daemon that honours [`RunRequest::no_marker`]
/// (queue-only gates). Clients set `no_marker` only for a daemon listing it.
pub const FEATURE_QUEUE_ONLY: &str = "queue-only";

/// Feature announced by a daemon that honours `trust_member_config` on
/// `queue-enqueue` and `queue-retry` (ADR-0018 section 6). A client refuses the
/// flag when the daemon does not list it, instead of having it ignored.
pub const FEATURE_QUEUE_TRUST_CONFIG: &str = "queue-trust-config";

/// Feature announced by a daemon that lands trains through pull requests
/// (`[queue] land = "pull-request"`, ADR-0025): the `awaiting_merge` states,
/// the `queue-pr-facts` message and `pr_landing` on `queue-approve`. A client
/// that does not see it refuses `--auto-merge`; a daemon refuses to land such
/// a train for a client that does not send `pr_landing`.
pub const FEATURE_QUEUE_PR_LANDING: &str = "queue-pr-landing";

/// Value of [`RunningJob::kind`] / [`QueuedJob::kind`] for `sluice exec` jobs.
pub const JOB_KIND_EXEC: &str = "exec";

/// [`ClientMessage::Cancel::reason`] of an MCP `verify` that ended early
/// because a sibling gate failed (ADR-0011 M4); also the `killed_by` value
/// of a job cancelled that way.
pub const CANCEL_EARLY_VERDICT: &str = "early-verdict";

/// `killed_by` of a job that the kernel OOM killer or `systemd-oomd` killed
/// for lack of memory (ADR-0019): its `status` is `killed` and `message`
/// says what happened.
pub const KILLED_BY_MEMORY: &str = "memory";

/// Maximum accepted length of one protocol line, in bytes (1 MiB).
pub const MAX_LINE_BYTES: usize = 1 << 20;

/// Message sent from a client to the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
#[allow(
    clippy::large_enum_variant,
    reason = "short-lived wire value; keeps the documented unboxed API"
)]
pub enum ClientMessage {
    /// Handshake, always the first line from the client.
    Hello {
        /// Protocol version the client speaks.
        protocol: u32,
        /// Client name and version, for diagnostics.
        client: String,
        /// Client process id.
        pid: u32,
    },
    /// Request to run (or coalesce into) a gate job.
    Run {
        /// Client-chosen request id, echoed in every reply.
        id: u64,
        /// The run request payload.
        #[serde(flatten)]
        request: RunRequest,
    },
    /// Request a status report.
    Status {
        /// Client-chosen request id.
        id: u64,
    },
    /// Request the tail of a job log.
    Logs {
        /// Client-chosen request id.
        id: u64,
        /// Job to read; `None` selects the newest job.
        #[serde(default)]
        job_id: Option<String>,
        /// Number of trailing lines wanted.
        #[serde(default)]
        tail: usize,
    },
    /// Fire-and-forget telemetry from a client that did not need the daemon.
    Event {
        /// Client-chosen request id (conventionally 0).
        id: u64,
        /// The event payload.
        #[serde(flatten)]
        event: ClientEvent,
    },
    /// Ask the daemon to stop.
    Stop {
        /// Client-chosen request id.
        id: u64,
        /// Kill running jobs instead of letting them finish.
        #[serde(default)]
        force: bool,
    },
    /// Detach this subscriber from a running `run` request.
    Cancel {
        /// Id of the `run` request to detach from.
        id: u64,
        /// Why the client detaches, recorded as the job's `killed_by` when
        /// this was its last subscriber (for example
        /// [`CANCEL_EARLY_VERDICT`]); omitted from the wire when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Run an arbitrary command under the budget, without cache (`sluice
    /// exec`). Only sent to a daemon announcing [`FEATURE_EXEC`].
    Exec {
        /// Client-chosen request id, echoed in every reply.
        id: u64,
        /// The exec request payload.
        #[serde(flatten)]
        request: ExecRequest,
    },
    /// Forward a signal to the job of an `exec` connection (valid on such a
    /// connection only; `bad-request` elsewhere).
    Signal {
        /// Id of the `exec` request.
        id: u64,
        /// Signal received by the client.
        signal: ExecSignal,
    },
    /// Merge queue: enqueue a branch. Reply: `queue-job`.
    QueueEnqueue {
        /// Client-chosen request id.
        #[serde(default)]
        id: u64,
        /// The enqueue payload.
        #[serde(flatten)]
        request: EnqueueRequest,
    },
    /// Merge queue: list trains and jobs. Reply: `queue-status`.
    QueueStatus {
        /// Client-chosen request id.
        #[serde(default)]
        id: u64,
        /// Restrict to one repository (its git common dir); `None` lists all.
        #[serde(default)]
        repo: Option<PathBuf>,
    },
    /// Merge queue: approve a `ready` train. Reply: `queue-approved`.
    QueueApprove {
        /// Client-chosen request id.
        #[serde(default)]
        id: u64,
        /// Train to approve.
        train_id: String,
        /// Train hash the client displayed; `stale-plan` when it no longer matches.
        train_hash: String,
        /// Surface the approval came from.
        via: ApproveVia,
        /// Allowlisted environment of the approving client, used for the push.
        #[serde(default)]
        env: BTreeMap<String, String>,
        /// The client opens the pull request of a train that lands through
        /// one (`sluice queue` of this version). A daemon refuses such a
        /// train without it; omitted from the wire when false.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pr_landing: bool,
    },
    /// Merge queue: re-queue a `conflict` or `failed` job. Reply: `queue-job`.
    QueueRetry {
        /// Client-chosen request id.
        #[serde(default)]
        id: u64,
        /// Job to retry.
        job_id: String,
        /// Branch head re-read by the client.
        head_sha: String,
        /// Surface the request came from (audit trail); `None` = CLI.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<ApproveVia>,
        /// Build the job's next train from the member's own `.sluice.toml`
        /// (human CLI only; only sent to a daemon announcing
        /// [`FEATURE_QUEUE_TRUST_CONFIG`]); omitted from the wire when false.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        trust_member_config: bool,
        /// Agent-detection variables of the client (only sent with
        /// `trust_member_config`), so the daemon can refuse an agent's request.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
    /// Merge queue: cancel a job. Reply: `queue-job`.
    QueueCancel {
        /// Client-chosen request id.
        #[serde(default)]
        id: u64,
        /// Job to cancel.
        job_id: String,
        /// Surface the request came from (audit trail); `None` = CLI.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<ApproveVia>,
    },
    /// Merge queue: evaluate `needs_reconcile` trains. Reply: `queue-reconcile`.
    QueueReconcile {
        /// Client-chosen request id.
        #[serde(default)]
        id: u64,
        /// Restrict to one repository (its git common dir); `None` means all.
        #[serde(default)]
        repo: Option<PathBuf>,
    },
    /// Merge queue: what a client's own forge CLI says about the pull
    /// requests of `awaiting_merge` trains (ADR-0025). Facts, not
    /// decisions: the daemon decides. Only sent to a daemon announcing
    /// [`FEATURE_QUEUE_PR_LANDING`]. Reply: `queue-reconcile` (one result per
    /// fact).
    QueuePrFacts {
        /// Client-chosen request id.
        #[serde(default)]
        id: u64,
        /// One report per train.
        facts: Vec<PrFact>,
        /// Allowlisted environment of the client (git credentials), used
        /// only to delete the branch of a train a human cancelled once the
        /// client closed its pull request; omitted from the wire when empty.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
}

/// Payload of a `queue-enqueue` request. The client resolves the branch,
/// its SHA and the worktree's cleanliness itself and sends facts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnqueueRequest {
    /// Absolute path of the repository's git common dir.
    pub repo: PathBuf,
    /// Absolute path of the root of the worktree the request comes from.
    pub worktree: PathBuf,
    /// Branch to queue (short name, without `refs/heads/`).
    pub branch: String,
    /// Commit of the branch captured by the client.
    pub head_sha: String,
    /// Landing target as typed by the user (`<remote>/<branch>` or a local
    /// branch); `None` selects the configured default.
    #[serde(default)]
    pub base: Option<String>,
    /// Who enqueued.
    pub caller: Caller,
    /// Agent session identifier, if any.
    #[serde(default)]
    pub session: Option<String>,
    /// Allowlisted environment of the enqueuing client (credentials for fetches).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Surface the request came from (audit trail); `None` = CLI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<ApproveVia>,
    /// Build the job's train from the branch's own `.sluice.toml` (human CLI
    /// only; only sent to a daemon announcing [`FEATURE_QUEUE_TRUST_CONFIG`]);
    /// omitted from the wire when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trust_member_config: bool,
}

/// Surface a queue request came from: `queue-approve` (required) and,
/// optionally, `queue-enqueue`, `queue-retry`, `queue-cancel`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApproveVia {
    /// The `sluice queue` CLI.
    Cli,
    /// The MCP tools (`queue_approve`, `queue_enqueue`, `queue_retry`,
    /// `queue_cancel`).
    Mcp,
}

/// Payload of a `run` request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRequest {
    /// Repository location.
    pub repo: RepoInfo,
    /// Gate definition as resolved by the client.
    pub gate: GateSpec,
    /// Cache key, `None` when the tree is unknown or caching is off.
    #[serde(default)]
    pub key: Option<CacheKey>,
    /// Working tree hash, `None` when unknown.
    #[serde(default)]
    pub tree: Option<TreeHash>,
    /// Committed tree hash, `None` when unknown.
    #[serde(default)]
    pub committed_tree: Option<TreeHash>,
    /// Command line to execute.
    pub cmd: String,
    /// Extra arguments appended to the command.
    #[serde(default)]
    pub extra: Vec<String>,
    /// Working directory for the gate process.
    pub cwd: PathBuf,
    /// Sanitised environment for the gate process.
    #[serde(default)]
    pub child_env: BTreeMap<String, String>,
    /// Environment used by the daemon to probe git state.
    #[serde(default)]
    pub probe_env: BTreeMap<String, String>,
    /// Who triggered the run.
    pub caller: Caller,
    /// Agent session identifier, if any.
    #[serde(default)]
    pub session: Option<String>,
    /// Client process id.
    pub client_pid: u32,
    /// Git hook that triggered the run, if any.
    #[serde(default)]
    pub hook: Option<String>,
    /// Queue-only gate: skip the marker double-check and never write a
    /// marker or a miss record. Only set for a daemon announcing
    /// [`FEATURE_QUEUE_ONLY`]; omitted from the wire when false.
    #[serde(default, skip_serializing_if = "is_false")]
    pub no_marker: bool,
    /// When the client sent the request (unix milliseconds), the first
    /// point of the job timeline; omitted from the wire when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_at: Option<u64>,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if signature"
)]
fn is_false(b: &bool) -> bool {
    !*b
}

/// Payload of an `exec` request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecRequest {
    /// Command and arguments; `argv[0]` is already resolved to an absolute
    /// path by the client. No shell is involved.
    pub argv: Vec<String>,
    /// Working directory (the caller's).
    pub cwd: PathBuf,
    /// Complete environment of the command (the caller's, verbatim).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Short label shown in `status` and messages (`cargo build`).
    #[serde(default)]
    pub label: String,
    /// Budget units (clamped by the daemon as for gates).
    #[serde(default)]
    pub weight: u32,
    /// Timeout in milliseconds; 0 means none.
    #[serde(default)]
    pub timeout_ms: u64,
    /// Coalescing key (`--coalesce-key`); `None` never coalesces. Requests
    /// coalesce only when key, `cwd` and `argv` are all equal.
    #[serde(default)]
    pub coalesce: Option<String>,
    /// Repository identity (main worktree or common dir) for the
    /// per-repository cap; `None` outside a repository.
    #[serde(default)]
    pub repo: Option<PathBuf>,
    /// Who asked.
    #[serde(default)]
    pub caller: Caller,
    /// Agent session identifier, if any.
    #[serde(default)]
    pub session: Option<String>,
    /// Client process id.
    #[serde(default)]
    pub client_pid: u32,
}

/// A signal forwarded by an `exec` client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum ExecSignal {
    /// SIGINT (Ctrl-C).
    Int,
    /// SIGTERM.
    Term,
    /// SIGHUP.
    Hup,
}

impl ExecSignal {
    /// The Linux signal number.
    pub fn number(self) -> i32 {
        match self {
            Self::Hup => 1,
            Self::Int => 2,
            Self::Term => 15,
        }
    }
}

/// Repository paths.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepoInfo {
    /// Absolute path of the working tree root.
    pub toplevel: PathBuf,
    /// Absolute path of the common git directory.
    pub common_dir: PathBuf,
    /// Absolute path of the git directory of this worktree.
    pub git_dir: PathBuf,
}

/// Gate definition sent with a run request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GateSpec {
    /// Gate name.
    pub name: String,
    /// Configured command.
    pub cmd: String,
    /// Scheduler weight (budget units). With `weight_auto` it is the
    /// ceiling the client computed from its own budget; daemons that
    /// predate `weight_auto` use it as a declared weight.
    #[serde(default)]
    pub weight: u32,
    /// `weight = "auto"` in the gate: the daemon replaces `weight` with
    /// `ceil(budget / 2)` of its own budget. Omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub weight_auto: bool,
    /// Timeout in milliseconds.
    #[serde(default)]
    pub timeout_ms: u64,
    /// Extra environment configured for the gate.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Whether results of this gate are cached.
    #[serde(default)]
    pub cache: bool,
    /// Quiet window after which the running job is reported as stalled, in
    /// milliseconds (ADR-0024): `Some(0)` is `"off"`; omitted for the
    /// default, `max(5 min, 3 x expected duration)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall_timeout_ms: Option<u64>,
}

/// Origin of a run request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Caller {
    /// An AI agent.
    Agent,
    /// A person at a terminal.
    #[default]
    Human,
    /// A value this peer does not know (sent by a newer release).
    #[serde(other)]
    Unknown,
}

/// Telemetry event payload carried by [`ClientMessage::Event`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum ClientEvent {
    /// The client served a cache hit without contacting the daemon.
    Hit {
        /// Repository the hit happened in.
        repo: PathBuf,
        /// Gate name.
        gate: String,
        /// Estimated time saved, in milliseconds.
        #[serde(default)]
        saved_ms: u64,
    },
}

/// Message sent from the daemon to a client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ServerMessage {
    /// Handshake reply.
    Welcome {
        /// Protocol version the daemon speaks.
        protocol: u32,
        /// Daemon name and version.
        daemon: String,
        /// Unique id of this daemon instance.
        instance: String,
        /// Daemon process id.
        pid: u32,
        /// Daemon start time (RFC 3339).
        started_at: String,
        /// Optional features served by this daemon (for example
        /// [`FEATURE_QUEUE`]); omitted from the wire when empty.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
    },
    /// The request entered the scheduler; always the first `run` event.
    Queued {
        /// Request id.
        id: u64,
        /// Job id.
        job_id: String,
        /// Position in the queue.
        position: usize,
        /// True when attached to an existing job.
        #[serde(default)]
        coalesced: bool,
        /// Weight of the job (effective: learned or configured).
        #[serde(default)]
        weight: u32,
        /// Configured weight after the budget and repository-cap clamp;
        /// omitted when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        weight_cfg: Option<u32>,
        /// Expected run time from the gate's history, in milliseconds;
        /// omitted when unknown.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_ms: Option<u64>,
    },
    /// The gate process started.
    Started {
        /// Request id.
        id: u64,
        /// Job id.
        job_id: String,
        /// Start time (RFC 3339).
        started_at: String,
        /// `exec` only: absolute path of the framed output spool the client
        /// replays (format in `kb/sluice/design/protocol.md`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spool: Option<PathBuf>,
    },
    /// Periodic progress while queued or running.
    Progress {
        /// Request id.
        id: u64,
        /// Job id.
        job_id: String,
        /// Milliseconds since the job was queued or started.
        #[serde(default)]
        elapsed_ms: u64,
        /// Bytes written to the log so far.
        #[serde(default)]
        log_bytes: u64,
        /// Queue position while queued.
        #[serde(default)]
        position: Option<usize>,
        /// Milliseconds the running job has shown no progress, present only
        /// while it is stalled (ADR-0024); omitted from the wire otherwise.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stalled_ms: Option<u64>,
    },
    /// The job finished; the server closes afterwards.
    Done {
        /// Request id.
        id: u64,
        /// Job id.
        job_id: String,
        /// Final outcome.
        outcome: Outcome,
    },
    /// Reply to a status request.
    Status {
        /// Request id.
        id: u64,
        /// The report.
        #[serde(flatten)]
        status: Box<StatusReport>,
    },
    /// Reply to a logs request.
    Log {
        /// Request id.
        id: u64,
        /// Job id.
        job_id: String,
        /// Path of the log file.
        path: PathBuf,
        /// Trailing log lines.
        #[serde(default)]
        lines: Vec<String>,
    },
    /// Reply to a stop request.
    Stopping {
        /// Request id.
        id: u64,
        /// Number of jobs still running.
        #[serde(default)]
        running: usize,
    },
    /// Request failed.
    Error {
        /// Request id (0 when unknown).
        #[serde(default)]
        id: u64,
        /// Machine-readable code.
        code: ErrorCode,
        /// Human-readable description.
        #[serde(default)]
        message: String,
    },
    /// Reply to `queue-enqueue`, `queue-retry` and `queue-cancel`.
    QueueJob {
        /// Request id.
        #[serde(default)]
        id: u64,
        /// The job after the request was applied.
        job: QueueJobView,
    },
    /// Reply to `queue-status`.
    QueueStatus {
        /// Request id.
        #[serde(default)]
        id: u64,
        /// The report.
        #[serde(flatten)]
        status: QueueStatusReport,
    },
    /// Reply to `queue-approve`.
    QueueApproved {
        /// Request id.
        #[serde(default)]
        id: u64,
        /// The train after approval.
        train: Box<QueueTrainView>,
    },
    /// Reply to `queue-reconcile`.
    QueueReconcile {
        /// Request id.
        #[serde(default)]
        id: u64,
        /// One entry per evaluated train.
        #[serde(default)]
        results: Vec<ReconcileResult>,
    },
}

/// Final result of a job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Outcome {
    /// Result category.
    pub status: OutcomeStatus,
    /// Process exit code, when the process exited normally.
    pub exit_code: Option<i32>,
    /// Wall-clock duration in milliseconds.
    pub duration_ms: u64,
    /// Path of the job log.
    pub log_path: Option<PathBuf>,
    /// Last lines of output.
    pub tail: Vec<String>,
    /// Whether a cache marker was written.
    pub marker_written: bool,
    /// Why no marker was written, if relevant.
    pub not_cached_reason: Option<String>,
    /// Job id this request was coalesced with.
    pub coalesced_with: Option<String>,
    /// Human-readable one-liner.
    pub message: String,
    /// Number of the signal that killed the process (`exec`); omitted when
    /// absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    /// Why the job log could not be written (the output was kept in memory
    /// for `tail` only); omitted when the log was written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_error: Option<String>,
    /// Time this subscriber waited for the job to start, in milliseconds
    /// (`started_at - attached_at`, 0 when it joined a running job); omitted
    /// when the job never started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_wait_ms: Option<u64>,
    /// Dominant reason the job waited (`budget`, `psi`, `repo-cap`,
    /// `head-reserved` or `order`); omitted when it did not wait.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_reason: Option<String>,
    /// How the job was admitted: `nominal`, `over` (over-admission) or
    /// `guard` (PSI starvation guard); omitted when it never started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admission: Option<String>,
    /// Who killed the job: `last-subscriber`, `early-verdict`, `stop`,
    /// `superseded` or `memory` (the kernel OOM killer or `systemd-oomd`
    /// killed the job for lack of memory; `message` says so and `status` is
    /// `killed`); omitted unless it was killed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub killed_by: Option<String>,
    /// Peak memory of the job's cgroup (`memory.peak`, page cache included)
    /// in bytes, when it was read; omitted otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_peak_bytes: Option<u64>,
    /// What the job left running with its output open after its command
    /// ended, and that Sluice stopped, in words; omitted when nothing was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leftover: Option<String>,
}

impl Outcome {
    /// The job was killed for lack of memory ([`KILLED_BY_MEMORY`]); a client
    /// prints [`Outcome::message`] instead of treating it as a cancel.
    #[must_use]
    pub fn killed_for_memory(&self) -> bool {
        self.status == OutcomeStatus::Killed && self.killed_by.as_deref() == Some(KILLED_BY_MEMORY)
    }
}

/// Category of an [`Outcome`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutcomeStatus {
    /// Exit code 0.
    Pass,
    /// Non-zero exit code.
    Fail,
    /// Timeout exceeded.
    Timeout,
    /// Killed (forced stop or last subscriber gone).
    Killed,
    /// A marker appeared while queued; nothing ran.
    Cached,
    /// Sluice itself failed.
    #[default]
    Error,
    /// A value this peer does not know (sent by a newer release).
    #[serde(other)]
    Unknown,
}

/// Code carried by [`ServerMessage::Error`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ErrorCode {
    /// Handshake or protocol version problem.
    Protocol,
    /// Malformed or unknown request.
    BadRequest,
    /// Requested job or resource does not exist.
    NotFound,
    /// Unexpected daemon failure.
    Internal,
    /// Merge queue: the job or train is not in a state that allows the request.
    ConflictState,
    /// Merge queue: the request is refused by policy (for example agent approval).
    NotAllowed,
    /// Merge queue: the train changed since the client displayed it.
    StalePlan,
    /// Merge queue: the branch already has an active job.
    DuplicateBranch,
    /// The daemon does not serve this request (no extension handles it).
    NotSupported,
    /// A value this peer does not know (sent by a newer release).
    #[serde(other)]
    Unknown,
}

/// Payload of the `status` reply.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct StatusReport {
    /// Schema version ([`STATUS_SCHEMA_VERSION`]).
    pub schema: u32,
    /// Daemon identity.
    pub daemon: DaemonInfo,
    /// Resource budget.
    pub budget: BudgetInfo,
    /// Running jobs.
    pub running: Vec<RunningJob>,
    /// Queued jobs.
    pub queued: Vec<QueuedJob>,
    /// Cumulative counters.
    pub totals: Totals,
    /// Merge-queue summary; absent when the daemon serves no queue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue: Option<QueueSummary>,
    /// Recent interventions of the kernel or `systemd-oomd` on Sluice's
    /// cgroups (containment). Optional and additive: absent from the JSON
    /// when there is none or the daemon does not record them, and ignored by
    /// older clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interventions: Option<Vec<Intervention>>,
    /// Containment state of the machine (`full`, `partial`, `off`) and the
    /// agents' CPU outside Sluice jobs. Absent from daemons without
    /// containment support or started without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub containment: Option<ContainmentInfo>,
    /// Usage of the live agent sessions (from cgroupfs). Absent when
    /// containment is not on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions: Option<Vec<SessionUsage>>,
}

/// Containment state in a status report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ContainmentInfo {
    /// `full`, `partial` or `off`.
    pub level: String,
    /// What is missing (`partial`) or why it is off (`off`), as in
    /// `containment: off (<detail>)`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// CPU the agents' sessions used over the last sampling window, as a
    /// percentage of all CPUs: CPU not spent in Sluice jobs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outside_jobs_cpu_percent: Option<f64>,
    /// Length of that window in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_ms: Option<u64>,
    /// The `systemd-oomd` memory pressure policy of the gates' scope, when
    /// the daemon created it (absent without `systemd-oomd`, below systemd
    /// 257, or with `memory_policy = "none"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gates_oom_policy: Option<OomPolicyInfo>,
}

/// A `ManagedOOMMemoryPressure` policy: the limit and how long it has to be
/// exceeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct OomPolicyInfo {
    /// `ManagedOOMMemoryPressureLimit`, whole percent.
    pub limit_percent: u32,
    /// `ManagedOOMMemoryPressureDurationSec`, seconds.
    pub duration_secs: u64,
}

/// Usage of one live agent session cgroup (`s-<id>`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SessionUsage {
    /// Session id (the directory name without `s-`).
    pub id: String,
    /// CPU time used by the session since its cgroup was created, seconds.
    pub cpu_seconds: f64,
    /// `memory.current`, bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    /// `memory.peak`, bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_peak_bytes: Option<u64>,
    /// `pids.current`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub procs: Option<u64>,
}

impl StatusReport {
    /// The containment part of the text status: the `containment:` line,
    /// the per-session lines, `outside jobs:` and `interventions:`. Empty
    /// when the daemon reports none of them. Shared by `sluice status` and
    /// the MCP `status` tool.
    #[must_use]
    pub fn containment_text(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        if let Some(c) = &self.containment {
            let _ = match c.detail.as_deref().filter(|d| !d.is_empty()) {
                Some(d) => writeln!(out, "containment: {} ({d})", c.level),
                None => writeln!(out, "containment: {}", c.level),
            };
        }
        for s in self.sessions.iter().flatten() {
            let mem = s
                .memory_bytes
                .map_or_else(|| "n/a".to_owned(), |b| format!("{} MB", b / (1024 * 1024)));
            let procs = s.procs.map_or_else(|| "n/a".to_owned(), |p| p.to_string());
            let _ = writeln!(
                out,
                "  s-{}  cpu {:.1}s  mem {mem}  procs {procs}",
                s.id, s.cpu_seconds
            );
        }
        if let Some(p) = self
            .containment
            .as_ref()
            .and_then(|c| c.outside_jobs_cpu_percent)
        {
            let _ = writeln!(out, "outside jobs: {p:.1}% CPU");
        }
        if let Some(p) = self.containment.as_ref().and_then(|c| c.gates_oom_policy) {
            let _ = writeln!(
                out,
                "gates memory policy: systemd-oomd at {}% for {}s",
                p.limit_percent, p.duration_secs
            );
        }
        if let Some(rows) = self.interventions.as_ref().filter(|r| !r.is_empty()) {
            let _ = writeln!(out, "interventions:");
            for i in rows {
                let session = i
                    .session
                    .as_deref()
                    .map_or_else(|| "-".to_owned(), |s| format!("s-{s}"));
                let detail = i
                    .detail
                    .as_deref()
                    .map_or_else(String::new, |d| format!(" ({d})"));
                let _ = writeln!(
                    out,
                    "  {}  {session}  {}  {}{detail}",
                    i.at, i.leaf, i.cause
                );
            }
        }
        out
    }
}

/// `18.0 GiB`: bytes in GiB with one decimal (the text status).
#[must_use]
pub fn gib_text(bytes: u64) -> String {
    // Display only: a count of bytes far below 2^53.
    #[allow(clippy::cast_precision_loss, reason = "one decimal of a display value")]
    let gib = bytes as f64 / f64::from(1u32 << 30);
    format!("{gib:.1} GiB")
}

/// An expected peak: `18.0 GiB` when learned from earlier runs, `~18.0 GiB`
/// when it is not; a daemon that names the basis gets it spelled out
/// (`~0.4 GiB (lower bound)`, `~2.2 GiB (guessed)`).
fn expected_text(bytes: u64, learned: Option<bool>, basis: Option<&str>) -> String {
    let guess = if learned == Some(false) { "~" } else { "" };
    let how = match basis {
        Some("lower-bound") => " (lower bound)",
        Some("family") => " (same gate, other arguments)",
        Some("guessed") => " (guessed)",
        _ => "",
    };
    format!("{guess}{}{how}", gib_text(bytes))
}

impl MemoryBudget {
    /// The `memory:` line of the text status (no trailing newline). Shared by
    /// `sluice status` and the MCP `status` tool.
    #[must_use]
    pub fn status_line(&self) -> String {
        let observed = if self.reserve_basis.as_deref() == Some("observed") {
            " (observed growth outside gates)"
        } else {
            ""
        };
        let session = self.session_some_avg10.map_or_default(|some| {
            format!(
                ", desktop memory pressure {some:.1}% some / {:.1}% full",
                self.session_full_avg10.unwrap_or(0.0)
            )
        });
        format!(
            "memory:   {} available, {} reserved{observed}, {} still to grow in running jobs{session}",
            gib_text(self.available_bytes),
            gib_text(self.reserve_bytes),
            gib_text(self.headroom_bytes)
        )
    }
}

impl RunningJob {
    /// The job's kernel ceiling in the text status, `  ceiling 14.5 GiB`, or
    /// nothing without one.
    fn ceiling_text(&self) -> String {
        self.memory_ceiling_bytes
            .map_or_default(|c| format!("  ceiling {}", gib_text(c)))
    }

    /// The job's swap, memory pressure and escaped processes in the text
    /// status (`  swap 1.2 GiB  psi 12.0%/4.0%  1 process outside its cgroup
    /// (95 MiB)`), each only when there is something to say (ADR-0028).
    fn pressure_text(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        if let Some(swap) = self.memory_swap_bytes.filter(|&b| b > 0) {
            let _ = write!(out, "  swap {}", gib_text(swap));
        }
        if let Some(some) = self.memory_pressure_some.filter(|&s| s >= 1.0) {
            let full = self.memory_pressure_full.unwrap_or(0.0);
            let _ = write!(out, "  psi {some:.1}%/{full:.1}%");
        }
        if let Some(n) = self.escaped_processes.filter(|&n| n > 0) {
            let _ = write!(
                out,
                "  {n} process{} outside its cgroup ({})",
                if n == 1 { "" } else { "es" },
                gib_text(self.escaped_bytes.unwrap_or(0))
            );
        }
        out
    }

    /// The job's memory in the text status, `  mem 3.1 GiB/18.0 GiB`
    /// (current/expected; the expected peak has a `~` when it is a guess), or
    /// nothing when the daemon sent none.
    #[must_use]
    pub fn memory_text(&self) -> String {
        self.memory_core_text() + &self.pressure_text()
    }

    fn memory_core_text(&self) -> String {
        match (self.memory_bytes, self.memory_expected_bytes) {
            (Some(now), Some(expected)) => {
                format!(
                    "  mem {}/{}{}",
                    gib_text(now),
                    expected_text(
                        expected,
                        self.memory_expected_learned,
                        self.memory_expected_basis.as_deref()
                    ),
                    if self.memory_beyond_estimate == Some(true) {
                        " (started alone beyond its estimate)"
                    } else {
                        ""
                    }
                ) + &self.ceiling_text()
            }
            (Some(now), None) => format!("  mem {}{}", gib_text(now), self.ceiling_text()),
            _ => String::new(),
        }
    }

    /// `  STALLED 6m12s (flat: cpu io output)` for a job that shows no
    /// progress (`dur` spells the milliseconds), or nothing.
    #[must_use]
    pub fn stalled_text(&self, dur: impl Fn(u64) -> String) -> String {
        self.stalled.as_ref().map_or_else(String::new, |s| {
            format!("  STALLED {} (flat: {})", dur(s.for_ms), s.flat.join(" "))
        })
    }
}

impl QueuedJob {
    /// The expected peak in the text status, `  mem 18.0 GiB`, or nothing.
    #[must_use]
    pub fn memory_text(&self) -> String {
        self.memory_expected_bytes.map_or_else(String::new, |b| {
            let basis = self.memory_expected_basis.as_deref();
            format!(
                "  mem {}",
                expected_text(b, self.memory_expected_learned, basis)
            )
        })
    }

    /// `  reserved, eta 4m05s` on the reserved head (`dur` spells the
    /// milliseconds), or nothing.
    #[must_use]
    pub fn reserved_text(&self, dur: impl Fn(u64) -> String) -> String {
        self.reserved_eta_ms
            .map_or_else(String::new, |ms| format!("  reserved, eta {}", dur(ms)))
    }

    /// The `: <detail>` appended to the wait reason, or nothing.
    #[must_use]
    pub fn wait_detail_text(&self) -> String {
        self.wait_detail
            .as_deref()
            .map_or_else(String::new, |d| format!(": {d}"))
    }
}

/// One kill of a process group of an agent session or a job by the kernel
/// OOM killer or by `systemd-oomd`, recorded by the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Intervention {
    /// When it happened (RFC 3339).
    pub at: String,
    /// Agent session id (the `s-<id>` directory without its prefix) when the
    /// cgroup belongs to a session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Cgroup path inside the Sluice scope (`s-abc/tools`, `jobs/<job-id>`).
    pub leaf: String,
    /// `oom_kill`, `oom_group_kill`, `oomd_memory_pressure` or `oomd_swap`.
    pub cause: String,
    /// Human-readable detail, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Merge-queue counters in a status report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct QueueSummary {
    /// Jobs not in a terminal state (`landed`, `cancelled`, `conflict`, `failed`).
    pub active: usize,
    /// Trains waiting for approval.
    pub ready: usize,
    /// Trains waiting for `sluice queue reconcile`.
    pub needs_reconcile: usize,
    /// Where merge trains get the environment of their tools (ADR-0020).
    /// Optional and additive: absent from the JSON when the daemon does not
    /// report it, and ignored by older clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_env: Option<QueueToolEnv>,
}

/// The environment merge trains run their tools in (ADR-0020), as reported
/// by the daemon. Only the `PATH` is reported, never the whole environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct QueueToolEnv {
    /// `login-shell`, `daemon` or `tool-path`.
    pub source: String,
    /// Why the login environment is not in use (`daemon` source only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The `PATH` trains run their tools with, when it is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Daemon identity in a status report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DaemonInfo {
    /// Unique instance id.
    pub instance: String,
    /// Process id.
    pub pid: u32,
    /// Start time (RFC 3339).
    pub started_at: String,
    /// Daemon version.
    pub version: String,
    /// Socket path.
    pub socket: PathBuf,
    /// Active log filter of the daemon (for example `info` or `debug`).
    /// Optional and additive: absent from the JSON when the daemon does not
    /// report it, and ignored by older clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_level: Option<String>,
}

/// Budget usage in a status report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct BudgetInfo {
    /// Total budget units.
    pub total: u32,
    /// Units in use.
    pub used: u32,
    /// Pressure stall information.
    pub psi: PsiInfo,
    /// Over-admission cap (`floor(overcommit * total)`); `used` may exceed
    /// `total` up to it. Omitted when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cap: Option<u32>,
    /// CPUs available to the daemon (affinity mask and cgroup limit).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    /// Mean idle CPUs over the last two utilisation samples.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_cpus: Option<f64>,
    /// Memory-aware admission (ADR-0019); omitted when it is off or the
    /// machine's memory could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemoryBudget>,
}

/// What memory-aware admission sees (`status`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
#[allow(
    clippy::struct_field_names,
    reason = "the unit in every name is part of the wire format"
)]
pub struct MemoryBudget {
    /// `MemAvailable` at the last admission pass, bytes (swap is never
    /// counted).
    pub available_bytes: u64,
    /// Memory kept for everything that is not a gate, bytes: `[admission]
    /// memory_reserve`, or more when the memory outside gates was seen to
    /// grow by more while heavy jobs ran (ADR-0026).
    pub reserve_bytes: u64,
    /// Where `reserve_bytes` comes from: `configured` or `observed`. Absent
    /// from older daemons.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reserve_basis: Option<String>,
    /// What the running jobs are still expected to grow by (expected peak
    /// minus current, summed), bytes.
    pub headroom_bytes: u64,
    /// `some avg10` of the memory pressure of the user's desktop session
    /// (`session.slice` of the user manager), percent (ADR-0028). Absent
    /// when the daemon runs under no user manager, and from older daemons.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_some_avg10: Option<f64>,
    /// `full avg10` of the same, percent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_full_avg10: Option<f64>,
}

/// Linux pressure stall information.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PsiInfo {
    /// Whether PSI gating is enabled.
    pub enabled: bool,
    /// CPU "some" 10 s average, if available.
    pub cpu_some_avg10: Option<f64>,
    /// Memory "some" 10 s average, if available.
    pub memory_some_avg10: Option<f64>,
    /// Whether PSI currently blocks new jobs.
    pub blocking: bool,
}

/// A running job in a status report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RunningJob {
    /// Job id.
    pub job_id: String,
    /// Repository path.
    pub repo: PathBuf,
    /// Gate name.
    pub gate: String,
    /// Weight.
    pub weight: u32,
    /// Start time (RFC 3339).
    pub started_at: String,
    /// Milliseconds since start.
    pub elapsed_ms: u64,
    /// Attached subscribers.
    pub subscribers: usize,
    /// Who requested it.
    pub caller: Caller,
    /// `"exec"` for `sluice exec` jobs; omitted for gates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Label of an `exec` job (its `gate` is `exec:<label>`); omitted for gates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Configured weight (after the clamp); `weight` is the effective one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight_cfg: Option<u32>,
    /// The effective weight (same value as `weight`, named explicitly for
    /// consumers that show configured and effective side by side).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight_effective: Option<u32>,
    /// True when the gate is configured with `weight = "auto"`; omitted
    /// otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight_auto: Option<bool>,
    /// Milliseconds the job waited in the queue before it started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waited_ms: Option<u64>,
    /// `nominal`, `over` (over-admission) or `guard` (PSI starvation guard).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admission: Option<String>,
    /// Measured demand so far (CPU time plus run-queue wait over wall time,
    /// in CPUs); gates and `exec` jobs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub demand: Option<f64>,
    /// Working set now (`anon` + swap of the job's cgroup, or the summed
    /// resident set without containment), bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    /// Peak the job is expected to reach, bytes (learned from earlier runs
    /// or guessed from its weight).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_expected_bytes: Option<u64>,
    /// `true` when `memory_expected_bytes` comes from earlier runs, `false`
    /// when it is a guess from the weight.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_expected_learned: Option<bool>,
    /// Where `memory_expected_bytes` comes from: `learned` (earlier passing
    /// or memory-killed runs), `family` (another command of the same gate),
    /// `lower-bound` (earlier failed or timed-out runs, which only show the
    /// peak was at least that) or `guessed` (from the weight and the gates of
    /// the machine). Absent from older daemons.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_expected_basis: Option<String>,
    /// `true` when the job started alone on an idle machine although its
    /// expected peak did not fit the free memory (ADR-0026). Absent
    /// otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_beyond_estimate: Option<bool>,
    /// The kernel ceiling last written to the job's `memory.max`, bytes
    /// (ADR-0027). Absent without one (ceiling off, no job leaf, or older
    /// daemons).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_ceiling_bytes: Option<u64>,
    /// `memory.swap.current` of the job's cgroup, bytes (ADR-0028). Absent
    /// without a job leaf or swap accounting, and from older daemons.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_swap_bytes: Option<u64>,
    /// `some avg10` of the job cgroup's memory pressure, percent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_pressure_some: Option<f64>,
    /// `full avg10` of the job cgroup's memory pressure, percent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_pressure_full: Option<f64>,
    /// Processes of the job that live outside its cgroup (their memory is
    /// not counted, limited or killed with the job). Absent when none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub escaped_processes: Option<u32>,
    /// Their summed resident set, bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub escaped_bytes: Option<u64>,
    /// Present while the job is stalled (ADR-0024): no progress for the
    /// whole quiet window. Sluice only reports it; the job is never ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stalled: Option<StalledJob>,
}

/// A running job that shows no progress (see [`RunningJob::stalled`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct StalledJob {
    /// Milliseconds the job has shown no progress. The memory and the
    /// weight it holds are the job's `memory_bytes` and `weight`.
    pub for_ms: u64,
    /// The signals that stayed flat, from `cpu`, `cpu-wait`, `io`,
    /// `faults`, `output` and `processes` (the ones the machine gives).
    pub flat: Vec<String>,
}

/// A queued job in a status report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct QueuedJob {
    /// Job id.
    pub job_id: String,
    /// Repository path.
    pub repo: PathBuf,
    /// Gate name.
    pub gate: String,
    /// Weight.
    pub weight: u32,
    /// Queue time (RFC 3339).
    pub queued_at: String,
    /// Milliseconds waiting so far.
    pub waiting_ms: u64,
    /// Attached subscribers.
    pub subscribers: usize,
    /// Why it is still waiting.
    pub reason: WaitReason,
    /// `"exec"` for `sluice exec` jobs; omitted for gates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Label of an `exec` job (its `gate` is `exec:<label>`); omitted for gates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Fairness lane (the worktree path the request came from).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lane: Option<PathBuf>,
    /// 1-based position in the priority order (the next admission pass).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rank: Option<usize>,
    /// Expected run time from the gate's history, in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_ms: Option<u64>,
    /// Configured weight (after the clamp); `weight` is the effective one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight_cfg: Option<u32>,
    /// The effective weight (same value as `weight`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight_effective: Option<u32>,
    /// True when the gate is configured with `weight = "auto"`; omitted
    /// otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight_auto: Option<bool>,
    /// Detail of `reason`: `outranked`, `lane` or `human-first` when the job
    /// would fit but higher-ranked jobs took the room; `memory` when the
    /// budget has room but the memory it is expected to use does not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_detail: Option<String>,
    /// Peak the job is expected to reach, bytes (learned or guessed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_expected_bytes: Option<u64>,
    /// `true` when `memory_expected_bytes` comes from earlier runs, `false`
    /// when it is a guess from the weight.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_expected_learned: Option<bool>,
    /// Where `memory_expected_bytes` comes from: `learned` (earlier passing
    /// or memory-killed runs), `lower-bound` (earlier failed or timed-out
    /// runs, which only show the peak was at least that) or `guessed` (from
    /// the weight and the gates of the machine). Absent from older daemons.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_expected_basis: Option<String>,
    /// Present on the reserved head only: milliseconds until it is predicted
    /// to start (its shadow time, ADR-0023). Absent from older daemons.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reserved_eta_ms: Option<u64>,
}

/// Why a queued job is not running yet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WaitReason {
    /// Not enough budget units free.
    #[default]
    Budget,
    /// Blocked by system pressure.
    Psi,
    /// Per-repository concurrency cap reached.
    RepoCap,
    /// Capacity reserved for an older queued job.
    HeadReserved,
    /// A value this peer does not know (sent by a newer release).
    #[serde(other)]
    Unknown,
}

/// Cumulative counters in a status report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Totals {
    /// Start of the counting period (RFC 3339).
    pub since: String,
    /// Jobs run.
    pub runs: u64,
    /// Jobs that passed.
    pub passes: u64,
    /// Jobs that failed.
    pub failures: u64,
    /// Jobs that timed out.
    pub timeouts: u64,
    /// Cache hits.
    pub hits: u64,
    /// Requests coalesced into existing jobs.
    pub coalesced: u64,
    /// Total queue wait, in milliseconds.
    pub wait_ms_total: u64,
    /// Total run time, in milliseconds.
    pub run_ms_total: u64,
    /// Estimated time saved by caching and coalescing, in milliseconds.
    pub time_saved_ms: u64,
    /// Time PSI admission spent blocking new jobs, in milliseconds (current
    /// daemon instance only, accumulated per sample; keeps what accrued if PSI
    /// later becomes unavailable).
    pub psi_blocked_ms_total: u64,
    /// Integral of the idle fraction of the daemon's CPUs while at least one
    /// job was queued, in milliseconds (current daemon instance only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_while_waiting_ms: Option<u64>,
    /// Wall time with at least one job queued, in milliseconds (current
    /// daemon instance only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_wall_ms: Option<u64>,
    /// Jobs started by over-admission (current daemon instance only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub over_admissions: Option<u64>,
    /// Jobs that started before a reserved head (ADR-0023; current daemon
    /// instance only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backfilled: Option<u64>,
    /// Summed over the reserved heads that started: how long after its first
    /// computed shadow time each did, in milliseconds (zero when earlier;
    /// current daemon instance only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backfill_head_delay_ms: Option<u64>,
}

/// Payload of the `queue-status` reply (also `sluice queue status --json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct QueueStatusReport {
    /// Schema version ([`QUEUE_STATUS_SCHEMA_VERSION`]).
    pub schema: u32,
    /// Trains, oldest first.
    pub trains: Vec<QueueTrainView>,
    /// Jobs, in queue order.
    pub jobs: Vec<QueueJobView>,
}

/// State of a merge-queue job (`queue_jobs.state`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueJobState {
    /// Waiting to be claimed into a train.
    #[default]
    Queued,
    /// Being merged into a train.
    Merging,
    /// Gates running on the train.
    Verifying,
    /// Train verified; waiting for approval.
    Ready,
    /// Approved; waiting for the push.
    Approved,
    /// Push in progress.
    Pushing,
    /// Landed on the target (terminal).
    Landed,
    /// Merge conflict; terminal until `queue-retry`.
    Conflict,
    /// Gate or push failure; terminal until `queue-retry`.
    Failed,
    /// Cancelled (terminal).
    Cancelled,
    /// Push outcome unknown; waiting for `queue-reconcile`.
    NeedsReconcile,
    /// Landing through a pull request (ADR-0025): the verified commit is on
    /// its `sluice/train/<id>` branch and the forge (a human) merges.
    AwaitingMerge,
    /// A state this client does not know (sent by a newer daemon).
    #[serde(other)]
    Unknown,
}

/// State of a merge-queue train (`queue_trains.state`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueTrainState {
    /// Members being merged.
    #[default]
    Building,
    /// Gates running.
    Verifying,
    /// Verified; waiting for approval.
    Ready,
    /// Approved; waiting for the push.
    Approved,
    /// Push in progress.
    Pushing,
    /// Landed on the target.
    Landed,
    /// Dissolved; its members went back to the queue or ended.
    Dissolved,
    /// Push outcome unknown; waiting for `queue-reconcile`.
    NeedsReconcile,
    /// Landing through a pull request: pushed to `sluice/train/<id>`, waiting
    /// for the forge to merge it.
    AwaitingMerge,
    /// A state this client does not know (sent by a newer daemon).
    #[serde(other)]
    Unknown,
}

/// One merge-queue job as shown to clients (columns of `queue_jobs`).
/// Timestamps are RFC 3339.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct QueueJobView {
    /// Job id.
    pub job_id: String,
    /// Git common dir of the repository.
    pub repo: PathBuf,
    /// Worktree the job was enqueued from.
    pub worktree: PathBuf,
    /// Queued branch.
    pub branch: String,
    /// Commit captured at enqueue (or retry).
    pub head_sha: String,
    /// Remote of the target; empty for a local target.
    pub remote: String,
    /// Target branch.
    pub target: String,
    /// Current state.
    pub state: QueueJobState,
    /// Train the job belongs to, if claimed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub train_id: Option<String>,
    /// 1-based position among the `queued` jobs of its target.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<usize>,
    /// Who enqueued.
    pub caller: Caller,
    /// Agent session identifier, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Machine-readable reason of the last side exit (e.g. `conflict`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Structured detail (conflicting paths, gate and sluice job id, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
    /// A cancel was requested while the job was `pushing`.
    pub cancel_requested: bool,
    /// Number of attempts (1 on enqueue).
    pub attempts: u32,
    /// Enqueue time.
    pub enqueued_at: String,
    /// Last state change.
    pub updated_at: String,
    /// Time the job reached a terminal state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    /// Only in the reply to `queue-enqueue`: this target refused a direct
    /// push before (ADR-0025). Additive: older clients ignore it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub learned_protection: Option<LearnedProtection>,
    /// Only in the reply to `queue-enqueue`: `"pull-request"` when the
    /// target's configuration lands trains through a pull request (ADR-0025).
    /// Additive: older clients ignore it, older daemons never send it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub land: Option<String>,
}

/// A push to a target that the forge refused as protected, remembered per
/// endpoint and target (reason `target_protected`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LearnedProtection {
    /// When it was first seen (RFC 3339).
    pub first_seen: String,
    /// The server's refusal text (short).
    pub evidence: String,
}

/// One gate of a train (`queue_trains.gates`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct TrainGate {
    /// Gate name.
    pub gate: String,
    /// Cache key of the gate on the train's tree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Sluice job id of the run, when one was submitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// Gate state: `pending`, `running`, `pass`, `cached`, `fail`, `timeout`,
    /// `killed` or `error`.
    pub status: String,
    /// Run time in milliseconds, once finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Remark on the result, e.g. `not cached: the gate modified the tree;
    /// verify the new tree again` for a pass that wrote no marker. Never
    /// part of the train hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// The preparation of a train's merge worktree (`[queue] prepare`), as
/// stored in `queue_trains.prepare`. Never part of the train hash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct TrainPrepare {
    /// `running`, `pass`, `fail`, `timeout`, `killed`, `error` or `dirty`
    /// (the command passed but left files the tree did not have).
    pub status: String,
    /// Sluice job id of the run, when one was submitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// Run time in milliseconds, once finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Log of the run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
}

/// One merge-queue train as shown to clients (columns of `queue_trains`).
/// Timestamps are RFC 3339.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct QueueTrainView {
    /// Train id (`t-<unix-ms>-<6 hex>`).
    pub train_id: String,
    /// Git common dir of the repository.
    pub repo: PathBuf,
    /// Remote of the target; empty for a local target.
    pub remote: String,
    /// Target branch.
    pub target: String,
    /// Commit the members were merged onto.
    pub base_sha: String,
    /// Current state.
    pub state: QueueTrainState,
    /// Member job ids, in merge order.
    pub members: Vec<String>,
    /// Landing commit `S`, once built.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_sha: Option<String>,
    /// Gates of the train.
    pub gates: Vec<TrainGate>,
    /// Train hash to send back in `queue-approve`, once `ready`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub train_hash: Option<String>,
    /// Surface of the approval, once approved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approved_via: Option<ApproveVia>,
    /// Approval time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approved_at: Option<String>,
    /// Creation time.
    pub created_at: String,
    /// Last state change.
    pub updated_at: String,
    /// Landing time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub landed_at: Option<String>,
    /// Free-form note (e.g. `rewritten_after_landing`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// `[queue] push_timeout` of the base, in milliseconds (bounds a
    /// client's wait for the landing).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub push_timeout_ms: Option<u64>,
    /// `[queue] network_timeout` of the base, in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_timeout_ms: Option<u64>,
    /// State of the train's `[queue] prepare` run; absent when the base has
    /// no `prepare` or the train never needed it (every gate hit the cache).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepare: Option<TrainPrepare>,
    /// `"member"` when the train runs the gates and `[queue]` settings of its
    /// member's own `.sluice.toml` (`--trust-member-config`); absent for an
    /// ordinary train, which runs the base's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_source: Option<String>,
    /// For a `config_source = "member"` train: the unified diff
    /// `git diff <base>...<head> -- .sluice.toml` (the whole member file, after
    /// a note, when the base has none), capped at 64 KiB with a truncation note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_diff: Option<String>,
    /// `"pull-request"` for a train that lands through a pull request
    /// (ADR-0025); absent for a push.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub land: Option<String>,
    /// The pull request of such a train, once its branch was pushed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<PullRequestView>,
}

/// The pull-request side of a train (columns of `queue_push_markers`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PullRequestView {
    /// The train's branch (`sluice/train/<id>`).
    pub branch: String,
    /// Pull request number, once known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number: Option<u64>,
    /// Pull request address, once known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Sluice's client opened it (it did not exist before).
    pub created_by_sluice: bool,
    /// What the approver's client did about auto-merge.
    #[serde(skip_serializing_if = "AutoMerge::is_default")]
    pub auto_merge: AutoMerge,
    /// When the train started waiting for the merge (RFC 3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// When a client last reported the pull request (RFC 3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
    /// What the forge last said: `open`, `merged` or `closed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_state: Option<String>,
    /// Commits the target gained since the train was built, as of the last
    /// report (the train is not requeued: the forge's rules decide).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_moved: Option<u64>,
    /// Remark of the last report (`forge_unreachable: ...`,
    /// `pr_head_changed`, `tree_differs_from_verified`, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Sluice deleted the branch (a dissolved train).
    pub branch_deleted: bool,
}

/// Decision taken by `queue-reconcile` for one train.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconcileDecision {
    /// The train landed.
    Landed,
    /// Nothing landed; back to `ready` (approval voided).
    Ready,
    /// Nothing landed and the target moved; members re-queued.
    Queued,
    /// Nothing landed and a cancel was pending; members cancelled.
    Cancelled,
    /// No decision possible yet; the train is unchanged (see `reason`).
    Refused,
    /// The train waits for its pull request to be merged (unchanged, or
    /// continued after an interrupted push; `reason` is the remark).
    AwaitingMerge,
    /// The members failed (`pr_closed`); `retry` is the way back.
    Failed,
    /// A decision this client does not know (sent by a newer daemon).
    #[serde(other)]
    Unknown,
}

/// Result of `queue-reconcile` for one train.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReconcileResult {
    /// Train evaluated.
    pub train_id: String,
    /// Decision taken.
    pub decision: ReconcileDecision,
    /// Why (e.g. `push_in_progress`, `endpoint_changed`, `rewritten_after_landing`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Serialises a message as compact JSON followed by `\n`.
///
/// # Errors
///
/// Returns an error if serialisation fails.
pub fn encode<T: Serialize>(msg: &T) -> Result<String, serde_json::Error> {
    let mut line = serde_json::to_string(msg)?;
    line.push('\n');
    Ok(line)
}

/// Parses one client line (trailing newline optional).
///
/// # Errors
///
/// Returns an error for malformed JSON or an unknown `type`.
pub fn decode_client(line: &str) -> Result<ClientMessage, serde_json::Error> {
    serde_json::from_str(line.trim_end_matches(['\n', '\r']))
}

/// Parses one server line (trailing newline optional).
///
/// # Errors
///
/// Returns an error for malformed JSON or an unknown `type`.
pub fn decode_server(line: &str) -> Result<ServerMessage, serde_json::Error> {
    serde_json::from_str(line.trim_end_matches(['\n', '\r']))
}

/// Returns true when `line` exceeds [`MAX_LINE_BYTES`].
#[must_use]
pub fn line_too_long(line: &str) -> bool {
    line.len() > MAX_LINE_BYTES
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_running_job_shows_its_kernel_ceiling() {
        let g = 1u64 << 30;
        let mut j = super::RunningJob {
            memory_bytes: Some(3 * g),
            memory_expected_bytes: Some(16 * g),
            memory_expected_learned: Some(true),
            ..super::RunningJob::default()
        };
        assert!(!j.memory_text().contains("ceiling"), "{}", j.memory_text());
        j.memory_ceiling_bytes = Some(14 * g + g / 2);
        assert!(
            j.memory_text().ends_with("  ceiling 14.5 GiB"),
            "{}",
            j.memory_text()
        );
        j.memory_expected_bytes = None;
        assert_eq!(j.memory_text(), "  mem 3.0 GiB  ceiling 14.5 GiB");
        let json = serde_json::to_string(&j).unwrap();
        assert!(json.contains("\"memory_ceiling_bytes\""), "{json}");
    }

    use super::*;

    #[test]
    fn wire_enums_round_trip_and_fall_back_to_unknown() {
        fn check<T>(known: &[(T, &str)], unknown: &T)
        where
            T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
        {
            for (value, text) in known {
                assert_eq!(&serde_json::to_string(value).unwrap(), text);
                assert_eq!(&serde_json::from_str::<T>(text).unwrap(), value);
            }
            let future: T = serde_json::from_str("\"from-the-future\"").unwrap();
            assert_eq!(&future, unknown);
        }
        check(
            &[(Caller::Agent, "\"agent\""), (Caller::Human, "\"human\"")],
            &Caller::Unknown,
        );
        check(
            &[
                (OutcomeStatus::Pass, "\"pass\""),
                (OutcomeStatus::Cached, "\"cached\""),
                (OutcomeStatus::Error, "\"error\""),
            ],
            &OutcomeStatus::Unknown,
        );
        check(
            &[
                (ErrorCode::BadRequest, "\"bad-request\""),
                (ErrorCode::NotSupported, "\"not-supported\""),
            ],
            &ErrorCode::Unknown,
        );
        check(
            &[
                (WaitReason::RepoCap, "\"repo-cap\""),
                (WaitReason::HeadReserved, "\"head-reserved\""),
            ],
            &WaitReason::Unknown,
        );
    }

    const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const TREE: &str = "0123456789abcdef0123456789abcdef01234567";

    fn run_request() -> RunRequest {
        let key: CacheKey = serde_json::from_str(&format!("\"{KEY}\"")).unwrap();
        let tree: TreeHash = serde_json::from_str(&format!("\"{TREE}\"")).unwrap();
        RunRequest {
            repo: RepoInfo {
                toplevel: "/abs".into(),
                common_dir: "/abs/.git".into(),
                git_dir: "/abs/.git".into(),
            },
            gate: GateSpec {
                name: "test".into(),
                cmd: "npm test".into(),
                weight: 4,
                weight_auto: false,
                timeout_ms: 1_200_000,
                env: BTreeMap::from([("NODE_ENV".into(), "test".into())]),
                cache: true,
                stall_timeout_ms: None,
            },
            key: Some(key),
            tree: Some(tree.clone()),
            committed_tree: Some(tree),
            cmd: "npm test".into(),
            extra: vec!["--grep".into(), "x".into()],
            cwd: "/abs/worktree".into(),
            child_env: BTreeMap::from([("HOME".into(), "/h".into())]),
            probe_env: BTreeMap::from([("GIT_DIR".into(), "/abs/.git".into())]),
            caller: Caller::Agent,
            session: Some("s1".into()),
            client_pid: 4242,
            hook: Some("pre-commit".into()),
            no_marker: false,
            requested_at: None,
        }
    }

    fn outcome() -> Outcome {
        Outcome {
            status: OutcomeStatus::Pass,
            exit_code: Some(0),
            duration_ms: 32100,
            log_path: Some("/l/j.log".into()),
            tail: vec!["a".into()],
            marker_written: true,
            not_cached_reason: None,
            coalesced_with: Some("j0".into()),
            message: "ok".into(),
            signal: None,
            log_error: None,
            ..Outcome::default()
        }
    }

    fn status_report() -> StatusReport {
        StatusReport {
            schema: STATUS_SCHEMA_VERSION,
            daemon: DaemonInfo {
                instance: "i".into(),
                pid: 1,
                started_at: "t".into(),
                version: "0.1.0".into(),
                socket: "/s".into(),
                log_level: None,
            },
            budget: BudgetInfo {
                total: 8,
                used: 5,
                psi: PsiInfo {
                    enabled: true,
                    cpu_some_avg10: Some(12.3),
                    memory_some_avg10: None,
                    blocking: false,
                },
                memory: Some(MemoryBudget {
                    available_bytes: 22 << 30,
                    reserve_bytes: 3 << 30,
                    headroom_bytes: 16 << 30,
                    ..MemoryBudget::default()
                }),
                ..BudgetInfo::default()
            },
            running: vec![RunningJob {
                job_id: "j".into(),
                repo: "/abs".into(),
                gate: "test".into(),
                weight: 4,
                started_at: "t".into(),
                elapsed_ms: 1200,
                subscribers: 2,
                caller: Caller::Human,
                kind: None,
                label: None,
                memory_bytes: Some(2 << 30),
                memory_expected_bytes: Some(18 << 30),
                memory_expected_learned: Some(true),
                ..RunningJob::default()
            }],
            queued: vec![
                QueuedJob {
                    job_id: "k".into(),
                    repo: "/abs".into(),
                    gate: "lint".into(),
                    weight: 1,
                    queued_at: "t".into(),
                    waiting_ms: 300,
                    subscribers: 1,
                    reason: WaitReason::HeadReserved,
                    kind: None,
                    label: None,
                    wait_detail: Some("memory".into()),
                    memory_expected_bytes: Some(18 << 30),
                    memory_expected_learned: Some(false),
                    ..QueuedJob::default()
                },
                QueuedJob {
                    job_id: "x".into(),
                    gate: "exec:cargo build".into(),
                    kind: Some(JOB_KIND_EXEC.into()),
                    label: Some("cargo build".into()),
                    ..QueuedJob::default()
                },
            ],
            totals: Totals {
                runs: 120,
                ..Totals::default()
            },
            queue: Some(QueueSummary {
                active: 3,
                ready: 1,
                needs_reconcile: 0,
                tool_env: None,
            }),
            interventions: Some(vec![Intervention {
                at: "2026-10-24T10:00:00Z".into(),
                session: Some("abc".into()),
                leaf: "s-abc/tools".into(),
                cause: "oom_kill".into(),
                detail: None,
            }]),
            containment: Some(ContainmentInfo {
                level: "partial".into(),
                detail: Some("memory, pids; cpu by nice".into()),
                outside_jobs_cpu_percent: Some(3.25),
                window_ms: Some(10_000),
                gates_oom_policy: None,
            }),
            sessions: Some(vec![SessionUsage {
                id: "abc".into(),
                cpu_seconds: 12.5,
                memory_bytes: Some(432_013_312),
                memory_peak_bytes: Some(500_000_000),
                procs: Some(18),
            }]),
        }
    }

    fn job_view() -> QueueJobView {
        QueueJobView {
            job_id: "1761-1-a1b2c3".into(),
            repo: "/abs/.git".into(),
            worktree: "/abs/wt".into(),
            branch: "feat/login".into(),
            head_sha: TREE.into(),
            remote: "origin".into(),
            target: "main".into(),
            state: QueueJobState::Conflict,
            train_id: Some("t-1761-9f2e01".into()),
            position: Some(2),
            caller: Caller::Agent,
            session: Some("s1".into()),
            reason: Some("conflict".into()),
            detail: Some(serde_json::json!({"paths": ["src/app.ts"]})),
            cancel_requested: false,
            attempts: 1,
            enqueued_at: "t".into(),
            updated_at: "t".into(),
            finished_at: None,
            learned_protection: None,
            land: None,
        }
    }

    fn train_view() -> QueueTrainView {
        QueueTrainView {
            train_id: "t-1761-9f2e01".into(),
            repo: "/abs/.git".into(),
            remote: "origin".into(),
            target: "main".into(),
            base_sha: TREE.into(),
            state: QueueTrainState::NeedsReconcile,
            members: vec!["1761-1-a1b2c3".into()],
            merge_sha: Some(TREE.into()),
            gates: vec![TrainGate {
                gate: "test".into(),
                key: Some(KEY.into()),
                job_id: Some("j".into()),
                status: "pass".into(),
                duration_ms: Some(12_400),
                note: None,
            }],
            train_hash: Some(KEY.into()),
            approved_via: Some(ApproveVia::Cli),
            approved_at: Some("t".into()),
            created_at: "t".into(),
            updated_at: "t".into(),
            landed_at: None,
            note: None,
            push_timeout_ms: Some(600_000),
            network_timeout_ms: Some(60_000),
            prepare: None,
            config_source: None,
            config_diff: None,
            land: None,
            pr: None,
        }
    }

    #[test]
    fn the_prepare_view_is_optional_on_the_wire() {
        let mut view = train_view();
        let json = serde_json::to_value(&view).unwrap();
        assert!(json.get("prepare").is_none(), "{json}");
        view.prepare = Some(TrainPrepare {
            status: "pass".into(),
            job_id: Some("j-1".into()),
            duration_ms: Some(41_200),
            log_path: None,
        });
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["prepare"]["status"], "pass");
        assert!(json["prepare"].get("log_path").is_none());
        let back: QueueTrainView = serde_json::from_value(json).unwrap();
        assert_eq!(back, view);
        // A view from an older daemon has no such field.
        let mut old = serde_json::to_value(train_view()).unwrap();
        old.as_object_mut().unwrap().remove("prepare");
        assert!(
            serde_json::from_value::<QueueTrainView>(old)
                .unwrap()
                .prepare
                .is_none()
        );
    }

    #[test]
    fn the_trust_flag_and_the_config_view_are_optional_on_the_wire() {
        // An old client never sends the flag; a false flag is not sent.
        let m = decode_client(
            r#"{"type":"queue-enqueue","id":1,"repo":"/r/.git","worktree":"/r","branch":"b","head_sha":"abc","caller":"human"}"#,
        )
        .unwrap();
        let ClientMessage::QueueEnqueue { mut request, .. } = m else {
            panic!("not queue-enqueue");
        };
        assert!(!request.trust_member_config);
        let line = encode(&ClientMessage::QueueEnqueue {
            id: 1,
            request: request.clone(),
        })
        .unwrap();
        assert!(!line.contains("trust_member_config"), "{line}");
        request.trust_member_config = true;
        let line = encode(&ClientMessage::QueueEnqueue { id: 1, request }).unwrap();
        assert!(line.contains(r#""trust_member_config":true"#), "{line}");
        let m = decode_client(r#"{"type":"queue-retry","job_id":"j","head_sha":"abc"}"#).unwrap();
        assert!(matches!(
            m,
            ClientMessage::QueueRetry {
                trust_member_config: false,
                ..
            }
        ));
        // The view fields appear only for a trusted train.
        let mut view = train_view();
        let json = serde_json::to_value(&view).unwrap();
        assert!(json.get("config_source").is_none(), "{json}");
        assert!(json.get("config_diff").is_none(), "{json}");
        view.config_source = Some("member".into());
        view.config_diff = Some("+gate".into());
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["config_source"], "member");
        let back: QueueTrainView = serde_json::from_value(json).unwrap();
        assert_eq!(back, view);
    }

    /// The merge-queue client messages of [`client_round_trip`].
    fn queue_client_messages() -> Vec<ClientMessage> {
        vec![
            ClientMessage::QueueEnqueue {
                id: 5,
                request: EnqueueRequest {
                    repo: "/abs/.git".into(),
                    worktree: "/abs/wt".into(),
                    branch: "feat/login".into(),
                    head_sha: TREE.into(),
                    base: Some("origin/main".into()),
                    caller: Caller::Agent,
                    session: Some("s1".into()),
                    env: BTreeMap::from([("SSH_AUTH_SOCK".into(), "/a".into())]),
                    via: Some(ApproveVia::Mcp),
                    trust_member_config: false,
                },
            },
            ClientMessage::QueueStatus {
                id: 6,
                repo: Some("/abs/.git".into()),
            },
            ClientMessage::QueueStatus { id: 6, repo: None },
            ClientMessage::QueueApprove {
                id: 7,
                train_id: "t-1".into(),
                train_hash: KEY.into(),
                via: ApproveVia::Mcp,
                env: BTreeMap::from([("HOME".into(), "/h".into())]),
                pr_landing: true,
            },
            ClientMessage::QueuePrFacts {
                id: 11,
                facts: vec![PrFact::of(
                    "t-1",
                    sluice_gate_core::forge::PrObservation::Missing,
                )],
                env: BTreeMap::new(),
            },
            ClientMessage::QueueRetry {
                id: 8,
                job_id: "j".into(),
                head_sha: TREE.into(),
                via: None,
                trust_member_config: false,
                env: BTreeMap::new(),
            },
            ClientMessage::QueueRetry {
                id: 8,
                job_id: "j".into(),
                head_sha: TREE.into(),
                via: Some(ApproveVia::Mcp),
                trust_member_config: true,
                env: BTreeMap::from([("CLAUDECODE".into(), "1".into())]),
            },
            ClientMessage::QueueCancel {
                id: 9,
                job_id: "j".into(),
                via: None,
            },
            ClientMessage::QueueCancel {
                id: 9,
                job_id: "j".into(),
                via: Some(ApproveVia::Mcp),
            },
            ClientMessage::QueueReconcile { id: 10, repo: None },
        ]
    }

    #[test]
    fn client_round_trip() {
        let mut msgs = vec![
            ClientMessage::Hello {
                protocol: 1,
                client: "c".into(),
                pid: 7,
            },
            ClientMessage::Run {
                id: 1,
                request: run_request(),
            },
            ClientMessage::Status { id: 2 },
            ClientMessage::Logs {
                id: 3,
                job_id: None,
                tail: 40,
            },
            ClientMessage::Logs {
                id: 3,
                job_id: Some("j".into()),
                tail: 5,
            },
            ClientMessage::Event {
                id: 0,
                event: ClientEvent::Hit {
                    repo: "/abs".into(),
                    gate: "test".into(),
                    saved_ms: 9,
                },
            },
            ClientMessage::Stop { id: 4, force: true },
            ClientMessage::Cancel {
                id: 1,
                reason: None,
            },
        ];
        msgs.extend(queue_client_messages());
        for m in msgs {
            let line = encode(&m).unwrap();
            assert!(line.ends_with('\n') && line.matches('\n').count() == 1);
            assert_eq!(decode_client(&line).unwrap(), m);
        }
    }

    #[test]
    fn server_round_trip() {
        let msgs = vec![
            ServerMessage::Welcome {
                protocol: 1,
                daemon: "d".into(),
                instance: "i".into(),
                pid: 1,
                started_at: "t".into(),
                features: vec![FEATURE_QUEUE.into()],
            },
            ServerMessage::Queued {
                id: 1,
                job_id: "j".into(),
                position: 0,
                coalesced: true,
                weight: 4,
                weight_cfg: None,
                expected_ms: None,
            },
            ServerMessage::Started {
                id: 1,
                job_id: "j".into(),
                started_at: "t".into(),
                spool: None,
            },
            ServerMessage::Started {
                id: 1,
                job_id: "j".into(),
                started_at: "t".into(),
                spool: Some("/s/logs/j.exec".into()),
            },
            ServerMessage::Progress {
                id: 1,
                job_id: "j".into(),
                elapsed_ms: 5000,
                log_bytes: 10,
                position: Some(2),
                stalled_ms: Some(300_000),
            },
            ServerMessage::Done {
                id: 1,
                job_id: "j".into(),
                outcome: outcome(),
            },
            ServerMessage::Status {
                id: 2,
                status: Box::new(status_report()),
            },
            ServerMessage::Log {
                id: 3,
                job_id: "j".into(),
                path: "/l".into(),
                lines: vec!["x".into()],
            },
            ServerMessage::Stopping { id: 4, running: 2 },
            ServerMessage::Error {
                id: 5,
                code: ErrorCode::BadRequest,
                message: "m".into(),
            },
        ];
        for m in msgs {
            assert_eq!(decode_server(&encode(&m).unwrap()).unwrap(), m);
        }
        for code in [
            ErrorCode::Protocol,
            ErrorCode::BadRequest,
            ErrorCode::NotFound,
            ErrorCode::Internal,
            ErrorCode::ConflictState,
            ErrorCode::NotAllowed,
            ErrorCode::StalePlan,
            ErrorCode::DuplicateBranch,
            ErrorCode::NotSupported,
        ] {
            let m = ServerMessage::Error {
                id: 0,
                code,
                message: String::new(),
            };
            assert_eq!(decode_server(&encode(&m).unwrap()).unwrap(), m);
        }
    }

    #[test]
    fn queue_server_round_trip() {
        let msgs = vec![
            ServerMessage::QueueJob {
                id: 6,
                job: job_view(),
            },
            ServerMessage::QueueJob {
                id: 6,
                job: QueueJobView::default(),
            },
            ServerMessage::QueueStatus {
                id: 7,
                status: QueueStatusReport {
                    schema: QUEUE_STATUS_SCHEMA_VERSION,
                    trains: vec![train_view(), QueueTrainView::default()],
                    jobs: vec![job_view()],
                },
            },
            ServerMessage::QueueApproved {
                id: 8,
                train: Box::new(train_view()),
            },
            ServerMessage::QueueReconcile {
                id: 9,
                results: vec![
                    ReconcileResult {
                        train_id: "t-1".into(),
                        decision: ReconcileDecision::Landed,
                        reason: Some("rewritten_after_landing".into()),
                    },
                    ReconcileResult {
                        train_id: "t-2".into(),
                        decision: ReconcileDecision::Refused,
                        reason: None,
                    },
                ],
            },
        ];
        for m in msgs {
            assert_eq!(decode_server(&encode(&m).unwrap()).unwrap(), m);
        }
    }

    #[test]
    fn spec_hello_welcome() {
        let c = decode_client(
            r#"{"type":"hello","protocol":1,"client":"sluice-gate 0.1.0","pid":4242}"#,
        )
        .unwrap();
        assert_eq!(
            c,
            ClientMessage::Hello {
                protocol: 1,
                client: "sluice-gate 0.1.0".into(),
                pid: 4242
            }
        );
        let s = decode_server(
            r#"{"type":"welcome","protocol":1,"daemon":"sluice-gate 0.1.0","instance":"u","pid":1234,"started_at":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        assert!(matches!(s, ServerMessage::Welcome { pid: 1234, .. }));
    }

    #[test]
    fn spec_queued_done() {
        let q = decode_server(
            r#"{"type":"queued","id":1,"job_id":"j","position":0,"coalesced":false,"weight":4}"#,
        )
        .unwrap();
        assert_eq!(
            q,
            ServerMessage::Queued {
                id: 1,
                job_id: "j".into(),
                position: 0,
                coalesced: false,
                weight: 4,
                weight_cfg: None,
                expected_ms: None
            }
        );
        let d = decode_server(
            r#"{"type":"done","id":1,"job_id":"j","outcome":{"status":"pass","exit_code":0,"duration_ms":32100,"log_path":"/x/j.log","tail":["last","lines"],"marker_written":true,"not_cached_reason":null,"coalesced_with":null,"message":"ok"}}"#,
        )
        .unwrap();
        let ServerMessage::Done { outcome, .. } = d else {
            panic!("not done");
        };
        assert_eq!(outcome.status, OutcomeStatus::Pass);
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(outcome.duration_ms, 32100);
        assert_eq!(outcome.tail, ["last", "lines"]);
        assert!(outcome.marker_written);
        assert_eq!(outcome.coalesced_with, None);
    }

    #[test]
    fn spec_status() {
        let line = r#"{"type":"status","id":2,"schema":1,
 "daemon":{"instance":"i","pid":1,"started_at":"t","version":"0.1.0","socket":"/s"},
 "budget":{"total":8,"used":5,"psi":{"enabled":true,"cpu_some_avg10":12.3,"memory_some_avg10":0.4,"blocking":false}},
 "running":[{"job_id":"j","repo":"/abs","gate":"test","weight":4,"started_at":"t","elapsed_ms":1200,"subscribers":2,"caller":"agent"}],
 "queued":[{"job_id":"k","repo":"/abs","gate":"lint","weight":1,"queued_at":"t","waiting_ms":300,"subscribers":1,"reason":"repo-cap"}],
 "totals":{"since":"t","runs":120,"passes":110,"failures":8,"timeouts":2,"hits":430,"coalesced":37,
           "wait_ms_total":1,"run_ms_total":2,"time_saved_ms":3}}"#;
        let ServerMessage::Status { id, status } = decode_server(line).unwrap() else {
            panic!("not status");
        };
        assert_eq!(id, 2);
        assert_eq!(status.schema, 1);
        assert_eq!(status.budget.used, 5);
        assert_eq!(status.budget.psi.cpu_some_avg10, Some(12.3));
        assert_eq!(status.running[0].caller, Caller::Agent);
        assert_eq!(status.queued[0].reason, WaitReason::RepoCap);
        assert_eq!(status.totals.hits, 430);
        assert_eq!(status.totals.time_saved_ms, 3);
    }

    #[test]
    fn spec_run_with_nulls() {
        let line = r#"{"type":"run","id":1,
 "repo":{"toplevel":"/abs","common_dir":"/abs/.git","git_dir":"/abs/.git"},
 "gate":{"name":"test","cmd":"npm test","weight":4,"timeout_ms":1200000,"env":{"NODE_ENV":"test"},"cache":true},
 "key":null,"tree":null,"committed_tree":null,
 "cmd":"npm test","extra":["--grep","x"],
 "cwd":"/abs/worktree","child_env":{"PATH":"p"},"probe_env":{"GIT_DIR":"d"},
 "caller":"human","session":null,"client_pid":4242,"hook":null}"#;
        let ClientMessage::Run { id, request } = decode_client(line).unwrap() else {
            panic!("not run");
        };
        assert_eq!(id, 1);
        assert!(
            request.key.is_none() && request.tree.is_none() && request.committed_tree.is_none()
        );
        assert_eq!(request.caller, Caller::Human);
        assert_eq!(request.gate.timeout_ms, 1_200_000);
    }

    fn exec_request() -> ExecRequest {
        ExecRequest {
            argv: vec!["/usr/bin/cargo".into(), "build".into(), "--release".into()],
            cwd: "/abs/worktree".into(),
            env: BTreeMap::from([("CLAUDECODE".into(), "1".into())]),
            label: "cargo build".into(),
            weight: 4,
            timeout_ms: 0,
            coalesce: None,
            repo: Some("/abs/main".into()),
            caller: Caller::Agent,
            session: None,
            client_pid: 4242,
        }
    }

    #[test]
    fn exec_messages_round_trip_and_match_the_spec() {
        let msgs = [
            ClientMessage::Exec {
                id: 1,
                request: exec_request(),
            },
            ClientMessage::Exec {
                id: 1,
                request: ExecRequest {
                    coalesce: Some("k".into()),
                    repo: None,
                    ..exec_request()
                },
            },
            ClientMessage::Signal {
                id: 1,
                signal: ExecSignal::Int,
            },
        ];
        for m in msgs {
            assert_eq!(decode_client(&encode(&m).unwrap()).unwrap(), m);
        }
        let line = r#"{"type":"exec","id":1,"argv":["/usr/bin/cargo","build","--release"],
 "cwd":"/abs/worktree","env":{"CLAUDECODE":"1"},
 "label":"cargo build","weight":4,"timeout_ms":0,"coalesce":null,
 "repo":"/abs/main","caller":"agent","session":null,"client_pid":4242}"#;
        assert_eq!(
            decode_client(line).unwrap(),
            ClientMessage::Exec {
                id: 1,
                request: exec_request()
            }
        );
        for (text, sig, n) in [
            ("INT", ExecSignal::Int, 2),
            ("TERM", ExecSignal::Term, 15),
            ("HUP", ExecSignal::Hup, 1),
        ] {
            let m =
                decode_client(&format!(r#"{{"type":"signal","id":1,"signal":"{text}"}}"#)).unwrap();
            assert_eq!(m, ClientMessage::Signal { id: 1, signal: sig });
            assert_eq!(sig.number(), n);
        }
    }

    #[test]
    fn additive_exec_fields_stay_off_the_wire_when_unset() {
        // Golden lines of v0.2: `run`, `started`, `done` and `status` entries
        // serialise exactly as before when the new optional fields are unset.
        let run = encode(&ClientMessage::Run {
            id: 1,
            request: run_request(),
        })
        .unwrap();
        assert!(!run.contains("no_marker"), "{run}");
        let mut req = run_request();
        req.no_marker = true;
        let run = encode(&ClientMessage::Run {
            id: 1,
            request: req,
        })
        .unwrap();
        assert!(run.contains(r#""no_marker":true"#), "{run}");
        let started = encode(&ServerMessage::Started {
            id: 1,
            job_id: "j".into(),
            started_at: "t".into(),
            spool: None,
        })
        .unwrap();
        assert_eq!(
            started,
            "{\"type\":\"started\",\"id\":1,\"job_id\":\"j\",\"started_at\":\"t\"}\n"
        );
        let done = encode(&outcome()).unwrap();
        assert!(!done.contains("signal"), "{done}");
        let running = serde_json::to_string(&RunningJob::default()).unwrap();
        assert!(
            !running.contains("kind") && !running.contains("label"),
            "{running}"
        );
        let queued = serde_json::to_string(&QueuedJob::default()).unwrap();
        assert!(
            !queued.contains("kind") && !queued.contains("label"),
            "{queued}"
        );
    }

    /// ADR-0011: `requested_at`, the cancel reason, the `queued` scheduler
    /// fields and the outcome timeline fields stay off the wire when unset,
    /// and old lines still decode.
    #[test]
    fn scheduler_wire_fields_are_additive() {
        let run = encode(&ClientMessage::Run {
            id: 1,
            request: run_request(),
        })
        .unwrap();
        assert!(!run.contains("requested_at"), "{run}");
        let mut req = run_request();
        req.requested_at = Some(1_700_000_000_000);
        let line = encode(&ClientMessage::Run {
            id: 1,
            request: req.clone(),
        })
        .unwrap();
        assert!(line.contains(r#""requested_at":1700000000000"#), "{line}");
        assert_eq!(
            decode_client(&line).unwrap(),
            ClientMessage::Run {
                id: 1,
                request: req
            }
        );

        let cancel = encode(&ClientMessage::Cancel {
            id: 1,
            reason: None,
        })
        .unwrap();
        assert_eq!(cancel, "{\"type\":\"cancel\",\"id\":1}\n");
        let early = encode(&ClientMessage::Cancel {
            id: 1,
            reason: Some(CANCEL_EARLY_VERDICT.into()),
        })
        .unwrap();
        assert!(early.contains(r#""reason":"early-verdict""#), "{early}");
        assert_eq!(
            decode_client(r#"{"type":"cancel","id":1}"#).unwrap(),
            ClientMessage::Cancel {
                id: 1,
                reason: None
            }
        );

        let queued = ServerMessage::Queued {
            id: 1,
            job_id: "j".into(),
            position: 1,
            coalesced: false,
            weight: 6,
            weight_cfg: None,
            expected_ms: None,
        };
        assert_eq!(
            encode(&queued).unwrap(),
            "{\"type\":\"queued\",\"id\":1,\"job_id\":\"j\",\"position\":1,\"coalesced\":false,\"weight\":6}\n"
        );

        let done = encode(&outcome()).unwrap();
        for k in [
            "queue_wait_ms",
            "wait_reason",
            "admission",
            "killed_by",
            "memory_peak_bytes",
        ] {
            assert!(!done.contains(k), "{done}");
        }
        let full = Outcome {
            queue_wait_ms: Some(31_000),
            wait_reason: Some("budget".into()),
            admission: Some("over".into()),
            killed_by: Some(CANCEL_EARLY_VERDICT.into()),
            memory_peak_bytes: Some(18 << 30),
            ..outcome()
        };
        let back: Outcome = serde_json::from_str(&serde_json::to_string(&full).unwrap()).unwrap();
        assert_eq!(back, full);
    }

    #[test]
    fn spec_event() {
        let m = decode_client(
            r#"{"type":"event","id":0,"event":"hit","repo":"/abs","gate":"test","saved_ms":32100}"#,
        )
        .unwrap();
        assert_eq!(
            m,
            ClientMessage::Event {
                id: 0,
                event: ClientEvent::Hit {
                    repo: "/abs".into(),
                    gate: "test".into(),
                    saved_ms: 32100
                }
            }
        );
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let m = decode_client(r#"{"type":"status","id":2,"future":{"a":1}}"#).unwrap();
        assert_eq!(m, ClientMessage::Status { id: 2 });
        let o: Outcome = serde_json::from_str(r#"{"status":"fail","new_field":true}"#).unwrap();
        assert_eq!(o.status, OutcomeStatus::Fail);
        let s = decode_server(r#"{"type":"stopping","id":4,"running":2,"extra":1}"#).unwrap();
        assert_eq!(s, ServerMessage::Stopping { id: 4, running: 2 });
    }

    #[test]
    fn unknown_type_is_an_error() {
        assert!(decode_client(r#"{"type":"bogus","id":1}"#).is_err());
        assert!(decode_server(r#"{"type":"bogus"}"#).is_err());
        assert!(decode_client("not json").is_err());
    }

    #[test]
    fn spellings() {
        let run = encode(&ClientMessage::Run {
            id: 1,
            request: run_request(),
        })
        .unwrap();
        assert!(run.contains(r#""type":"run""#));
        assert!(run.contains(r#""caller":"agent""#));
        let done = encode(&ServerMessage::Done {
            id: 1,
            job_id: "j".into(),
            outcome: outcome(),
        })
        .unwrap();
        assert!(done.contains(r#""type":"done""#));
        assert!(done.contains(r#""status":"pass""#));
        let err = encode(&ServerMessage::Error {
            id: 1,
            code: ErrorCode::BadRequest,
            message: String::new(),
        })
        .unwrap();
        assert!(err.contains(r#""code":"bad-request""#));
        let st = encode(&OutcomeStatus::Cached).unwrap();
        assert_eq!(st, "\"cached\"\n");
        assert!(encode(&WaitReason::RepoCap).unwrap().contains("repo-cap"));
    }

    #[test]
    fn welcome_without_features_parses_and_empty_features_are_omitted() {
        let w = decode_server(
            r#"{"type":"welcome","protocol":1,"daemon":"d","instance":"i","pid":1,"started_at":"t"}"#,
        )
        .unwrap();
        let ServerMessage::Welcome { features, .. } = &w else {
            panic!("not welcome");
        };
        assert_eq!(*features, Vec::<String>::new());
        assert!(!encode(&w).unwrap().contains("features"));
        let q = decode_server(
            r#"{"type":"welcome","protocol":1,"daemon":"d","instance":"i","pid":1,"started_at":"t","features":["queue"]}"#,
        )
        .unwrap();
        assert!(
            matches!(q, ServerMessage::Welcome { features, .. } if features == [FEATURE_QUEUE])
        );
    }

    #[test]
    fn status_queue_summary_is_optional() {
        let mut report = status_report();
        report.queue = None;
        let line = encode(&ServerMessage::Status {
            id: 2,
            status: Box::new(report),
        })
        .unwrap();
        assert!(!line.contains("\"queue\""));
        let ServerMessage::Status { status, .. } = decode_server(&line).unwrap() else {
            panic!("not status");
        };
        assert_eq!(status.queue, None);
        let line = encode(&ServerMessage::Status {
            id: 2,
            status: Box::new(status_report()),
        })
        .unwrap();
        assert!(line.contains(r#""queue":{"active":3,"ready":1,"needs_reconcile":0}"#));
    }

    #[test]
    fn queue_spellings() {
        let m = decode_client(
            r#"{"type":"queue-enqueue","id":1,"repo":"/r/.git","worktree":"/r","branch":"b","head_sha":"abc","caller":"human"}"#,
        )
        .unwrap();
        let ClientMessage::QueueEnqueue { request, .. } = m else {
            panic!("not queue-enqueue");
        };
        assert_eq!(request.base, None);
        assert!(request.env.is_empty());
        // `via` is optional (old clients never send it) and omitted when unset.
        assert_eq!(request.via, None);
        let line = encode(&ClientMessage::QueueEnqueue { id: 1, request }).unwrap();
        assert!(!line.contains("via"), "{line}");
        let m = decode_client(r#"{"type":"queue-cancel","job_id":"j","via":"mcp"}"#).unwrap();
        assert!(matches!(
            m,
            ClientMessage::QueueCancel {
                via: Some(ApproveVia::Mcp),
                ..
            }
        ));
        let m = decode_client(
            r#"{"type":"queue-approve","train_id":"t","train_hash":"h","via":"cli"}"#,
        )
        .unwrap();
        assert!(matches!(
            m,
            ClientMessage::QueueApprove {
                id: 0,
                via: ApproveVia::Cli,
                ..
            }
        ));
        let job = encode(&ServerMessage::QueueJob {
            id: 1,
            job: job_view(),
        })
        .unwrap();
        assert!(job.contains(r#""type":"queue-job""#));
        assert!(job.contains(r#""state":"conflict""#));
        let st = encode(&QueueTrainState::NeedsReconcile).unwrap();
        assert_eq!(st, "\"needs_reconcile\"\n");
        let unknown: QueueJobState = serde_json::from_str(r#""bisecting""#).unwrap();
        assert_eq!(unknown, QueueJobState::Unknown);
        let err = encode(&ServerMessage::Error {
            id: 1,
            code: ErrorCode::NotSupported,
            message: String::new(),
        })
        .unwrap();
        assert!(err.contains(r#""code":"not-supported""#));
        assert!(
            encode(&ErrorCode::ConflictState)
                .unwrap()
                .contains("conflict-state")
        );
        let status = encode(&ServerMessage::QueueStatus {
            id: 3,
            status: QueueStatusReport {
                schema: 1,
                ..QueueStatusReport::default()
            },
        })
        .unwrap();
        assert_eq!(
            status,
            "{\"type\":\"queue-status\",\"id\":3,\"schema\":1,\"trains\":[],\"jobs\":[]}\n"
        );
    }

    #[test]
    fn line_limit() {
        assert!(!line_too_long("short"));
        assert!(!line_too_long(&"a".repeat(MAX_LINE_BYTES)));
        assert!(line_too_long(&"a".repeat(MAX_LINE_BYTES + 1)));
    }

    #[test]
    fn the_memory_basis_is_spelled_out_and_older_daemons_still_render() {
        let queued = |learned, basis: Option<&str>| QueuedJob {
            memory_expected_bytes: Some(1 << 30),
            memory_expected_learned: learned,
            memory_expected_basis: basis.map(str::to_owned),
            ..QueuedJob::default()
        };
        let text = |j: &QueuedJob| j.memory_text();
        assert_eq!(text(&queued(Some(true), Some("learned"))), "  mem 1.0 GiB");
        assert_eq!(
            text(&queued(Some(false), Some("lower-bound"))),
            "  mem ~1.0 GiB (lower bound)"
        );
        assert_eq!(
            text(&queued(Some(false), Some("guessed"))),
            "  mem ~1.0 GiB (guessed)"
        );
        // A daemon without the field: the text of 0.7.0.
        assert_eq!(text(&queued(Some(false), None)), "  mem ~1.0 GiB");
        // The field is additive: absent on the wire when unset, and a report
        // without it parses.
        let json = serde_json::to_string(&queued(Some(true), None)).unwrap();
        assert!(!json.contains("memory_expected_basis"), "{json}");
        let with = serde_json::to_string(&queued(Some(false), Some("guessed"))).unwrap();
        assert!(
            with.contains(r#""memory_expected_basis":"guessed""#),
            "{with}"
        );
        assert_eq!(
            serde_json::from_str::<QueuedJob>(&json)
                .unwrap()
                .memory_expected_basis,
            None
        );
    }
    #[test]
    fn the_backfill_fields_are_additive() {
        let head = QueuedJob {
            reserved_eta_ms: Some(245_000),
            ..QueuedJob::default()
        };
        assert_eq!(
            head.reserved_text(|ms| format!("{}s", ms / 1000)),
            "  reserved, eta 245s"
        );
        assert_eq!(QueuedJob::default().reserved_text(|_| String::new()), "");
        let plain = serde_json::to_string(&QueuedJob::default()).unwrap();
        assert!(!plain.contains("reserved_eta_ms"), "{plain}");
        let with = serde_json::to_string(&head).unwrap();
        assert!(with.contains(r#""reserved_eta_ms":245000"#), "{with}");
        let totals = Totals {
            backfilled: Some(3),
            backfill_head_delay_ms: Some(1500),
            ..Totals::default()
        };
        let json = serde_json::to_string(&totals).unwrap();
        assert!(json.contains(r#""backfilled":3"#), "{json}");
        assert!(json.contains(r#""backfill_head_delay_ms":1500"#), "{json}");
        let old = serde_json::to_string(&Totals::default()).unwrap();
        assert!(!old.contains("backfill"), "{old}");
        assert_eq!(
            serde_json::from_str::<Totals>(&old).unwrap().backfilled,
            None
        );
    }
    /// ADR-0024: `stalled` on a running job and `stalled_ms` on `progress`
    /// are additive: absent from the wire unless the job is stalled, and
    /// older peers' messages decode without them.
    #[test]
    fn the_stalled_fields_are_additive() {
        let plain = serde_json::to_string(&RunningJob::default()).unwrap();
        assert!(!plain.contains("stalled"), "{plain}");
        let job = RunningJob {
            stalled: Some(StalledJob {
                for_ms: 372_000,
                flat: vec!["cpu".into(), "io".into(), "output".into()],
            }),
            ..RunningJob::default()
        };
        let json = serde_json::to_string(&job).unwrap();
        assert!(
            json.contains(r#""stalled":{"for_ms":372000,"flat":["cpu","io","output"]}"#),
            "{json}"
        );
        assert_eq!(serde_json::from_str::<RunningJob>(&json).unwrap(), job);
        assert_eq!(
            job.stalled_text(|ms| format!("{}s", ms / 1000)),
            "  STALLED 372s (flat: cpu io output)"
        );
        assert_eq!(RunningJob::default().stalled_text(|_| String::new()), "");
        let old = r#"{"type":"progress","id":1,"job_id":"j","elapsed_ms":5,"log_bytes":2}"#;
        let ServerMessage::Progress { stalled_ms, .. } = decode_server(old).unwrap() else {
            panic!("progress expected");
        };
        assert_eq!(stalled_ms, None);
        let quiet = encode(&ServerMessage::Progress {
            id: 1,
            job_id: "j".into(),
            elapsed_ms: 5,
            log_bytes: 2,
            position: None,
            stalled_ms: None,
        })
        .unwrap();
        assert!(!quiet.contains("stalled_ms"), "{quiet}");
    }
}
