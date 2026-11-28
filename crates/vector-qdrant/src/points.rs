//! Point requests, on a channel of this crate's own.
//!
//! The client's own calls send a request again, on a fresh connection,
//! after an `Internal`, `Unavailable`, `Cancelled` or `Unknown` status, and
//! Qdrant may still apply the first copy after its caller saw it fail. A
//! copy applied late runs out of turn: a reservation that lands after a
//! delete it raced makes chunk ids again that the put then attaches its
//! vectors to. And the client decodes a reply of any size, so a collection
//! holding points larger than this crate writes could fill the host's
//! memory before a reply is read. So every point request goes through
//! [`Points`] instead: one request on a channel that never sends one again,
//! its reply decoded up to [`MAX_RESPONSE_BYTES`] and refused past it as
//! gRPC `OutOfRange`, its failure unavailable, and the store's retry a new
//! put attempt under ids of its own.

use std::sync::OnceLock;

use qdrant_client::QdrantError;
use qdrant_client::config::QdrantConfig;
use qdrant_client::qdrant::points_client::PointsClient;
use qdrant_client::qdrant::{
    GetPoints, GetResponse, QueryGroupsResponse, QueryPointGroups, ScrollPoints, ScrollResponse,
    UpdateBatchPoints, UpdateBatchResponse,
};
use tonic::metadata::AsciiMetadataValue;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};

use crate::QdrantConfigError;

/// The largest reply to a point request that is decoded: twice what the
/// index sizes each page to, as its sizes are estimates.
pub(crate) const MAX_RESPONSE_BYTES: usize = 8 << 20;

/// Where point requests go, reached as the client reaches Qdrant: the same
/// URL, deadlines, keep-alive and API key, with TLS from the system's roots
/// for an `https` URL.
pub(crate) struct Points {
    endpoint: Endpoint,
    api_key: Option<AsciiMetadataValue>,
    /// Connected on the first request, inside the caller's runtime; it
    /// reconnects for the next request after a failure, and never resends.
    channel: OnceLock<Channel>,
}

impl Points {
    /// The point requests of the client `config` describes.
    pub(crate) fn new(config: &QdrantConfig) -> Result<Self, QdrantConfigError> {
        let refused = || QdrantConfigError("the Qdrant client cannot be built".into());
        let endpoint = Endpoint::from_shared(config.uri.clone())
            .map_err(|_| refused())?
            .timeout(config.timeout)
            .connect_timeout(config.connect_timeout)
            .keep_alive_while_idle(config.keep_alive_while_idle);
        let endpoint = if endpoint.uri().scheme_str() == Some("https") {
            endpoint
                .tls_config(ClientTlsConfig::new().with_native_roots())
                .map_err(|_| refused())?
        } else {
            endpoint
        };
        let api_key = config
            .api_key
            .as_deref()
            .map(AsciiMetadataValue::try_from)
            .transpose()
            .map_err(|_| refused())?;
        Ok(Self {
            endpoint,
            api_key,
            channel: OnceLock::new(),
        })
    }

    /// The client of one request, its replies held to
    /// [`MAX_RESPONSE_BYTES`].
    fn client(&self) -> PointsClient<Channel> {
        let channel = self
            .channel
            .get_or_init(|| self.endpoint.connect_lazy())
            .clone();
        PointsClient::new(channel).max_decoding_message_size(MAX_RESPONSE_BYTES)
    }

    /// `message` with the API key.
    fn request<T>(&self, message: T) -> tonic::Request<T> {
        let mut request = tonic::Request::new(message);
        if let Some(api_key) = &self.api_key {
            request.metadata_mut().insert("api-key", api_key.clone());
        }
        request
    }

    /// Send `request` once and wait for Qdrant's answer.
    pub(crate) async fn update_batch(
        &self,
        request: UpdateBatchPoints,
    ) -> Result<UpdateBatchResponse, QdrantError> {
        let reply = self.client().update_batch(self.request(request)).await?;
        Ok(reply.into_inner())
    }

    pub(crate) async fn get(&self, request: GetPoints) -> Result<GetResponse, QdrantError> {
        let reply = self.client().get(self.request(request)).await?;
        Ok(reply.into_inner())
    }

    pub(crate) async fn scroll(
        &self,
        request: ScrollPoints,
    ) -> Result<ScrollResponse, QdrantError> {
        let reply = self.client().scroll(self.request(request)).await?;
        Ok(reply.into_inner())
    }

    pub(crate) async fn query_groups(
        &self,
        request: QueryPointGroups,
    ) -> Result<QueryGroupsResponse, QdrantError> {
        let reply = self.client().query_groups(self.request(request)).await?;
        Ok(reply.into_inner())
    }
}
