use mongodb::{options::ClientOptions, Client, Collection};
use std::{future::Future, io, pin::Pin, task::Context, task::Poll, time::Duration};
use tokio::{runtime::Handle, sync::OnceCell, time::timeout};
use winston_transport::{TransportError, TransportResult};

/// How long the driver looks for a usable server, unless the connection string
/// says. Shorter than the default write timeout, so that a write to an
/// unreachable server fails with the driver's reason.
const SERVER_SELECTION_TIMEOUT: Duration = Duration::from_secs(5);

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
                        let mut options = ClientOptions::parse(uri)
                            .await
                            .map_err(TransportError::other)?;
                        options
                            .server_selection_timeout
                            .get_or_insert(SERVER_SELECTION_TIMEOUT);
                        Client::with_options(options).map_err(TransportError::other)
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
