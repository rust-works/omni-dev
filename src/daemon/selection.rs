//! Build-time selection of which default-registry services the daemon hosts.
//!
//! By default the daemon hosts every service (see
//! [`build_default_registry`](super::build_default_registry)). An operator can
//! narrow that to a subset — e.g. only `worktrees`, with no Snowflake auth
//! machinery and no browser-bridge TCP planes — via the `daemon run --services`
//! flag or the [`SERVICES_ENV`] environment variable.
//!
//! The selection is resolved at daemon **build** time and gates each service's
//! construction and registration; [`ServiceRegistry`](super::registry::ServiceRegistry)
//! stays append-only, so a *runtime* enable/disable toggle remains a follow-up
//! (#1318).
//!
//! Because launchd/systemd `exec` a fixed `daemon run` command with a minimal
//! environment, a shell env var never reaches a service-managed daemon; `daemon
//! start`/`restart` therefore bake the resolved selection into the generated
//! plist / unit as a `--services a,b,c` argument (see [`ServiceSelection::to_csv`]).

use anyhow::{bail, Result};
use clap::ValueEnum;

use super::services::{bridge, sessions, snowflake, worktrees};

/// Environment variable naming the service subset the daemon should host
/// (comma-separated canonical names). Honored by a manually-run `daemon run`;
/// overridden by an explicit `--services` flag.
pub const SERVICES_ENV: &str = "OMNI_DEV_DAEMON_SERVICES";

/// Canonical name of the removed Anthropic gateway daemon service (#2302).
///
/// Still accepted by `--services` (hidden from help) and [`SERVICES_ENV`] so
/// launchd plists and systemd units written before the removal do not fail to
/// parse on upgrade; it logs a warning and hosts nothing.
pub const REMOVED_GATEWAY_SERVICE_NAME: &str = "anthropic-gateway";

/// One of the daemon's default-registry services.
///
/// The `#[value(name = …)]` strings are the services' canonical
/// `SERVICE_NAME`s, so `--services`, the `status` op, and the control-socket
/// wire name all agree (guarded by a drift test below). The test-only `echo`
/// service is intentionally excluded — it is never in the default registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum DaemonServiceKind {
    /// The browser bridge (`browser-bridge`).
    #[value(name = "browser-bridge")]
    Bridge,
    /// The Snowflake query service (`snowflake`).
    #[value(name = "snowflake")]
    Snowflake,
    /// The cross-window worktrees registry (`worktrees`).
    #[value(name = "worktrees")]
    Worktrees,
    /// The Claude Code sessions tracker (`sessions`).
    #[value(name = "sessions")]
    Sessions,
    /// Removed Anthropic Messages gateway (`anthropic-gateway`, #2302).
    ///
    /// Accepted for backwards compatibility with pre-upgrade launchd plists
    /// and systemd units; hidden from help, warns, and hosts nothing.
    #[value(name = "anthropic-gateway", hide = true)]
    Gateway,
}

impl DaemonServiceKind {
    /// Every active selectable kind, in canonical registration order.
    pub const ALL: [Self; 4] = [
        Self::Bridge,
        Self::Snowflake,
        Self::Worktrees,
        Self::Sessions,
    ];

    /// Whether this variant names a removed service kept only for backwards
    /// compatibility with installed service units.
    #[must_use]
    pub fn is_removed(self) -> bool {
        matches!(self, Self::Gateway)
    }

    /// The service's canonical name — identical to its `SERVICE_NAME` constant
    /// and its clap value name.
    pub fn to_name(self) -> &'static str {
        match self {
            Self::Bridge => bridge::SERVICE_NAME,
            Self::Snowflake => snowflake::SERVICE_NAME,
            Self::Worktrees => worktrees::SERVICE_NAME,
            Self::Sessions => sessions::SERVICE_NAME,
            Self::Gateway => REMOVED_GATEWAY_SERVICE_NAME,
        }
    }

    /// Resolves a canonical service name to its kind, or `None` for an unknown
    /// token. Recognises the removed [`REMOVED_GATEWAY_SERVICE_NAME`] so
    /// callers can warn and avoid silently falling back to hosting everything.
    fn from_name(name: &str) -> Option<Self> {
        if name == REMOVED_GATEWAY_SERVICE_NAME {
            return Some(Self::Gateway);
        }
        Self::ALL.into_iter().find(|k| k.to_name() == name)
    }
}

