//! A server speaking enough of the MongoDB wire protocol to fail on cue, which a
//! real one cannot be told to do. It runs on its own threads and so serves a
//! test with or without a tokio runtime.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex, MutexGuard},
    thread,
};

use mongodb::bson::{doc, Bson, Document};

/// What happens to one `insert` in place of the normal reply.
pub enum Fault {
    /// Stores this many documents and drops the connection without an answer.
    StoreThenHangUp(usize),
    /// Never answers.
    Hang,
    /// Fails the whole command with this code.
    Command(i32),
}

#[derive(Default)]
pub struct State {
    pub docs: Vec<Document>,
    /// The key of each index asked for, refused or not.
    pub index_requests: Vec<Document>,
    pub indexes: Vec<Document>,
    pub refuse_indexes: bool,
    pub faults: VecDeque<Fault>,
    /// The write error given to a document with this message.
    pub reject: HashMap<String, i32>,
    /// Error code and text for the first insert of a document with this message.
    pub reject_once: HashMap<String, (i32, String)>,
    /// The connection each insert, find and delete arrived on.
    pub connections: Vec<usize>,
    pub delete_sizes: Vec<usize>,
    /// Words a duplicate `_id` as for a clustered collection, which has no
    /// index to name.
    pub clustered: bool,
}

impl State {
    pub fn messages(&self) -> Vec<&str> {
        let mut messages: Vec<_> = self
            .docs
            .iter()
            .map(|d| d.get_str("message").unwrap())
            .collect();
        messages.sort_unstable();
        messages
    }

    fn insert(&mut self, doc: Document) -> Result<(), (i32, String)> {
        let id = doc.get("_id").cloned();
        if self
            .docs
            .iter()
            .any(|stored| stored.get("_id") == id.as_ref())
        {
            let index = if self.clustered { "" } else { " index: _id_" };
            let text = "E11000 duplicate key error collection: db.logs";
            return Err((11000, format!("{text}{index} dup key: {{ _id: 1 }}")));
        }
        let message = doc.get_str("message").unwrap();
        if let Some(error) = self.reject_once.remove(message) {
            return Err(error);
        }
        if let Some(code) = self.reject.get(message) {
            return Err((*code, "rejected".into()));
        }
        if doc.contains_key("language") && self.indexes.iter().any(reads_language) {
            return Err((17262, "language override unsupported: rust".into()));
        }
        self.docs.push(doc);
        Ok(())
    }
}

/// A text index takes a document's `language` for its own, unless told to look
/// at another key.
fn reads_language(index: &Document) -> bool {
    let key = index.get_document("key").unwrap();
    key.values().any(|kind| kind.as_str() == Some("text"))
        && !index.contains_key("language_override")
}

pub struct FakeMongo {
    pub uri: String,
    state: Arc<Mutex<State>>,
}

impl FakeMongo {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        thread::spawn(move || {
            for (id, stream) in listener.incoming().enumerate() {
                let (stream, state) = (stream.unwrap(), Arc::clone(&shared));
                thread::spawn(move || serve(stream, id, &state));
            }
        });
        Self {
            uri: format!("mongodb://127.0.0.1:{port}/?directConnection=true"),
            state,
        }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
}

fn serve(mut stream: TcpStream, connection: usize, state: &Mutex<State>) -> io::Result<()> {
    loop {
        let (request, command) = read(&mut stream)?;
        let Some(reply) = answer(&command, connection, state) else {
            return Ok(());
        };
        write(&mut stream, request, &reply)?;
    }
}

