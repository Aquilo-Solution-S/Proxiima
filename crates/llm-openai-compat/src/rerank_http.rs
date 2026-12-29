use async_trait::async_trait;
use proxiima_core::embedding::LlmError;
use proxiima_core::{RerankClient, RerankError, RerankScores};
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

use crate::openai_compat::{RESPONSE_ENVELOPE_BYTES, read_body};
use crate::{Lane, OpenAiCompatConfig};

/// Bytes of one result beside the text some servers repeat in it.
const BYTES_PER_RESULT: usize = 256;

/// The second ranking of a recall, asked of a server that has
/// `POST {base_url}/rerank` in the form of Jina, Cohere, vLLM and llama.cpp:
/// `{model, query, documents}`, answered by
/// `{results: [{index, relevance_score}]}` in any order. Redirects are refused.
#[derive(Debug, Clone)]
pub struct RerankHttpClient {
    config: OpenAiCompatConfig,
    client: reqwest::Client,
    endpoint: reqwest::Url,
    model: String,
}

impl RerankHttpClient {
    /// # Errors
    /// `LlmError::Internal` where `model` is blank or `config` is refused, as
    /// [`crate::OpenAiCompatEmbeddingClient::new`] refuses it.
    pub fn new(model: impl Into<String>, config: OpenAiCompatConfig) -> Result<Self, LlmError> {
        let model = model.into();
        if model.trim().is_empty() {
            return Err(LlmError::Internal("rerank model must not be blank".into()));
        }
        let (endpoint, client) = config.connect(Lane::Rerank)?;
        Ok(Self {
            config,
            client,
            endpoint,
            model,
        })
    }
}

#[derive(Serialize)]
struct RerankRequest<'a> {
    model: &'a str,
    query: &'a str,
    documents: &'a [String],
}

/// `_other` is there for `flatten`: with it an answer has to be an object, where
/// serde would take an array of the values as well.
#[derive(Deserialize)]
struct RerankResponse {
    results: Vec<RerankResult>,
    #[serde(flatten)]
    _other: IgnoredAny,
}

/// As [`RerankResponse`], an object.
#[derive(Deserialize)]
struct RerankResult {
    index: usize,
    relevance_score: f64,
    #[serde(flatten)]
    _other: IgnoredAny,
}

#[async_trait]
impl RerankClient for RerankHttpClient {
    async fn rerank(&self, question: &str, texts: &[String]) -> Result<RerankScores, RerankError> {
        let request = RerankRequest {
            model: &self.model,
            query: question,
            documents: texts,
        };
        let mut request = self.client.post(self.endpoint.clone()).json(&request);
        if let Some(token) = &self.config.bearer_token {
            request = request.bearer_auth(token);
        }
        let sent = request.send().await;
        let mut response = sent.map_err(|_| RerankError::Unreachable)?;
        // The body of a refusal may repeat the texts, so it is not read.
        if !response.status().is_success() {
            return Err(RerankError::Refused(response.status().as_u16()));
        }
        // A byte of a repeated text is escaped as `\u0000` at the longest.
        let repeated: usize = texts.iter().map(|text| 6 * text.len()).sum();
        let limit = RESPONSE_ENVELOPE_BYTES + texts.len() * BYTES_PER_RESULT + repeated;
        let body = read_body(&mut response, limit).await;
        let body = body.map_err(|_| RerankError::Unusable)?;
        let answer = serde_json::from_slice::<RerankResponse>(&body);
        let results = answer.map_err(|_| RerankError::Unusable)?.results;
        let scores = results
            .iter()
            .map(|text| (text.index, text.relevance_score));
        RerankScores::of(texts.len(), scores)
    }
}

#[cfg(test)]
#[path = "rerank_http_tests.rs"]
mod tests;
