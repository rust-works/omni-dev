//! Atlassian configuration helpers kept for migrating to
//! [jiraiya](https://github.com/rust-works/jiraiya).
//!
//! All Jira, Confluence, JFM, and ADF functionality moved to jiraiya (#2298).
//! This module retains only what `omni-dev atlassian migrate secrets` needs:
//! the credential key constants in [`auth`], instance URL validation in
//! [`instance_url`], and the migration engine in `migrate`.

pub mod auth;
pub mod instance_url;
pub(crate) mod migrate;
