//! Telemetry: counters and per-phase latency histograms.
//!
//! Cluster-wide in shared memory when `pg_loro` is preloaded, per backend otherwise.
//! Lock-free atomics on the hot path. Exposed relationally (`loro.stat_*` views) and as a
//! flat `(name, labels, value)` series for the CNPG exporter, OTel Collector or ClickHouse.
//! Operations slower than `pg_loro.log_min_duration` emit one structured LOG line, which
//! pg_otel ships to the OTLP logs endpoint with the statement's trace context.
use pgrx::prelude::*;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::Instant;

pub const COUNTERS: [&str; 25] = [
    "open_bytes",
    "save_bytes",
    "merge_bytes",
    "patches",
    "patch_ops",
    "stale_checks",
    "stale_rejections",
    "forbidden_rejections",
    "pending_documents_saved",
    "sync_bytes",
    "compaction_bytes_saved",
    "journal_rows",
    "notifications",
    "errors",
    "trigger_skips",
    "projection_bytes",
    "documents_created",
    "forks",
    "merges_branch",
    "reverts",
    "folded_updates",
    "slow_operations",
    "projections_incremental",
    "projections_full",
    "doc_cache_hits",
];

#[derive(Clone, Copy)]
pub enum M {
    OpenBytes,
    SaveBytes,
    MergeBytes,
    Patches,
    PatchOps,
    StaleChecks,
    StaleRejections,
    ForbiddenRejections,
    PendingSaved,
    SyncBytes,
    CompactionSaved,
    JournalRows,
    Notifications,
    Errors,
    TriggerSkips,
    ProjectionBytes,
    DocumentsCreated,
    Forks,
    BranchMerges,
    Reverts,
    FoldedUpdates,
    SlowOps,
    ProjectionsIncremental,
    ProjectionsFull,
    DocCacheHits,
}

pub const PHASES: [&str; 11] = [
    "open",
    "merge",
    "save",
    "projection",
    "patch",
    "trigger",
    "sync",
    "compact",
    "fold",
    "jsonb",
    "journal",
];

#[derive(Clone, Copy, Debug)]
pub enum Phase {
    Open,
    Merge,
    Save,
    Projection,
    Patch,
    Trigger,
    Sync,
    Compact,
    Fold,
    /// Converting projection values to jsonb datums and splicing them.
    Jsonb,
    /// Exporting the committed delta, rendering its paths and inserting the journal row.
    Journal,
}

/// Upper bounds (µs) of histogram buckets; the last bucket is +Inf.
pub const BOUNDS_US: [u64; 15] = [
    10,
    25,
    50,
    100,
    250,
    500,
    1_000,
    2_500,
    5_000,
    10_000,
    25_000,
    50_000,
    100_000,
    500_000,
    u64::MAX,
];

#[repr(C)]
pub struct Hist {
    pub buckets: [AtomicU64; 15],
    pub count: AtomicU64,
    pub sum_us: AtomicU64,
    pub max_us: AtomicU64,
}

impl Hist {
    fn new() -> Hist {
        Hist {
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            count: AtomicU64::new(0),
            sum_us: AtomicU64::new(0),
            max_us: AtomicU64::new(0),
        }
    }
    fn record(&self, us: u64) {
        let i = BOUNDS_US.iter().position(|b| us <= *b).unwrap_or(14);
        self.buckets[i].fetch_add(1, Relaxed);
        self.count.fetch_add(1, Relaxed);
        self.sum_us.fetch_add(us, Relaxed);
        self.max_us.fetch_max(us, Relaxed);
    }
    /// Bucket upper bound at quantile q (Prometheus-style, conservative).
    pub fn quantile(&self, q: f64) -> Option<u64> {
        let n = self.count.load(Relaxed);
        if n == 0 {
            return None;
        }
        let target = ((n as f64) * q).ceil().max(1.0) as u64;
        let mut seen = 0;
        for (i, b) in self.buckets.iter().enumerate() {
            seen += b.load(Relaxed);
            if seen >= target {
                return Some(if i == 14 {
                    self.max_us.load(Relaxed)
                } else {
                    BOUNDS_US[i].min(self.max_us.load(Relaxed).max(1))
                });
            }
        }
        Some(self.max_us.load(Relaxed))
    }
    fn reset(&self) {
        self.buckets.iter().for_each(|b| b.store(0, Relaxed));
        self.count.store(0, Relaxed);
        self.sum_us.store(0, Relaxed);
        self.max_us.store(0, Relaxed);
    }
}

#[repr(C)]
pub struct Telemetry {
    counters: [AtomicU64; COUNTERS.len()],
    hists: [Hist; PHASES.len()],
    reset_at: AtomicU64,
}

impl Default for Telemetry {
    fn default() -> Self {
        Telemetry {
            counters: std::array::from_fn(|_| AtomicU64::new(0)),
            hists: std::array::from_fn(|_| Hist::new()),
            reset_at: AtomicU64::new(now_epoch()),
        }
    }
}

