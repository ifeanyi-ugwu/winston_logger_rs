//! Proxying: moving log entries from one transport to another.
//!
//! Built on the handles a transport hands out: `query_handle` from
//! [`Queryable`](crate::Queryable) (non-destructive read), `ingest_handle` from
//! [`Ingestible`](crate::Ingestible) (write), and the transport-specific
//! *destructive* reads
//! ([`FileRotateHandle::rotate_and_drain`](https://docs.rs/winston_file/latest/winston_file/struct.FileRotateHandle.html#method.rotate_and_drain),
//! [`MongoDBQueryHandle::query_consuming`](https://docs.rs/winston_mongodb/latest/winston_mongodb/struct.MongoDBQueryHandle.html#method.query_consuming)).
//!
//! # The delivery model
//!
//! Moving data across a process boundary that might crash, you get to pick:
//!
//! - **at-most-once** — delete from the source *before* the target confirms.
//!   Crash in between ⇒ lost. Never the default here.
//! - **at-least-once** — target confirms, *then* delete from the source.
//!   Crash in between ⇒ the next run re-ships ⇒ duplicate at the target.
//!   **This is what these primitives give you.**
//! - **exactly-once** = at-least-once **+ an idempotent target** (one that
//!   dedups on a stable key). The target absorbs the re-ship, so it converges
//!   with no net duplicates.
//!
//! There is no fourth option without distributed-transaction machinery these
//! helpers can't provide. So: the building blocks are at-least-once
//! (they never lose data); "exactly-once" means layering idempotency on top.
//!
//! # The pieces
//!
//! **Sources** (where unshipped data lives across a crash):
//!
//! | source | destructive read | crash-recoverable? |
//! |---|---|---|
//! | `DailyRotateFile` | rotated files via `rotation_handle().list_rotated_files()` | ✅ rotated files have predictable names; re-discovered every pass |
//! | `MongoDBTransport` | `consume_handle().query_consuming(opts)` → `(source, token)` | ✅ docs stay in the collection until `token.delete_consumed(receipt)` |
//! | `FileTransport` | `rotate_handle().rotate_and_drain()` → `FileDrain` | ⚠️ a crash after the rename orphans the `*.drain-*` file — recover with `rotate_handle().list_pending_drains()` at startup |
//! | `HttpTransport`, stdout/stderr | — | n/a (no local store to read from) |
//!
//! **Targets** (the write side):
//!
//! | target | `ingest_handle` | idempotent variant |
//! |---|---|---|
//! | `MongoDBTransport` | plain `insert_many`, auto `_id` | `idempotent_ingest_handle()` — keys on [`content_id`] as `_id`; re-ship = no-op |
//! | `HttpTransport` | POST; each entry carries `_id = content_id` unless its meta already has an `_id` | only if the *endpoint* dedups on `_id` |
//! | `FileTransport`, `DailyRotateFile` | append a line | **not idempotent** — appending the same line twice gives two lines, and a flat file has no key-based upsert |
//! | stdout/stderr | — | n/a |
//!
//! **Glue:**
//!
//! - [`pipe_to_ingest`] — drain one source into one target, batched. Returns
//!   a [`DrainReceipt`] on full success; that receipt is what authorizes the
//!   source-side delete (`MongoDBConsumeToken::delete_consumed` *requires* it,
//!   so "delete before the ship completed" is a type error).
//! - [`fan_out_to_ingests`] — broadcast one source to N targets in parallel.
//!   `FanOutStats::into_drain_receipt()` yields `Some` only if every target
//!   took the whole payload (don't delete the source otherwise).
//! - [`ship_rotated_files`](https://docs.rs/winston_daily_rotate_file/latest/winston_daily_rotate_file/archive/fn.ship_rotated_files.html)
//!   — the DailyRotate workflow: list rotated files (decompressing `.gz`),
//!   drain each into a target, delete on success. Owns the delete internally
//!   so it's safe by construction.
//! - [`content_id`] — the dedup key: a recursively-key-sorted sha256 of the
//!   entry, stable across re-reads.
//!
//! # The rules
//!
//! 1. **Delete the source only after a [`DrainReceipt`].** The type system
//!    enforces this for `delete_consumed`, and `ship_rotated_files` deletes a
//!    file only after shipping it succeeds. Nothing enforces it for a file you
//!    delete yourself, from a `FileDrain` or `list_rotated_files`.
//! 2. **One proxy per source.** Two processes draining the same collection or
//!    file both ship overlapping sets ⇒ duplicates (absorbed only by an
//!    idempotent target).
//! 3. **No overlapping ship passes.** `ship_rotated_files` reserves each file,
//!    so passes through handles of one transport never ship the same file at
//!    once. A pass you write over `list_rotated_files`, `list_pending_drains`
//!    or a MongoDB query has no such guard: if pass N+1 starts before pass N
//!    has deleted its data, both ship it. Serialize those passes (a
//!    process-local mutex, or a single scheduler).
//! 4. **Flat-file targets are not idempotent.** Re-ship after a crash
//!    re-appends. For exactly-once, the target must be a keyed store —
//!    `idempotent_ingest_handle` MongoDB, or a dedup-aware HTTP endpoint.
//! 5. **Recover orphaned drains.** If you use `FileRotateHandle::rotate_and_drain`,
//!    call `list_pending_drains()` at startup and re-ship anything left over.
//!
//! # The exactly-once-ish recipe
//!
//! `DailyRotateFile` (source) → `MongoDBTransport::idempotent_ingest_handle`
//! (target), keyed on `content_id`:
//!
//! 1. DailyRotate writes `logform::json()` lines (canonical — sorted keys),
//!    rotating by date or size. Add `logform::timestamp()` ahead of `json()`:
//!    entries with equal level, message and meta share a `content_id` and are
//!    stored once. The timestamp has millisecond precision, and equal entries
//!    within one millisecond still collapse; [`content_id`] says how to keep
//!    them apart.
//! 2. Periodically: for each rotated file, drain it via [`pipe_to_ingest`]
//!    (it's `ship_rotated_files`' loop) into the idempotent Mongo handle;
//!    delete the file once the `DrainReceipt` is in hand.
//! 3. Crash anywhere ⇒ the rotated file survives ⇒ the next pass re-ships ⇒
//!    the docs that made it are skipped as duplicate `_id`s, the rest are
//!    inserted ⇒ converges. No loss, no net duplicates — given rules 2 and 3
//!    above, and provided `max_files` does not delete a file before it ships.
//!    A file with an entry MongoDB can never store, such as one nested deeper
//!    than 100 levels, fails on every pass and stays on disk.

