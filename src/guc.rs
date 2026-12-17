//! Runtime settings. All are usable without shared_preload_libraries except the worker ones.
use pgrx::guc::{GucContext, GucFlags, GucRegistry, GucSetting};
use std::ffi::CString;

const KB: i32 = 1024;

pub static MAX_DOC_KB: GucSetting<i32> = GucSetting::<i32>::new(64 * KB);
pub static MAX_UPDATE_KB: GucSetting<i32> = GucSetting::<i32>::new(8 * KB);
pub static MAX_PENDING_KB: GucSetting<i32> = GucSetting::<i32>::new(4 * KB);
pub static DECODE_CACHE_KB: GucSetting<i32> = GucSetting::<i32>::new(16 * KB);
pub static MAX_PROJECTION_KB: GucSetting<i32> = GucSetting::<i32>::new(32 * KB);
pub static MAX_VERSION_KB: GucSetting<i32> = GucSetting::<i32>::new(256);
pub static MEMORY_BUDGET_MB: GucSetting<i32> = GucSetting::<i32>::new(256);
pub static MAX_ACTORS: GucSetting<i32> = GucSetting::<i32>::new(1024);
pub static LOG_MIN_DURATION_MS: GucSetting<i32> = GucSetting::<i32>::new(250);
pub static ACTOR: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
pub static STALE_CONTEXT: GucSetting<bool> = GucSetting::<bool>::new(true);
pub static INCREMENTAL_PROJECTION: GucSetting<bool> = GucSetting::<bool>::new(true);

pub static COMPACT_THRESHOLD_KB: GucSetting<i32> = GucSetting::<i32>::new(8 * KB);
pub static COMPACT_KEEP_HOURS: GucSetting<i32> = GucSetting::<i32>::new(24 * 7);
pub static FOLD_THRESHOLD: GucSetting<i32> = GucSetting::<i32>::new(64);

pub static WORKER_ENABLED: GucSetting<bool> = GucSetting::<bool>::new(true);
pub static WORKER_DATABASE: GucSetting<Option<CString>> =
    GucSetting::<Option<CString>>::new(Some(c"postgres"));
pub static WORKER_INTERVAL_MS: GucSetting<i32> = GucSetting::<i32>::new(5_000);
pub static WORKER_BATCH: GucSetting<i32> = GucSetting::<i32>::new(100);

fn kb(s: &GucSetting<i32>) -> usize {
    s.get().max(1) as usize * 1024
}
pub fn max_doc_bytes() -> usize {
    kb(&MAX_DOC_KB)
}
pub fn max_update_bytes() -> usize {
    kb(&MAX_UPDATE_KB)
}
pub fn decode_cache_bytes() -> usize {
    // 0 disables the cache (kb() clamps to at least 1 kB for the limits).
    DECODE_CACHE_KB.get().max(0) as usize * 1024
}
pub fn max_pending_bytes() -> usize {
    kb(&MAX_PENDING_KB)
}
pub fn max_projection_bytes() -> usize {
    kb(&MAX_PROJECTION_KB)
}
pub fn max_version_bytes() -> usize {
    kb(&MAX_VERSION_KB)
}
pub fn memory_budget() -> usize {
    MEMORY_BUDGET_MB.get().max(1) as usize * 1024 * 1024
}
pub fn max_actors() -> usize {
    MAX_ACTORS.get().max(1) as usize
}

fn int(
    name: &'static std::ffi::CStr,
    short: &'static std::ffi::CStr,
    s: &'static GucSetting<i32>,
    min: i32,
    max: i32,
    ctx: GucContext,
    flags: GucFlags,
) {
    GucRegistry::define_int_guc(name, short, short, s, min, max, ctx, flags);
}

