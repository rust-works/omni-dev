//! Embedded reference resources shared by the CLI and the MCP server.
//!
//! Resources are exposed via two surfaces that stay in lock step:
//! - CLI: `omni-dev resources show <id>` / `omni-dev resources list`
//! - MCP: `omni-dev://<id>`
//!
//! Content is embedded into the binary at compile time so installed builds
//! (`cargo install omni-dev`) serve it without reading from disk.
//!
//! Note: the JFM specification (`specs/jfm`) moved to
//! [jiraiya](https://github.com/rust-works/jiraiya) (`jiraiya://specs/jfm`,
//! #2298).

/// One entry in the embedded-resource registry.
pub struct Resource {
    /// Canonical, path-style id (e.g. `"specs/<name>"`).
    pub id: &'static str,
    /// Raw embedded content.
    pub content: &'static str,
    /// MIME type advertised to MCP clients.
    pub mime_type: &'static str,
}

/// The complete static registry. Kept lexicographically sorted by `id` so
/// `list` output stays deterministic as entries are added.
pub const REGISTRY: &[Resource] = &[];

/// Returns the resource with the given canonical id, or `None`.
///
/// Lookup is exact-string and case-sensitive. The `omni-dev://` URI scheme
/// must be stripped by the caller before lookup.
pub fn get(id: &str) -> Option<&'static Resource> {
    REGISTRY.iter().find(|r| r.id == id)
}

/// All ids in registry order. Used for `list` output and error messages.
pub fn ids() -> impl Iterator<Item = &'static str> {
    REGISTRY.iter().map(|r| r.id)
}

/// Comma-separated list of known ids, for error messages.
pub fn known_ids_csv() -> String {
    ids().collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn get_specs_jfm_is_removed() {
        assert!(get("specs/jfm").is_none());
    }

    #[test]
    fn get_unknown_returns_none() {
        assert!(get("specs/bogus").is_none());
        assert!(get("").is_none());
        assert!(get("jfm").is_none());
    }

    #[test]
    fn ids_and_known_ids_csv_reflect_registry() {
        assert_eq!(ids().count(), REGISTRY.len());
        assert_eq!(known_ids_csv(), "");
    }
}