use std::fmt;

use futures::future::join_all;
use logform::LogInfo;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{DynIngestHandle, DynQuerySource, TransportError, TransportResult};

/// A stable content-derived identifier for a log entry — the dedup key that
/// turns at-least-once delivery into effectively exactly-once *for an
/// idempotent target* (one that upserts on this key).
///
/// It's `sha256` of a *canonical* JSON serialization of the entry: its level,
/// message and meta, with **all keys sorted recursively**. Meta named `level`
/// or `message` counts separately and never replaces the entry's own fields.
///
/// The recursive sort means the id doesn't depend on `HashMap` iteration order,
/// `serde_json`'s `Map` backing, or which order a formatter happened to write
/// the meta fields — re-reading a persisted entry (e.g. a JSON line from a
/// rotated file) and hashing it again yields the same id, which is exactly what
/// a re-ship after a crash needs.
///
/// Flat formats such as `logform::json()` omit meta named `level` or
/// `message`. An entry carrying it gets a different id in memory than when read
/// back from such a file, so a target can end up holding both. Reading the same
/// line again yields the same id.
///
/// Returned as a 64-char lowercase hex string, suitable as a MongoDB `_id` or
/// an HTTP idempotency key.
///
/// Caveat: two log calls that produce byte-identical `(level, message, meta)`
/// get the *same* id and will be deduped to one. For logs that's almost
/// always desirable; if you have genuinely-distinct events that must not
/// collide, add a disambiguator to `meta` (a sequence number, a UUID) before
/// they're persisted.
pub fn content_id(info: &LogInfo) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("level".to_string(), Value::String(info.level.clone()));
    obj.insert("message".to_string(), Value::String(info.message.clone()));
    for (k, v) in info.extra_meta() {
        obj.insert(k.to_string(), v.clone());
    }
    // A target may store metadata named like a field under another name, so it
    // counts toward the id. An array never equals the plain object form, so no
    // key a caller chooses can collide with it.
    let shadowed: serde_json::Map<String, Value> = ["level", "message"]
        .into_iter()
        .filter_map(|name| Some((name.to_string(), info.meta.get(name)?.clone())))
        .collect();
    let mut hashed = Value::Object(obj);
    if !shadowed.is_empty() {
        hashed = Value::Array(vec![hashed, Value::Object(shadowed)]);
    }
    let canonical = canonicalize(&hashed);
    // `serde_json::to_string` on a value we built in sorted order preserves
    // that order regardless of the `Map` backing.
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    hex::encode(digest)
}

