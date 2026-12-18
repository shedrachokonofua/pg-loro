//! `loro.journal`: the committed change feed and journal-mode appends.
//!
//! * `commit` rows are written by the binding trigger: the exact Loro update between the
//!   old and new row version, so observers (agents, SSE fan-out, pg-stream/CDC) receive
//!   committed changes in allocation order (commit order can differ).
//! * `append` rows are written by `loro.append()` for hot documents: an update costs one
//!   small insert (WAL ≈ update size) instead of rewriting the checkpoint. Readers use
//!   `loro.current(doc)`; maintenance folds appends into the row (`loro.fold`).
use crate::doc::{Doc, limit};
use crate::error::{Code, OrFail};
use crate::guc;
use crate::metrics::{M, Phase, Timer, add};
use crate::projection::RawJsonb;
use pgrx::Uuid;
use pgrx::prelude::*;

pub fn actor_setting() -> Option<String> {
    guc::ACTOR
        .get()
        .and_then(|c| c.into_string().ok())
        .filter(|s| !s.is_empty())
}

thread_local! {
    static OWNER: std::cell::Cell<Option<pg_sys::Oid>> = const { std::cell::Cell::new(None) };
}

/// Run `f` as the owner of loro.journal, like PostgreSQL's RI triggers do. Callers can
/// therefore not write the journal directly; only the trigger and loro.append can.
/// PostgreSQL restores the user id on error (transaction/subtransaction abort).
fn as_owner<R>(f: impl FnOnce() -> R) -> R {
    let owner = OWNER.with(|c| {
        c.get().unwrap_or_else(|| {
            let o = Spi::get_one::<pg_sys::Oid>(
                "SELECT relowner FROM pg_catalog.pg_class WHERE oid = 'loro.journal'::regclass",
            )
            .ok()
            .flatten()
            .or_fail(Code::Internal, "loro.journal is missing");
            c.set(Some(o));
            o
        })
    });
    with_user(owner, false, f)
}

/// Run `f` with `role` as the current user. PostgreSQL restores the previous user id and
/// security context itself if `f` errors (transaction or subtransaction abort).
/// `restricted` adds SECURITY_RESTRICTED_OPERATION, as autovacuum and REINDEX do when they
/// run a table owner's code: inside, the code cannot SET ROLE back to the caller.
#[allow(unsafe_code)]
pub fn with_user<R>(role: pg_sys::Oid, restricted: bool, f: impl FnOnce() -> R) -> R {
    let mut uid = pg_sys::Oid::INVALID;
    let mut ctx: i32 = 0;
    let mut flags = pg_sys::SECURITY_LOCAL_USERID_CHANGE as i32;
    if restricted {
        flags |= pg_sys::SECURITY_RESTRICTED_OPERATION as i32;
    }
    // SAFETY: plain FFI calls on backend-local state, used exactly as PostgreSQL's own RI
    // triggers and autovacuum do; `role` is a role oid read from the catalogs by the caller.
    unsafe {
        pg_sys::GetUserIdAndSecContext(&mut uid, &mut ctx);
        pg_sys::SetUserIdAndSecContext(role, ctx | flags);
    }
    let r = f();
    // SAFETY: restores the values read above.
    unsafe { pg_sys::SetUserIdAndSecContext(uid, ctx) };
    r
}

/// Maintenance step for one binding, run as the table's owner in a security-restricted
/// context: loro.maintain is run by a superuser (or the worker), and the UPDATE fires the
/// owner's own triggers and index expressions, which must not run with superuser rights.
/// `stmt` takes $1 bigint, $2 bigint, $3 interval. Returns the number of rows updated.
#[pg_extern]
fn loro_exec_as_owner(
    relation: pg_sys::Oid,
    stmt: &str,
    a: i64,
    b: i64,
    c: pgrx::datum::Interval,
) -> i64 {
    let owner = Spi::get_one_with_args::<pg_sys::Oid>(
        "SELECT relowner FROM pg_catalog.pg_class WHERE oid = $1",
        &[relation.into()],
    )
    .ok()
    .flatten()
    .or_fail(Code::State, "bound relation no longer exists");
    with_user(owner, true, || {
        Spi::connect_mut(|client| {
            client
                .update(stmt, None, &[a.into(), b.into(), c.into()])
                .map(|t| t.len() as i64)
        })
        .or_fail(Code::Internal, "maintenance statement failed")
    })
}

/// One journal row to insert.
pub struct Entry<'a> {
    pub doc_id: [u8; 16],
    pub relation: Option<pg_sys::Oid>,
    pub kind: &'a str,
    pub update: &'a [u8],
    pub from_version: &'a [u8],
    pub to_version: &'a [u8],
    /// Committing identity; NULL means session_user.
    pub actor: Option<String>,
    pub writers: Vec<String>,
    pub paths: Vec<String>,
    pub notify: bool,
}

