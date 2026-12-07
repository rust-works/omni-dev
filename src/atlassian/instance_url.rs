//! Validation of the Atlassian instance URL.
//!
//! The instance URL reaches omni-dev from `atlassian auth login`,
//! `ATLASSIAN_INSTANCE_URL` (environment or settings), `--instance` and
//! `OMNI_DEV_ATLASSIAN_INSTANCE`. Every source goes through
//! [`validate_instance_url`] before credentials are sent to it, so a URL
//! without a scheme, a browser address pasted in, or a plain `http://` site
//! is refused with a message naming the fix instead of failing later with an
//! unrelated error, or sending the credentials in clear text.

use std::net::IpAddr;

use anyhow::{bail, Result};
use url::{Host, Url};

use crate::utils::env::{truthy_var, EnvSource};

/// Environment variable / settings key that permits `http://` instance URLs.
///
/// For a Server/Data Center site that is only reachable over plain HTTP on a
/// private network. It never applies to Atlassian Cloud (`*.atlassian.net` or
/// legacy `*.jira.com`).
pub const ALLOW_INSECURE_HTTP_ENV: &str = "OMNI_DEV_ATLASSIAN_ALLOW_INSECURE_HTTP";

/// Whether [`ALLOW_INSECURE_HTTP_ENV`] is set to a truthy value in `env`.
pub(crate) fn allow_insecure_http(env: &impl EnvSource) -> bool {
    truthy_var(env, ALLOW_INSECURE_HTTP_ENV)
}

