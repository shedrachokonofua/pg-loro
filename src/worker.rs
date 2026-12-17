//! Maintenance worker (preload only): folds journal-mode documents, compacts large
//! histories and prunes the journal by calling `loro.maintain()` each cycle. Every
//! document is decoded under pg_loro.memory_budget; batches are bounded by
//! pg_loro.worker_batch, so one cycle's memory and time are bounded.
use pgrx::bgworkers::*;
use pgrx::prelude::*;
use std::time::Duration;

pub fn register() {
    BackgroundWorkerBuilder::new("pg_loro maintenance")
        .set_type("pg_loro_worker")
        .set_library("pg_loro")
        .set_function("pg_loro_worker_main")
        .enable_spi_access()
        .set_start_time(BgWorkerStartTime::RecoveryFinished)
        .set_restart_time(Some(Duration::from_secs(10)))
        .load();
}

#[allow(unsafe_code)]
#[pg_guard]
// SAFETY: unique worker entry symbol matching the name and ABI used by register().
#[unsafe(no_mangle)]
pub extern "C-unwind" fn pg_loro_worker_main(_arg: pg_sys::Datum) {
    BackgroundWorker::attach_signal_handlers(SignalWakeFlags::SIGHUP | SignalWakeFlags::SIGTERM);
    let db = crate::guc::WORKER_DATABASE
        .get()
        .and_then(|c| c.into_string().ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "postgres".into());
    BackgroundWorker::connect_worker_to_spi(Some(&db), None);
    log!("pg_loro_worker: started on database '{db}'");
    let mut cycle: u64 = 0;
    while BackgroundWorker::wait_latch(Some(Duration::from_millis(
        crate::guc::WORKER_INTERVAL_MS.get().clamp(100, 3_600_000) as u64,
    ))) {
        if BackgroundWorker::sighup_received() {
            // SAFETY: standard bgworker SIGHUP handling on the worker's main thread.
            unsafe { pg_sys::ProcessConfigFile(pg_sys::GucContext::PGC_SIGHUP) };
        }
        // SAFETY: side-effect-free query of shared recovery state.
        if !crate::guc::WORKER_ENABLED.get() || unsafe { pg_sys::RecoveryInProgress() } {
            continue;
        }
        cycle += 1;
        // Compaction decodes large documents: run it every 60th cycle only.
        let compact = cycle % 60 == 1;
        PgTryBuilder::new(|| {
            BackgroundWorker::transaction(|| {
                let installed = Spi::get_one::<bool>(
                    "SELECT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'pg_loro')",
                )
                .ok()
                .flatten()
                .unwrap_or(false);
                if installed {
                    let _ = Spi::run_with_args(
                        "SELECT loro.maintain(compact => $1)",
                        &[compact.into()],
                    );
                }
            });
        })
        .catch_others(|e| {
            // SAFETY: abort the failed cycle's transaction, as pgrx bgworkers must.
            unsafe {
                if pg_sys::IsTransactionState() {
                    pg_sys::AbortCurrentTransaction();
                }
            }
            warning!("pg_loro_worker: cycle failed: {e:?}");
        })
        .execute();
    }
    log!("pg_loro_worker: shutting down");
}
