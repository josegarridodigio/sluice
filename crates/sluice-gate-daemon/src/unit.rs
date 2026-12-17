//! The daemon's side of [`JobUnit`] (ADR-0031): ending one from async code
//! and reading what it uses. The unit itself is in `sluice-gate-core`.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub use sluice_gate_core::unit::{
    Ending, Holders, JobUnit, UnitSpec, boot_ticks, end_all_blocking, leaf_pids, pipe_inode,
};

use crate::stall::{self, Readings};

/// Logs processes found in a job's leaf that cannot be the job's.
pub(crate) fn report_refused(leaf: &Path, refused: &[u32]) {
    if !refused.is_empty() {
        tracing::error!(
            leaf = %leaf.display(),
            pids = ?refused,
            "the job's cgroup holds processes that cannot be the job's; they were left alone \
             and the cgroup was not killed as a whole"
        );
    }
}

/// Ends `unit` ([`Ending`]), the reading of `/proc` off the async threads.
async fn end(unit: &Arc<JobUnit>, grace: Duration, whole: bool) {
    let first = Arc::clone(unit);
    let mut state = blocking(move || Ending::begin(&first, grace, whole)).await;
    while let Some(mut ending) = state.take() {
        tokio::time::sleep(sluice_gate_core::unit::POLL).await;
        let unit = Arc::clone(unit);
        state = blocking(move || {
            let over = ending.step(&unit);
            if over {
                report_refused(unit.leaf().unwrap_or(Path::new("-")), &ending.refused);
            }
            (!over).then_some(ending)
        })
        .await
        .flatten();
    }
}

/// Ends the whole job: SIGTERM, then SIGKILL after `grace`. Returns when
/// nothing is left, or shortly after the SIGKILL at the latest.
pub async fn terminate(unit: &Arc<JobUnit>, grace: Duration) {
    end(unit, grace, true).await;
}

/// Ends what still holds the output of a job whose leader has ended, and the
/// rest of its group. Returns who held it.
pub async fn release_output(unit: &Arc<JobUnit>, grace: Duration) -> Holders {
    let first = Arc::clone(unit);
    let holders = blocking(move || first.describe_holders())
        .await
        .unwrap_or_default();
    end(unit, grace, false).await;
    holders
}

/// CPU time of everything that ever ran in the leaf, microseconds. `None`
/// without a leaf, or when nothing ran in it: the job was never moved there.
#[must_use]
pub fn cpu_us(unit: &JobUnit) -> Option<u64> {
    stall::read_leaf(unit.leaf()?)
        .map(|r| r.cpu_us)
        .filter(|&us| us > 0)
}

/// Counters that show whether what is left of the job is working: the
/// leaf's, or those of the holders of the output.
#[must_use]
pub fn readings(unit: &JobUnit) -> Option<Readings> {
    if !unit.leaf_members().is_empty()
        && let Some(r) = unit.leaf().and_then(stall::read_leaf)
    {
        return Some(r);
    }
    let pids: Vec<u32> = unit.output_holders().iter().map(|p| p.pid).collect();
    stall::read_group(unit.proc_root(), &pids)
}

/// Runs `f`, which reads `/proc` or cgroup files, off the async threads.
pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}
