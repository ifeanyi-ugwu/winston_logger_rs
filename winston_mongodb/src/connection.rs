use std::{
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use mongodb::{
    bson::{doc, Document},
    error::ErrorKind,
    options::{ClientOptions, IndexOptions},
    Client, Collection, IndexModel,
};
use tokio::{runtime::Handle, sync::OnceCell, time::timeout};
use winston_transport::{TransportError, TransportResult};

use crate::insert::driver_error;

/// How long the driver looks for a usable server, unless the connection string
/// says. Shorter than the default write timeout, so that a write to an
/// unreachable server fails with the driver's reason.
const SERVER_SELECTION_TIMEOUT: Duration = Duration::from_secs(5);

/// The key a text index reads a document's language from. By default it is
/// `language`, and the server refuses a document that holds anything else there.
const TEXT_LANGUAGE_KEY: &str = "winston_text_language";

pub(crate) enum Source {
    Uri {
        uri: String,
        opened: OnceCell<Client>,
    },
    Client(Client),
}

/// One client, opened on first use and shared by a transport and its handles.
pub(crate) struct Connection {
    pub source: Source,
    pub database: String,
    pub collection: String,
    pub write_timeout: Duration,
    pub expire_after: Option<Duration>,
    pub text_index: bool,
    /// The runtime the transport was built in, if any.
    pub runtime: Option<Handle>,
}

impl Connection {
    /// A failed attempt is not remembered, so the next call tries again.
    pub async fn collection<T: Send + Sync>(&self) -> TransportResult<Collection<T>> {
        let client = match &self.source {
            Source::Client(client) => client,
            Source::Uri { uri, opened } => {
                opened
                    .get_or_try_init(|| async {
                        if hides_user_info(uri) {
                            return Err(invalid());
                        }
                        let mut options = ClientOptions::parse(uri).await.map_err(unreadable)?;
                        options
                            .server_selection_timeout
                            .get_or_insert(SERVER_SELECTION_TIMEOUT);
                        Client::with_options(options).map_err(driver_error)
                    })
                    .await?
            }
        };
        Ok(client.database(&self.database).collection(&self.collection))
    }

    pub fn handle(&self) -> TransportResult<Handle> {
        self.runtime
            .clone()
            .map_or_else(Handle::try_current, Ok)
            .map_err(|_| {
                TransportError::permanent(io::Error::other(
                    "MongoDB needs a tokio runtime: build the transport inside one",
                ))
            })
    }

    /// Runs `work` inside the tokio runtime, whichever executor polls it.
    pub async fn run<T>(
        &self,
        work: impl Future<Output = TransportResult<T>> + Send,
    ) -> TransportResult<T> {
        InRuntime {
            runtime: self.handle()?,
            work: Box::pin(work),
        }
        .await
    }

    /// [`run`](Self::run), cut off at the write timeout. The driver has no
    /// socket timeout and would wait for a silent server forever.
    pub async fn run_write<T>(
        &self,
        work: impl Future<Output = TransportResult<T>> + Send,
    ) -> TransportResult<T> {
        self.run(async {
            match timeout(self.write_timeout, work).await {
                Ok(result) => result,
                Err(_) => Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("MongoDB did not answer within {:?}", self.write_timeout),
                )
                .into()),
            }
        })
        .await
    }

    /// Asks for every index, one by one so that a refused one does not hold up
    /// the others, and returns the first error.
    pub async fn ensure_indexes(&self) -> TransportResult<()> {
        self.run(async {
            let collection = self.collection::<Document>().await?;
            let mut result = Ok(());
            for index in self.indexes() {
                let created = collection.create_index(index).await;
                result = result.and(created.map(drop).map_err(driver_error));
            }
            result
        })
        .await
    }

    fn indexes(&self) -> Vec<IndexModel> {
        let index = |keys, options| IndexModel::builder().keys(keys).options(options).build();
        let expiring = IndexOptions::builder()
            .expire_after(self.expire_after)
            .build();
        let mut indexes = vec![
            index(doc! { "timestamp": 1 }, expiring),
            index(doc! { "level": 1, "timestamp": 1 }, IndexOptions::default()),
        ];
        if self.text_index {
            let text = IndexOptions::builder()
                .language_override(TEXT_LANGUAGE_KEY.to_owned())
                .build();
            indexes.push(index(doc! { "message": "text" }, text));
        }
        indexes
    }
}

/// The driver quotes the part of the connection string it stopped at. After an
/// unescaped `?` or `/` in a password, that part is the password.
fn unreadable(error: mongodb::error::Error) -> TransportError {
    match &*error.kind {
        ErrorKind::DnsResolve { .. } => TransportError::other(io::Error::other(
            "the host in the connection string could not be resolved",
        )),
        _ => invalid(),
    }
}

fn invalid() -> TransportError {
    TransportError::permanent(io::Error::new(
        io::ErrorKind::InvalidInput,
        "the connection string is not valid; reserved characters in a user name, \
         password or option must be percent-encoded",
    ))
}

/// Whether an unescaped `?` comes before the only `@`. In
/// `user:31337?a=b@host` the driver takes `user:31337` for the host and port, and
/// names them in its connection errors.
fn hides_user_info(uri: &str) -> bool {
    uri.split_once('?')
        .is_some_and(|(before, after)| !before.contains('@') && after.contains('@'))
}

struct InRuntime<F> {
    runtime: Handle,
    work: Pin<Box<F>>,
}

impl<F: Future> Future for InRuntime<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let runtime = self.runtime.clone();
        let _entered = runtime.enter();
        self.work.as_mut().poll(cx)
    }
}
