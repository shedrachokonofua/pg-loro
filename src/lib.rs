#![deny(unsafe_code)]
// pgrx needs TableIterator row types spelled out in #[pg_extern] signatures (aliases break
// its SQL generation), so long tuple types are expected there.
#![allow(clippy::type_complexity)]
//! pg_loro: Loro CRDT documents as a native PostgreSQL capability.
//!
//! Layers, each usable alone:
//! * values (`api`): pure functions over a self-describing document envelope;
//! * bindings (`bind`): a trigger that keeps ordinary projection/version columns and a
//!   committed change journal in step with a document column on any table;
//! * journal mode (`journal`): append-only hot writes folded by maintenance;
//! * telemetry (`metrics`) and maintenance (`worker`) when preloaded.
use pgrx::prelude::*;

pgrx::pg_module_magic!();

mod api;
mod bind;
mod doc;
mod envelope;
mod error;
mod guc;
mod journal;
mod metrics;
mod patch;
mod paths;
#[allow(unsafe_code)]
mod pg;
mod projection;
mod worker;

#[allow(unsafe_code)]
#[pg_guard]
pub extern "C-unwind" fn _PG_init() {
    // SAFETY: reading a postmaster-set global during _PG_init on the main thread.
    let preload = unsafe { pg_sys::process_shared_preload_libraries_in_progress };
    guc::init(preload);
    {
        if preload {
            metrics::init_shmem();
            if guc::WORKER_ENABLED.get() {
                worker::register();
            }
        }
    }
    // SAFETY: static NUL-terminated string; called once from _PG_init.
    unsafe { pgrx::pg_sys::MarkGUCPrefixReserved(c"pg_loro".as_ptr()) };
}
