use crate::tuning::{HnswIterativeScan, PgTuning};
use pgvector::{HalfVector, Vector};
use proxiima_core::{EmbeddingDim, EmbeddingSpace, SqlText, StorageError};

const REQUIRED_PGVECTOR: [u32; 3] = proxiima_core::ledger!(Proxiima.Embeddings.pgvectorMinimum);
pub(crate) const REQUIRED_PGVECTOR_MAJOR: u32 = REQUIRED_PGVECTOR[0];
pub(crate) const REQUIRED_PGVECTOR_MINOR: u32 = REQUIRED_PGVECTOR[1];
pub(crate) const REQUIRED_PGVECTOR_PATCH: u32 = REQUIRED_PGVECTOR[2];

/// The HNSW search settings for one semantic search, in one statement.
///
/// `SET LOCAL` takes a single parameter, so these are inherently several
/// statements — and sqlx's `query` uses the extended protocol, which sends
/// one statement per round trip, making every semantic search pay two
/// round trips before its query starts. `raw_sql` uses the simple
/// protocol, which accepts them in one message; there is nothing to bind
/// here, so the usual reason to prefer the extended protocol does not apply.
///
/// `hnsw.max_scan_tuples` is only reachable under an iterative scan, so the
/// `Off` arm sends nothing. When iterative scan is on, the session always
/// pins the crate/env value so a server GUC cannot raise the ceiling.
pub(crate) fn set_hnsw_search_sql(tuning: &PgTuning) -> SqlText {
    let mut sql = SqlText::new("SET LOCAL hnsw.ef_search = ");
    sql.push_u64(u64::from(tuning.hnsw_ef_search))
        .push("; SET LOCAL hnsw.iterative_scan = ")
        .push(tuning.hnsw_iterative_scan.as_setting());
    // `Proxiima.Search.hnswSettings`.
    if tuning.hnsw_iterative_scan != HnswIterativeScan::Off {
        sql.push("; SET LOCAL hnsw.max_scan_tuples = ")
            .push_u64(u64::from(tuning.hnsw_max_scan_tuples));
    }
    sql
}

/// One width lane's fixed SQL, for a statement that aliases
/// `proxiima_core.embeddings` as `emb`.
///
/// The pgvector migrations index each supported width with a partial expression
/// index, `(vec::halfvec(N)) WHERE dim = N`: at half precision three 1024-wide
/// vectors share an index page instead of one, and the candidates' scores still
/// come from the full-precision column. The
/// planner serves a query from that index only when the statement text names
/// the same expression and a predicate that implies `dim = N`, including
/// under a generic plan, so the width is spelled as a literal here and never
/// bound. Every fragment is a compile-time constant chosen by a closed enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Lane {
    /// The stored `dim` value.
    pub(crate) width: i16,
    /// `emb.dim = N`: the lane index's predicate.
    pub(crate) predicate: &'static str,
    /// `emb.vec::halfvec(N)`: the lane index's expression.
    pub(crate) vec: &'static str,
    /// `::halfvec(N)`: the cast a query-vector bind takes to meet `vec`.
    /// [`half_vector`] binds in the type it names, so it only checks the
    /// typmod.
    pub(crate) cast: &'static str,
}

macro_rules! lane {
    ($width:ident) => {
        Lane {
            width: proxiima_core::ledger!(Proxiima.Embeddings.$width),
            predicate: concat!(
                "emb.dim = ",
                proxiima_core::ledger!(Proxiima.Embeddings.$width)
            ),
            vec: concat!(
                "emb.vec::halfvec(",
                proxiima_core::ledger!(Proxiima.Embeddings.$width),
                ")"
            ),
            cast: concat!(
                "::halfvec(",
                proxiima_core::ledger!(Proxiima.Embeddings.$width),
                ")"
            ),
        }
    };
}

impl Lane {
    #[must_use]
    pub(crate) const fn of(dim: EmbeddingDim) -> Self {
        match dim {
            EmbeddingDim::D384 => lane!(width384),
            EmbeddingDim::D768 => lane!(width768),
            EmbeddingDim::D1024 => lane!(width1024),
            EmbeddingDim::D1536 => lane!(width1536),
            EmbeddingDim::D2048 => lane!(width2048),
            EmbeddingDim::D3072 => lane!(width3072),
        }
    }

    /// The lane for a stored `dim`.
    ///
    /// # Errors
    ///
    /// See [`stored_dim`].
    pub(crate) fn from_stored(dim: i16) -> Result<Self, StorageError> {
        stored_dim(dim).map(Self::of)
    }
}

/// The width a stored `dim` column holds.
///
/// # Errors
///
/// `StorageError::Internal` for a width no lane indexes. The column's CHECK
/// makes that unreachable for a row this binary's migrations wrote.
pub(crate) fn stored_dim(dim: i16) -> Result<EmbeddingDim, StorageError> {
    usize::try_from(dim)
        .ok()
        .and_then(EmbeddingDim::from_width)
        .ok_or_else(|| StorageError::Internal(format!("stored embedding width {dim} has no lane")))
}

