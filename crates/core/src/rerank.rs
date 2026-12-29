//! A second ranking of what a recall found, by a model that reads the question
//! and a text together.
//!
//! The search compares the question with every stored text by words and by
//! vectors, and so never reads the two side by side. A host that serves such a
//! model injects a client for it. The HTTP client is
//! `proxiima_llm_openai_compat::RerankHttpClient`.

use async_trait::async_trait;

/// Scores texts by how well each answers a question.
#[async_trait]
pub trait RerankClient: std::fmt::Debug + Send + Sync {
    /// The scores of `texts`. They compare within one call alone.
    ///
    /// A recall waits `Proxiima.Search.rerankTimeoutMs` for them. The call runs in the
    /// recall's own task, as those of every other client of a host do: it must not block
    /// its thread, and a panic in it ends the recall.
    ///
    /// # Errors
    /// Why there are none. The recall then keeps the order of its search.
    async fn rerank(&self, question: &str, texts: &[String]) -> Result<RerankScores, RerankError>;
}

/// A finite score for each text of a request, a higher one for a better answer.
#[derive(Debug, Clone, PartialEq)]
pub struct RerankScores(Vec<f64>);

impl RerankScores {
    /// The scores of `texts` texts, each `by_place` with the place its text has in
    /// the request, in any order.
    ///
    /// # Errors
    /// [`RerankError::Unusable`] unless each text has one finite score.
    pub fn of(
        texts: usize,
        by_place: impl IntoIterator<Item = (usize, f64)>,
    ) -> Result<Self, RerankError> {
        let mut scores = vec![None; texts];
        for (text, score) in by_place {
            let place = scores.get_mut(text).ok_or(RerankError::Unusable)?;
            if place.is_some() || !score.is_finite() {
                return Err(RerankError::Unusable);
            }
            // The two zeros are one score.
            *place = Some(score + 0.0);
        }
        let scores: Option<Vec<_>> = scores.into_iter().collect();
        scores.map(Self).ok_or(RerankError::Unusable)
    }

    /// The scores in the order of the request, if it had `texts` texts.
    pub(crate) fn for_texts(self, texts: usize) -> Result<Vec<f64>, RerankError> {
        Some(self.0)
            .filter(|scores| scores.len() == texts)
            .ok_or(RerankError::Unusable)
    }
}

/// Why a second ranking failed. It goes to the log, so it has no room for what a
/// server said: that may repeat the question or a text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RerankError {
    #[error("its server could not be reached")]
    Unreachable,
    #[error("its server answered with the HTTP status {0}")]
    Refused(u16),
    #[error("its answer is not one finite score for each text")]
    Unusable,
    #[error("no answer in time")]
    Late,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scores_are_one_finite_number_for_each_text() {
        let of = |scored: &[(usize, f64)]| RerankScores::of(2, scored.iter().copied());
        let scores = of(&[(1, 0.9), (0, -4.5)]).expect("scores");
        assert_eq!(scores.clone().for_texts(2), Ok(vec![-4.5, 0.9]));
        assert_eq!(scores.for_texts(3), Err(RerankError::Unusable));
        for wrong in [
            &[][..],
            &[(0, 0.5)],
            &[(0, 0.5), (0, 0.5)],
            &[(0, 0.5), (2, 0.5)],
            &[(0, 0.5), (1, 0.5), (1, 0.5)],
            &[(0, 0.5), (1, f64::NAN)],
            &[(0, 0.5), (1, f64::INFINITY)],
        ] {
            assert_eq!(of(wrong), Err(RerankError::Unusable), "{wrong:?}");
        }
        let zeros = of(&[(0, -0.0), (1, 0.0)]).and_then(|zeros| zeros.for_texts(2));
        let zeros = zeros.expect("scores");
        assert!(zeros[0].total_cmp(&zeros[1]).is_eq());
    }
}