/// Recursively rebuild a JSON value with every object's keys sorted.
fn canonicalize(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let mut out = serde_json::Map::new();
            for (k, val) in entries {
                out.insert(k.clone(), canonicalize(val));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize).collect()),
        other => other.clone(),
    }
}

/// Proof that a drain completed — every entry the source produced was handed
/// to (and acknowledged by) the target.
///
/// Returned by [`pipe_to_ingest`] only on full success, and by
/// [`FanOutStats::into_drain_receipt`] only when every fan-out target
/// succeeded. No other code can construct one. A source-side operation that
/// *deletes* the shipped data — most notably
/// [`MongoDBConsumeToken::delete_consumed`](https://docs.rs/winston_mongodb/latest/winston_mongodb/struct.MongoDBConsumeToken.html#method.delete_consumed)
/// — takes one as a parameter, which makes deleting the source before the ship
/// completed a type error.
///
/// Non-`Clone`, consumed when passed to a commit op — one drain, one receipt,
/// one commit. Pass the receipt from the drain that shipped *this* source's
/// data; the type system can't verify that linkage, so don't mix receipts
/// from different drains.
///
/// ```compile_fail,E0451
/// let forged = winston_transport::DrainReceipt { entries_shipped: 3 };
/// ```
#[derive(Debug)]
#[must_use = "a receipt authorizes deleting the source; drop it explicitly to keep the source"]
pub struct DrainReceipt {
    entries_shipped: usize,
}

impl DrainReceipt {
    /// How many entries the drain shipped.
    pub fn entries_shipped(&self) -> usize {
        self.entries_shipped
    }
}

/// Drain `source` into `target` in batches of `batch_size`.
///
/// Returns a [`DrainReceipt`] on full success — pass it to a source-side
/// commit op (e.g. `MongoDBConsumeToken::delete_consumed`) to authorize
/// deleting the just-shipped data.
///
/// On error, the entries already shipped stay shipped — there's no rollback,
/// and **no receipt is returned**, so the source-side delete can't happen.
/// The contract is at-least-once: on failure, leave the source intact and
/// let the next run re-ship; the target must tolerate duplicates (be
/// idempotent — dedup on a stable key) or you accept them.
///
/// # Example
///
/// ```
/// # use winston_transport::{proxy::pipe_to_ingest, DynIngestHandle, DynQuerySource};
/// # async fn ex(
/// #     source: Box<dyn DynQuerySource>,
/// #     target: &dyn DynIngestHandle,
/// # ) {
/// let receipt = pipe_to_ingest(
///     source,
///     target,
///     /*batch_size*/ 100,
/// ).await.expect("ship failed");
/// println!("shipped {} entries", receipt.entries_shipped());
/// // ...now `token.delete_consumed(receipt)` is allowed.
/// # }
/// ```
pub async fn pipe_to_ingest(
    mut source: Box<dyn DynQuerySource>,
    target: &dyn DynIngestHandle,
    batch_size: usize,
) -> TransportResult<DrainReceipt> {
    let cap = batch_size.max(1);
    let mut total = 0usize;
    let mut batch: Vec<LogInfo> = Vec::with_capacity(cap);

    while let Some(entry) = source.next_dyn().await? {
        batch.push(entry);
        if batch.len() >= cap {
            let n = batch.len();
            target.ingest(std::mem::take(&mut batch)).await?;
            total += n;
        }
    }
    if !batch.is_empty() {
        let n = batch.len();
        target.ingest(batch).await?;
        total += n;
    }
    Ok(DrainReceipt {
        entries_shipped: total,
    })
}

