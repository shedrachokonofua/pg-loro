#![cfg_attr(not(feature = "pg19"), allow(dead_code))]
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
#[cfg(feature = "pg19")]
use pgrx::prelude::*;

#[cfg(feature = "pg19")]
pgrx::pg_module_magic!();

#[cfg(feature = "pg19")]
mod api;
#[cfg(feature = "pg19")]
mod bind;
#[cfg(feature = "pg19")]
mod doc;
mod envelope;
#[cfg(feature = "pg19")]
mod error;
#[cfg(feature = "pg19")]
mod guc;
#[cfg(feature = "pg19")]
mod journal;
#[cfg(feature = "pg19")]
mod metrics;
#[cfg(feature = "pg19")]
mod patch;
#[cfg(feature = "pg19")]
mod paths;
#[cfg(feature = "pg19")]
#[allow(unsafe_code)]
mod pg;
#[cfg(feature = "pg19")]
mod projection;
#[cfg(feature = "pg19")]
mod worker;

#[cfg(feature = "pg19")]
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

mod decision;
mod history;
#[cfg(not(feature = "pg19"))]
mod error {
    pub enum Code {
        Corrupt,
        Limit,
    }
    pub fn fail(_: Code, msg: &str) -> ! {
        panic!("{msg}")
    }
}
#[cfg(all(test, not(feature = "pg19")))]
mod verification;
