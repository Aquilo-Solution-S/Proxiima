use crate::ToolError;

/// The most characters of a refused id that its refusal repeats: a URI around
/// a UUID still shows whole.
const SHOWN_CHARS: usize = 100;

/// Parse the wire form: one hyphenated UUID, without a class or store prefix.
///
/// # Errors
///
/// Returns invalid input for any other spelling.
pub fn parse_wire_uuid(raw: &str) -> Result<uuid::Uuid, ToolError> {
    raw.parse::<uuid::fmt::Hyphenated>()
        .map(uuid::fmt::Hyphenated::into_uuid)
        .map_err(|_| {
            let shown: String = raw.chars().take(SHOWN_CHARS).collect();
            ToolError::InvalidInput(format!(
                "Use the full UUID from the result. Expected a hyphenated UUID (36 characters), got {shown:?}"
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::{SHOWN_CHARS, parse_wire_uuid};

    #[test]
    fn wire_ids_accept_only_bare_hyphenated_uuids() {
        let id = uuid::Uuid::now_v7();
        assert_eq!(parse_wire_uuid(&id.to_string()).expect("UUID"), id);
        for raw in [
            format!("F:{id}"),
            format!("A:{id}"),
            format!("P:{id}"),
            format!("G:{id}"),
            format!("R:{id}"),
            id.simple().to_string(),
            format!("{{{id}}}"),
            format!("urn:uuid:{id}"),
            "not-a-uuid".into(),
        ] {
            let refused = parse_wire_uuid(&raw).expect_err(&raw).to_string();
            assert!(refused.contains(&format!("{raw:?}")), "{refused}");
        }
    }

    #[test]
    fn a_refused_id_repeats_a_uri_and_no_whole_text() {
        let uri = format!("proxiima://memory/{}", uuid::Uuid::now_v7());
        let refused = parse_wire_uuid(&uri)
            .expect_err("a URI is no id")
            .to_string();
        assert!(refused.contains(&uri), "{refused}");
        let text = "ä".repeat(SHOWN_CHARS + 1);
        let refused = parse_wire_uuid(&text)
            .expect_err("a text is no id")
            .to_string();
        assert!(refused.contains(&"ä".repeat(SHOWN_CHARS)), "{refused}");
        assert!(!refused.contains(&text), "{refused}");
    }
}
