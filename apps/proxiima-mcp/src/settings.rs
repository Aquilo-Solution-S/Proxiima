//! The settings this host reads itself ([`proxiima::settings!`]); the
//! facade's are [`proxiima::settings::all`].

proxiima::settings! {
    PROXIIMA_TOOL_PROFILE: Choice {
        purpose: "served-surface profile: `memory` (fail-closed) or `full` (adds owner transfer, sharing a decision and membership changes); every profile serves the declared reads",
        when_needed: "deployment commands plus mandatory reads",
        default: "memory",
    }
    PROXIIMA_TOOL_ALLOW: List {
        purpose: "canonical tool ids added to the profile",
        when_needed: "extend deployment commands",
    }
    PROXIIMA_TOOL_DENY: List {
        purpose: "canonical tool ids removed from the profile",
        when_needed: "narrow commands; mandatory reads cannot be denied",
    }
    PROXIIMA_EMBED_ROUTER_URL: Url {
        purpose: "embedding gateway that names each Owner's model at `/embeddings/route` and embeds at `/embeddings`; replaces the single-model settings and reads `PROXIIMA_EMBED_API_KEY` as its bearer",
        when_needed: "a model per Owner",
    }
    PROXIIMA_EMBED_BASE_URL: Url {
        purpose: "embedding endpoint; redirects are refused, so configure the provider's final endpoint directly",
        when_needed: "enable embeddings",
    }
    PROXIIMA_EMBED_API_KEY: Secret {
        purpose: "embedding bearer",
        when_needed: "hosted embedding endpoint",
    }
    PROXIIMA_EMBED_MODEL: Text {
        purpose: "embedding model",
        when_needed: "enable embeddings",
    }
    PROXIIMA_EMBED_DIM: Integer {
        purpose: "embedding vector width, one the store indexes",
        when_needed: "non-default model width",
        default: concat!(proxiima_core::ledger!(Proxiima.Embeddings.defaultWidth)),
    }
    PROXIIMA_EMBED_MATRYOSHKA: Boolean {
        purpose: "nested-prefix request switch",
        when_needed: "Matryoshka model",
        default: concat!(proxiima_core::ledger!(Proxiima.Embeddings.defaultMatryoshka)),
    }
    PROXIIMA_EMBED_MAX_INPUT_CHARS: Integer {
        purpose: concat!("embedding input ceiling in characters, at least ", proxiima_core::ledger!(Proxiima.Embeddings.inputCapMin)),
        when_needed: "provider input tuning",
        default: concat!(proxiima_core::ledger!(Proxiima.Embeddings.inputCapDefault)),
    }
    PROXIIMA_EMBED_QUERY_INSTRUCTION: Text {
        purpose: concat!("template every search query is embedded in; holds `",
            proxiima_core::ledger!(Proxiima.Embeddings.queryPlaceholder), "`, and `",
            proxiima_core::ledger!(Proxiima.Embeddings.queryNewlineEscape), "` is a newline"),
        when_needed: "instruction-tuned model",
    }
    PROXIIMA_RERANK_BASE_URL: Url {
        purpose: "experimental: server that ranks what `core_recall` found a second time, at `/rerank`; it is sent the question and a passage of each found text, a message with the lines around it, of every space the caller reads and of Goals shared with them; redirects are refused",
        when_needed: "a reranking model is served",
    }
    PROXIIMA_RERANK_MODEL: Text {
        purpose: "reranking model",
        when_needed: "with `PROXIIMA_RERANK_BASE_URL`",
    }
    PROXIIMA_RERANK_API_KEY: Secret {
        purpose: "reranking bearer",
        when_needed: "hosted reranking endpoint",
    }
    OTEL_EXPORTER_OTLP_ENDPOINT: Url {
        purpose: "metrics are exported over OTLP to this endpoint; the OpenTelemetry SDK reads it and the other standard `OTEL_EXPORTER_OTLP_*` variables from the process environment",
        when_needed: "export metrics",
    }
    OTEL_SERVICE_NAME: Text {
        purpose: "`service.name` of the exported metrics; unset, `service.name` in `OTEL_RESOURCE_ATTRIBUTES` names the service, else `proxiima-mcp`",
        when_needed: "name this deployment in its metrics",
    }
}

#[cfg(test)]
mod tests {
    /// The embedding rows are read only once an endpoint and a model are
    /// named, so the environment names both.
    #[test]
    fn declared_defaults_are_what_the_readers_do_unset() {
        assert_eq!(
            super::PROXIIMA_TOOL_PROFILE.default(),
            Some(proxiima_core::ledger!(Proxiima.ToolSurface.memoryProfile))
        );
        let registered = crate::registered_tool_ids().expect("registered keys");
        let base = [
            ("PROXIIMA_EMBED_BASE_URL", "http://127.0.0.1:1/v1"),
            ("PROXIIMA_EMBED_MODEL", "model"),
        ];
        proxiima_core::test_fixtures::assert_declared_defaults(super::SETTINGS, &base, |lookup| {
            format!(
                "{:?} {:?}",
                crate::served_surface_from_env(&lookup, &registered),
                crate::embedding_client_from_env(
                    lookup,
                    proxiima::EmbeddingRuntimePolicy::default()
                ),
            )
        });
    }

    const BEGIN: &str = "<!-- settings:begin -->\n";
    const END: &str = "<!-- settings:end -->";

    /// Rewrite the generated region and fail on drift.
    #[test]
    fn the_operator_page_is_the_rendered_settings_table() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/configuration.md");
        let page = std::fs::read_to_string(&path).expect("read docs/configuration.md");
        let start = page
            .find(BEGIN)
            .expect("docs/configuration.md has the begin marker")
            + BEGIN.len();
        let end = start
            + page[start..]
                .find(END)
                .expect("docs/configuration.md has the end marker");
        // `Proxiima.Configuration.documentationSources`
        let table = format!(
            "\n{}\n",
            proxiima::settings::markdown_table(proxiima::settings::all().chain(super::SETTINGS))
        );
        if page[start..end] != table {
            std::fs::write(&path, format!("{}{table}{}", &page[..start], &page[end..]))
                .expect("write docs/configuration.md");
            panic!(
                "docs/configuration.md differed from the settings declarations; \
                 it was regenerated and must be committed"
            );
        }
    }
}
