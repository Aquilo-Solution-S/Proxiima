//! The settings this crate reads ([`proxiima_core::settings!`]).
//!
//! A host reads them with [`crate::QdrantVectorIndexConfig::from_env`] when
//! it chooses this index; the facade's operator table does not list them.

proxiima_core::settings! {
    PROXIIMA_QDRANT_URL: Url {
        purpose: "Qdrant gRPC endpoint of the store's vector index, a root URL without a path; plaintext `http` only for loopback or a host named in `PROXIIMA_PLAINTEXT_HOSTS`",
        when_needed: "a host keeps chunk vectors in Qdrant",
    }
    PROXIIMA_QDRANT_API_KEY: Secret {
        purpose: "Qdrant API key",
        when_needed: "the Qdrant server requires one",
    }
    PROXIIMA_QDRANT_COLLECTION_PREFIX: Text {
        purpose: "first part of every collection name, 1 to 64 of `[A-Za-z0-9-]`",
        when_needed: "several deployments share one Qdrant server",
        default: "proxiima",
    }
    PROXIIMA_QDRANT_TIMEOUT_SECONDS: Seconds {
        purpose: "deadline on each Qdrant request and on a search's zero-score pass, 1 to 3600",
        when_needed: "a slow or distant Qdrant server",
        default: concat!(proxiima_core::ledger!(Proxiima.Search.vectorRequestSeconds)),
    }
    PROXIIMA_QDRANT_HNSW_EF: Integer {
        purpose: concat!(
            "HNSW search breadth of a semantic query, ",
            proxiima_core::ledger!(Proxiima.Search.hnswEfSearchMin),
            " to ",
            proxiima_core::ledger!(Proxiima.Search.hnswEfSearchMax),
        ),
        when_needed: "recall or latency tuning",
        default: "256",
    }
}

#[cfg(test)]
mod tests {
    use crate::QdrantVectorIndexConfig;

    #[test]
    fn declared_defaults_are_what_the_reader_does_unset() {
        let base = [("PROXIIMA_QDRANT_URL", "http://127.0.0.1:6334")];
        proxiima_core::test_fixtures::assert_declared_defaults(super::SETTINGS, &base, |lookup| {
            format!("{:?}", QdrantVectorIndexConfig::from_lookup(&lookup))
        });
    }
}
