//! The typed answer of one tool call: what a terminal returns and every
//! request behavior passes along ([`TerminalDispatch`](super::TerminalDispatch),
//! [`Next::run`](super::Next::run), [`RequestBehavior::handle`](super::RequestBehavior::handle)).

use base64::Engine as _;

/// One content block of a [`ToolReply`].
///
/// Proxiima's own type, so the public API does not move when the MCP SDK
/// does; the transport maps each variant onto the MCP content block of the
/// same name. `data` and `blob` are base64 (standard alphabet, padded), as
/// MCP carries binary content; [`Self::image`] and [`Self::audio`] encode
/// raw bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolContent {
    /// A `text` block.
    Text(String),
    /// An `image` block.
    Image { data: String, mime_type: String },
    /// An `audio` block.
    Audio { data: String, mime_type: String },
    /// A `resource_link` block: a reference the client may fetch.
    ResourceLink(ResourceLink),
    /// An embedded `resource` block with text contents.
    TextResource {
        uri: String,
        mime_type: Option<String>,
        text: String,
    },
    /// An embedded `resource` block with binary contents.
    BlobResource {
        uri: String,
        mime_type: Option<String>,
        blob: String,
    },
}

impl ToolContent {
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }

    /// An `image` block from raw bytes.
    #[must_use]
    pub fn image(bytes: impl AsRef<[u8]>, mime_type: impl Into<String>) -> Self {
        Self::Image {
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
            mime_type: mime_type.into(),
        }
    }

    /// An `audio` block from raw bytes.
    #[must_use]
    pub fn audio(bytes: impl AsRef<[u8]>, mime_type: impl Into<String>) -> Self {
        Self::Audio {
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
            mime_type: mime_type.into(),
        }
    }
}

/// A reference to a resource the client may fetch, as a
/// [`ToolContent::ResourceLink`] block carries it.
///
/// Built with [`Self::new`] and the `with_*` setters; the struct is
/// `#[non_exhaustive]`, so a field added later does not break callers.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResourceLink {
    pub uri: String,
    pub name: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub mime_type: Option<String>,
}

impl ResourceLink {
    #[must_use]
    pub fn new(uri: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            uri: uri.into(),
            name: name.into(),
            title: None,
            description: None,
            mime_type: None,
        }
    }

    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    #[must_use]
    pub fn with_mime_type(mut self, mime_type: impl Into<String>) -> Self {
        self.mime_type = Some(mime_type.into());
        self
    }
}

/// The answer of one tool call.
///
/// A tool that ran answers with a variant; a call that could not run (the
/// scope gate's refusal, authentication, an unknown tool, invalid input, a
/// host's [`ToolError`](crate::ToolError)) answers with that error, and
/// each transport says how it reports it. The one error that
/// becomes a reply is the tool's own failure,
/// [`ToolError::Failure`](crate::ToolError::Failure) (a registry
/// tool's [`ToolError::Failure`](crate::ToolError::Failure)): its text,
/// unchanged, is the one block of a [`Self::Failure`]. A surface that
/// carries only JSON turns such a failure back into that error.
///
/// ```compile_fail,E0277
/// let error = proxiima_core::ToolError::NotAuthorized("tool".into());
/// let _reply: proxiima_core::ToolReply = error.into();
/// ```
///
/// A structured failure carries a JSON object, so any other JSON value does
/// not build one:
///
/// ```compile_fail,E0308
/// let _reply = proxiima_core::ToolReply::StructuredFailure {
///     structured: serde_json::json!("not an object"),
///     content: Vec::new(),
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolReply {
    /// A JSON object, sent as `structuredContent` plus its text rendering.
    /// Every registry tool that succeeds answers this way, and a behavior
    /// that only post-processes JSON matches this variant and passes the
    /// others on.
    Structured(serde_json::Value),
    /// A JSON object, sent as `structuredContent` plus its text rendering,
    /// and `content` after that text: an image the object describes, or
    /// `resource_link` blocks for follow-up reads. Allowed on tools that
    /// declare an output schema. The blocks are sent only here, so their
    /// bytes do not belong in `structured` as well; a JSON-only surface
    /// answers `structured` and leaves the blocks out.
    StructuredWithContent {
        structured: serde_json::Value,
        content: Vec<ToolContent>,
    },
    /// Content blocks and no `structuredContent`.
    Content(Vec<ToolContent>),
    /// The tool ran and failed in a way the caller should read and may
    /// retry: content blocks with `isError: true`. Proxiima does not redact
    /// them; the tool owns what it puts here. A registry tool answers this
    /// way with [`ToolError::Failure`](crate::ToolError::Failure).
    Failure(Vec<ToolContent>),
    /// The tool ran and failed with details a program reads: `structured` is
    /// sent as `structuredContent` beside the content blocks, with
    /// `isError: true`. Only from a tool that declares no output schema
    /// (docs/protocol.md). Proxiima does not redact either; the host owns
    /// what it puts here.
    StructuredFailure {
        structured: serde_json::Map<String, serde_json::Value>,
        content: Vec<ToolContent>,
    },
}