/// Drain `source` into every target in `targets`, in parallel batches.
///
/// Each batch of up to `batch_size` entries is cloned across all targets and
/// shipped concurrently via `join_all`. The next batch is read only after
/// every target has finished the current one, so at most one batch is in
/// flight, held in memory once per target and once more for the original. The
/// function returns when the source is exhausted.
///
/// Independent per-target accounting via [`FanOutStats`]: a failing target
/// records the failure and its last error, and the function keeps going — the
/// remaining targets still receive the rest of the source. This is the
/// "best-effort broadcast" semantic: every target gets as many entries as it
/// can. Delete the source only when
/// [`into_drain_receipt`](FanOutStats::into_drain_receipt) yields a receipt.
///
/// A source that fails ends the fan-out with a [`FanOutError`], which carries
/// the accounting of the batches already sent. Entries read since the last full
/// batch are not sent. `?` converts it to a
/// [`TransportError`] and drops the accounting.
///
/// Empty target list short-circuits with `Ok(FanOutStats::default())` —
/// nothing to do.
///
/// # Example
///
/// ```
/// # use winston_transport::{proxy::fan_out_to_ingests, DynIngestHandle, DynQuerySource};
/// # async fn ex(
/// #     source: Box<dyn DynQuerySource>,
/// #     http_ingest: Box<dyn DynIngestHandle>,
/// #     mongo_ingest: Box<dyn DynIngestHandle>,
/// #     archive_file_ingest: Box<dyn DynIngestHandle>,
/// #     path: &std::path::Path,
/// # ) -> Result<(), Box<dyn std::error::Error>> {
/// let stats = fan_out_to_ingests(
///     source,
///     &[&*http_ingest, &*mongo_ingest, &*archive_file_ingest],
///     /*batch_size*/ 100,
/// ).await?;
/// for err in stats.per_target_last_error().iter().flatten() {
///     eprintln!("a target fell behind: {err}");
/// }
/// // Only delete the source if every target took the full payload.
/// if stats.into_drain_receipt().is_some() {
///     std::fs::remove_file(path)?;
/// }
/// # Ok(())
/// # }
/// ```
pub async fn fan_out_to_ingests(
    mut source: Box<dyn DynQuerySource>,
    targets: &[&dyn DynIngestHandle],
    batch_size: usize,
) -> Result<FanOutStats, FanOutError> {
    if targets.is_empty() {
        return Ok(FanOutStats::default());
    }

    let mut stats = FanOutStats {
        per_target_shipped: vec![0; targets.len()],
        per_target_failed: vec![0; targets.len()],
        per_target_last_error: vec![None; targets.len()],
        source_exhausted: false,
    };
    let cap = batch_size.max(1);
    let mut batch: Vec<LogInfo> = Vec::with_capacity(cap);

    loop {
        match source.next_dyn().await {
            Ok(Some(entry)) => batch.push(entry),
            Ok(None) => break,
            Err(source) => return Err(FanOutError { source, stats }),
        }
        if batch.len() >= cap {
            send_batch_to_all(&mut batch, targets, &mut stats).await;
        }
    }
    if !batch.is_empty() {
        send_batch_to_all(&mut batch, targets, &mut stats).await;
    }
    stats.source_exhausted = true;
    Ok(stats)
}

/// Helper: send `batch` to every target concurrently, recording outcomes
/// into `stats`. Each target gets its own clone of the batch — slight
/// allocation cost in exchange for parallel writes.
async fn send_batch_to_all(
    batch: &mut Vec<LogInfo>,
    targets: &[&dyn DynIngestHandle],
    stats: &mut FanOutStats,
) {
    let chunk = std::mem::take(batch);
    let n = chunk.len();
    let mut futs = Vec::with_capacity(targets.len());
    for (i, target) in targets.iter().enumerate() {
        let chunk_for_target = chunk.clone();
        futs.push(async move { (i, target.ingest(chunk_for_target).await) });
    }
    let results = join_all(futs).await;
    for (i, result) in results {
        match result {
            Ok(()) => stats.per_target_shipped[i] += n,
            Err(err) => {
                stats.per_target_failed[i] += 1;
                stats.per_target_last_error[i] = Some(err);
            }
        }
    }
}