/// The space a stored `(model_id, dim)` pair names.
///
/// # Errors
///
/// See [`stored_dim`].
pub(crate) fn stored_space(model_id: String, dim: i16) -> Result<EmbeddingSpace, StorageError> {
    Ok(EmbeddingSpace::new(model_id, stored_dim(dim)?))
}

/// `values` as a binary-encoded `vector` bind.
///
/// Never bind a vector as text: a text parameter cast in SQL
/// (`$n::vector(N)`) is not a constant under a generic plan, which Postgres
/// picks for a prepared statement after five executions, so `vector_in`
/// re-parses the whole literal for every row the statement scores.
///
/// # Errors
///
/// [`StorageError::ConstraintViolation`] for a component beyond ±65,504: a
/// [`Lane`]'s index holds half precision, and pgvector refuses the vector
/// when it is stored or searched by.
pub(crate) fn vector(values: &[f32]) -> Result<Vector, StorageError> {
    if half_vector(values)
        .as_slice()
        .iter()
        .any(|component| component.is_infinite())
    {
        return Err(StorageError::ConstraintViolation(
            "an embedding component is outside half precision's range of ±65504".into(),
        ));
    }
    Ok(Vector::from(values.to_vec()))
}

/// `values` as the query-vector bind a [`Lane`]'s `cast` applies to, rounded to
/// half precision. Binary-encoded, like [`vector`].
#[must_use]
pub(crate) fn half_vector(values: &[f32]) -> HalfVector {
    HalfVector::from_f32_slice(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The largest value half precision rounds down to 65,504 binds, the next
    /// is refused before Postgres sees it.
    #[test]
    fn a_vector_beyond_half_precision_is_refused() {
        for beyond in [65_520.0, -65_520.0, f32::MAX] {
            assert!(matches!(
                vector(&[0.5, beyond]),
                Err(StorageError::ConstraintViolation(_))
            ));
        }
        let largest = f32::from_bits(65_520.0_f32.to_bits() - 1);
        assert_eq!(
            vector(&[largest, -largest]).expect("in range").as_slice(),
            [largest, -largest]
        );
    }

    /// The fragments are the lane's expression and predicate; that the
    /// planner serves each from its index is pinned by `hot_path_plans`.
    #[test]
    fn every_lane_spells_its_width() {
        let widths: [usize; EmbeddingDim::ALL.len()] =
            proxiima_core::ledger!(Proxiima.Embeddings.indexedWidths);
        assert_eq!(EmbeddingDim::ALL.map(EmbeddingDim::width), widths);

        for dim in EmbeddingDim::ALL {
            let lane = Lane::of(dim);
            assert_eq!(usize::try_from(lane.width).ok(), Some(dim.width()));
            assert_eq!(Lane::from_stored(lane.width).ok(), Some(lane));
            assert_eq!(lane.predicate, format!("emb.dim = {}", dim.width()));
            assert_eq!(lane.vec, format!("emb.vec::halfvec({})", dim.width()));
            assert_eq!(lane.cast, format!("::halfvec({})", dim.width()));
        }
        assert!(Lane::from_stored(512).is_err());
    }

    #[test]
    fn hnsw_session_settings_match_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../core/tests/ledger_vectors.json")).unwrap();
        let rows = vectors["Proxiima.Search.hnswSettings"].as_array().unwrap();
        for row in rows {
            let hnsw_iterative_scan = match row["in"][0].as_str() {
                Some("off") => HnswIterativeScan::Off,
                Some("strictOrder") => HnswIterativeScan::StrictOrder,
                Some("relaxedOrder") => HnswIterativeScan::RelaxedOrder,
                other => panic!("unexpected HNSW mode: {other:?}"),
            };
            let tuning = PgTuning {
                hnsw_iterative_scan,
                ..PgTuning::default()
            };
            let sql = set_hnsw_search_sql(&tuning);
            let emitted: Vec<_> = sql
                .as_str()
                .split("; ")
                .map(|setting| setting.split_once(" = ").unwrap().0)
                .collect();
            let expected: Vec<_> = row["out"]
                .as_array()
                .unwrap()
                .iter()
                .map(|field| match field.as_str() {
                    Some("searchBreadth") => "SET LOCAL hnsw.ef_search",
                    Some("iterativeScan") => "SET LOCAL hnsw.iterative_scan",
                    Some("scanTupleCap") => "SET LOCAL hnsw.max_scan_tuples",
                    other => panic!("unexpected HNSW setting: {other:?}"),
                })
                .collect();
            assert_eq!(emitted, expected, "{row}");
        }
    }

    /// Golden text: at default tuning the session settings are exactly this
    /// statement, so a change to the defaults or to the builder has to be
    /// typed here.
    #[test]
    fn default_tuning_sets_the_golden_session_statement() {
        assert_eq!(
            set_hnsw_search_sql(&PgTuning::default()).as_str(),
            "SET LOCAL hnsw.ef_search = 100; SET LOCAL hnsw.iterative_scan = relaxed_order; \
             SET LOCAL hnsw.max_scan_tuples = 20000"
        );
    }
}