/// `None` hangs up.
fn answer(command: &Document, connection: usize, state: &Mutex<State>) -> Option<Document> {
    let name = command.keys().next().unwrap().as_str();
    let mut state = state.lock().unwrap();
    if ["insert", "find", "delete"].contains(&name) {
        state.connections.push(connection);
    }
    Some(match name {
        "insert" => {
            let mut docs = documents(command, "documents");
            match state.faults.pop_front() {
                Some(Fault::StoreThenHangUp(stored)) => {
                    for doc in docs.drain(..stored) {
                        let _ = state.insert(doc);
                    }
                    return None;
                }
                Some(Fault::Hang) => {
                    drop(state);
                    loop {
                        thread::park();
                    }
                }
                Some(Fault::Command(code)) => {
                    return Some(doc! { "ok": 0.0, "code": code, "errmsg": "refused" });
                }
                None => {}
            }
            let ordered = command.get_bool("ordered").unwrap_or(true);
            let mut errors = Vec::new();
            let count = docs.len();
            for (index, doc) in docs.into_iter().enumerate() {
                if let Err((code, text)) = state.insert(doc) {
                    errors.push(doc! { "index": index as i32, "code": code, "errmsg": text });
                    if ordered {
                        break;
                    }
                }
            }
            let mut reply = doc! { "ok": 1.0, "n": (count - errors.len()) as i32 };
            if !errors.is_empty() {
                reply.insert("writeErrors", errors);
            }
            reply
        }
        "createIndexes" => {
            let indexes = documents(command, "indexes");
            for index in &indexes {
                let key = index.get_document("key").unwrap().clone();
                state.index_requests.push(key);
            }
            if state.refuse_indexes {
                doc! { "ok": 0.0, "code": 13, "errmsg": "not authorized to create an index" }
            } else {
                state.indexes.extend(indexes);
                doc! { "ok": 1.0 }
            }
        }
        "find" => {
            let batch = state.docs.clone();
            doc! { "ok": 1.0, "cursor": { "id": 0_i64, "ns": "db.logs", "firstBatch": batch } }
        }
        "delete" => {
            let delete = documents(command, "deletes").remove(0);
            let ids = delete
                .get_document("q")
                .unwrap()
                .get_document("_id")
                .unwrap();
            let ids = ids.get_array("$in").unwrap();
            state.delete_sizes.push(ids.len());
            let ids: HashSet<_> = ids.iter().map(Bson::to_string).collect();
            let before = state.docs.len();
            state.docs.retain(|doc| {
                !doc.get("_id")
                    .is_some_and(|id| ids.contains(&id.to_string()))
            });
            doc! { "ok": 1.0, "n": (before - state.docs.len()) as i32 }
        }
        _ => doc! {
            "ok": 1.0,
            "ismaster": true,
            "maxBsonObjectSize": 16 * 1024 * 1024,
            "maxMessageSizeBytes": 48_000_000,
            "maxWriteBatchSize": 100_000,
            "minWireVersion": 0,
            "maxWireVersion": 17,
        },
    })
}

fn documents(command: &Document, name: &str) -> Vec<Document> {
    let array = command.get_array(name).unwrap();
    array
        .iter()
        .map(|doc| doc.as_document().unwrap().clone())
        .collect()
}

const HEADER: usize = 16;
const OP_MSG: i32 = 2013;

/// The request id and the command, with its document sequences folded in.
fn read(stream: &mut TcpStream) -> io::Result<(i32, Document)> {
    let mut header = [0; HEADER];
    stream.read_exact(&mut header)?;
    let int = |at: usize| i32::from_le_bytes(header[at..at + 4].try_into().unwrap());
    assert_eq!(int(12), OP_MSG);
    let mut body = vec![0; int(0) as usize - HEADER];
    stream.read_exact(&mut body)?;

    let mut rest = &body[4..];
    let mut command = Document::new();
    let mut sequences = Vec::new();
    while let Some((kind, section)) = rest.split_first() {
        let length = i32::from_le_bytes(section[..4].try_into().unwrap()) as usize;
        let (mut section, after) = section.split_at(length);
        rest = after;
        if *kind == 0 {
            command = Document::from_reader(&mut section).unwrap();
            continue;
        }
        section = &section[4..];
        let end = section.iter().position(|byte| *byte == 0).unwrap();
        let name = String::from_utf8(section[..end].to_vec()).unwrap();
        section = &section[end + 1..];
        let mut docs = Vec::new();
        while !section.is_empty() {
            docs.push(Bson::Document(Document::from_reader(&mut section).unwrap()));
        }
        sequences.push((name, docs));
    }
    command.extend(
        sequences
            .into_iter()
            .map(|(name, docs)| (name, docs.into())),
    );
    Ok((int(4), command))
}

fn write(stream: &mut TcpStream, response_to: i32, reply: &Document) -> io::Result<()> {
    let mut body = Vec::new();
    reply.to_writer(&mut body).unwrap();
    let length = (HEADER + 5 + body.len()) as i32;
    let mut message = Vec::new();
    for int in [length, 0, response_to, OP_MSG, 0] {
        message.extend(int.to_le_bytes());
    }
    message.push(0);
    message.extend(body);
    stream.write_all(&message)
}