pub fn init(preload: bool) {
    int(
        c"pg_loro.max_document_size",
        c"Largest stored pg_loro document (envelope).",
        &MAX_DOC_KB,
        64,
        1024 * 1024,
        GucContext::Suset,
        GucFlags::UNIT_KB,
    );
    int(
        c"pg_loro.max_update_size",
        c"Largest single Loro update accepted.",
        &MAX_UPDATE_KB,
        1,
        1024 * 1024,
        GucContext::Suset,
        GucFlags::UNIT_KB,
    );
    int(
        c"pg_loro.max_pending_size",
        c"Largest buffer of updates waiting on dependencies.",
        &MAX_PENDING_KB,
        1,
        1024 * 1024,
        GucContext::Suset,
        GucFlags::UNIT_KB,
    );
    int(
        c"pg_loro.decode_cache_size",
        c"Largest document a backend keeps decoded between calls (0 disables the cache).",
        &DECODE_CACHE_KB,
        0,
        1024 * 1024,
        GucContext::Userset,
        GucFlags::UNIT_KB,
    );
    int(
        c"pg_loro.max_projection_size",
        c"Largest JSON projection materialized.",
        &MAX_PROJECTION_KB,
        1,
        1024 * 1024,
        GucContext::Suset,
        GucFlags::UNIT_KB,
    );
    int(
        c"pg_loro.max_version_size",
        c"Largest encoded version vector or frontiers accepted.",
        &MAX_VERSION_KB,
        1,
        64 * 1024,
        GucContext::Suset,
        GucFlags::UNIT_KB,
    );
    int(
        c"pg_loro.memory_budget",
        c"Loro memory budget per open document, in MB.",
        &MEMORY_BUDGET_MB,
        8,
        64 * 1024,
        GucContext::Suset,
        GucFlags::UNIT_MB,
    );
    int(
        c"pg_loro.max_actors",
        c"Most server-side actors (stable peers) per document lineage.",
        &MAX_ACTORS,
        1,
        1_000_000,
        GucContext::Suset,
        GucFlags::default(),
    );
    int(
        c"pg_loro.log_min_duration",
        c"Log pg_loro operations slower than this (-1 disables).",
        &LOG_MIN_DURATION_MS,
        -1,
        3_600_000,
        GucContext::Suset,
        GucFlags::UNIT_MS,
    );
    GucRegistry::define_string_guc(
        c"pg_loro.actor",
        c"Actor recorded on journal rows written by this session (default: session_user).",
        c"Set per transaction by brokers: SET LOCAL pg_loro.actor = 'agent:research-1'.",
        &ACTOR,
        GucContext::Userset,
        GucFlags::default(),
    );
    GucRegistry::define_bool_guc(
        c"pg_loro.incremental_projection",
        c"Update binding projections in place from the previous row's projection.",
        c"When off, every write rebuilds the projection from the whole document.",
        &INCREMENTAL_PROJECTION,
        GucContext::Userset,
        GucFlags::default(),
    );
    GucRegistry::define_bool_guc(
        c"pg_loro.stale_detail",
        c"Include conflicting paths in stale-read errors.",
        c"Include conflicting paths in stale-read errors.",
        &STALE_CONTEXT,
        GucContext::Userset,
        GucFlags::default(),
    );
    int(
        c"pg_loro.compact_threshold",
        c"Maintenance compacts documents larger than this.",
        &COMPACT_THRESHOLD_KB,
        64,
        1024 * 1024,
        GucContext::Sighup,
        GucFlags::UNIT_KB,
    );
    int(
        c"pg_loro.compact_keep_hours",
        c"History (hours) kept when maintenance compacts a document.",
        &COMPACT_KEEP_HOURS,
        0,
        24 * 3650,
        GucContext::Sighup,
        GucFlags::default(),
    );
    int(
        c"pg_loro.fold_threshold",
        c"Maintenance folds journal-mode documents with this many unfolded updates.",
        &FOLD_THRESHOLD,
        1,
        1_000_000,
        GucContext::Sighup,
        GucFlags::default(),
    );
    GucRegistry::define_bool_guc(
        c"pg_loro.worker_enabled",
        c"Run the pg_loro maintenance worker (requires preload).",
        c"Run the pg_loro maintenance worker (requires preload).",
        &WORKER_ENABLED,
        GucContext::Sighup,
        GucFlags::default(),
    );
    // Postmaster-context settings may only be defined while preloading.
    if preload {
        GucRegistry::define_string_guc(
            c"pg_loro.worker_database",
            c"Database the maintenance worker connects to.",
            c"Database the maintenance worker connects to.",
            &WORKER_DATABASE,
            GucContext::Postmaster,
            GucFlags::default(),
        );
    }
    int(
        c"pg_loro.worker_interval",
        c"Maintenance worker cycle interval.",
        &WORKER_INTERVAL_MS,
        100,
        3_600_000,
        GucContext::Sighup,
        GucFlags::UNIT_MS,
    );
    int(
        c"pg_loro.worker_batch",
        c"Documents per maintenance cycle.",
        &WORKER_BATCH,
        1,
        100_000,
        GucContext::Sighup,
        GucFlags::default(),
    );
}