/// A comma-joined list of every active selectable service name, for warning text.
fn known_names() -> String {
    DaemonServiceKind::ALL
        .iter()
        .map(|k| k.to_name())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Which default-registry services a daemon should host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServiceSelection {
    /// Host every active selectable service — the default when nothing is specified.
    All,
    /// Host exactly these active services (deduped, first-seen order, non-empty).
    Only(Vec<DaemonServiceKind>),
    /// Host no selectable services (e.g. a selection naming only the removed
    /// `anthropic-gateway`). Never silently escalates to [`All`](Self::All).
    None,
}

impl ServiceSelection {
    /// Whether `kind` is hosted under this selection.
    pub fn includes(&self, kind: DaemonServiceKind) -> bool {
        if kind.is_removed() {
            return false;
        }
        match self {
            Self::All => true,
            Self::Only(kinds) => kinds.contains(&kind),
            Self::None => false,
        }
    }

    /// Rejects [`ServiceSelection::None`] before baking or launching a daemon.
    ///
    /// `to_csv()` has no valid `--services` representation for an empty
    /// selection, so launchers (`daemon start`, `daemon restart`, plist/unit
    /// renderers, and detached spawn) must call this rather than silently
    /// omitting `--services` and turning the daemon into [`All`](Self::All).
    pub fn ensure_launchable(&self) -> Result<()> {
        if matches!(self, Self::None) {
            bail!(
                "no active daemon services selected: `{REMOVED_GATEWAY_SERVICE_NAME}` has been \
                 removed in favour of airmate (https://github.com/rust-works/airmate). Run \
                 `omni-dev daemon stop` to unload any existing unit, or start the daemon without \
                 `{REMOVED_GATEWAY_SERVICE_NAME}`."
            );
        }
        Ok(())
    }

    /// The selection as a `--services` CSV value: `Some("a,b")` for a subset,
    /// `None` when hosting everything (so the launcher bakes no argument) or
    /// nothing (callers must gate with [`ensure_launchable`](Self::ensure_launchable)
    /// before calling this).
    pub fn to_csv(&self) -> Option<String> {
        match self {
            Self::All | Self::None => None,
            Self::Only(kinds) => Some(
                kinds
                    .iter()
                    .map(|k| k.to_name())
                    .collect::<Vec<_>>()
                    .join(","),
            ),
        }
    }

    /// Resolves the selection from the CLI flag values and an optional env-var
    /// value. Pure (no environment access) so it is unit-testable.
    ///
    /// Precedence: a non-empty `flag` wins outright; otherwise the `env` CSV is
    /// parsed (blank and unknown tokens are warn-and-skipped); an empty result
    /// means host everything ([`ServiceSelection::All`]), unless the removed
    /// `anthropic-gateway` was the only recognised service — in which case
    /// [`ServiceSelection::None`] is returned so it never silently turns into
    /// hosting everything (#2302).
    pub fn resolve(flag: &[DaemonServiceKind], env: Option<&str>) -> Self {
        if !flag.is_empty() {
            return Self::from_kinds(flag.iter().copied());
        }
        if let Some(raw) = env {
            let mut kinds = Vec::new();
            for token in raw.split(',') {
                let token = token.trim();
                if token.is_empty() {
                    continue;
                }
                if let Some(kind) = DaemonServiceKind::from_name(token) {
                    kinds.push(kind);
                } else {
                    tracing::warn!(
                        "ignoring unknown service `{token}` in {SERVICES_ENV} (known: {})",
                        known_names()
                    );
                }
            }
            if !kinds.is_empty() {
                return Self::from_kinds(kinds.into_iter());
            }
        }
        Self::All
    }

    /// Reads [`SERVICES_ENV`] and delegates to [`resolve`](Self::resolve). Used by
    /// `daemon run` (build side) and `daemon start` (bake side).
    pub fn from_flag_or_env(flag: &[DaemonServiceKind]) -> Self {
        Self::resolve(flag, std::env::var(SERVICES_ENV).ok().as_deref())
    }

    /// The selection a running daemon reported in its `status`, for `daemon
    /// restart`'s subset-preserving path.
    ///
    /// A daemon that reports `hosts_all` says outright whether it hosts
    /// everything (#2226). An older one does not, so its service names are
    /// read instead ([`from_service_names`](Self::from_service_names)).
    pub fn from_running<'a>(
        names: impl IntoIterator<Item = &'a str>,
        hosts_all: Option<bool>,
    ) -> Self {
        match hosts_all {
            Some(true) => Self::All,
            Some(false) => {
                let kinds: Vec<DaemonServiceKind> = names
                    .into_iter()
                    .filter_map(DaemonServiceKind::from_name)
                    .collect();
                if kinds.is_empty() {
                    // The daemon explicitly reported `hosts_all = false` with
                    // no active selectable services (e.g. an upgraded
                    // gateway-only daemon); never escalate to `All`.
                    Self::None
                } else {
                    Self::from_kinds(kinds.into_iter())
                }
            }
            None => Self::from_service_names(names),
        }
    }

    /// Builds a selection from live service names, for a daemon too old to
    /// report `hosts_all`. Unknown names are ignored; an empty result means
    /// host everything, unless only the removed `anthropic-gateway` was named
    /// (which resolves to [`ServiceSelection::None`]).
    pub fn from_service_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
        Self::from_kinds(names.into_iter().filter_map(DaemonServiceKind::from_name))
    }

    /// Dedupes active `kinds` preserving first-seen order, warning and
    /// dropping any removed service ([`DaemonServiceKind::Gateway`]).
    ///
    /// - If only removed services were present, returns [`None`](Self::None) so
    ///   an old `--services anthropic-gateway` unit or env var never silently
    ///   escalates to hosting everything (#2302).
    /// - If no services were present at all, returns [`All`](Self::All).
    /// - If every active selectable service is present, collapses to
    ///   [`All`](Self::All) so a full daemon bakes no `--services` argument and
    ///   a future selectable service still auto-enables on `restart` (#1352).
    fn from_kinds(kinds: impl Iterator<Item = DaemonServiceKind>) -> Self {
        let mut seen: Vec<DaemonServiceKind> = Vec::new();
        let mut saw_removed = false;
        for k in kinds {
            if k.is_removed() {
                saw_removed = true;
                continue;
            }
            if !seen.contains(&k) {
                seen.push(k);
            }
        }
        if saw_removed {
            tracing::warn!(
                "daemon service `{REMOVED_GATEWAY_SERVICE_NAME}` has been removed in favour of \
                 airmate (https://github.com/rust-works/airmate); ignoring it"
            );
        }
        if seen.is_empty() {
            if saw_removed {
                Self::None
            } else {
                Self::All
            }
        } else if seen.len() == DaemonServiceKind::ALL.len() {
            Self::All
        } else {
            Self::Only(seen)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use DaemonServiceKind::*;

    #[test]
    fn value_names_match_the_service_constants() {
        // The clap value name, `to_name()`, and each service's `SERVICE_NAME`
        // must all agree, so `--services`, `status`, and the wire name never
        // drift apart.
        for (kind, expected) in [
            (Bridge, bridge::SERVICE_NAME),
            (Snowflake, snowflake::SERVICE_NAME),
            (Worktrees, worktrees::SERVICE_NAME),
            (Sessions, sessions::SERVICE_NAME),
            (Gateway, REMOVED_GATEWAY_SERVICE_NAME),
        ] {
            assert_eq!(kind.to_name(), expected);
            let possible = kind.to_possible_value().unwrap();
            assert_eq!(
                possible.get_name(),
                expected,
                "clap value name drifted from SERVICE_NAME for {kind:?}"
            );
            assert_eq!(
                possible.is_hide_set(),
                kind.is_removed(),
                "clap hide state mismatch for {kind:?}"
            );
        }
    }

    #[test]
    fn flag_wins_over_env() {
        assert_eq!(
            ServiceSelection::resolve(&[Worktrees], Some("sessions")),
            ServiceSelection::Only(vec![Worktrees])
        );
    }

    #[test]
    fn env_is_read_when_the_flag_is_empty() {
        assert_eq!(
            ServiceSelection::resolve(&[], Some("worktrees,sessions")),
            ServiceSelection::Only(vec![Worktrees, Sessions])
        );
    }

    #[test]
    fn unknown_and_blank_env_tokens_are_skipped() {
        assert_eq!(
            ServiceSelection::resolve(&[], Some(" worktrees , bogus ,, sessions ")),
            ServiceSelection::Only(vec![Worktrees, Sessions])
        );
    }

    #[test]
    fn an_empty_or_all_unknown_selection_is_all() {
        assert_eq!(ServiceSelection::resolve(&[], None), ServiceSelection::All);
        assert_eq!(
            ServiceSelection::resolve(&[], Some("")),
            ServiceSelection::All
        );
        assert_eq!(
            ServiceSelection::resolve(&[], Some("nope,also-nope")),
            ServiceSelection::All
        );
    }

    #[test]
    fn selections_are_deduped_in_first_seen_order() {
        assert_eq!(
            ServiceSelection::resolve(&[Sessions, Worktrees, Sessions], None),
            ServiceSelection::Only(vec![Sessions, Worktrees])
        );
        assert_eq!(
            ServiceSelection::resolve(&[], Some("worktrees,worktrees")),
            ServiceSelection::Only(vec![Worktrees])
        );
    }

    #[test]
    fn a_full_known_set_collapses_to_all() {
        // Naming every active selectable service is equivalent to `All`, so it
        // bakes no `--services` argument (#1352 review) — whether it arrives via
        // the flag, the env var, or a running daemon's status names (which also
        // carry the always-on `github` service, dropped as non-selectable).
        assert_eq!(
            ServiceSelection::resolve(&[Bridge, Snowflake, Worktrees, Sessions], None),
            ServiceSelection::All
        );
        assert_eq!(
            ServiceSelection::resolve(&[Bridge, Snowflake, Worktrees, Sessions, Gateway], None),
            ServiceSelection::All
        );
        assert_eq!(
            ServiceSelection::resolve(&[], Some("browser-bridge,snowflake,worktrees,sessions")),
            ServiceSelection::All
        );
        assert_eq!(
            ServiceSelection::resolve(
                &[],
                Some("browser-bridge,snowflake,worktrees,sessions,anthropic-gateway")
            ),
            ServiceSelection::All
        );
        assert_eq!(
            ServiceSelection::from_service_names([
                "browser-bridge",
                "snowflake",
                "worktrees",
                "sessions",
                "github",
            ]),
            ServiceSelection::All
        );
        // A full set collapses even when it arrives out of order or with repeats.
        assert_eq!(
            ServiceSelection::resolve(&[Sessions, Worktrees, Snowflake, Bridge, Bridge], None),
            ServiceSelection::All
        );
    }

    #[test]
    fn removed_gateway_is_dropped_and_gateway_only_becomes_none() {
        // Mixed with active services: gateway is dropped and the rest remain.
        assert_eq!(
            ServiceSelection::resolve(&[Worktrees, Gateway], None),
            ServiceSelection::Only(vec![Worktrees])
        );
        assert_eq!(
            ServiceSelection::resolve(&[], Some("worktrees,anthropic-gateway")),
            ServiceSelection::Only(vec![Worktrees])
        );
        assert_eq!(
            ServiceSelection::from_service_names(["worktrees", "anthropic-gateway"]),
            ServiceSelection::Only(vec![Worktrees])
        );

        // Gateway alone: never silently turns into `All` (#2302).
        assert_eq!(
            ServiceSelection::resolve(&[Gateway], None),
            ServiceSelection::None
        );
        assert_eq!(
            ServiceSelection::resolve(&[Gateway, Gateway], None),
            ServiceSelection::None
        );
        assert_eq!(
            ServiceSelection::resolve(&[], Some("anthropic-gateway")),
            ServiceSelection::None
        );
        assert_eq!(
            ServiceSelection::resolve(&[], Some("bogus,anthropic-gateway")),
            ServiceSelection::None
        );
        assert_eq!(
            ServiceSelection::from_service_names(["anthropic-gateway"]),
            ServiceSelection::None
        );
    }

    #[test]
    fn a_reported_selection_wins_over_the_names() {
        // `hosts_all: Some(true)` stays `All` even when only a subset of names
        // is reported.
        assert_eq!(
            ServiceSelection::from_running(["worktrees"], Some(true)),
            ServiceSelection::All
        );
        // `hosts_all: Some(false)` preserves a proper subset.
        assert_eq!(
            ServiceSelection::from_running(["worktrees", "sessions", "github"], Some(false)),
            ServiceSelection::Only(vec![Worktrees, Sessions])
        );
        // `hosts_all: Some(false)` with all four active services collapses to `All`.
        assert_eq!(
            ServiceSelection::from_running(
                ["browser-bridge", "snowflake", "worktrees", "sessions"],
                Some(false)
            ),
            ServiceSelection::All
        );
        // `hosts_all: Some(false)` with only the removed gateway or only `github`
        // preserves an empty selection instead of escalating to `All`.
        assert_eq!(
            ServiceSelection::from_running(["anthropic-gateway", "github"], Some(false)),
            ServiceSelection::None
        );
        assert_eq!(
            ServiceSelection::from_running(["github"], Some(false)),
            ServiceSelection::None
        );
        // An old daemon (no `hosts_all`) falls back to the names.
        assert_eq!(
            ServiceSelection::from_running(
                ["browser-bridge", "snowflake", "worktrees", "sessions"],
                None
            ),
            ServiceSelection::All
        );
    }

    #[test]
    fn to_csv_round_trips_and_omits_for_all_and_none() {
        assert_eq!(
            ServiceSelection::Only(vec![Worktrees, Sessions]).to_csv(),
            Some("worktrees,sessions".to_string())
        );
        assert_eq!(ServiceSelection::All.to_csv(), None);
        assert_eq!(ServiceSelection::None.to_csv(), None);
    }

    #[test]
    fn ensure_launchable_rejects_only_none() {
        ServiceSelection::All.ensure_launchable().unwrap();
        ServiceSelection::Only(vec![Worktrees])
            .ensure_launchable()
            .unwrap();
        let err = ServiceSelection::None.ensure_launchable().unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("anthropic-gateway"), "{msg}");
        assert!(msg.contains("airmate"), "{msg}");
    }

    #[test]
    fn includes_matches_membership_and_never_includes_removed_gateway() {
        assert!(ServiceSelection::All.includes(Bridge));
        assert!(!ServiceSelection::All.includes(Gateway));
        let only = ServiceSelection::Only(vec![Worktrees]);
        assert!(only.includes(Worktrees));
        assert!(!only.includes(Bridge));
        assert!(!only.includes(Gateway));
        for kind in DaemonServiceKind::ALL {
            assert!(!ServiceSelection::None.includes(kind));
        }
        assert!(!ServiceSelection::None.includes(Gateway));
    }

    #[test]
    fn from_service_names_maps_and_ignores_unknowns() {
        assert_eq!(
            ServiceSelection::from_service_names(["worktrees", "browser-bridge"]),
            ServiceSelection::Only(vec![Worktrees, Bridge])
        );
        // Unknown names are dropped; an all-unknown or empty list is `All`.
        assert_eq!(
            ServiceSelection::from_service_names(["mystery"]),
            ServiceSelection::All
        );
        assert_eq!(
            ServiceSelection::from_service_names(std::iter::empty::<&str>()),
            ServiceSelection::All
        );
    }
}
