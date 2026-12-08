//! MCP resource URIs: parsing and read dispatch.
//!
//! Resources expose omni-dev content at stable URIs so an MCP client can
//! fetch them without issuing a tool call. Each URI template is backed by
//! the same core function the CLI uses, so surface and CLI stay in lock
//! step. See issue #606 for the URI catalogue.
//!
//! Note: `jira://`, `confluence://`, and `omni-dev://specs/jfm` moved to
//! `jiraiya-mcp` (<https://github.com/rust-works/jiraiya>, #2298).

use anyhow::Result;
use rmcp::{
    model::{
        ListResourceTemplatesResult, ListResourcesResult, ReadResourceResult, Resource,
        ResourceContents, ResourceTemplate,
    },
    ErrorData as McpError,
};
use serde_json::json;

use crate::resources::{self, Resource as EmbeddedResource};

/// A parsed omni-dev resource URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceUri {
    /// `omni-dev://specs/{name}` — embedded reference spec.
    Specs {
        /// Spec identifier — see [`crate::resources::get`] for the registered set.
        name: String,
    },
}

/// Errors returned by the URI parser.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum UriParseError {
    /// The URI scheme is not one omni-dev knows about.
    #[error("unknown URI scheme in `{0}`; expected omni-dev://")]
    UnknownScheme(String),
    /// The URI authority/path shape does not match any known template.
    #[error("malformed URI `{0}`: {1}")]
    Malformed(String, &'static str),
    /// The path identifier is empty.
    #[error("empty identifier in URI `{0}`")]
    EmptyIdentifier(String),
}

impl ResourceUri {
    /// Parses a resource URI string.
    ///
    /// Rejects URIs that do not match one of the known templates.
    pub fn parse(uri: &str) -> Result<Self, UriParseError> {
        if let Some(rest) = uri.strip_prefix("omni-dev://specs/") {
            if rest.is_empty() {
                return Err(UriParseError::EmptyIdentifier(uri.to_string()));
            }
            return Ok(Self::Specs {
                name: rest.to_string(),
            });
        }

        // Reject `omni-dev://` URIs with a different path shape explicitly
        // rather than falling through to UnknownScheme, so the client sees
        // what's actually wrong.
        if uri.starts_with("omni-dev://") {
            return Err(UriParseError::Malformed(
                uri.to_string(),
                "expected `omni-dev://specs/<name>`",
            ));
        }

        Err(UriParseError::UnknownScheme(uri.to_string()))
    }
}

