mod common;

use common::finishes;
use logform::{FormattedEntry, LogInfo};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use winston::{default_spawner, single_threaded_spawner, LogQuery, Logger, LoggerTransport};
use winston_transport::{
    DynQueryHandle, DynQuerySource, Medium, Queryable, Transport, TransportResult,
};

/// Queries its own logger from the worker.
struct Asking {
    logger: Arc<OnceLock<Logger>>,
    answers: mpsc::Sender<Vec<Result<usize, String>>>,
    written: Arc<Mutex<usize>>,
}

impl Transport for Asking {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
        let results = self
            .logger
            .get()
            .unwrap()
            .query_blocking(&LogQuery::new())
            .into_iter()
            .map(|r| match r.result {
                Ok(entries) => Ok(entries.len()),
                Err(error) => {
                    assert!(error.is_permanent());
                    Err(error.to_string())
                }
            })
            .collect();
        self.answers.send(results).unwrap();
        *self.written.lock().unwrap() += 1;
        Ok(())
    }
}

struct NoHistory;

impl DynQueryHandle for NoHistory {
    fn query(&self, _: &LogQuery) -> TransportResult<Box<dyn DynQuerySource>> {
        unreachable!("the query is refused before it reaches the transport")
    }
}

impl Queryable for Asking {
    fn query_handle(&self) -> Box<dyn DynQueryHandle> {
        Box::new(NoHistory)
    }
}

#[test]
fn query_blocking_from_a_worker_is_refused_and_loses_nothing() {
    for spawner in [default_spawner(), single_threaded_spawner()] {
        finishes(move || {
            let own = Arc::new(OnceLock::new());
            let (answers, answered) = mpsc::channel();
            let written = Arc::new(Mutex::new(0));
            let logger = Logger::builder().spawner(spawner).build();
            logger
                .add_transport(LoggerTransport::queryable(Asking {
                    logger: Arc::clone(&own),
                    answers,
                    written: Arc::clone(&written),
                }))
                .unwrap();
            let _ = own.set(logger.clone());
            for _ in 0..3 {
                logger.log(LogInfo::new("info", "x"));
            }
            // A closed logger has no transports left to answer for.
            logger.flush().unwrap();
            assert_eq!(*written.lock().unwrap(), 3);
            let answer = answered.recv().unwrap();
            assert_eq!(answer.len(), 1);
            let error = answer[0].as_ref().unwrap_err();
            assert!(error.contains("query_blocking"), "{error}");
        });
    }
}
