use std::{error::Error, fmt};

use mongodb::{
    bson::RawDocumentBuf,
    error::{ErrorKind, IndexedWriteError},
    Collection,
};
use winston_transport::{TransportError, TransportResult};

use crate::document::Unstorable;

/// Entries that MongoDB cannot store, whatever the number of attempts.
///
/// Wrapped in the [permanent](TransportError::permanent) error a write returns;
/// reach it with [`TransportError::downcast_ref`].
///
/// The transport stores the other entries of the batch. An
/// [ingest handle](crate::MongoDBIngestHandle) does too when the server rejects
/// an entry, but it sends none of a batch holding one that cannot be sent, such
/// as an entry over 16 MiB or nested too deeply.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RejectedEntries {
    /// How many entries the write covered.
    pub total: usize,
    /// The rejected entries, in batch order. Never empty in an error this crate
    /// returns. An ingest handle that refuses a batch before sending it lists only the
    /// entries it could not convert.
    pub rejected: Vec<RejectedEntry>,
}

/// One entry of a batch that MongoDB cannot store. It holds the position and not
/// the entry, so keep the batch if you need the content.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RejectedEntry {
    /// The entry's position in the batch.
    pub index: usize,
    /// Text for a person, not for matching on. It is this crate's reason for not
    /// sending the entry, or the server's message and code. The server's message can
    /// quote entry data, such as a duplicate key.
    pub reason: String,
}

impl fmt::Display for RejectedEntries {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} of {} entries rejected",
            self.rejected.len(),
            self.total
        )?;
        if let Some(first) = self.rejected.first() {
            write!(f, ", the first at {}: {}", first.index, first.reason)?;
        }
        Ok(())
    }
}

impl Error for RejectedEntries {}

/// Documents ready to send, beside the entries that did not become one.
pub(crate) struct Batch {
    docs: Vec<RawDocumentBuf>,
    /// The position in the batch of each of `docs`.
    positions: Vec<usize>,
    refused: RejectedEntries,
}

impl Batch {
    pub fn new(converted: impl Iterator<Item = Result<RawDocumentBuf, Unstorable>>) -> Self {
        let mut batch = Self {
            docs: Vec::new(),
            positions: Vec::new(),
            refused: RejectedEntries {
                total: 0,
                rejected: Vec::new(),
            },
        };
        for (index, doc) in converted.enumerate() {
            batch.refused.total += 1;
            match doc {
                Ok(doc) => {
                    batch.docs.push(doc);
                    batch.positions.push(index);
                }
                Err(Unstorable(reason)) => batch.refuse(index, reason),
            }
        }
        batch
    }

    fn refuse(&mut self, index: usize, reason: String) {
        self.refused.rejected.push(RejectedEntry { index, reason });
    }

    pub fn check(self) -> TransportResult<Self> {
        if self.refused.rejected.is_empty() {
            Ok(self)
        } else {
            Err(TransportError::permanent(self.refused))
        }
    }

    /// Stores every document that can be stored. One whose `_id` is taken was
    /// stored by an earlier attempt.
    pub async fn insert(mut self, collection: &Collection<RawDocumentBuf>) -> TransportResult<()> {
        if self.docs.is_empty() {
            return self.check().map(drop);
        }
        let docs = std::mem::take(&mut self.docs);
        if let Err(error) = collection.insert_many(docs).ordered(false).await {
            let ErrorKind::InsertMany(failure) = &*error.kind else {
                return Err(driver_error(error));
            };
            let failed: Vec<_> = failure
                .write_errors
                .iter()
                .flatten()
                .filter(|e| !is_stored_already(e))
                .collect();
            if failure.write_concern_error.is_some() || failed.iter().any(|e| may_clear(e.code)) {
                return Err(driver_error(error));
            }
            for e in failed {
                self.refuse(
                    self.positions[e.index],
                    format!("{} (code {})", e.message, e.code),
                );
            }
            self.refused.rejected.sort_by_key(|entry| entry.index);
        }
        self.check().map(drop)
    }
}

/// A unique index of the application's reports the same code for another entry.
/// The driver keeps no field that tells the two apart, only the server's text.
fn is_stored_already(error: &IndexedWriteError) -> bool {
    error.code == 11000 && is_about_id(&error.message)
}

/// The text reads `… index: _id_ dup key: { _id: … }`. A collation can follow
/// the index name, older servers leave the key's name out, and a clustered
/// collection has no index to name.
fn is_about_id(message: &str) -> bool {
    let Some((place, key)) = message.split_once(" dup key: ") else {
        return false;
    };
    match place.rsplit_once(" index: ") {
        Some((_, index)) => index.split(' ').next() == Some("_id_"),
        None => key.starts_with("{ _id: "),
    }
}

/// Whether a failure to write one document can pass: a state change of the
/// server, a lock or a full disk. The remaining codes are about the document.
fn may_clear(code: i32) -> bool {
    const TRANSIENT: [i32; 19] = [
        6, 7, 24, 46, 50, 64, 89, 91, 112, 189, 262, 9001, 10058, 10107, 11600, 11602, 13435,
        13436, 14031,
    ];
    TRANSIENT.contains(&code)
}

/// Permanent where a repeat would meet the same answer. An unknown server code
/// counts as transient: a needless retry costs less than a lost entry.
pub(crate) fn driver_error(error: mongodb::error::Error) -> TransportError {
    /// BadValue, FailedToParse, Unauthorized, TypeMismatch, AuthenticationFailed,
    /// InvalidBSON, InvalidNamespace, UnknownReplWriteConcern,
    /// UnsatisfiableWriteConcern, CommandNotSupportedOnView.
    const PERMANENT: [i32; 10] = [2, 9, 13, 14, 18, 22, 73, 79, 100, 166];
    let permanent = match &*error.kind {
        ErrorKind::InvalidArgument { .. }
        | ErrorKind::Authentication { .. }
        | ErrorKind::BsonSerialization(_)
        | ErrorKind::InvalidTlsConfig { .. }
        | ErrorKind::IncompatibleServer { .. }
        | ErrorKind::Shutdown => true,
        ErrorKind::Command(e) => PERMANENT.contains(&e.code),
        ErrorKind::InsertMany(e) => e
            .write_concern_error
            .as_ref()
            .is_some_and(|e| PERMANENT.contains(&e.code)),
        _ => false,
    };
    if permanent {
        TransportError::permanent(error)
    } else {
        TransportError::other(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_duplicate_is_told_by_the_index_or_the_key_the_server_names() {
        let duplicate = |rest: &str| {
            is_about_id(&format!(
                "E11000 duplicate key error collection: db.logs{rest}"
            ))
        };
        for id in [
            " index: _id_ dup key: { _id: \"a\" }",
            " index: _id_ dup key: { : \"a\" }",
            " index: _id_ collation: { locale: \"fr\" } dup key: { _id: \"a\" }",
            " dup key: { _id: \"a\" }",
        ] {
            assert!(duplicate(id), "{id}");
        }
        for other in [
            " index: request_1 dup key: { request: \"a\" }",
            " index: _id_1_request_1 dup key: { _id: \"a\", request: 1 }",
            " index: request_1 dup key: { request: \" index: _id_ dup key: { _id: \" }",
            " dup key: { request: \"a\" }",
            "",
        ] {
            assert!(!duplicate(other), "{other}");
        }
    }
}