/// Comma-separated spec short-names (without the `specs/` prefix) from `registry`.
fn specs_only_csv_from(registry: &[EmbeddedResource]) -> String {
    registry
        .iter()
        .filter_map(|r| r.id.strip_prefix("specs/"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Builds the resource template catalogue for `registry`.
fn resource_templates_from(registry: &[EmbeddedResource]) -> Vec<ResourceTemplate> {
    let known = specs_only_csv_from(registry);
    if known.is_empty() {
        return Vec::new();
    }
    vec![
        ResourceTemplate::new("omni-dev://specs/{name}", "omni_dev_spec")
            .with_description(format!(
                "Reference specs maintained by omni-dev (known: {known})."
            ))
            .with_mime_type("text/markdown"),
    ]
}

/// The static catalogue of resource templates omni-dev advertises.
///
/// Returned by `list_resource_templates`. URIs are RFC 6570 templates; the
/// placeholders match the identifiers [`ResourceUri::parse`] understands.
/// Returns an empty list when no embedded specs are registered.
pub fn resource_templates() -> Vec<ResourceTemplate> {
    resource_templates_from(resources::REGISTRY)
}

/// Resources surfaced by `list_resources`.
///
/// Per the MCP spec, resources returned here must have concrete URIs. We
/// expose the URI templates themselves as informational pointers so a client
/// that does not support `list_resource_templates` can still discover the
/// URI shape; real content lives behind `read_resource`.
pub fn resource_listing() -> Vec<Resource> {
    resource_templates()
        .into_iter()
        .map(template_to_resource)
        .collect()
}

/// Projects a [`ResourceTemplate`] into an informational [`Resource`] whose
/// concrete URI is the template's URI template, copying through every optional
/// field the template carries.
fn template_to_resource(tpl: ResourceTemplate) -> Resource {
    let mut resource = Resource::new(tpl.uri_template, tpl.name);
    if let Some(title) = tpl.title {
        resource = resource.with_title(title);
    }
    if let Some(description) = tpl.description {
        resource = resource.with_description(description);
    }
    if let Some(mime_type) = tpl.mime_type {
        resource = resource.with_mime_type(mime_type);
    }
    if let Some(icons) = tpl.icons {
        resource = resource.with_icons(icons);
    }
    resource
}

/// Resolves a parsed URI against `registry`.
fn read_resource_from(
    uri: &ResourceUri,
    raw_uri: &str,
    registry: &[EmbeddedResource],
) -> Result<ReadResourceResult> {
    match uri {
        ResourceUri::Specs { name } => {
            let full_id = format!("specs/{name}");
            let resource = registry.iter().find(|r| r.id == full_id).ok_or_else(|| {
                let known = specs_only_csv_from(registry);
                if known.is_empty() {
                    anyhow::anyhow!("unknown spec `{name}` (no embedded specs are registered)")
                } else {
                    anyhow::anyhow!("unknown spec `{name}`; known: {known}")
                }
            })?;
            Ok(ReadResourceResult::new(vec![ResourceContents::text(
                resource.content.to_string(),
                raw_uri,
            )
            .with_mime_type(resource.mime_type)]))
        }
    }
}

/// Resolves a parsed URI into [`ReadResourceResult`] contents.
pub async fn read_resource(uri: &ResourceUri, raw_uri: &str) -> Result<ReadResourceResult> {
    read_resource_from(uri, raw_uri, resources::REGISTRY)
}

/// Converts a URI-lookup failure into a protocol-level `resource_not_found`.
///
/// The raw URI is included in `data` per the MCP spec so the client can tell
/// which resource failed when multiple reads are in flight.
pub fn not_found(uri: &str, reason: impl std::fmt::Display) -> McpError {
    McpError::resource_not_found(
        format!("resource_not_found: {reason}"),
        Some(json!({ "uri": uri })),
    )
}

/// Builds the full [`ListResourcesResult`] payload.
pub fn list_resources_result() -> ListResourcesResult {
    ListResourcesResult::with_all_items(resource_listing())
}

/// Builds the full [`ListResourceTemplatesResult`] payload.
pub fn list_resource_templates_result() -> ListResourceTemplatesResult {
    ListResourceTemplatesResult::with_all_items(resource_templates())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const SAMPLE_REGISTRY: &[EmbeddedResource] = &[EmbeddedResource {
        id: "specs/example",
        content: "# Example Spec\n",
        mime_type: "text/markdown",
    }];

    #[test]
    fn parse_omni_dev_specs_uri() {
        assert_eq!(
            ResourceUri::parse("omni-dev://specs/example").unwrap(),
            ResourceUri::Specs {
                name: "example".to_string()
            }
        );
    }

    #[test]
    fn parse_rejects_removed_jira_and_confluence_schemes() {
        for uri in [
            "jira://issue/PROJ-1",
            "jira://issue/PROJ-1.adf",
            "confluence://page/12345",
            "confluence://page/12345.adf",
            "https://example.com",
        ] {
            let err = ResourceUri::parse(uri).unwrap_err();
            assert!(
                matches!(err, UriParseError::UnknownScheme(_)),
                "expected UnknownScheme for {uri}, got {err:?}"
            );
        }
    }

    #[test]
    fn parse_rejects_malformed_and_empty_omni_dev_uris() {
        let err = ResourceUri::parse("omni-dev://specs/").unwrap_err();
        assert!(matches!(err, UriParseError::EmptyIdentifier(_)));
        assert!(err.to_string().contains("empty identifier"));

        let err = ResourceUri::parse("omni-dev://other/foo").unwrap_err();
        assert!(matches!(err, UriParseError::Malformed(_, _)));
        assert!(err.to_string().contains("omni-dev://specs/<name>"));
    }

    #[test]
    fn catalogue_exposes_no_atlassian_or_jfm_resources() {
        assert!(resource_templates().is_empty());
        assert!(resource_listing().is_empty());
        assert!(list_resources_result().resources.is_empty());
        assert!(list_resource_templates_result()
            .resource_templates
            .is_empty());
    }

    #[test]
    fn resource_templates_from_advertises_registered_specs() {
        let templates = resource_templates_from(SAMPLE_REGISTRY);
        assert_eq!(templates.len(), 1);
        assert_eq!(templates[0].uri_template, "omni-dev://specs/{name}");
        assert!(templates[0]
            .description
            .as_deref()
            .unwrap()
            .contains("example"));
        assert_eq!(templates[0].mime_type.as_deref(), Some("text/markdown"));
    }

    #[test]
    fn template_to_resource_preserves_optional_fields() {
        let tpl = ResourceTemplate::new("omni-dev://specs/{name}", "omni_dev_spec")
            .with_title("Spec")
            .with_description("desc")
            .with_mime_type("text/markdown")
            .with_icons(vec![rmcp::model::Icon::new("https://example.com/icon.png")]);
        let res = template_to_resource(tpl);
        assert_eq!(res.uri, "omni-dev://specs/{name}");
        assert_eq!(res.name, "omni_dev_spec");
        assert_eq!(res.title.as_deref(), Some("Spec"));
        assert_eq!(res.description.as_deref(), Some("desc"));
        assert_eq!(res.mime_type.as_deref(), Some("text/markdown"));
        assert_eq!(res.icons.as_ref().map(Vec::len), Some(1));
    }

    #[test]
    fn not_found_carries_uri_in_data() {
        let err = not_found("jira://issue/X-1", "unknown URI scheme");
        assert!(err.message.contains("resource_not_found"));
        assert_eq!(err.data, Some(json!({ "uri": "jira://issue/X-1" })));
    }

    #[test]
    fn read_resource_from_resolves_and_reports_known_specs() {
        let uri = ResourceUri::parse("omni-dev://specs/example").unwrap();
        let result = read_resource_from(&uri, "omni-dev://specs/example", SAMPLE_REGISTRY).unwrap();
        assert_eq!(result.contents.len(), 1);
        match &result.contents[0] {
            ResourceContents::TextResourceContents {
                text,
                mime_type,
                uri: reply_uri,
                ..
            } => {
                assert_eq!(text, "# Example Spec\n");
                assert_eq!(mime_type.as_deref(), Some("text/markdown"));
                assert_eq!(reply_uri, "omni-dev://specs/example");
            }
            other => panic!("expected text contents, got {other:?}"),
        }

        let missing = ResourceUri::parse("omni-dev://specs/missing").unwrap();
        let err =
            read_resource_from(&missing, "omni-dev://specs/missing", SAMPLE_REGISTRY).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("unknown spec `missing`"), "{msg}");
        assert!(msg.contains("known: example"), "{msg}");
    }

    #[tokio::test]
    async fn read_resource_specs_jfm_is_not_found() {
        let uri = ResourceUri::parse("omni-dev://specs/jfm").unwrap();
        let err = read_resource(&uri, "omni-dev://specs/jfm")
            .await
            .expect_err("specs/jfm was removed");
        assert!(err.to_string().contains("unknown spec `jfm`"));
    }
}
