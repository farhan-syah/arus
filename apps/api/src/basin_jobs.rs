//! Isolated asynchronous 1D catchment routing job queue backed by a 2-core semaphore cap.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arus_hydraulics::{RiverNetworkReport, RiverNetworkSpec, run_river_network_cancellable};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

const MAX_RETAINED_BASIN_JOBS: usize = 64;

/// Lifecycle state of an asynchronous 1D basin routing job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BasinJobStatus {
    Queued,
    Running,
    Completed,
    Cancelled,
    Failed,
}

/// Request payload for `POST /api/v1/basin-jobs`.
#[derive(Debug, Clone, Deserialize)]
pub struct BasinJobRequest {
    pub spec: RiverNetworkSpec,
    /// Optional storm rainfall/runoff multiplier validated in `0.1..=5.0`.
    #[serde(default)]
    pub storm_scale: Option<f64>,
    /// Optional forecast horizon step count (`<= 168` local, `<= 48` hosted).
    #[serde(default)]
    pub horizon_steps: Option<usize>,
    /// Rejected on 1D catchment routing (`422`).
    #[serde(default)]
    pub interventions: Vec<serde_json::Value>,
    /// Rejected on 1D catchment routing (`422`).
    #[serde(default)]
    pub bunds: Vec<serde_json::Value>,
    /// Rejected on 1D catchment routing (`422`).
    #[serde(default)]
    pub ponds: Vec<serde_json::Value>,
    /// Rejected on 1D catchment routing (`422`).
    #[serde(default)]
    pub surface_interventions: Vec<serde_json::Value>,
}

/// Compact summary extracted from a completed [`RiverNetworkReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BasinJobReportSummary {
    pub accepted_time_s: f64,
    pub branch_count: usize,
    pub junction_count: usize,
    pub max_branch_residual_m3: f64,
    pub total_infiltration_m3: f64,
    pub total_outlet_outflow_m3: f64,
    pub floodplain_wet_cells: usize,
    pub floodplain_max_depth_m: f64,
}

impl BasinJobReportSummary {
    #[must_use]
    pub fn from_report(report: &RiverNetworkReport) -> Self {
        Self {
            accepted_time_s: report.accepted_time_s,
            branch_count: report.branch_count,
            junction_count: report.junction_count,
            max_branch_residual_m3: report.max_branch_residual_m3,
            total_infiltration_m3: report.total_infiltration_m3,
            total_outlet_outflow_m3: report.total_outlet_outflow_m3,
            floodplain_wet_cells: report.floodplain_wet_cells,
            floodplain_max_depth_m: report.floodplain_max_depth_m,
        }
    }
}

/// Public JSON status snapshot for one async 1D basin job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BasinJobRecord {
    pub job_id: String,
    pub status: BasinJobStatus,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<BasinJobReportSummary>,
}

#[derive(Debug)]
struct BasinJobEntry {
    job_id: String,
    status: BasinJobStatus,
    created_at: Instant,
    finished_at: Option<Instant>,
    error: Option<String>,
    summary: Option<BasinJobReportSummary>,
    cancel: Arc<AtomicBool>,
}

impl BasinJobEntry {
    fn snapshot(&self) -> BasinJobRecord {
        let end = self.finished_at.unwrap_or_else(Instant::now);
        let elapsed_ms = u64::try_from(end.duration_since(self.created_at).as_millis())
            .unwrap_or(u64::MAX);
        BasinJobRecord {
            job_id: self.job_id.clone(),
            status: self.status,
            elapsed_ms,
            error: self.error.clone(),
            summary: self.summary.clone(),
        }
    }
}

#[derive(Debug, Default)]
struct BasinJobStoreInner {
    entries: HashMap<String, BasinJobEntry>,
    order: VecDeque<String>,
}

/// In-memory store tracking isolated async 1D basin routing jobs and cooperative cancellation.
#[derive(Debug, Default)]
pub struct BasinJobStore {
    inner: Mutex<BasinJobStoreInner>,
    next_id: AtomicU64,
}

