use mongodb::{Client, Collection};
use std::{future::Future, io, pin::Pin, task::Context, task::Poll};
use tokio::{runtime::Handle, sync::OnceCell};
use winston_transport::{TransportError, TransportResult};

pub(crate) enum Source {
    Uri {
        uri: String,
        opened: OnceCell<Client>,
    },
}

/// One client, opened on first use and shared by a transport and its handles.
pub(crate) struct Connection {
    pub source: Source,
    pub database: String,
    pub collection: String,
    /// The runtime the transport was built in, if any.
    pub runtime: Option<Handle>,
}

impl Connection {
    /// A failed attempt is not remembered, so the next call tries again.
    pub async fn collection<T: Send + Sync>(&self) -> TransportResult<Collection<T>> {
        let client = match &self.source {
            Source::Uri { uri, opened } => {
                opened
                    .get_or_try_init(|| async {
                        Client::with_uri_str(uri)
                            .await
                            .map_err(TransportError::other)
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