pub fn insert(e: Entry) -> i64 {
    let Entry {
        doc_id,
        relation,
        kind,
        update,
        from_version,
        to_version,
        actor,
        writers,
        paths,
        notify,
    } = e;
    let seq: i64 = as_owner(|| Spi::get_one_with_args::<i64>(
        "INSERT INTO loro.journal(doc_id, relation, kind, update, from_version, to_version, actor, writers, paths)
         VALUES ($1, $2::oid::regclass, $3, $4, $5, $6, coalesce($7, session_user::text), $8, $9) RETURNING seq",
        &[
            Uuid::from_bytes(doc_id).into(),
            relation.map(|o| o.to_u32() as i64).into(),
            kind.into(),
            update.into(),
            from_version.into(),
            to_version.into(),
            actor.into(),
            writers.into(),
            paths.into(),
        ],
    ))
    .or_fail(Code::Internal, "journal insert failed")
    .or_fail(Code::Internal, "journal insert returned nothing");
    add(M::JournalRows, 1);
    if notify {
        // Delivered by PostgreSQL only if the transaction commits.
        Spi::run_with_args(
            "SELECT pg_notify('loro', json_build_object('doc_id', $1::uuid, 'seq', $2::bigint, 'kind', $3::text)::text)",
            &[Uuid::from_bytes(doc_id).into(), seq.into(), kind.into()],
        )
        .or_fail(Code::Internal, "notify failed");
        add(M::Notifications, 1);
    }
    seq
}

pub fn mark_folded(doc_id: [u8; 16], version: &loro::VersionVector) {
    // Never acknowledge by sequence range. A lower sequence may have committed
    // since fold_into took its snapshot. Keep pending dependencies until applied.
    let ids: Vec<i64> = Spi::connect(|c| {
        c.select(
            "SELECT seq,to_version FROM loro.journal WHERE doc_id=$1 AND kind='append'",
            None,
            &[Uuid::from_bytes(doc_id).into()],
        )
        .map(|rows| {
            rows.filter_map(|row| {
                let bytes = row.get::<Vec<u8>>(2).ok()??;
                crate::history::covers(version, &crate::doc::decode_vv(&bytes))
                    .then(|| row.get::<i64>(1).ok().flatten())
                    .flatten()
            })
            .collect()
        })
    })
    .or_fail(Code::Internal, "cannot check folded versions");
    as_owner(|| {
        Spi::run_with_args(
            "UPDATE loro.journal SET kind = 'folded' WHERE doc_id = $1 AND kind = 'append' AND seq = ANY($2)",
            &[Uuid::from_bytes(doc_id).into(), ids.into()],
        )
    })
    .or_fail(Code::Internal, "cannot mark folded updates");
}

/// Import unfolded appends for this document; returns how many were applied.
pub fn fold_into(d: &mut Doc) -> usize {
    let t = Timer::start();
    let id = Uuid::from_bytes(d.env.doc_id);
    let rows: Vec<(i64, Vec<u8>)> = Spi::connect(|c| {
        c.select(
            "SELECT seq, update FROM loro.journal
             WHERE doc_id = $1 AND kind = 'append' ORDER BY seq",
            None,
            &[id.into()],
        )
        .map(|tab| {
            tab.map(|r| {
                (
                    r.get::<i64>(1).ok().flatten().unwrap_or(0),
                    r.get::<Vec<u8>>(2).ok().flatten().unwrap_or_default(),
                )
            })
            .collect()
        })
    })
    .or_fail(Code::Internal, "journal read failed");
    let n = rows.len();
    if n == 0 {
        return 0;
    }
    let blobs: Vec<Vec<u8>> = rows.iter().map(|(_, u)| u.clone()).collect();
    d.doc
        .import_batch(&blobs)
        .or_fail(Code::Corrupt, "cannot fold journal updates");
    d.env.folded_seq = crate::decision::next_checkpoint(d.env.folded_seq, rows[n - 1].0)
        .or_fail(Code::Limit, "checkpoint overflow");
    add(M::FoldedUpdates, n as u64);
    t.done(Phase::Fold, blobs.iter().map(Vec::len).sum());
    n
}

/// Ordinary appends are compatible with one another and with folding. Only
/// advancing a shallow root needs exclusion. Hash collisions only cause retries.
fn history_lock(id: Uuid, exclusive: bool) -> bool {
    let sql = if exclusive {
        "SELECT pg_catalog.pg_try_advisory_xact_lock(pg_catalog.hashtextextended($1::uuid::text, 1346849874))"
    } else {
        "SELECT pg_catalog.pg_try_advisory_xact_lock_shared(pg_catalog.hashtextextended($1::uuid::text, 1346849874))"
    };
    Spi::get_one_with_args::<bool>(sql, &[id.into()])
        .ok()
        .flatten()
        == Some(true)
}