/// Per-target accounting for [`fan_out_to_ingests`]. Indexed by the position
/// of the target in the input slice. A target that failed N batches has
/// `per_target_failed()[i] == N`; the entries from those batches are NOT
/// counted in `per_target_shipped()[i]`, although a failed batch may have been
/// written in part. A target with zero failures received
/// `per_target_shipped()[i]` entries in total.
///
/// The counters are read-only, since a receipt is built from them:
///
/// ```compile_fail,E0616
/// # fn ex(mut stats: winston_transport::FanOutStats) {
/// stats.per_target_failed.clear();
/// # }
/// ```
///
/// ```compile_fail,E0616
/// # fn ex(mut stats: winston_transport::FanOutStats) {
/// stats.per_target_shipped.clear();
/// # }
/// ```
///
/// ```compile_fail,E0616
/// # fn ex(mut stats: winston_transport::FanOutStats) {
/// stats.per_target_last_error.clear();
/// # }
/// ```
#[derive(Debug, Default)]
pub struct FanOutStats {
    per_target_shipped: Vec<usize>,
    per_target_failed: Vec<usize>,
    per_target_last_error: Vec<Option<TransportError>>,
    /// False while the source has entries left, so counters cut short by a
    /// source error never yield a receipt.
    source_exhausted: bool,
}

impl FanOutStats {
    /// Number of entries successfully shipped to each target.
    pub fn per_target_shipped(&self) -> &[usize] {
        &self.per_target_shipped
    }

    /// Number of batches each target failed.
    pub fn per_target_failed(&self) -> &[usize] {
        &self.per_target_failed
    }

    /// The error of each target's most recent failed batch, `None` for a target
    /// that failed none.
    pub fn per_target_last_error(&self) -> &[Option<TransportError>] {
        &self.per_target_last_error
    }

    /// `true` iff there was at least one target and none of them failed any
    /// batch. The stats inside a [`FanOutError`] can be clean although the
    /// source was not read to its end.
    pub fn all_targets_clean(&self) -> bool {
        !self.per_target_shipped.is_empty() && self.per_target_failed.iter().all(|&n| n == 0)
    }

    /// Consume the stats and produce a [`DrainReceipt`] *iff* every target
    /// took the full payload — i.e. the source was read to its end, there was
    /// at least one target and zero failures. `None` otherwise, which is the
    /// signal to NOT delete the source: the next run must re-ship so the
    /// lagging target catches up.
    pub fn into_drain_receipt(self) -> Option<DrainReceipt> {
        if self.source_exhausted && self.all_targets_clean() {
            Some(DrainReceipt {
                // On a fully-clean fan-out every target got the same count.
                entries_shipped: self.per_target_shipped.first().copied().unwrap_or(0),
            })
        } else {
            None
        }
    }
}

/// The source of a [`fan_out_to_ingests`] failed before it was exhausted.
#[derive(Debug)]
#[non_exhaustive]
pub struct FanOutError {
    /// Why the source failed.
    pub source: TransportError,
    /// What each target had received by then.
    pub stats: FanOutStats,
}

impl fmt::Display for FanOutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "fan-out source failed: {}", self.source)
    }
}

impl std::error::Error for FanOutError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

