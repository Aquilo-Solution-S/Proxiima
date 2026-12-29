//! The host's second ranking, asked within a bounded time.

use std::sync::Arc;
use std::time::Duration;

use super::Engine;
use crate::rerank::{RerankClient, RerankError};

/// The longest a recall waits for its second ranking.
const RERANK_TIMEOUT: Duration =
    Duration::from_millis(crate::ledger!(Proxiima.Search.rerankTimeoutMs));

impl Engine {
    /// Install the host's second ranking: `core_recall` reads more than it shows
    /// and has `reranker` order it. Without one, the search's own order stands.
    #[must_use]
    pub fn with_reranker(mut self, reranker: Arc<dyn RerankClient>) -> Self {
        self.reranker = Some(reranker);
        self
    }

    /// Whether the host installed a second ranking.
    #[must_use]
    pub fn has_reranker(&self) -> bool {
        self.reranker.is_some()
    }

    /// A score for each of `texts`, in their order. `None` without a second
    /// ranking, and where it fails or takes too long, which the log says.
    pub(crate) async fn rerank(&self, question: &str, texts: &[String]) -> Option<Vec<f64>> {
        let reranker = self.reranker.as_deref().filter(|_| texts.len() > 1)?;
        let latest = tokio::time::Instant::now() + RERANK_TIMEOUT;
        // The timer can be a millisecond late, so the time itself is compared as well:
        // what is there only when it is over changes no order.
        let scores = tokio::select! {
            biased;
            () = tokio::time::sleep_until(latest) => Err(RerankError::Late),
            scores = reranker.rerank(question, texts) => scores,
        };
        let in_time = tokio::time::Instant::now() < latest;
        let scores = if in_time {
            scores
        } else {
            Err(RerankError::Late)
        };
        scores
            // The host's client is not ours: it can answer another request.
            .and_then(|scores| scores.for_texts(texts.len()))
            .inspect_err(|error| tracing::warn!(%error, "recall without its second ranking"))
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RerankScores, SpiiceRegistry, StoragePorts};

    /// Answers with its scores, or never.
    #[derive(Debug)]
    struct Fixed(Option<Vec<f64>>);

    #[async_trait::async_trait]
    impl RerankClient for Fixed {
        async fn rerank(&self, _: &str, _: &[String]) -> Result<RerankScores, RerankError> {
            match &self.0 {
                Some(scores) => RerankScores::of(scores.len(), (0..).zip(scores.clone())),
                None => std::future::pending().await,
            }
        }
    }

    /// Has its scores when the time is over.
    #[derive(Debug)]
    struct Slow;

    #[async_trait::async_trait]
    impl RerankClient for Slow {
        async fn rerank(&self, _: &str, texts: &[String]) -> Result<RerankScores, RerankError> {
            tokio::time::sleep(RERANK_TIMEOUT).await;
            RerankScores::of(texts.len(), texts.iter().map(|_| 0.5).enumerate())
        }
    }

    fn engine(client: impl RerankClient + 'static) -> Engine {
        let engine = Engine::new_or_panic_for_tests(
            SpiiceRegistry::new().freeze_or_panic_for_tests(),
            StoragePorts::rejecting_for_tests(),
        );
        engine.with_reranker(Arc::new(client))
    }

    async fn scores(client: Fixed, texts: usize) -> Option<Vec<f64>> {
        let texts = vec!["a text".to_owned(); texts];
        engine(client).rerank("a question", &texts).await
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_does_not_score_each_text_in_time_counts_for_nothing() {
        let own = vec![0.5, -3.0];
        assert_eq!(scores(Fixed(Some(own.clone())), 2).await, Some(own));
        for wrong in [vec![], vec![0.5], vec![0.5; 3]] {
            assert_eq!(scores(Fixed(Some(wrong)), 2).await, None);
        }
        let asked = tokio::time::Instant::now();
        assert_eq!(scores(Fixed(None), 2).await, None);
        assert_eq!(asked.elapsed(), RERANK_TIMEOUT);
        let texts = ["a text", "another"].map(str::to_owned);
        assert_eq!(engine(Slow).rerank("a question", &texts).await, None);
        // One text has its order.
        let asked = tokio::time::Instant::now();
        assert_eq!(scores(Fixed(None), 1).await, None);
        assert!(asked.elapsed().is_zero());
    }
}
