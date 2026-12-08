//! Atlassian credential environment variable and settings keys.
//!
//! Retained for `omni-dev atlassian migrate secrets` after the Jira and
//! Confluence integrations moved to
//! [jiraiya](https://github.com/rust-works/jiraiya) (#2298).

/// Environment variable / settings key for the Atlassian instance URL.
pub const ATLASSIAN_INSTANCE_URL: &str = "ATLASSIAN_INSTANCE_URL";

/// Environment variable / settings key for the Atlassian user email.
pub const ATLASSIAN_EMAIL: &str = "ATLASSIAN_EMAIL";

/// Environment variable / settings key for the Atlassian API token.
pub const ATLASSIAN_API_TOKEN: &str = "ATLASSIAN_API_TOKEN";

/// Legacy environment variable that overrode the Atlassian instance URL.
///
/// Read by `omni-dev atlassian migrate secrets` as a fallback when neither
/// `~/.omni-dev/settings.json` nor `ATLASSIAN_INSTANCE_URL` supplies a site.
pub const ATLASSIAN_INSTANCE_OVERRIDE_ENV: &str = "OMNI_DEV_ATLASSIAN_INSTANCE";

/// Environment variable / settings key for a Server/Data Center PAT.
pub const ATLASSIAN_PAT: &str = "ATLASSIAN_PAT";
