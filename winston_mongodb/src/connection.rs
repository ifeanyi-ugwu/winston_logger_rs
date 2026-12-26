use mongodb::{Client, Collection};
use tokio::sync::OnceCell;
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
}