impl BasinJobStore {
    /// Enqueues a 1D river-network job and spawns a background task acquiring `semaphore`.
    pub fn submit(
        self: &Arc<Self>,
        semaphore: Arc<Semaphore>,
        spec: RiverNetworkSpec,
        timeout_secs: u64,
    ) -> BasinJobRecord {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let job_id = format!("basin-job-{seq}");
        let cancel = Arc::new(AtomicBool::new(false));
        let entry = BasinJobEntry {
            job_id: job_id.clone(),
            status: BasinJobStatus::Queued,
            created_at: Instant::now(),
            finished_at: None,
            error: None,
            summary: None,
            cancel: Arc::clone(&cancel),
        };
        let initial = entry.snapshot();

        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.entries.insert(job_id.clone(), entry);
            inner.order.push_back(job_id.clone());
            while inner.order.len() > MAX_RETAINED_BASIN_JOBS {
                if let Some(oldest) = inner.order.pop_front() {
                    let is_active = inner.entries.get(&oldest).is_some_and(|e| {
                        matches!(e.status, BasinJobStatus::Queued | BasinJobStatus::Running)
                    });
                    if !is_active {
                        inner.entries.remove(&oldest);
                    }
                }
            }
        }

        let store = Arc::clone(self);
        let job_id_task = job_id;
        tokio::spawn(async move {
            let Ok(permit) = semaphore.acquire_owned().await else {
                store.finish_failed(&job_id_task, "river-network semaphore closed".to_owned());
                return;
            };
            if cancel.load(Ordering::Relaxed) {
                store.finish_cancelled(&job_id_task);
                return;
            }
            store.mark_running(&job_id_task);

            let cancel_worker = Arc::clone(&cancel);
            let handle = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                run_river_network_cancellable(&spec, &cancel_worker)
            });

            match tokio::time::timeout(Duration::from_secs(timeout_secs.max(5)), handle).await {
                Ok(Ok(Ok(report))) => {
                    if cancel.load(Ordering::Relaxed) {
                        store.finish_cancelled(&job_id_task);
                    } else {
                        store.finish_completed(
                            &job_id_task,
                            BasinJobReportSummary::from_report(&report),
                        );
                    }
                }
                Ok(Ok(Err(e))) => {
                    if cancel.load(Ordering::Relaxed) {
                        store.finish_cancelled(&job_id_task);
                    } else {
                        store.finish_failed(&job_id_task, e.to_string());
                    }
                }
                Ok(Err(e)) => {
                    store.finish_failed(&job_id_task, format!("basin job worker join error: {e}"));
                }
                Err(_) => {
                    cancel.store(true, Ordering::Relaxed);
                    store.finish_failed(
                        &job_id_task,
                        format!("basin job timed out after {timeout_secs}s"),
                    );
                }
            }
        });

        initial
    }

    /// Returns a snapshot of one basin job by ID.
    #[must_use]
    pub fn get(&self, job_id: &str) -> Option<BasinJobRecord> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.entries.get(job_id).map(BasinJobEntry::snapshot)
    }

    /// Flips the cooperative cancellation flag for `job_id` and marks queued/running jobs cancelled.
    #[must_use]
    pub fn cancel(&self, job_id: &str) -> Option<BasinJobRecord> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = inner.entries.get_mut(job_id)?;
        entry.cancel.store(true, Ordering::Relaxed);
        if matches!(
            entry.status,
            BasinJobStatus::Queued | BasinJobStatus::Running
        ) {
            entry.status = BasinJobStatus::Cancelled;
            entry.finished_at = Some(Instant::now());
        }
        Some(entry.snapshot())
    }

    fn mark_running(&self, job_id: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = inner.entries.get_mut(job_id)
            && entry.status == BasinJobStatus::Queued
        {
            entry.status = BasinJobStatus::Running;
        }
    }

    fn finish_completed(&self, job_id: &str, summary: BasinJobReportSummary) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = inner.entries.get_mut(job_id)
            && entry.status != BasinJobStatus::Cancelled
        {
            entry.status = BasinJobStatus::Completed;
            entry.summary = Some(summary);
            entry.finished_at = Some(Instant::now());
        }
    }

    fn finish_cancelled(&self, job_id: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = inner.entries.get_mut(job_id) {
            entry.status = BasinJobStatus::Cancelled;
            entry.finished_at.get_or_insert_with(Instant::now);
        }
    }

    fn finish_failed(&self, job_id: &str, message: String) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = inner.entries.get_mut(job_id)
            && entry.status != BasinJobStatus::Cancelled
        {
            entry.status = BasinJobStatus::Failed;
            entry.error = Some(message);
            entry.finished_at = Some(Instant::now());
        }
    }
}
