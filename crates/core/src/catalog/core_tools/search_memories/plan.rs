//! Page one's statements frozen into a continuation plan's body.
//!
//! The store keeps the body next to the plan's fingerprints
//! ([`crate::SearchContinuationPlan`]), and a continuation on any replica
//! reads page one's exact query vectors back from it, so the cursor stays a
//! random handle plus the resume point and no caller can alter the vectors or
//! the statement grouping.

use serde::{Deserialize, Serialize};

use crate::{OwnerId, SpaceVector};

/// One statement's scoring arm as page one ran it. The cursor fingerprint
/// already binds each Owner's rendered query wording, so the plan keeps
/// only the vector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "arm", rename_all = "snake_case")]
pub(super) enum FrozenArm {
    Degraded,
    Semantic {
        #[serde(with = "exact_vector")]
        query: SpaceVector,
    },
    Hybrid {
        #[serde(with = "exact_vector")]
        query: SpaceVector,
    },
}

/// One statement of page one: its sorted Owners and their shared arm.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct FrozenStatement {
    pub(super) owners: Vec<OwnerId>,
    #[serde(flatten)]
    pub(super) arm: FrozenArm,
}

/// Page one's statements and the purge epochs its vector reads answered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct FrozenPlan {
    pub(super) statements: Vec<FrozenStatement>,
    /// Page one's [`crate::verbs::query::MemorySearchPage::purge_epochs`]: a
    /// continuation whose vector read answers another epoch for an Owner
    /// resumes nothing.
    pub(super) purge_epochs: Vec<(OwnerId, u64)>,
}

impl FrozenPlan {
    pub(super) fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a frozen plan serializes: its keys are strings")
    }

    /// The plan a stored body holds, or why it holds none.
    pub(super) fn decode(body: &[u8]) -> Result<Self, serde_json::Error> {
        serde_json::from_slice(body)
    }
}

/// A query vector as its model and its components' little-endian `f32`
/// bytes, so it reads back bit for bit. The width is the component count.
mod exact_vector {
    use base64::Engine as _;
    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use crate::{EmbeddingDim, EmbeddingSpace, SpaceVector};

    const BASE64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD_NO_PAD;

    #[derive(Serialize, Deserialize)]
    struct Encoded {
        model_id: String,
        values: String,
    }

    pub(super) fn serialize<S: Serializer>(
        vector: &SpaceVector,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let bytes: Vec<u8> = vector
            .values()
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        Encoded {
            model_id: vector.space().model_id().to_owned(),
            values: BASE64.encode(bytes),
        }
        .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<SpaceVector, D::Error> {
        let encoded = Encoded::deserialize(deserializer)?;
        let bytes = BASE64.decode(encoded.values).map_err(D::Error::custom)?;
        let (components, rest) = bytes.as_chunks::<{ size_of::<f32>() }>();
        if !rest.is_empty() {
            return Err(D::Error::custom(
                "vector bytes are not whole f32 components",
            ));
        }
        let values: Vec<f32> = components.iter().copied().map(f32::from_le_bytes).collect();
        let dim = EmbeddingDim::try_from(values.len()).map_err(D::Error::custom)?;
        SpaceVector::new(EmbeddingSpace::new(encoded.model_id, dim), values)
            .map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EmbeddingDim, EmbeddingSpace};

    fn vector(values: impl Fn(usize) -> f32) -> SpaceVector {
        let dim = EmbeddingDim::D384;
        SpaceVector::new(
            EmbeddingSpace::new("test-model", dim),
            (0..dim.width()).map(values).collect(),
        )
        .expect("width")
    }

    #[test]
    fn a_plan_reads_back_its_exact_vectors() {
        let awkward = [
            0.1_f32,
            -0.0,
            f32::MIN_POSITIVE,
            f32::MIN_POSITIVE / 3.0,
            f32::MAX,
            1.0 / 3.0,
        ];
        let plan = FrozenPlan {
            statements: vec![
                FrozenStatement {
                    owners: vec![OwnerId::new(uuid::Uuid::from_u128(1))],
                    arm: FrozenArm::Semantic {
                        query: vector(|i| awkward[i % awkward.len()]),
                    },
                },
                FrozenStatement {
                    owners: vec![
                        OwnerId::new(uuid::Uuid::from_u128(2)),
                        OwnerId::new(uuid::Uuid::from_u128(3)),
                    ],
                    arm: FrozenArm::Hybrid {
                        query: vector(|i| {
                            f32::from_bits(0x3e80_0001 + u32::try_from(i).expect("small index"))
                        }),
                    },
                },
                FrozenStatement {
                    owners: vec![OwnerId::new(uuid::Uuid::from_u128(4))],
                    arm: FrozenArm::Degraded,
                },
            ],
            purge_epochs: vec![(OwnerId::new(uuid::Uuid::from_u128(1)), u64::MAX)],
        };
        let read = FrozenPlan::decode(&plan.encode()).expect("decodes");
        let bits = |plan: &FrozenPlan| -> Vec<Vec<u32>> {
            plan.statements
                .iter()
                .filter_map(|statement| match &statement.arm {
                    FrozenArm::Degraded => None,
                    FrozenArm::Semantic { query } | FrozenArm::Hybrid { query } => {
                        Some(query.values().iter().map(|value| value.to_bits()).collect())
                    }
                })
                .collect()
        };
        assert_eq!(bits(&read), bits(&plan), "every component bit for bit");
        assert_eq!(read, plan);
    }

    #[test]
    fn a_body_that_is_no_plan_is_refused() {
        let semantic = |values: &str| {
            format!(
                r#"{{"statements":[{{"owners":[],"arm":"semantic",
                    "query":{{"model_id":"m","values":"{values}"}}}}],"purge_epochs":[]}}"#
            )
        };
        // Three components: no width the store indexes.
        assert!(FrozenPlan::decode(semantic("AAAAAAAAAAAAAAAA").as_bytes()).is_err());
        // Five bytes: not whole components.
        assert!(FrozenPlan::decode(semantic("AAAAAAA").as_bytes()).is_err());
        assert!(FrozenPlan::decode(b"not a plan").is_err());
    }
}