impl From<FanOutError> for TransportError {
    fn from(e: FanOutError) -> Self {
        e.source
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::QuerySource;
    use std::sync::{Arc, Mutex};
    use std::{future::Future, pin::Pin};

    /// Vec-backed source: yields one entry per `next` until exhausted.
    struct VecSource(std::vec::IntoIter<LogInfo>);

    impl QuerySource for VecSource {
        async fn next(&mut self) -> TransportResult<Option<LogInfo>> {
            Ok(self.0.next())
        }
    }

    /// Vec-backed ingest sink: every batch is appended to a shared store
    /// the test reads back to assert what got shipped.
    #[derive(Clone)]
    struct CaptureIngest(Arc<Mutex<Vec<LogInfo>>>);

    impl DynIngestHandle for CaptureIngest {
        fn ingest<'s>(
            &'s self,
            logs: Vec<LogInfo>,
        ) -> Pin<Box<dyn Future<Output = TransportResult<()>> + Send + 's>> {
            let store = Arc::clone(&self.0);
            Box::pin(async move {
                store.lock().unwrap().extend(logs);
                Ok(())
            })
        }
    }

    #[test]
    fn content_id_is_stable_and_order_independent() {
        // Build the "same" entry two different ways: meta keys inserted in
        // different orders, plus a nested object also in different orders.
        let a = LogInfo::new("info", "hello")
            .with_meta("b", serde_json::json!({"y": 2, "x": 1}))
            .with_meta("a", 1);
        let b = LogInfo::new("info", "hello")
            .with_meta("a", 1)
            .with_meta("b", serde_json::json!({"x": 1, "y": 2}));
        assert_eq!(content_id(&a), content_id(&b), "key order must not matter");
        assert_eq!(content_id(&a).len(), 64, "sha256 hex is 64 chars");

        // A different message → different id.
        let c = LogInfo::new("info", "goodbye");
        assert_ne!(content_id(&a), content_id(&c));
    }

    #[test]
    fn metadata_named_like_a_field_does_not_replace_it_in_the_id() {
        let first = LogInfo::new("info", "first").with_meta("message", "x");
        let second = LogInfo::new("info", "second").with_meta("message", "x");
        assert_ne!(content_id(&first), content_id(&second), "message");

        let info = LogInfo::new("info", "m").with_meta("level", "x");
        let error = LogInfo::new("error", "m").with_meta("level", "x");
        assert_ne!(content_id(&info), content_id(&error), "level");
    }

    #[test]
    fn entries_differing_only_in_metadata_named_like_a_field_have_different_ids() {
        let base = LogInfo::new("info", "m");
        for name in ["level", "message"] {
            let one = base.clone().with_meta(name, 1);
            let two = base.clone().with_meta(name, 2);
            assert_ne!(content_id(&one), content_id(&two), "{name}");
        }
        let echoed = base.clone().with_meta("level", "info");
        assert_ne!(content_id(&echoed), content_id(&base));
    }

    #[test]
    fn the_id_of_an_entry_is_fixed() {
        let entry =
            LogInfo::new("info", "hello").with_meta("a", serde_json::json!({"y": 2, "x": 1}));
        // Targets already hold entries under their ids.
        assert_eq!(
            content_id(&entry),
            "5acc45606b7bd2de4309c83d5d4b00f39fa6f9941fc597e1f663fcc0bc112580"
        );
    }

    #[test]
    fn pipe_to_ingest_drains_and_batches() {
        let entries: Vec<LogInfo> = (0..7)
            .map(|i| LogInfo::new("info", format!("entry {i}")))
            .collect();
        let source: Box<dyn DynQuerySource> = Box::new(VecSource(entries.into_iter()));

        let captured = Arc::new(Mutex::new(Vec::new()));
        let target = CaptureIngest(Arc::clone(&captured));

        let receipt = futures::executor::block_on(pipe_to_ingest(source, &target, 3))
            .expect("pipe_to_ingest");

        assert_eq!(receipt.entries_shipped(), 7);
        let got = captured.lock().unwrap();
        assert_eq!(got.len(), 7);
        assert_eq!(got[0].message, "entry 0");
        assert_eq!(got[6].message, "entry 6");
    }

    #[test]
    fn fan_out_to_ingests_broadcasts_to_all_targets() {
        let entries: Vec<LogInfo> = (0..5)
            .map(|i| LogInfo::new("info", format!("e{i}")))
            .collect();
        let source: Box<dyn DynQuerySource> = Box::new(VecSource(entries.into_iter()));

        let c1 = Arc::new(Mutex::new(Vec::new()));
        let c2 = Arc::new(Mutex::new(Vec::new()));
        let c3 = Arc::new(Mutex::new(Vec::new()));
        let t1 = CaptureIngest(Arc::clone(&c1));
        let t2 = CaptureIngest(Arc::clone(&c2));
        let t3 = CaptureIngest(Arc::clone(&c3));

        let stats = futures::executor::block_on(fan_out_to_ingests(
            source,
            &[&t1, &t2, &t3],
            /*batch_size*/ 2,
        ))
        .expect("fan_out_to_ingests");

        assert_eq!(stats.per_target_shipped(), vec![5, 5, 5]);
        assert_eq!(stats.per_target_failed(), vec![0, 0, 0]);
        assert!(stats.all_targets_clean());

        for store in [&c1, &c2, &c3] {
            let got = store.lock().unwrap();
            assert_eq!(got.len(), 5);
            assert_eq!(got[0].message, "e0");
            assert_eq!(got[4].message, "e4");
        }

        // A clean fan-out yields a receipt with the (shared) shipped count.
        let receipt = stats.into_drain_receipt().expect("clean fan-out → Some");
        assert_eq!(receipt.entries_shipped(), 5);
    }

    #[test]
    fn fan_out_to_ingests_empty_targets_short_circuits() {
        let source: Box<dyn DynQuerySource> =
            Box::new(VecSource(vec![LogInfo::new("info", "x")].into_iter()));

        let stats =
            futures::executor::block_on(fan_out_to_ingests(source, &[], /*batch_size*/ 1))
                .expect("fan_out_to_ingests");

        assert!(stats.per_target_shipped().is_empty());
        assert!(stats.per_target_failed().is_empty());
        assert!(!stats.all_targets_clean(), "no targets → not clean");
        assert!(
            stats.into_drain_receipt().is_none(),
            "no targets → no receipt (don't delete the source)"
        );
    }

    /// A failing target records the failure but doesn't abort other targets.
    struct AlwaysFails;
    impl DynIngestHandle for AlwaysFails {
        fn ingest<'s>(
            &'s self,
            _logs: Vec<LogInfo>,
        ) -> Pin<Box<dyn Future<Output = TransportResult<()>> + Send + 's>> {
            Box::pin(async { Err(TransportError::from("simulated failure")) })
        }
    }

    #[test]
    fn fan_out_isolates_target_failures() {
        let entries: Vec<LogInfo> = (0..4)
            .map(|i| LogInfo::new("info", format!("e{i}")))
            .collect();
        let source: Box<dyn DynQuerySource> = Box::new(VecSource(entries.into_iter()));

        let captured = Arc::new(Mutex::new(Vec::new()));
        let good = CaptureIngest(Arc::clone(&captured));
        let bad = AlwaysFails;

        let stats = futures::executor::block_on(fan_out_to_ingests(
            source,
            &[&good, &bad],
            /*batch_size*/ 2,
        ))
        .expect("fan_out_to_ingests");

        // Good target gets everything; bad target records two batch failures.
        assert_eq!(stats.per_target_shipped(), vec![4, 0]);
        assert_eq!(stats.per_target_failed(), vec![0, 2]);
        assert_eq!(captured.lock().unwrap().len(), 4);
        let last_errors: Vec<_> = stats
            .per_target_last_error()
            .iter()
            .map(|e| e.as_ref().map(ToString::to_string))
            .collect();
        assert_eq!(last_errors, [None, Some("simulated failure".to_owned())]);
        assert!(!stats.all_targets_clean());
        assert!(
            stats.into_drain_receipt().is_none(),
            "a failing target → no receipt (don't delete the source)"
        );
    }

    #[test]
    fn a_source_error_keeps_the_stats_and_yields_no_receipt() {
        struct BreaksAfter(usize);
        impl QuerySource for BreaksAfter {
            async fn next(&mut self) -> TransportResult<Option<LogInfo>> {
                if self.0 == 0 {
                    return Err("cursor lost".into());
                }
                self.0 -= 1;
                Ok(Some(LogInfo::new("info", "x")))
            }
        }
        let target = CaptureIngest(Arc::default());

        let err = futures::executor::block_on(fan_out_to_ingests(
            Box::new(BreaksAfter(3)),
            &[&target],
            /*batch_size*/ 2,
        ))
        .expect_err("the source fails");

        assert_eq!(err.source.to_string(), "cursor lost");
        assert_eq!(err.stats.per_target_shipped(), [2]);
        assert!(
            err.stats.into_drain_receipt().is_none(),
            "a part-read source → no receipt (don't delete the source)"
        );
    }

    //
    // These encode the at-least-once / exactly-once semantics as executable
    // specs: a pipe that fails mid-stream returns no `DrainReceipt`, and a
    // retry of the whole source re-ships the batches that already made it.
    // Whether that re-ship produces *net* duplicates depends entirely on the
    // target: a plain (append-style) target shows them; an idempotent target
    // (dedups on `content_id`) absorbs them.

    use std::collections::HashSet;

    /// Target that fails its Nth `ingest` call exactly once, then behaves
    /// forever after. When `idempotent`, it dedups stored entries on
    /// `content_id`; otherwise it appends every entry (so duplicates are
    /// visible in `plain`).
    #[derive(Clone)]
    struct FailingTarget {
        state: Arc<Mutex<FtState>>,
        idempotent: bool,
    }
    struct FtState {
        calls: usize,
        fail_on_call: usize,
        plain: Vec<LogInfo>,
        deduped: HashSet<String>,
    }
    impl FailingTarget {
        fn new(fail_on_call: usize, idempotent: bool) -> Self {
            Self {
                state: Arc::new(Mutex::new(FtState {
                    calls: 0,
                    fail_on_call,
                    plain: Vec::new(),
                    deduped: HashSet::new(),
                })),
                idempotent,
            }
        }
        fn plain_len(&self) -> usize {
            self.state.lock().unwrap().plain.len()
        }
        fn deduped_len(&self) -> usize {
            self.state.lock().unwrap().deduped.len()
        }
    }
    impl DynIngestHandle for FailingTarget {
        fn ingest<'s>(
            &'s self,
            logs: Vec<LogInfo>,
        ) -> Pin<Box<dyn Future<Output = TransportResult<()>> + Send + 's>> {
            let idempotent = self.idempotent;
            let state = Arc::clone(&self.state);
            Box::pin(async move {
                let mut st = state.lock().unwrap();
                st.calls += 1;
                if st.calls == st.fail_on_call {
                    return Err(TransportError::from("simulated mid-stream failure"));
                }
                if idempotent {
                    for e in &logs {
                        st.deduped.insert(content_id(e));
                    }
                } else {
                    st.plain.extend(logs);
                }
                Ok(())
            })
        }
    }

    fn four_entries() -> Box<dyn DynQuerySource> {
        Box::new(VecSource(
            (0..4)
                .map(|i| LogInfo::new("info", format!("e{i}")))
                .collect::<Vec<_>>()
                .into_iter(),
        ))
    }

    /// At-least-once with a plain (non-idempotent) target: the run-1 failure
    /// (on the 2nd batch) yields no receipt, run 2 re-ships the whole source,
    /// and the first batch ends up at the target twice.
    #[test]
    fn at_least_once_plain_target_shows_duplicates_on_retry() {
        let target = FailingTarget::new(/*fail_on_call*/ 2, /*idempotent*/ false);

        // Run 1: batch [e0,e1] ships (call 1), batch [e2,e3] fails (call 2).
        let r1 = futures::executor::block_on(pipe_to_ingest(
            four_entries(),
            &target,
            /*batch_size*/ 2,
        ));
        assert!(r1.is_err(), "the failing batch must surface as Err");
        assert_eq!(target.plain_len(), 2, "only the first batch made it");

        // Run 2: re-ship the whole source. Batch [e0,e1] ships AGAIN, then
        // [e2,e3]. Now e0,e1 are at the target twice.
        let r2 = futures::executor::block_on(pipe_to_ingest(four_entries(), &target, 2))
            .expect("retry should succeed (the target only fails once)");
        assert_eq!(r2.entries_shipped(), 4);
        assert_eq!(
            target.plain_len(),
            6,
            "non-idempotent target: 2 (run1) + 4 (run2) = 6, with e0/e1 duped"
        );
    }

    /// Same scenario, but the target dedups on `content_id`: the re-shipped
    /// first batch is a no-op, so the target converges to exactly the 4
    /// distinct entries — effectively exactly-once.
    #[test]
    fn at_least_once_idempotent_target_converges_on_retry() {
        let target = FailingTarget::new(/*fail_on_call*/ 2, /*idempotent*/ true);

        let r1 = futures::executor::block_on(pipe_to_ingest(four_entries(), &target, 2));
        assert!(r1.is_err());
        assert_eq!(target.deduped_len(), 2);

        let r2 = futures::executor::block_on(pipe_to_ingest(four_entries(), &target, 2))
            .expect("retry should succeed");
        assert_eq!(r2.entries_shipped(), 4);
        assert_eq!(
            target.deduped_len(),
            4,
            "idempotent target: re-ship absorbed, converges to 4 distinct"
        );
    }
}