impl ToolReply {
    /// A structured JSON answer paired with MCP `resource_link` follow-ups.
    #[must_use]
    pub fn structured_with_links(structured: serde_json::Value, links: Vec<ResourceLink>) -> Self {
        Self::StructuredWithContent {
            structured,
            content: links.into_iter().map(ToolContent::ResourceLink).collect(),
        }
    }

    /// The JSON of a [`Self::Structured`] or [`Self::StructuredWithContent`]
    /// reply; any other reply comes back unchanged. For a surface that carries
    /// JSON only.
    ///
    /// # Errors
    ///
    /// The reply itself when it is [`Self::Content`], [`Self::Failure`] or
    /// [`Self::StructuredFailure`].
    pub fn into_structured(self) -> Result<serde_json::Value, Self> {
        // `Proxiima.ToolSurface.jsonReply`.
        match self {
            Self::Structured(value)
            | Self::StructuredWithContent {
                structured: value, ..
            } => Ok(value),
            other @ (Self::Content(_) | Self::Failure(_) | Self::StructuredFailure { .. }) => {
                Err(other)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_blocks_carry_standard_padded_base64() {
        assert_eq!(
            ToolContent::image([0xfb, 0xff], "image/png"),
            ToolContent::Image {
                data: "+/8=".into(),
                mime_type: "image/png".into(),
            }
        );
        assert_eq!(
            ToolContent::audio(b"ab", "audio/wav"),
            ToolContent::Audio {
                data: "YWI=".into(),
                mime_type: "audio/wav".into(),
            }
        );
    }

    #[test]
    fn resource_link_builder_sets_optional_fields() {
        let link = ResourceLink::new("app://item/1", "item-1")
            .with_title("Item 1")
            .with_description("Summary of item 1")
            .with_mime_type("application/json");
        assert_eq!(link.uri, "app://item/1");
        assert_eq!(link.name, "item-1");
        assert_eq!(link.title.as_deref(), Some("Item 1"));
        assert_eq!(link.description.as_deref(), Some("Summary of item 1"));
        assert_eq!(link.mime_type.as_deref(), Some("application/json"));
    }

    #[test]
    fn only_structured_replies_become_json() {
        let json = serde_json::json!({"a": 1});
        assert_eq!(
            ToolReply::Structured(json.clone()).into_structured(),
            Ok(json.clone())
        );
        let with_content = ToolReply::StructuredWithContent {
            structured: json.clone(),
            content: vec![ToolContent::image([1_u8], "image/png")],
        };
        assert_eq!(with_content.clone().into_structured(), Ok(json));
        let content = ToolReply::Content(vec![ToolContent::text("x")]);
        assert_eq!(content.clone().into_structured(), Err(content));
        let failure = ToolReply::Failure(vec![ToolContent::text("x")]);
        assert_eq!(failure.clone().into_structured(), Err(failure));
        let structured_failure = ToolReply::StructuredFailure {
            structured: serde_json::Map::from_iter([("code".to_owned(), serde_json::json!("x"))]),
            content: vec![ToolContent::text("x")],
        };
        assert_eq!(
            structured_failure.clone().into_structured(),
            Err(structured_failure.clone())
        );
        let cases = [
            (
                "structured",
                ToolReply::Structured(serde_json::json!({"a": 1})),
            ),
            ("structuredWithContent", with_content),
            ("content", ToolReply::Content(Vec::new())),
            ("failure", ToolReply::Failure(Vec::new())),
            ("structuredFailure", structured_failure),
        ];
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/ledger_vectors.json")).unwrap();
        for row in vectors["Proxiima.ToolSurface.jsonReply"]
            .as_array()
            .unwrap()
        {
            let (_, reply) = cases
                .iter()
                .find(|(name, _)| row["in"][0] == *name)
                .unwrap();
            assert_eq!(
                reply.clone().into_structured().is_ok(),
                row["out"].as_bool().unwrap(),
                "{row}"
            );
        }
    }
}