pub fn guard_compaction(doc_id: [u8; 16]) {
    let id = Uuid::from_bytes(doc_id);
    let exclusive = history_lock(id, true);
    let pending = Spi::get_one_with_args::<bool>(
        "SELECT EXISTS(SELECT FROM loro.journal WHERE doc_id=$1 AND kind='append')",
        &[id.into()],
    )
    .ok()
    .flatten();
    if !crate::decision::can_compact(exclusive, pending) {
        crate::error::fail(
            Code::State,
            "fold outstanding journal appends before compacting",
        );
    }
}

/// Journal-mode write: record an update without rewriting the row.
///
/// Authorization: the caller must be able to lock the target row `FOR KEY SHARE`
/// in `relation`, i.e. hold UPDATE privilege and pass the table's UPDATE RLS policies.
#[pg_extern(volatile)]
fn loro_append(
    relation: pg_sys::Oid,
    doc_id: Uuid,
    update: &[u8],
    actor: default!(Option<&str>, "NULL"),
) -> i64 {
    limit(update.len(), guc::max_update_bytes(), "update");
    let m = loro::LoroDoc::decode_import_blob_meta(update, true)
        .or_fail(Code::Corrupt, "invalid Loro blob");
    if !matches!(m.mode, loro::EncodedBlobMode::Updates) {
        crate::error::fail(Code::Invalid, "append takes Loro updates, not snapshots");
    }
    if !history_lock(doc_id, false) {
        crate::error::fail(
            Code::State,
            "document is being compacted; retry after synchronization",
        );
    }
    let (col,allowed,max_bytes)=Spi::get_three_with_args::<String,Vec<String>,i32>(
        "SELECT doc_column::text, allowed_roots, max_document_bytes FROM loro.bindings WHERE relation = $1::oid::regclass AND mode = 'journal' LIMIT 1",
        &[(relation.to_u32() as i64).into()],
    ).or_fail(Code::State,"cannot load journal binding");
    let col = pgrx::spi::quote_identifier(
        col.or_fail(Code::State, "relation has no journal-mode pg_loro binding"),
    );
    let table = Spi::get_one_with_args::<String>(
        "SELECT $1::oid::regclass::text",
        &[(relation.to_u32() as i64).into()],
    )
    .ok()
    .flatten()
    .or_fail(Code::Internal, "relation name");
    let denied = "no such document visible for update in that relation";
    let restricted = allowed.is_some() || max_bytes.is_some();
    let lock = if restricted {
        "NO KEY UPDATE"
    } else {
        "KEY SHARE"
    };
    // Keep the unrestricted hot path a TOAST prefix read. On a shallow
    // document, test import before accepting an update based on trimmed history.
    let (found,raw)=Spi::get_two_with_args::<bool,Vec<u8>>(
        &format!("SELECT true,CASE WHEN $2 OR (get_byte(substring({col} FROM 1 FOR 6),5) & 1)=1 THEN {col} END FROM {table} WHERE loro.doc_id({col})=$1 FOR {lock}"),
        &[doc_id.into(),restricted.into()]
    ).or_fail(Code::Forbidden,denied);
    if found != Some(true) {
        crate::error::fail(Code::Forbidden, denied);
    }
    if let Some(raw) = raw {
        let mut d = Doc::open(&raw);
        fold_into(&mut d);
        let from = d.version();
        d.doc.import(update).or_fail(
            Code::State,
            "cannot append at this history root; synchronize first",
        );
        crate::bind::check_roots(&d, &from, &allowed.unwrap_or_default());
        let saved = d.save();
        if let Some(max) = max_bytes {
            limit(saved.len(), max as usize, "journal document");
        }
    }
    let actor = actor.map(str::to_string).or_else(actor_setting);
    insert(Entry {
        doc_id: *doc_id.as_bytes(),
        relation: Some(relation),
        kind: "append",
        update,
        from_version: &crate::doc::encode_vv(&m.partial_start_vv),
        to_version: &crate::doc::encode_vv(&m.partial_end_vv),
        actor,
        writers: vec![],
        paths: vec![],
        notify: true,
    })
}

/// Current state including unfolded appends (read path for journal mode).
#[pg_extern(stable)]
fn loro_current(doc: &[u8]) -> Vec<u8> {
    let mut d = Doc::open(doc);
    if fold_into(&mut d) == 0 {
        return doc.to_vec();
    }
    d.save()
}

/// Fold appends into the checkpoint: `UPDATE t SET doc = loro.fold(doc) WHERE ...`.
#[pg_extern(volatile)]
fn loro_fold(doc: &[u8]) -> Vec<u8> {
    loro_current(doc)
}

#[pg_extern(stable)]
fn loro_current_jsonb(doc: &[u8]) -> RawJsonb {
    let mut d = Doc::open(doc);
    fold_into(&mut d);
    d.projection()
}