fn now_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// SAFETY: only atomics, no pointers; valid at any address and when zeroed.
#[allow(unsafe_code)]
unsafe impl pgrx::shmem::PGRXSharedMemory for Telemetry {}
// SAFETY: name is unique to this extension; initialized by pg_shmem_init! at preload.

#[allow(unsafe_code)]
static SHARED: pgrx::PgLwLock<Telemetry> = unsafe { pgrx::PgLwLock::new(c"pg_loro_telemetry") };
static PRELOADED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static LOCAL: RefCell<Telemetry> = RefCell::new(Telemetry::default());
}

pub fn init_shmem() {
    pgrx::pg_shmem_init!(SHARED = Telemetry::default());
    PRELOADED.store(true, Relaxed);
}

pub fn shared() -> bool {
    PRELOADED.load(Relaxed)
}

fn with<R>(f: impl FnOnce(&Telemetry) -> R) -> R {
    if shared() {
        // Atomics need only a share lock; writers never block each other.
        let g = SHARED.share();
        f(&g)
    } else {
        LOCAL.with(|c| f(&c.borrow()))
    }
}

pub fn add(m: M, n: u64) {
    with(|t| t.counters[m as usize].fetch_add(n, Relaxed));
}

pub fn observe(p: Phase, us: u64) {
    with(|t| t.hists[p as usize].record(us));
}

pub struct Timer(Instant);
impl Timer {
    pub fn start() -> Timer {
        Timer(Instant::now())
    }
    pub fn us(&self) -> u64 {
        self.0.elapsed().as_micros() as u64
    }
    /// Record into a phase histogram and log if slow.
    pub fn done(self, p: Phase, bytes: usize) -> u64 {
        let us = self.us();
        observe(p, us);
        slow(p, us, bytes);
        us
    }
}

fn slow(p: Phase, us: u64, bytes: usize) {
    let min = crate::guc::LOG_MIN_DURATION_MS.get();
    if min >= 0 && us >= (min as u64) * 1000 {
        add(M::SlowOps, 1);
        // One parseable line; pg_otel exports it with the current trace context.
        log!(
            "pg_loro slow operation: phase={:?} duration_us={} bytes={}",
            p,
            us,
            bytes
        );
    }
}

pub fn bump_error() {
    // Never fail while reporting a failure.
    let _ = std::panic::catch_unwind(|| add(M::Errors, 1));
}

pub fn record_open(bytes: usize, t: Timer) {
    add(M::OpenBytes, bytes as u64);
    t.done(Phase::Open, bytes);
}
pub fn record_save(bytes: usize, t: Timer) {
    add(M::SaveBytes, bytes as u64);
    t.done(Phase::Save, bytes);
}
pub fn record_merge(bytes: usize, t: Timer) {
    add(M::MergeBytes, bytes as u64);
    t.done(Phase::Merge, bytes);
}
pub fn record_projection(bytes: usize, t: Timer) {
    add(M::ProjectionBytes, bytes as u64);
    t.done(Phase::Projection, bytes);
}

pub fn reset() {
    with(|t| {
        t.counters.iter().for_each(|a| a.store(0, Relaxed));
        t.hists.iter().for_each(Hist::reset);
        t.reset_at.store(now_epoch(), Relaxed);
    });
}

#[pg_extern]
fn loro_stat_counters() -> TableIterator<'static, (name!(metric, String), name!(value, i64))> {
    let rows = with(|t| {
        COUNTERS
            .iter()
            .enumerate()
            .map(|(i, n)| (n.to_string(), t.counters[i].load(Relaxed) as i64))
            .collect::<Vec<_>>()
    });
    TableIterator::new(rows)
}

#[pg_extern]
fn loro_stat_latencies() -> TableIterator<
    'static,
    (
        name!(phase, String),
        name!(calls, i64),
        name!(total_us, i64),
        name!(mean_us, f64),
        name!(p50_us, Option<i64>),
        name!(p95_us, Option<i64>),
        name!(p99_us, Option<i64>),
        name!(max_us, i64),
        name!(buckets, Vec<i64>),
    ),
> {
    let rows = with(|t| {
        PHASES
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let h = &t.hists[i];
                let c = h.count.load(Relaxed) as i64;
                let s = h.sum_us.load(Relaxed) as i64;
                (
                    n.to_string(),
                    c,
                    s,
                    if c > 0 { s as f64 / c as f64 } else { 0.0 },
                    h.quantile(0.50).map(|v| v as i64),
                    h.quantile(0.95).map(|v| v as i64),
                    h.quantile(0.99).map(|v| v as i64),
                    h.max_us.load(Relaxed) as i64,
                    h.buckets.iter().map(|b| b.load(Relaxed) as i64).collect(),
                )
            })
            .collect::<Vec<_>>()
    });
    TableIterator::new(rows)
}

#[pg_extern]
fn loro_stat_reset_epoch() -> i64 {
    with(|t| t.reset_at.load(Relaxed) as i64)
}

#[pg_extern]
fn loro_reset_stats() {
    reset();
}