/// Checks an instance URL and returns it as the `url` crate normalises it,
/// without trailing slashes: the form requests are built from.
///
/// Refuses, with a message that says how to fix it:
/// - a URL without a scheme, or with a scheme other than `https` or `http`;
/// - a URL without a host, or with a user name or password;
/// - a query string or fragment;
/// - a path on an Atlassian Cloud (`*.atlassian.net`, `*.jira.com`) host, which
///   has none (other hosts keep theirs: it is the Server/Data Center context
///   path);
/// - `http://` on a Cloud host, always, and on any other host unless
///   `allow_insecure_http` is set. A loopback host (`localhost`, `127.0.0.0/8`,
///   `::1`) may use `http://`: the request does not leave the machine.
pub fn validate_instance_url(raw: &str, allow_insecure_http: bool) -> Result<String> {
    let raw_trimmed = raw.trim();
    if raw_trimmed.is_empty() {
        bail!("Instance URL is required, e.g. https://example.atlassian.net");
    }
    // Checked before anything echoes the URL, so a password is never printed.
    if has_user_info(raw_trimmed) {
        bail!(
            "Instance URL must not contain a user name or password; \
             configure them as credentials instead"
        );
    }
    let trimmed = trim_trailing_slashes(raw_trimmed);
    // Messages echo the URL without its query or fragment, which may carry
    // a secret (`?access_token=...`), since errors reach the request log.
    let shown = display_url(trimmed);
    if !trimmed.contains("://") {
        bail!(
            "Instance URL `{shown}` does not start with https://; use \
             `https://{}`",
            without_malformed_scheme(shown)
        );
    }
    let url = Url::parse(trimmed)
        .map_err(|e| anyhow::anyhow!("Instance URL `{shown}` is invalid: {e}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        bail!(
            "Instance URL must not contain a user name or password; \
             configure them as credentials instead"
        );
    }
    let Some(host) = url.host() else {
        bail!("Instance URL `{shown}` has no host");
    };
    let scheme = url.scheme();
    if scheme != "https" && scheme != "http" {
        bail!(
            "Instance URL `{shown}` must start with https:// \
             (found `{scheme}://`)"
        );
    }
    let cloud = is_cloud_host(&host);
    if url.query().is_some() || url.fragment().is_some() {
        let suggested_scheme = if cloud { "https" } else { scheme };
        bail!(
            "Instance URL `{shown}` has a query string or fragment; \
             use the site address only, e.g. `{}`",
            site_root(&url, suggested_scheme)
        );
    }
    if cloud && !matches!(url.path(), "" | "/") {
        bail!(
            "Instance URL `{shown}` has a path (`{}`), but Atlassian \
             Cloud sites have none; use `{}`",
            url.path(),
            site_root(&url, "https")
        );
    }
    if scheme == "http" {
        if cloud {
            bail!(
                "Instance URL `{shown}` uses http://, which would send \
                 your credentials unencrypted; use `{}`",
                site_root(&url, "https")
            );
        }
        if !allow_insecure_http && !is_loopback(&host) {
            bail!(
                "Instance URL `{shown}` uses http://, which would send \
                 your credentials unencrypted; use https://, or set \
                 {ALLOW_INSECURE_HTTP_ENV}=1 for a site on a trusted private network"
            );
        }
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// Sanitizes a raw instance URL for display in status reports: returns `None`
/// when the URL contains embedded userinfo (so a password is never printed),
/// and strips any query string or fragment (which may carry tokens) and
/// redundant trailing slashes.
pub(crate) fn sanitize_instance_url_for_display(raw: &str) -> Option<String> {
    let raw_trimmed = raw.trim();
    if raw_trimmed.is_empty() || has_user_info(raw_trimmed) {
        return None;
    }
    let shown = display_url(raw_trimmed);
    if shown.is_empty() {
        None
    } else {
        Some(shown.to_string())
    }
}

/// Strips trailing `/` characters without eating the `://` of a degenerate
/// scheme-only input such as `"https://"`.
fn trim_trailing_slashes(s: &str) -> &str {
    let stripped = s.trim_end_matches('/');
    if s.contains("://") && !stripped.contains("://") {
        s
    } else {
        stripped
    }
}

/// `s` without any query string or fragment (which may carry a secret) and
/// without redundant trailing slashes.
fn display_url(s: &str) -> &str {
    let before_qf = s.trim().split(['?', '#']).next().unwrap_or_default();
    trim_trailing_slashes(before_qf)
}

/// `s` without a leading `http`/`https` scheme that lacks its `://`, as in
/// `https:/host` or `https//host`; otherwise `s` itself.
fn without_malformed_scheme(s: &str) -> &str {
    let lower = s.to_ascii_lowercase();
    for scheme in ["https", "http"] {
        if lower.starts_with(scheme) {
            let rest = &s[scheme.len()..];
            if rest.starts_with([':', '/', '\\']) {
                return rest.trim_start_matches(':').trim_start_matches(['/', '\\']);
            }
        }
    }
    s
}

/// Whether the authority of `s` (after any `scheme://` and extra leading `/`
/// or `\` that WHATWG URL parsing ignores, or after a malformed scheme, up to
/// the first `/`, `\`, `?` or `#`) has a `user[:password]@` part.
fn has_user_info(s: &str) -> bool {
    let rest = match s.split_once("://") {
        Some((_, after)) => after.trim_start_matches(['/', '\\']),
        None => without_malformed_scheme(s).trim_start_matches(['/', '\\']),
    };
    rest.split(['/', '\\', '?', '#'])
        .next()
        .is_some_and(|authority| authority.contains('@'))
}

/// `<scheme>://host[:port]` of `url`.
fn site_root(url: &Url, scheme: &str) -> String {
    let mut root = format!("{scheme}://{}", url.host_str().unwrap_or_default());
    if let Some(port) = url.port() {
        root.push_str(&format!(":{port}"));
    }
    root
}

/// Domains whose sites are all Atlassian Cloud: `atlassian.net`, and the
/// legacy `jira.com`.
const CLOUD_DOMAINS: [&str; 2] = ["atlassian.net", "jira.com"];

/// Whether `host` is an Atlassian Cloud site (in [`CLOUD_DOMAINS`]).
fn is_cloud_host(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => {
            let domain = domain.trim_end_matches('.').to_ascii_lowercase();
            CLOUD_DOMAINS.iter().any(|cloud| {
                domain == *cloud
                    || domain
                        .strip_suffix(cloud)
                        .is_some_and(|sub| sub.ends_with('.'))
            })
        }
        Host::Ipv4(_) | Host::Ipv6(_) => false,
    }
}

/// Whether `host` is this machine: `localhost` or a loopback address.
fn is_loopback(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => IpAddr::V4(*ip).is_loopback(),
        Host::Ipv6(ip) => IpAddr::V6(*ip).is_loopback(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_support::env::MapEnv;

    fn ok(raw: &str) -> String {
        validate_instance_url(raw, false).unwrap()
    }

    fn err(raw: &str, allow: bool) -> String {
        validate_instance_url(raw, allow).unwrap_err().to_string()
    }

    #[test]
    fn accepts_and_trims_https_sites() {
        assert_eq!(
            ok("https://example.atlassian.net"),
            "https://example.atlassian.net"
        );
        assert_eq!(
            ok("  https://example.atlassian.net//  "),
            "https://example.atlassian.net"
        );
        assert_eq!(
            ok("https://jira.example.com:8443/jira/"),
            "https://jira.example.com:8443/jira"
        );
    }

    #[test]
    fn refuses_a_url_without_a_scheme_and_shows_the_fix() {
        let msg = err("example.atlassian.net", false);
        assert!(msg.contains("does not start with https://"), "{msg}");
        assert!(msg.contains("`https://example.atlassian.net`"), "{msg}");
        // `host:port` parses as a scheme in the URL grammar; still no scheme.
        let msg = err("localhost:8080", false);
        assert!(msg.contains("`https://localhost:8080`"), "{msg}");
        // A query string is never echoed: it may hold a secret.
        let msg = err("example.atlassian.net/?access_token=hunter2", false);
        assert!(!msg.contains("hunter2"), "{msg}");
        assert!(msg.contains("use `https://example.atlassian.net`"), "{msg}");
        // A mistyped scheme is replaced, not prefixed.
        for raw in [
            "https:/example.atlassian.net",
            "https//example.atlassian.net",
            "HTTP:example.atlassian.net",
        ] {
            let msg = err(raw, false);
            assert!(msg.contains("use `https://example.atlassian.net`"), "{msg}");
        }
        let msg = err("httpbin.example.com", false);
        assert!(msg.contains("use `https://httpbin.example.com`"), "{msg}");
    }

    #[test]
    fn refuses_empty_other_schemes_and_missing_hosts() {
        assert!(err("   ", false).contains("required"));
        assert!(err("ftp://example.com", false).contains("must start with https://"));
        assert!(err("https://:443", false).contains("is invalid"));
        assert!(err("file:///etc/passwd", false).contains("has no host"));
        // Degenerate scheme-only inputs must report empty host, not `use https://`.
        for raw in ["https://", "https:///", "http://"] {
            let msg = err(raw, false);
            assert!(msg.contains("empty host"), "{raw}: {msg}");
            assert!(!msg.contains("use `https://`"), "{raw}: {msg}");
        }
    }

    #[test]
    fn refuses_user_info_without_echoing_it() {
        for raw in [
            "https://me:hunter2@example.atlassian.net",
            "https:///user:hunter2@example.atlassian.net",
            "http:///user:hunter2@example.atlassian.net",
            r"https://\user:hunter2@example.atlassian.net",
            r"https:\\user:hunter2@example.atlassian.net",
            "https:/user:hunter2@example.atlassian.net",
            "me:hunter2@example.atlassian.net",
        ] {
            let msg = err(raw, false);
            assert!(msg.contains("user name or password"), "{raw}: {msg}");
            assert!(!msg.contains("hunter2"), "{raw}: {msg}");
        }
        assert!(err("https://me@jira.example.com", false).contains("user name"));
        // An `@` in the path is not user info.
        assert_eq!(
            ok("https://jira.example.com/@team"),
            "https://jira.example.com/@team"
        );
    }

    #[test]
    fn refuses_query_strings_and_fragments() {
        let msg = err(
            "https://example.atlassian.net/browse/PROJ-1?focusedCommentId=1",
            false,
        );
        assert!(msg.contains("query string or fragment"), "{msg}");
        assert!(!msg.contains("focusedCommentId"), "{msg}");
        assert!(msg.contains("`https://example.atlassian.net`"), "{msg}");
        // An http:// Cloud URL with a query/fragment still suggests https://.
        let msg = err("http://example.atlassian.net/browse/PROJ-1?x=1", true);
        assert!(msg.contains("query string or fragment"), "{msg}");
        assert!(msg.contains("`https://example.atlassian.net`"), "{msg}");
        assert!(err("https://jira.example.com/jira#top", false).contains("fragment"));
    }

    #[test]
    fn refuses_a_path_on_a_cloud_site_and_names_it() {
        let msg = err(
            "https://example.atlassian.net/jira/software/projects/PROJ/boards/1",
            false,
        );
        assert!(
            msg.contains("(`/jira/software/projects/PROJ/boards/1`)"),
            "{msg}"
        );
        assert!(msg.contains("use `https://example.atlassian.net`"), "{msg}");
        assert!(err("https://EXAMPLE.Atlassian.NET/wiki", false).contains("has a path"));
        assert!(err("https://example.jira.com/secure", false).contains("has a path"));
        assert!(err("http://example.jira.com", true).contains("unencrypted"));
        // The fix for an http:// Cloud address with a path is https.
        let msg = err("http://example.atlassian.net/wiki", true);
        assert!(msg.contains("use `https://example.atlassian.net`"), "{msg}");
    }

    #[test]
    fn keeps_a_server_context_path() {
        assert_eq!(
            ok("https://example.com/confluence"),
            "https://example.com/confluence"
        );
        // A look-alike domain is not Cloud.
        assert_eq!(
            ok("https://notatlassian.net/jira"),
            "https://notatlassian.net/jira"
        );
        assert_eq!(ok("https://myjira.com/jira"), "https://myjira.com/jira");
    }

    #[test]
    fn returns_the_url_as_requests_will_use_it() {
        // A trailing backslash is a path separator to the parser: the Cloud
        // check sees no path, so the base must not keep it either.
        assert_eq!(
            ok("https://example.atlassian.net\\"),
            "https://example.atlassian.net"
        );
        assert_eq!(
            ok("https://EXAMPLE.atlassian.net:443/"),
            "https://example.atlassian.net"
        );
        assert_eq!(
            ok("https://jira.example.com/my\tjira/"),
            "https://jira.example.com/myjira"
        );
    }

    #[test]
    fn refuses_http_on_cloud_even_with_the_opt_in() {
        for allow in [false, true] {
            let msg = err("http://example.atlassian.net", allow);
            assert!(msg.contains("unencrypted"), "{msg}");
            assert!(msg.contains("use `https://example.atlassian.net`"), "{msg}");
            assert!(!msg.contains(ALLOW_INSECURE_HTTP_ENV), "{msg}");
        }
    }

    #[test]
    fn refuses_http_elsewhere_unless_opted_in() {
        let msg = err("http://jira.internal:8080/jira", false);
        assert!(msg.contains("unencrypted"), "{msg}");
        assert!(
            msg.contains("OMNI_DEV_ATLASSIAN_ALLOW_INSECURE_HTTP=1"),
            "{msg}"
        );
        assert_eq!(
            validate_instance_url("http://jira.internal:8080/jira/", true).unwrap(),
            "http://jira.internal:8080/jira"
        );
    }

    #[test]
    fn allows_http_to_loopback_without_the_opt_in() {
        for raw in [
            "http://127.0.0.1:12345",
            "http://127.1.2.3",
            "http://localhost:8080/jira",
            "http://LOCALHOST",
            "http://[::1]:9000",
        ] {
            assert!(validate_instance_url(raw, false).is_ok(), "{raw}");
        }
        // A name that merely starts with localhost is not loopback.
        assert!(err("http://localhost.example.com", false).contains("unencrypted"));
    }

    #[test]
    fn opt_in_is_read_as_a_boolean() {
        assert!(!allow_insecure_http(&MapEnv::new()));
        assert!(allow_insecure_http(
            &MapEnv::new().with(ALLOW_INSECURE_HTTP_ENV, "1")
        ));
        assert!(allow_insecure_http(
            &MapEnv::new().with(ALLOW_INSECURE_HTTP_ENV, "true")
        ));
        assert!(!allow_insecure_http(
            &MapEnv::new().with(ALLOW_INSECURE_HTTP_ENV, "0")
        ));
    }
}
