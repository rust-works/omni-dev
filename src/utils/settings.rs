//! Settings and configuration utilities.
//!
//! This module provides functionality to read settings from $HOME/.omni-dev/settings.json
//! and use them as a fallback for environment variables.
//!
//! It also owns the write side: [`Settings::upsert_env_vars_in`] and
//! [`Settings::remove_env_vars_in`] (plus their base-`env` shorthands
//! [`Settings::upsert_env_vars`] / [`Settings::remove_env_vars`]) are the only
//! production paths that mutate the settings file. Writes target the active
//! profile's `env` when a profile is given, mirroring the read-side isolation
//! of [`Settings::resolve_with`] (issue #1116). Because the `env` maps hold
//! credentials, every write is hardened: parent directory
//! `0700`, file `0600`, re-tightened on each write (issue #1128).

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::utils::env::{EnvSource, SecretTriple, SystemEnv};
use crate::utils::secret_env;

/// Where a resolved environment value came from, for provenance reporting
/// (issue #1143).
///
/// An ambient setting — a shell export or a `settings.json` `env` entry — is
/// sticky across invocations, so warnings about security-sensitive values
/// (e.g. the claude-cli escape hatches) name the source to distinguish a
/// deliberate one-off flag from a forgotten persistent setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvValueSource {
    /// Exported into the process environment by a command-line flag during
    /// this invocation (see `AiBackendArgs::apply`).
    CliFlag,
    /// The process environment (a shell export or inherited variable).
    ProcessEnv,
    /// The base `env` map in `$HOME/.omni-dev/settings.json`.
    SettingsEnv,
    /// The named profile's `env` map in `$HOME/.omni-dev/settings.json`.
    SettingsProfile(String),
}

impl fmt::Display for EnvValueSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CliFlag => write!(f, "command-line flag"),
            Self::ProcessEnv => write!(f, "process environment variable (e.g. a shell export)"),
            Self::SettingsEnv => write!(f, "the env map in $HOME/.omni-dev/settings.json"),
            Self::SettingsProfile(name) => {
                write!(
                    f,
                    "the profile '{name}' env map in $HOME/.omni-dev/settings.json"
                )
            }
        }
    }
}

/// Env-var keys that `AiBackendArgs::apply` exported from command-line
/// flags this invocation. Additive-only, written once at startup, so readers
/// can attribute a process-env hit to the flag that set it rather than to an
/// ambient shell export. Not an env-mutation seam: tests exercise the sourced
/// resolvers through their injected `from_cli_flag` parameter instead.
static CLI_FLAG_EXPORTS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Records that `key` was exported into the process environment by a
/// command-line flag, so [`get_env_var_sourced`] reports
/// [`EnvValueSource::CliFlag`] for it instead of
/// [`EnvValueSource::ProcessEnv`].
pub fn note_cli_flag_export(key: &str) {
    // Recover from poisoning rather than losing provenance: the set is
    // insert-only, so a panicked writer cannot leave it inconsistent.
    let mut set = CLI_FLAG_EXPORTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    set.insert(key.to_string());
}

/// Returns whether `key` was exported by a command-line flag this invocation.
#[must_use]
pub fn exported_by_cli_flag(key: &str) -> bool {
    CLI_FLAG_EXPORTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(key)
}

/// Environment variable that selects the active profile, mirroring `AWS_PROFILE`.
///
/// Read from the **raw** process environment only (never through the profile
/// fallback, which would be circular); the `--profile` flag propagates its value
/// here in `Cli::propagate_profile_flag`.
pub const PROFILE_ENV_VAR: &str = "OMNI_DEV_PROFILE";

/// A named credential/config bundle inside `settings.json` — its own `env` map,
/// selected per invocation via `--profile` / `OMNI_DEV_PROFILE`.
#[derive(Debug, Default, Deserialize)]
pub struct Profile {
    /// Environment variable overrides applied when this profile is active.
    #[serde(default)]
    pub env: HashMap<String, String>,
}

/// The `mcp` section of `settings.json` — defaults for the `omni-dev-mcp`
/// server (issue #620).
///
/// Every field is optional; an unset field falls back to the built-in default,
/// so an absent `mcp` block preserves the server's behaviour byte-for-byte. See
/// [`Settings::load_mcp`] for the loader and `crate::mcp` for the wiring.
#[derive(Debug, Default, Deserialize)]
pub struct McpSettings {
    /// Default AI model for the `ai_chat` tool, used when the tool's own
    /// `model` parameter is absent. Falls back to the model registry default.
    #[serde(default)]
    pub default_model: Option<String>,

    /// Default tracing directive for the server (e.g. `"info"`,
    /// `"omni_dev::mcp=debug"`). `RUST_LOG` overrides this when set; the
    /// built-in fallback is `"warn"`.
    #[serde(default)]
    pub log_level: Option<String>,

    /// Default cap, in bytes, on an MCP tool response before it is truncated.
    /// Falls back to the server's built-in `DEFAULT_MAX_RESPONSE_BYTES`
    /// (100 KB). A value of `0` disables truncation.
    #[serde(default)]
    pub max_response_bytes: Option<usize>,
}

/// Defaults for the long-lived daemon, independent of the launcher's environment.
#[derive(Debug, Default, Deserialize)]
pub struct DaemonSettings {
    /// Tracing directive (e.g. `"info"` or `"omni_dev::sessions=debug"`).
    /// A valid `RUST_LOG` overrides this; the built-in fallback is `"info"`.
    #[serde(default)]
    pub log_level: Option<String>,

    /// Size cap on `daemon.log`, the file the launchd and detached-spawn daemon
    /// writes its output to: a byte count or a string such as `"64mb"` (`kb`,
    /// `mb`, `gb`; binary units). Over it, the daemon keeps the log's tail in
    /// `daemon.log.1` and truncates the file (#2304). Falls back to 64 MiB; `0`
    /// removes the cap.
    #[serde(default)]
    pub log_max_size: Option<ByteSizeSetting>,
}

/// A byte size in `settings.json`: a bare number, or a string with a unit
/// (`"64mb"`).
///
/// Any other JSON value (`-1`, `1.5`, `true`) lands in [`Other`](Self::Other)
/// instead of failing the parse: a bad value for one daemon knob must not make
/// the whole settings file unreadable, which would drop every profile and
/// credential for the daemon. The consumer warns and uses its default.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum ByteSizeSetting {
    /// A count of bytes.
    Bytes(u64),
    /// A size with an optional unit, parsed by the request log's size parser.
    Text(String),
    /// Any other JSON value; not a size.
    Other(serde_json::Value),
}

/// Settings loaded from $HOME/.omni-dev/settings.json.
#[derive(Debug, Default, Deserialize)]
pub struct Settings {
    /// Environment variable overrides — the default bundle, consulted only when
    /// **no** profile is active.
    #[serde(default)]
    pub env: HashMap<String, String>,

    /// Named profiles. Selecting one replaces the base `env` in the fallback
    /// chain (isolated / AWS-faithful); see [`Settings::resolve_with`].
    #[serde(default)]
    pub profiles: HashMap<String, Profile>,

    /// MCP server defaults (issue #620); an absent block yields
    /// [`McpSettings::default`].
    #[serde(default)]
    pub mcp: McpSettings,

    /// Daemon tracing defaults; an absent section preserves the built-in filter.
    #[serde(default)]
    pub daemon: DaemonSettings,
}

/// Returns the active profile name from `raw` (the process environment), or
/// `None` when `OMNI_DEV_PROFILE` is unset or empty.
///
/// Reads the **raw** env only, so it is pure over the injected source and never
/// resolves through the profile fallback.
pub fn active_profile_from<E: EnvSource>(raw: &E) -> Option<String> {
    raw.var(PROFILE_ENV_VAR).filter(|s| !s.is_empty())
}

/// Renders ` (profile '<name>')` for credential-store CLI messages, or the
/// empty string when no profile is active — so `auth login`/`logout` output
/// names the env map it actually wrote to (issue #1116).
#[must_use]
pub fn profile_suffix(profile: Option<&str>) -> String {
    profile.map_or_else(String::new, |name| format!(" (profile '{name}')"))
}

/// An [`EnvSource`](crate::utils::env::EnvSource) with the settings/profile
/// fallback — the value form of [`get_env_var`].
///
/// Reads the real process environment first, then the active profile's `env`
/// (or the base `env` when no profile is active) in
/// `$HOME/.omni-dev/settings.json`.
///
/// Pass `&SettingsEnv::load()` from a thin production wrapper; tests inject a
/// pure `MapEnv` into the same `*_with(&impl EnvSource, …)` seam instead of
/// mutating the process environment.
#[derive(Debug, Default)]
pub struct SettingsEnv {
    settings: Settings,
    active_profile: Option<String>,
}

impl SettingsEnv {
    /// Loads settings from the default location, falling back to an empty
    /// settings map if they are absent or unreadable (env-only behaviour),
    /// warning first if the file exists but fails to parse (issue #1744).
    /// The active profile is read from `OMNI_DEV_PROFILE`.
    pub fn load() -> Self {
        Self::load_with_profile(active_profile_from(&SystemEnv).as_deref())
    }

    /// Like [`load`](Self::load) but with the active profile supplied
    /// explicitly — for tests and embedders that select a profile without
    /// setting `OMNI_DEV_PROFILE` in the process environment.
    pub fn load_with_profile(profile: Option<&str>) -> Self {
        Self {
            settings: Settings::load_or_warn_default(),
            active_profile: profile.map(str::to_string),
        }
    }

    /// Wraps an already-loaded [`Settings`], skipping the disk read/parse
    /// [`load`](Self::load)/[`load_with_profile`](Self::load_with_profile)
    /// perform — for callers that already loaded `Settings` and would
    /// otherwise discard it just to re-read the same file a second time
    /// (issue #1533).
    pub fn from_settings(settings: Settings, profile: Option<&str>) -> Self {
        Self {
            settings,
            active_profile: profile.map(str::to_string),
        }
    }
}

impl EnvSource for SettingsEnv {
    fn var(&self, key: &str) -> Option<String> {
        self.settings
            .resolve_with(&SystemEnv, self.active_profile.as_deref(), key)
    }

    fn var_triple(&self, key: &str, file_key: &str, command_key: &str) -> SecretTriple {
        self.settings.resolve_triple_with(
            &SystemEnv,
            self.active_profile.as_deref(),
            key,
            file_key,
            command_key,
        )
    }
}

/// A borrowed [`SettingsEnv`]: the settings/profile fallback over an
/// already-loaded [`Settings`], for callers that keep using the `Settings`
/// afterwards. Built by [`Settings::env_source`].
#[derive(Debug)]
pub struct SettingsEnvRef<'a> {
    settings: &'a Settings,
    active_profile: Option<String>,
}

impl EnvSource for SettingsEnvRef<'_> {
    fn var(&self, key: &str) -> Option<String> {
        self.settings
            .resolve_with(&SystemEnv, self.active_profile.as_deref(), key)
    }

    fn var_triple(&self, key: &str, file_key: &str, command_key: &str) -> SecretTriple {
        self.settings.resolve_triple_with(
            &SystemEnv,
            self.active_profile.as_deref(),
            key,
            file_key,
            command_key,
        )
    }
}

/// Process-wide de-duplication for [`Settings::load_or_warn_default`]'s
/// warning (issue #1744). Remembers the last failure warned about: a repeat
/// of the same failure is silent, while a successful load forgets it — so a
/// long-lived process (the daemon, the MCP server) warns afresh if the file is
/// fixed and later broken again, even with an identical error.
struct LoadWarnDedup(Mutex<Option<String>>);

impl LoadWarnDedup {
    const fn new() -> Self {
        Self(Mutex::new(None))
    }

    /// Records one load's outcome (`None` = success, `Some` = the failure's
    /// message) and returns whether that failure should be warned about.
    fn observe(&self, failure: Option<&str>) -> bool {
        let mut last = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match failure {
            None => {
                *last = None;
                false
            }
            Some(message) if last.as_deref() == Some(message) => false,
            Some(message) => {
                *last = Some(message.to_string());
                true
            }
        }
    }
}

static LOAD_WARN_DEDUP: LoadWarnDedup = LoadWarnDedup::new();

/// Warns that settings failed to load and defaults are being used, unless
/// `dedup` has already reported this exact failure. Takes the dedup as a
/// parameter so a test can assert the once-only behaviour on a private one.
fn warn_settings_fallback(dedup: &LoadWarnDedup, message: &str) {
    if dedup.observe(Some(message)) {
        tracing::warn!(
            "{message}; falling back to default settings for this invocation — \
             any settings.json configuration is being ignored"
        );
    }
}

/// What is wrong with a settings file's contents, and where, without quoting
/// any of them: the file holds credentials, and serde_json's type errors
/// repeat the offending value (issue #2281).
pub(crate) fn describe_parse_error(error: &serde_json::Error) -> String {
    use serde_json::error::Category;
    match error.classify() {
        // serde_json's texts for these are fixed.
        Category::Syntax | Category::Eof => error.to_string(),
        // Only the leading words are matched, and none of the text is kept.
        Category::Data | Category::Io => {
            let message = error.to_string();
            let kind = ["invalid type", "invalid value", "duplicate field"]
                .into_iter()
                .find(|kind| message.starts_with(kind))
                .unwrap_or("unexpected data");
            format!("{kind} at line {} column {}", error.line(), error.column())
        }
    }
}

/// Whether `key` is a registered secret, so it has a `_FILE` companion.
fn is_secret_env_var(key: &str) -> bool {
    secret_env::SECRET_ENV_VARS.contains(&key)
}

/// Refuses to overwrite a registered secret that `env` fetches through its
/// `<NAME>_COMMAND` companion (ADR-0090). Unlike a `_FILE` companion, which a
/// login replaces (ADR-0089), the command names a store the user chose
/// precisely to keep the secret out of settings.json; writing the new value
/// there in plaintext would silently undo that. An empty value counts as
/// unset, as everywhere else.
fn refuse_secret_commands<'a>(
    env: &serde_json::Map<String, serde_json::Value>,
    keys: impl Iterator<Item = &'a str>,
    profile: Option<&str>,
) -> Result<()> {
    for key in keys.filter(|key| is_secret_env_var(key)) {
        let command_var = secret_env::command_var_name(key);
        let set = env
            .get(&command_var)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|v| !v.is_empty());
        if set {
            let map = match profile {
                Some(name) => format!("profiles.{name}.env"),
                None => "env".to_string(),
            };
            anyhow::bail!(
                "{key} is fetched by {command_var} in the {map} map of settings.json, so a login \
                 would replace it with a plaintext value there and nothing was saved; store the \
                 new value in the store {command_var} reads, or remove {command_var} first"
            );
        }
    }
    Ok(())
}

impl Settings {
    /// Loads settings from the default location.
    pub fn load() -> Result<Self> {
        let settings_path = Self::get_settings_path()?;
        Self::load_from_path(&settings_path)
    }

    /// Loads settings from the default location, warning and falling back to
    /// [`Settings::default`] if the file exists but fails to read or parse —
    /// the disk boundary every non-`Result` call site shares (issue #1744).
    /// A *missing* file is not an error and never warns (see
    /// [`Self::load_from_path`]).
    ///
    /// The warning fires once per distinct failure per process, not once per
    /// call: a single command loads settings several times (client creation,
    /// then each helper), and repeating an identical warning
    /// for every read buried the refusal it explains. A successful load resets
    /// this, so a long-lived process warns again if the file breaks again.
    pub fn load_or_warn_default() -> Self {
        match Self::load() {
            Ok(settings) => {
                LOAD_WARN_DEDUP.observe(None);
                settings
            }
            Err(e) => {
                warn_settings_fallback(&LOAD_WARN_DEDUP, &format!("{e:#}"));
                Self::default()
            }
        }
    }

    /// Loads just the [`mcp`](McpSettings) section, warning and falling back
    /// to its defaults when the settings file is absent or unreadable — so
    /// the MCP server always boots even with a malformed `settings.json`
    /// (issue #620), same warn-then-default contract as
    /// [`Self::load_or_warn_default`] (issue #1744).
    pub fn load_mcp() -> McpSettings {
        Self::load_or_warn_default().mcp
    }

    /// Loads daemon defaults with the shared warn-and-default contract.
    pub fn load_daemon() -> DaemonSettings {
        Self::load_or_warn_default().daemon
    }

    /// Records a bootstrap settings failure after tracing has been installed.
    /// Shares deduplication with later settings reads in the same process.
    pub fn warn_bootstrap_failure(message: &str) {
        warn_settings_fallback(&LOAD_WARN_DEDUP, message);
    }

    /// Loads settings from a specific path.
    ///
    /// # Errors
    ///
    /// When the file exists but cannot be read or parsed. The error names the
    /// file and where the problem is, never any of its contents, which hold
    /// credentials.
    pub fn load_from_path<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref();

        // If file doesn't exist, return default settings
        if !path.exists() {
            return Ok(Self::default());
        }

        // Read and parse the settings file
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read settings file: {}", path.display()))?;

        serde_json::from_str::<Self>(&content)
            .map_err(|e| anyhow::Error::msg(describe_parse_error(&e)))
            .with_context(|| format!("Failed to parse settings file: {}", path.display()))
    }

    /// Returns the default settings path.
    pub fn get_settings_path() -> Result<PathBuf> {
        let home_dir = dirs::home_dir().context("Failed to determine home directory")?;

        Ok(home_dir.join(".omni-dev").join("settings.json"))
    }

    /// Returns an environment variable with fallback to settings, honouring the
    /// active profile from `OMNI_DEV_PROFILE`.
    pub fn get_env_var(&self, key: &str) -> Option<String> {
        self.resolve_with(&SystemEnv, active_profile_from(&SystemEnv).as_deref(), key)
    }

    /// Isolated / AWS-faithful resolution: `raw` (the process environment) wins;
    /// then the active profile's `env` if `active` is set, else the base `env`.
    /// The base map is **not** consulted when a profile is active, so a missing
    /// key fails loud rather than silently reusing a default credential against
    /// the wrong tenant.
    ///
    /// This is the pure seam: production wrappers pass `&SystemEnv`; tests pass
    /// a `MapEnv` and an explicit `active`, mutating no process-global state.
    pub fn resolve_with<E: EnvSource>(
        &self,
        raw: &E,
        active: Option<&str>,
        key: &str,
    ) -> Option<String> {
        self.resolve_with_source(raw, active, key)
            .map(|(value, _)| value)
    }

    /// Resolves `key`, `file_key` and `command_key` **as a triple from one
    /// layer**, for the secret resolver ([`crate::utils::secret_env`],
    /// ADR-0089, ADR-0090): the raw environment's triple if it sets any member
    /// (even to an empty value, which neutralises the lower layers exactly as
    /// [`Settings::resolve_with`] does); otherwise the active profile's `env`
    /// triple, or the base `env` triple when no profile is active. So
    /// `NAME_FILE` in the process env overrides `NAME` in settings.json, while
    /// two members in one layer are left for the resolver to reject.
    pub fn resolve_triple_with<E: EnvSource>(
        &self,
        raw: &E,
        active: Option<&str>,
        key: &str,
        file_key: &str,
        command_key: &str,
    ) -> SecretTriple {
        let raw_triple = (raw.var(key), raw.var(file_key), raw.var(command_key));
        if raw_triple.0.is_some() || raw_triple.1.is_some() || raw_triple.2.is_some() {
            return raw_triple;
        }
        let layer = match active {
            Some(name) => self.profiles.get(name).map(|p| &p.env),
            None => Some(&self.env),
        };
        layer.map_or((None, None, None), |env| {
            (
                env.get(key).cloned(),
                env.get(file_key).cloned(),
                env.get(command_key).cloned(),
            )
        })
    }

    /// An [`EnvSource`] over these settings with the process environment in
    /// front and the active profile read from `OMNI_DEV_PROFILE` — the
    /// borrowed form of [`SettingsEnv`], for the secret resolver.
    #[must_use]
    pub fn env_source(&self) -> SettingsEnvRef<'_> {
        SettingsEnvRef {
            settings: self,
            active_profile: active_profile_from(&SystemEnv),
        }
    }

    /// Like [`Settings::resolve_with`], but also reports which layer supplied
    /// the value: the raw process environment, the active profile's `env`, or
    /// the base `env` (issue #1143). Same precedence, same profile isolation.
    ///
    /// A [`EnvValueSource::CliFlag`] attribution is layered on top by
    /// [`get_env_var_sourced`], which knows about flag exports; this resolver
    /// only distinguishes what it can see.
    pub fn resolve_with_source<E: EnvSource>(
        &self,
        raw: &E,
        active: Option<&str>,
        key: &str,
    ) -> Option<(String, EnvValueSource)> {
        if let Some(value) = raw.var(key) {
            return Some((value, EnvValueSource::ProcessEnv));
        }
        match active {
            Some(name) => self
                .profiles
                .get(name)
                .and_then(|p| p.env.get(key).cloned())
                .map(|value| (value, EnvValueSource::SettingsProfile(name.to_string()))),
            None => self
                .env
                .get(key)
                .cloned()
                .map(|value| (value, EnvValueSource::SettingsEnv)),
        }
    }

    /// Merges the given key/value pairs into the base `env` object of the
    /// settings file at `path` — [`Settings::upsert_env_vars_in`] with no
    /// profile.
    pub fn upsert_env_vars(path: &Path, vars: &[(&str, &str)]) -> Result<()> {
        Self::upsert_env_vars_in(path, None, vars)
    }

    /// Merges the given key/value pairs into the `env` object targeted by
    /// `profile` — `profiles.<name>.env` when `Some`, the base `env` when
    /// `None` — creating the file, its parent directory, and any missing
    /// intermediate objects as needed. Writes therefore land where
    /// [`Settings::resolve_with`] will look for them (issue #1116).
    ///
    /// A `profile` absent from the file is created rather than rejected; the
    /// CLI validates the active profile before dispatch, so this only affects
    /// library callers.
    ///
    /// The file is read and written as a generic JSON value, so every other
    /// field (other profiles, unknown keys) is preserved verbatim. Because the
    /// `env` maps hold credentials, the write is hardened: parent directory
    /// `0700`, file `0600` (see [`write_settings`]).
    pub fn upsert_env_vars_in(
        path: &Path,
        profile: Option<&str>,
        vars: &[(&str, &str)],
    ) -> Result<()> {
        Self::replace_env_vars_in(path, profile, vars, &[])
    }

    /// Replaces keys and removes obsolete credentials in one settings write.
    ///
    /// Preserves unrelated settings, rejects selected secret helpers before any
    /// mutation, and removes obsolete secrets' file and command companions.
    pub(crate) fn replace_env_vars_in(
        path: &Path,
        profile: Option<&str>,
        vars: &[(&str, &str)],
        remove: &[&str],
    ) -> Result<()> {
        let mut settings_value = read_or_default_settings(path)?;

        let env = ensure_env_object(&mut settings_value, profile)?;
        refuse_secret_commands(env, vars.iter().map(|(key, _)| *key), profile)?;
        for key in remove {
            env.remove(*key);
            if is_secret_env_var(key) {
                env.remove(&secret_env::file_var_name(key));
                env.remove(&secret_env::command_var_name(key));
            }
        }
        for (key, value) in vars {
            env.insert(
                (*key).to_string(),
                serde_json::Value::String((*value).to_string()),
            );
            // A registered secret's `_FILE` companion in the same map would
            // make every later read a same-layer conflict (ADR-0089), so the
            // value just written replaces it.
            if is_secret_env_var(key) {
                env.remove(&secret_env::file_var_name(key));
            }
        }

        write_settings(path, &settings_value)
    }

    /// Fails when any of the registered secrets in `keys` is fetched through
    /// a `<NAME>_COMMAND`, either in the `env` object targeted by `profile`
    /// (the check [`Settings::upsert_env_vars_in`] applies before writing) or
    /// in the process environment `raw`, which outranks whatever a login would
    /// write there and would silently shadow it. Exposed so an interactive
    /// login can refuse *before* it spends a browser flow on a token it would
    /// then be unable to use (ADR-0090). A missing file or map passes.
    pub fn ensure_secrets_replaceable(
        path: &Path,
        profile: Option<&str>,
        keys: &[&str],
        raw: &impl EnvSource,
    ) -> Result<()> {
        for key in keys.iter().copied().filter(|key| is_secret_env_var(key)) {
            let command_var = secret_env::command_var_name(key);
            if raw.var(&command_var).is_some_and(|v| !v.is_empty()) {
                anyhow::bail!(
                    "{key} is fetched by {command_var}, which is set in the environment and \
                     would shadow anything a login saved, so nothing was saved; store the new \
                     value in the store {command_var} reads, or unset {command_var} first"
                );
            }
        }
        if !path.exists() {
            return Ok(());
        }
        let mut settings_value = read_or_default_settings(path)?;
        match env_object_mut(&mut settings_value, profile) {
            Some(env) => refuse_secret_commands(env, keys.iter().copied(), profile),
            None => Ok(()),
        }
    }

    /// Removes the given keys from the base `env` object of the settings file
    /// at `path` — [`Settings::remove_env_vars_in`] with no profile.
    pub fn remove_env_vars(path: &Path, keys: &[&str]) -> Result<bool> {
        Self::remove_env_vars_in(path, None, keys)
    }

    /// Removes the given keys from the `env` object targeted by `profile`
    /// (`profiles.<name>.env` when `Some`, the base `env` when `None`),
    /// leaving all other settings — including the same keys in other env
    /// maps — intact.
    ///
    /// Returns `true` if any key was present in the targeted map and removed
    /// (the file is rewritten, hardened as in
    /// [`Settings::upsert_env_vars_in`]), `false` when the file did not
    /// exist, the targeted map was absent, or it contained none of the keys
    /// (the file is left untouched).
    pub fn remove_env_vars_in(path: &Path, profile: Option<&str>, keys: &[&str]) -> Result<bool> {
        if !path.exists() {
            return Ok(false);
        }
        let mut settings_value = read_or_default_settings(path)?;

        let mut removed = false;
        if let Some(env) = env_object_mut(&mut settings_value, profile) {
            for key in keys {
                if env.remove(*key).is_some() {
                    removed = true;
                }
                // Logging out must not leave a registered secret still
                // resolvable through its `_FILE` or `_COMMAND` companion
                // (ADR-0089, ADR-0090).
                if is_secret_env_var(key) {
                    for companion in [
                        secret_env::file_var_name(key),
                        secret_env::command_var_name(key),
                    ] {
                        if env.remove(&companion).is_some() {
                            removed = true;
                        }
                    }
                }
            }
        }

        if removed {
            write_settings(path, &settings_value)?;
        }
        Ok(removed)
    }

    /// Validates that `name` is a known profile, returning a hard error that
    /// lists the known profiles (sorted) otherwise. Called once at the CLI
    /// boundary so a typo never silently falls back to base credentials.
    pub fn validate_profile(&self, name: &str) -> Result<()> {
        if self.profiles.contains_key(name) {
            return Ok(());
        }
        let known = if self.profiles.is_empty() {
            "(none)".to_string()
        } else {
            let mut names: Vec<&str> = self.profiles.keys().map(String::as_str).collect();
            names.sort_unstable();
            names.join(", ")
        };
        Err(anyhow::anyhow!(
            "unknown profile '{name}'; known profiles: {known}"
        ))
    }
}

/// Navigates `root` to the env object targeted by `profile` — the base `env`
/// when `None`, `profiles.<name>.env` when `Some`. Thin specialization of
/// [`ensure_object_at`] for the two-level `env`/`profiles.<name>.env` shape.
fn ensure_env_object<'a>(
    root: &'a mut serde_json::Value,
    profile: Option<&str>,
) -> Result<&'a mut serde_json::Map<String, serde_json::Value>> {
    match profile {
        Some(name) => ensure_object_at(root, &["profiles", name, "env"]),
        None => ensure_object_at(root, &["env"]),
    }
}

/// Navigates `root` to the env object targeted by `profile`, or `None` when
/// any node on the way is absent or not an object. Thin specialization of
/// [`object_at_mut`] for the two-level `env`/`profiles.<name>.env` shape.
fn env_object_mut<'a>(
    root: &'a mut serde_json::Value,
    profile: Option<&str>,
) -> Option<&'a mut serde_json::Map<String, serde_json::Value>> {
    match profile {
        Some(name) => object_at_mut(root, &["profiles", name, "env"]),
        None => object_at_mut(root, &["env"]),
    }
}

/// Navigates `root` through each of `segments` in turn, creating missing
/// intermediate objects and replacing non-object nodes along the way, and
/// returns the object at the end of the path. The creating counterpart of
/// [`object_at_mut`], for upserts. Generalizes what were previously two
/// hardcoded two-level walks (`env`, `profiles.<name>.env`) to an arbitrary
/// depth, so a further settings substructure reuses the same file-handling
/// code rather than duplicating it.
fn ensure_object_at<'a>(
    root: &'a mut serde_json::Value,
    segments: &[&str],
) -> Result<&'a mut serde_json::Map<String, serde_json::Value>> {
    let mut current = root;
    for segment in segments {
        if !current
            .get(*segment)
            .is_some_and(serde_json::Value::is_object)
        {
            current[*segment] = serde_json::json!({});
        }
        current = current
            .get_mut(*segment)
            .context("Internal error: target key missing immediately after being created")?;
    }
    current
        .as_object_mut()
        .context("Internal error: target key is not an object after initialization")
}

/// Navigates `root` through each of `segments` in turn, or returns `None`
/// when any node on the way is absent or not an object. The non-creating
/// counterpart of [`ensure_object_at`], for removals.
fn object_at_mut<'a>(
    root: &'a mut serde_json::Value,
    segments: &[&str],
) -> Option<&'a mut serde_json::Map<String, serde_json::Value>> {
    let mut current = root;
    for segment in segments {
        current = current.get_mut(*segment)?;
    }
    current.as_object_mut()
}

/// Reads and parses the settings file at `path` as a generic JSON value
/// (preserving unknown fields), or returns `{}` when the file does not exist.
fn read_or_default_settings(path: &Path) -> Result<serde_json::Value> {
    if path.exists() {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        serde_json::from_str(&content)
            .map_err(|e| anyhow::Error::msg(describe_parse_error(&e)))
            .with_context(|| format!("Failed to parse {}", path.display()))
    } else {
        Ok(serde_json::json!({}))
    }
}

/// The single hardened write site for the settings file: creates the parent
/// directory `0700`, writes the pretty-printed JSON through a `0600` handle
/// (no window where a fresh file is world-readable), and re-tightens a
/// pre-existing looser-permission file on every write (issue #1128).
fn write_settings(path: &Path, value: &serde_json::Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            crate::daemon::paths::ensure_dir_0700(parent)?;
        }
    }
    let formatted =
        serde_json::to_string_pretty(value).context("Failed to serialize settings JSON")?;
    write_file_0600(path, &formatted)
        .with_context(|| format!("Failed to write {}", path.display()))?;
    crate::daemon::paths::set_file_0600(path)?;
    Ok(())
}

/// Creates/truncates `path` with owner-only (`0600`) permissions on Unix.
#[cfg(unix)]
fn write_file_0600(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(contents.as_bytes())
}

/// Non-Unix fallback: a plain write ([`set_file_0600`](crate::daemon::paths::set_file_0600)
/// is a no-op there too).
#[cfg(not(unix))]
fn write_file_0600(path: &Path, contents: &str) -> std::io::Result<()> {
    fs::write(path, contents)
}

/// Returns an environment variable with fallback to settings, honouring the
/// active profile from `OMNI_DEV_PROFILE`.
pub fn get_env_var(key: &str) -> Result<String> {
    get_env_var_with(&SystemEnv, Settings::load, key)
}

/// Like [`get_env_var`], but also reports where the value came from.
///
/// The source is a command-line flag export, the process environment, or a
/// settings.json `env` map (issue #1143) — for warnings about
/// security-sensitive values (e.g. the claude-cli escape hatches) that
/// should name their source.
pub fn get_env_var_sourced(key: &str) -> Result<(String, EnvValueSource)> {
    get_env_var_sourced_with(&SystemEnv, Settings::load, exported_by_cli_flag(key), key)
}

/// Pure core of [`get_env_var`]: [`get_env_var_sourced_with`] with the source
/// dropped.
fn get_env_var_with<E, F>(env: &E, load: F, key: &str) -> Result<String>
where
    E: EnvSource,
    F: FnOnce() -> Result<Settings>,
{
    get_env_var_sourced_with(env, load, false, key).map(|(value, _)| value)
}

/// Pure core of [`get_env_var_sourced`]: `env` is the raw source, `load`
/// produces the settings lazily — it is invoked only on a raw-env miss,
/// preserving the no-disk fast path — and `from_cli_flag` says whether a flag
/// exported `key` this invocation (injected so tests never touch the
/// process-global flag registry). Tests inject a `MapEnv` and a closure
/// returning `Ok`/`Err` to cover both the resolved and load-failure branches
/// without touching disk.
fn get_env_var_sourced_with<E, F>(
    env: &E,
    load: F,
    from_cli_flag: bool,
    key: &str,
) -> Result<(String, EnvValueSource)>
where
    E: EnvSource,
    F: FnOnce() -> Result<Settings>,
{
    // A raw process-env hit short-circuits without loading settings from disk.
    // A flag export always lands in the process env, so the flag attribution
    // only ever applies on this branch.
    if let Some(value) = env.var(key) {
        let source = if from_cli_flag {
            EnvValueSource::CliFlag
        } else {
            EnvValueSource::ProcessEnv
        };
        return Ok((value, source));
    }
    match load() {
        Ok(settings) => settings
            .resolve_with_source(env, active_profile_from(env).as_deref(), key)
            .ok_or_else(|| anyhow::anyhow!("Environment variable not found: {key}")),
        Err(err) => {
            // If we couldn't load settings, just return the original env var error
            Err(anyhow::anyhow!("Environment variable not found: {key}").context(err))
        }
    }
}

/// Tries multiple environment variables with fallback to settings.
pub fn get_env_vars(keys: &[&str]) -> Result<String> {
    // patchcov: coverage ignore reason="process-bound: binds the real process env and the settings file on disk; get_env_vars_with is the tested core"
    get_env_vars_with(&SystemEnv, Settings::load, keys)
} // patchcov: coverage end

/// Pure core of [`get_env_vars`]: the first of `keys` that resolves wins.
fn get_env_vars_with<E, F>(env: &E, load: F, keys: &[&str]) -> Result<String>
where
    E: EnvSource,
    F: Fn() -> Result<Settings>,
{
    for key in keys {
        if let Ok(value) = get_env_var_with(env, &load, key) {
            return Ok(value);
        }
    }

    Err(anyhow::anyhow!(
        "None of the environment variables found: {keys:?}"
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    #[test]
    fn daemon_log_max_size_accepts_a_number_or_a_string() {
        let size = |json: &str| {
            serde_json::from_str::<super::Settings>(json)
                .unwrap()
                .daemon
                .log_max_size
        };
        assert_eq!(size("{}"), None);
        assert_eq!(
            size(r#"{"daemon":{"log_max_size":1048576}}"#),
            Some(super::ByteSizeSetting::Bytes(1_048_576))
        );
        assert_eq!(
            size(r#"{"daemon":{"log_max_size":"64mb"}}"#),
            Some(super::ByteSizeSetting::Text("64mb".to_string()))
        );
        // A value that is no size must not fail the whole settings file.
        for bad in ["-1", "1.5", "true", "[1]", "null"] {
            let parsed = size(&format!(r#"{{"daemon":{{"log_max_size":{bad}}}}}"#));
            assert!(
                matches!(parsed, None | Some(super::ByteSizeSetting::Other(_))),
                "{bad}: {parsed:?}"
            );
        }
    }

    #[test]
    fn daemon_settings_are_optional_and_accept_directives() {
        for json in ["{}", r#"{"daemon":{}}"#] {
            let settings: super::Settings = serde_json::from_str(json).unwrap();
            assert!(settings.daemon.log_level.is_none());
        }
        let settings: super::Settings =
            serde_json::from_str(r#"{"daemon":{"log_level":"info,omni_dev::sessions=debug"}}"#)
                .unwrap();
        assert_eq!(
            settings.daemon.log_level.as_deref(),
            Some("info,omni_dev::sessions=debug")
        );
    }

    use super::*;
    use crate::test_support::env::MapEnv;
    use std::env;
    use std::fs;
    use tempfile::TempDir;

    /// Serialises a test that points `HOME` at a fresh tempdir (so
    /// `Settings::load()` reads a `settings.json` the test wrote) on the
    /// crate-wide [`crate::test_support::HOME_ENV_MUTEX`], and restores `HOME`
    /// and `OMNI_DEV_PROFILE` when dropped.
    struct HomeGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        home: Option<String>,
        profile: Option<String>,
        dir: TempDir,
    }

    impl HomeGuard {
        fn take() -> Self {
            let lock = crate::test_support::HOME_ENV_MUTEX
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let guard = Self {
                _lock: lock,
                home: env::var("HOME").ok(),
                profile: env::var(PROFILE_ENV_VAR).ok(),
                dir: TempDir::new().unwrap(),
            };
            env::set_var("HOME", guard.dir.path());
            env::remove_var(PROFILE_ENV_VAR);
            guard
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            for (key, value) in [("HOME", &self.home), (PROFILE_ENV_VAR, &self.profile)] {
                match value {
                    Some(v) => env::set_var(key, v),
                    None => env::remove_var(key),
                }
            }
        }
    }

    /// Builds a `Settings` with a base `env` and one profile, for the pure
    /// resolver tests (no disk, no process env).
    fn settings_with_profile() -> Settings {
        let mut base = HashMap::new();
        base.insert("ATLASSIAN_EMAIL".to_string(), "base@x.com".to_string());
        base.insert("SHARED".to_string(), "base-shared".to_string());

        let mut work_env = HashMap::new();
        work_env.insert("ATLASSIAN_EMAIL".to_string(), "me@work.com".to_string());

        let mut profiles = HashMap::new();
        profiles.insert("work".to_string(), Profile { env: work_env });

        Settings {
            env: base,
            profiles,
            ..Settings::default()
        }
    }

    #[test]
    fn settings_load_from_path() {
        // Create a temporary directory (use current dir to avoid TMPDIR issues in tarpaulin)
        let temp_dir = {
            std::fs::create_dir_all("tmp").ok();
            TempDir::new_in("tmp").unwrap()
        };
        let settings_path = temp_dir.path().join("settings.json");

        // Create a test settings file
        let settings_json = r#"{
            "env": {
                "TEST_VAR": "test_value",
                "CLAUDE_API_KEY": "test_api_key"
            }
        }"#;
        fs::write(&settings_path, settings_json).unwrap();

        // Load settings
        let settings = Settings::load_from_path(&settings_path).unwrap();

        // Check env vars
        assert_eq!(settings.env.get("TEST_VAR").unwrap(), "test_value");
        assert_eq!(settings.env.get("CLAUDE_API_KEY").unwrap(), "test_api_key");
    }

    #[test]
    fn load_warn_dedup_warns_once_per_distinct_failure() {
        let dedup = LoadWarnDedup::new();
        assert!(dedup.observe(Some("broken A")));
        assert!(!dedup.observe(Some("broken A")), "a repeat is silent");
        assert!(dedup.observe(Some("broken B")), "a new failure warns");
        assert!(!dedup.observe(Some("broken B")));
    }

    #[test]
    fn load_warn_dedup_rewarns_after_a_successful_load() {
        // A long-lived process must warn again if the file is fixed and then
        // broken again, even with an identical error message.
        let dedup = LoadWarnDedup::new();
        assert!(dedup.observe(Some("broken")));
        assert!(!dedup.observe(None), "a success never warns");
        assert!(dedup.observe(Some("broken")));
    }

    #[test]
    fn load_or_warn_default_warns_and_falls_back_when_settings_json_fails_to_parse() {
        // The shared loader every non-`Result` call site now uses (issue
        // #1744) — a missing settings.json resolves to defaults with no
        // warning (the ordinary case); this covers "file exists but doesn't
        // parse", which must warn rather than silently drop configuration.
        let guard = HomeGuard::take();
        let settings_dir = guard.dir.path().join(".omni-dev");
        fs::create_dir_all(&settings_dir).unwrap();
        fs::write(settings_dir.join("settings.json"), "{not valid json").unwrap();

        let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
            let settings = Settings::load_or_warn_default();
            assert!(settings.env.is_empty());
            assert!(settings.profiles.is_empty());
        });
        assert!(logs.contains("settings.json"), "{logs}");
    }

    #[test]
    fn load_daemon_reads_the_daemon_section_of_settings_json() {
        let guard = HomeGuard::take();
        let settings_dir = guard.dir.path().join(".omni-dev");
        fs::create_dir_all(&settings_dir).unwrap();
        fs::write(
            settings_dir.join("settings.json"),
            r#"{"daemon":{"log_level":"omni_dev::sessions=debug"}}"#,
        )
        .unwrap();

        assert_eq!(
            Settings::load_daemon().log_level.as_deref(),
            Some("omni_dev::sessions=debug")
        );
    }

    #[test]
    fn load_daemon_warns_and_falls_back_when_settings_json_fails_to_parse() {
        let guard = HomeGuard::take();
        let settings_dir = guard.dir.path().join(".omni-dev");
        fs::create_dir_all(&settings_dir).unwrap();
        fs::write(settings_dir.join("settings.json"), "{not valid json").unwrap();

        let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
            assert!(Settings::load_daemon().log_level.is_none());
        });
        assert!(logs.contains("settings.json"), "{logs}");
    }

    #[test]
    fn a_settings_fallback_is_warned_about_once_per_distinct_failure() {
        let dedup = LoadWarnDedup::new();
        let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
            warn_settings_fallback(&dedup, "broken A");
            warn_settings_fallback(&dedup, "broken A");
            warn_settings_fallback(&dedup, "broken B");
        });
        assert_eq!(logs.matches("broken A").count(), 1, "{logs}");
        assert_eq!(logs.matches("broken B").count(), 1, "{logs}");
        assert!(logs.contains("falling back to default settings"), "{logs}");
    }

    /// Issue #2281: the file holds credentials, so a parse error says what kind
    /// of mistake is where, and quotes none of the file.
    #[test]
    fn a_parse_error_names_the_position_without_quoting_the_file() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for (contents, expected) in [
            (r#"{ "env": "sekrit" }"#, "invalid type at line 1 column 17"),
            (
                r#"{ "env": { "ATLASSIAN_API_TOKEN": 8675309 } }"#,
                "invalid type at line 1 column 41",
            ),
            (
                r#"{ "env": { "ATLASSIAN_API_TOKEN": true } }"#,
                "invalid type at line 1 column 38",
            ),
            (
                r#"{ "profiles": { "work": "SECRET-MISPLACED-TOKEN" } }"#,
                "invalid type at line 1 column 48",
            ),
            (
                r#"{ "daemon": "sekrit" }"#,
                "invalid type at line 1 column 20",
            ),
            (r#""sekrit""#, "invalid type at line 1 column 8"),
            (
                r#"{ "mcp": { "max_response_bytes": -8675309 } }"#,
                "invalid value at line 1 column ",
            ),
            (
                // A value that imitates the rest of serde's message.
                r#"{ "env": "sekrit, expected a map at line 9 column 9" }"#,
                "invalid type at line 1 column ",
            ),
            (
                r#"{ "env": {}, "env": { "A": "sekrit" } }"#,
                "duplicate field at line 1 column ",
            ),
            (
                r#"{ "env": { "A": "sekrit" "B": "" } }"#,
                "expected `,` or `}` at line 1 column 26",
            ),
            (
                r#"{ "env": { "A": "sekrit"#,
                "EOF while parsing a string at line 1 column 23",
            ),
        ] {
            fs::write(&path, contents).unwrap();
            let err = Settings::load_from_path(&path).unwrap_err();
            let message = format!("{err:#}");
            let debug = format!("{err:?}");
            let prefix = format!("Failed to parse settings file: {}: ", path.display());
            let detail = message
                .strip_prefix(&prefix)
                .unwrap_or_else(|| panic!("no path in {message}"));
            assert!(detail.starts_with(expected), "{contents}: {detail}");
            for rendered in [&message, &debug] {
                assert!(
                    !rendered.contains("sekrit")
                        && !rendered.contains("SECRET-MISPLACED-TOKEN")
                        && !rendered.contains("8675309")
                        && !rendered.contains("at line 9"),
                    "{contents}: {rendered}"
                );
            }
        }
    }

    #[test]
    fn describe_parse_error_redacts_unrecognised_data_and_io_errors() {
        let custom: serde_json::Error =
            serde::de::Error::custom("unknown field `SECRET-KEY`, expected `env`");
        let described = describe_parse_error(&custom);
        assert_eq!(described, "unexpected data at line 0 column 0");
        assert!(!described.contains("SECRET-KEY"));

        let io_err = serde_json::Error::io(std::io::Error::other("SECRET-IO-DETAIL"));
        let described = describe_parse_error(&io_err);
        assert_eq!(described, "unexpected data at line 0 column 0");
        assert!(!described.contains("SECRET-IO-DETAIL"));
    }

    #[test]
    fn load_or_warn_default_redacts_mistyped_values_from_warning() {
        let guard = HomeGuard::take();
        let settings_dir = guard.dir.path().join(".omni-dev");
        fs::create_dir_all(&settings_dir).unwrap();
        fs::write(
            settings_dir.join("settings.json"),
            r#"{"profiles": {"work": "SECRET-MISPLACED-TOKEN"}}"#,
        )
        .unwrap();

        let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
            let settings = Settings::load_or_warn_default();
            assert!(settings.profiles.is_empty());
        });
        assert!(logs.contains("settings.json"), "{logs}");
        assert!(logs.contains("invalid type at line 1 column "), "{logs}");
        assert!(!logs.contains("SECRET-MISPLACED-TOKEN"), "{logs}");
    }

    #[test]
    fn read_or_default_settings_parse_error_never_quotes_file_contents() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for (contents, expected) in [
            (
                r#"{ "env": { "A": "SECRET-MISPLACED-TOKEN" "B": "" } }"#,
                "expected `,` or `}` at line 1 column 42",
            ),
            (
                r#"{ "env": { "A": "SECRET-MISPLACED-TOKEN"#,
                "EOF while parsing a string at line 1 column 39",
            ),
        ] {
            fs::write(&path, contents).unwrap();
            let err = read_or_default_settings(&path).unwrap_err();
            let message = format!("{err:#}");
            let debug = format!("{err:?}");
            let prefix = format!("Failed to parse {}: ", path.display());
            let detail = message
                .strip_prefix(&prefix)
                .unwrap_or_else(|| panic!("no path in {message}"));
            assert_eq!(detail, expected, "{contents}: {detail}");
            for rendered in [&message, &debug] {
                assert!(!rendered.contains("SECRET-MISPLACED-TOKEN"), "{rendered}");
            }
        }
    }

    #[test]
    fn warn_bootstrap_failure_reports_the_failure_it_is_handed() {
        // The bootstrap load in `main` fails before tracing exists, so it hands
        // its error over afterwards. Repeat suppression is asserted above on a
        // private dedup: doing it here would race every parallel test whose
        // successful load resets the process-wide one.
        let message = "Failed to parse settings file: /bootstrap-test/settings.json";
        let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
            Settings::warn_bootstrap_failure(message);
        });
        assert!(logs.contains("/bootstrap-test/settings.json"), "{logs}");
    }

    #[test]
    fn settings_get_env_var() {
        // Create a temporary directory (use current dir to avoid TMPDIR issues in tarpaulin)
        let temp_dir = {
            std::fs::create_dir_all("tmp").ok();
            TempDir::new_in("tmp").unwrap()
        };
        let settings_path = temp_dir.path().join("settings.json");

        // Create a test settings file
        let settings_json = r#"{
            "env": {
                "TEST_VAR": "test_value",
                "CLAUDE_API_KEY": "test_api_key"
            }
        }"#;
        fs::write(&settings_path, settings_json).unwrap();

        // Load settings
        let settings = Settings::load_from_path(&settings_path).unwrap();

        // Set actual environment variable
        env::set_var("TEST_VAR_ENV", "env_value");

        // Test precedence - env var should take precedence
        env::set_var("TEST_VAR", "env_override");
        assert_eq!(settings.get_env_var("TEST_VAR").unwrap(), "env_override");

        // Test fallback to settings
        env::remove_var("TEST_VAR"); // Remove from environment
        assert_eq!(settings.get_env_var("TEST_VAR").unwrap(), "test_value");

        // Test actual env var
        assert_eq!(settings.get_env_var("TEST_VAR_ENV").unwrap(), "env_value");

        // Clean up
        env::remove_var("TEST_VAR_ENV");
    }

    // ── profile resolution (pure: MapEnv raw env, explicit active profile) ──

    #[test]
    fn resolve_no_profile_uses_base_env() {
        let settings = settings_with_profile();
        let raw = MapEnv::new();
        assert_eq!(
            settings
                .resolve_with(&raw, None, "ATLASSIAN_EMAIL")
                .as_deref(),
            Some("base@x.com")
        );
    }

    #[test]
    fn resolve_active_profile_uses_profile_env() {
        let settings = settings_with_profile();
        let raw = MapEnv::new();
        assert_eq!(
            settings
                .resolve_with(&raw, Some("work"), "ATLASSIAN_EMAIL")
                .as_deref(),
            Some("me@work.com")
        );
    }

    #[test]
    fn resolve_active_profile_does_not_consult_base() {
        // Isolated / AWS-faithful: a key present only in base is invisible while
        // a profile is active — fail loud rather than reuse a default token.
        let settings = settings_with_profile();
        let raw = MapEnv::new();
        assert_eq!(settings.resolve_with(&raw, Some("work"), "SHARED"), None);
    }

    #[test]
    fn resolve_process_env_wins_over_profile_and_base() {
        let settings = settings_with_profile();
        let raw = MapEnv::new().with("ATLASSIAN_EMAIL", "cli@x.com");
        assert_eq!(
            settings
                .resolve_with(&raw, Some("work"), "ATLASSIAN_EMAIL")
                .as_deref(),
            Some("cli@x.com")
        );
        assert_eq!(
            settings
                .resolve_with(&raw, None, "ATLASSIAN_EMAIL")
                .as_deref(),
            Some("cli@x.com")
        );
    }

    #[test]
    fn resolve_unknown_active_profile_yields_none() {
        // An unknown name never falls back to base; validation catches it at the
        // CLI boundary, but the resolver itself stays isolated.
        let settings = settings_with_profile();
        let raw = MapEnv::new();
        assert_eq!(
            settings.resolve_with(&raw, Some("nope"), "ATLASSIAN_EMAIL"),
            None
        );
    }

    // ── pair resolution (issue #2006: NAME / NAME_FILE per layer) ──

    #[test]
    fn upsert_of_a_secret_replaces_its_file_companion_in_the_same_map() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"env": {"DATADOG_API_KEY_FILE": "/run/k", "OTHER_FILE": "/keep"},
                "profiles": {"work": {"env": {"DATADOG_API_KEY_FILE": "/w"}}}}"#,
        )
        .unwrap();

        Settings::upsert_env_vars_in(&path, None, &[("DATADOG_API_KEY", "v")]).unwrap();

        let val = read_json(&path);
        assert_eq!(val["env"]["DATADOG_API_KEY"], "v");
        assert!(val["env"].get("DATADOG_API_KEY_FILE").is_none());
        // Non-secret keys and other maps are untouched.
        assert_eq!(val["env"]["OTHER_FILE"], "/keep");
        assert_eq!(val["profiles"]["work"]["env"]["DATADOG_API_KEY_FILE"], "/w");
    }

    #[test]
    fn remove_of_a_secret_also_removes_its_file_companion() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"env": {"DATADOG_API_KEY_FILE": "/run/k"}}"#).unwrap();

        assert!(Settings::remove_env_vars_in(&path, None, &["DATADOG_API_KEY"]).unwrap());
        assert!(read_json(&path)["env"]
            .get("DATADOG_API_KEY_FILE")
            .is_none());
    }

    #[test]
    fn upsert_of_a_secret_refuses_when_its_command_is_set_in_the_same_map() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let before = r#"{"env": {"DATADOG_API_KEY_COMMAND": "op read op://v/dd"},
                "profiles": {"work": {"env": {"DATADOG_API_KEY_COMMAND": "/w"}}}}"#;
        fs::write(&path, before).unwrap();

        let err = Settings::upsert_env_vars_in(
            &path,
            None,
            &[("DATADOG_SITE", "eu"), ("DATADOG_API_KEY", "s3cr3t-value")],
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("DATADOG_API_KEY_COMMAND"), "{err}");
        assert!(err.contains("nothing was saved"), "{err}");
        assert!(!err.contains("s3cr3t-value"), "the value leaked: {err}");
        assert!(!err.contains("op read"), "the command leaked: {err}");
        // Nothing was written, not even the non-secret key that came first.
        assert_eq!(fs::read_to_string(&path).unwrap(), before);

        // The profile's map is judged on its own.
        let err = Settings::upsert_env_vars_in(&path, Some("work"), &[("DATADOG_API_KEY", "v")])
            .unwrap_err()
            .to_string();
        assert!(err.contains("profiles.work.env"), "{err}");
    }

    #[test]
    fn upsert_ignores_an_empty_command_and_other_maps_commands() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"env": {"DATADOG_API_KEY_COMMAND": ""},
                "profiles": {"work": {"env": {"DATADOG_APP_KEY_COMMAND": "/w"}}}}"#,
        )
        .unwrap();
        Settings::upsert_env_vars_in(&path, None, &[("DATADOG_API_KEY", "v")]).unwrap();
        assert_eq!(read_json(&path)["env"]["DATADOG_API_KEY"], "v");
        // A command in another map, or for a non-secret key, never blocks.
        Settings::upsert_env_vars_in(&path, None, &[("DATADOG_APP_KEY", "v")]).unwrap();
        Settings::upsert_env_vars_in(&path, None, &[("DATADOG_SITE", "eu")]).unwrap();
    }

    #[test]
    fn ensure_secrets_replaceable_is_the_same_check_without_writing() {
        let (_tmp, path) = temp_settings_path();
        let none = MapEnv::new();
        // A missing file passes.
        Settings::ensure_secrets_replaceable(&path, None, &["DATADOG_API_KEY"], &none).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"env": {"DATADOG_API_KEY_COMMAND": "/c"}}"#).unwrap();
        assert!(
            Settings::ensure_secrets_replaceable(&path, None, &["DATADOG_API_KEY"], &none).is_err()
        );
        // Another key, another map, or an absent map passes.
        Settings::ensure_secrets_replaceable(&path, None, &["DATADOG_APP_KEY"], &none).unwrap();
        Settings::ensure_secrets_replaceable(&path, Some("work"), &["DATADOG_API_KEY"], &none)
            .unwrap();

        // A command exported in the process environment shadows whatever a
        // login would write, so it is refused even when settings.json is clean.
        let (_tmp2, clean) = temp_settings_path();
        let exported = MapEnv::new().with("DATADOG_API_KEY_COMMAND", "op read op://v/dd");
        let err =
            Settings::ensure_secrets_replaceable(&clean, None, &["DATADOG_API_KEY"], &exported)
                .unwrap_err()
                .to_string();
        assert!(err.contains("set in the environment"), "{err}");
        assert!(!err.contains("op read"), "{err}");
        Settings::ensure_secrets_replaceable(&clean, None, &["DATADOG_APP_KEY"], &exported)
            .unwrap();
    }

    #[test]
    fn remove_of_a_secret_also_removes_its_command_companion() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"env": {"DATADOG_API_KEY_COMMAND": "/c", "OTHER_COMMAND": "/keep"}}"#,
        )
        .unwrap();

        assert!(Settings::remove_env_vars_in(&path, None, &["DATADOG_API_KEY"]).unwrap());
        let val = read_json(&path);
        assert!(val["env"].get("DATADOG_API_KEY_COMMAND").is_none());
        assert_eq!(val["env"]["OTHER_COMMAND"], "/keep");
    }

    fn settings_with_env(base: &[(&str, &str)], work: &[(&str, &str)]) -> Settings {
        let map = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect::<HashMap<_, _>>()
        };
        let mut profiles = HashMap::new();
        profiles.insert("work".to_string(), Profile { env: map(work) });
        Settings {
            env: map(base),
            profiles,
            ..Settings::default()
        }
    }

    #[test]
    fn resolve_triple_takes_the_process_env_triple_over_settings() {
        // `NAME_FILE` in the process env beats `NAME` in settings.json: the
        // layers never mix, so this is not a conflict.
        let settings = settings_with_env(&[("K", "from-settings")], &[]);
        let raw = MapEnv::new().with("K_FILE", "/run/k");
        assert_eq!(
            settings.resolve_triple_with(&raw, None, "K", "K_FILE", "K_COMMAND"),
            (None, Some("/run/k".to_string()), None)
        );
        // So does `NAME_COMMAND`, over both settings members.
        let settings = settings_with_env(&[("K", "v"), ("K_FILE", "/f")], &[]);
        let raw = MapEnv::new().with("K_COMMAND", "/bin/op");
        assert_eq!(
            settings.resolve_triple_with(&raw, None, "K", "K_FILE", "K_COMMAND"),
            (None, None, Some("/bin/op".to_string()))
        );
    }

    #[test]
    fn resolve_triple_falls_back_to_one_settings_layer_as_a_triple() {
        let settings = settings_with_env(
            &[("K", "v"), ("K_FILE", "/f"), ("K_COMMAND", "/c")],
            &[("K_FILE", "/w")],
        );
        let raw = MapEnv::new();
        // All three in the base layer come back together (the resolver rejects it).
        assert_eq!(
            settings.resolve_triple_with(&raw, None, "K", "K_FILE", "K_COMMAND"),
            (
                Some("v".to_string()),
                Some("/f".to_string()),
                Some("/c".to_string())
            )
        );
        // A profile replaces the base layer entirely.
        assert_eq!(
            settings.resolve_triple_with(&raw, Some("work"), "K", "K_FILE", "K_COMMAND"),
            (None, Some("/w".to_string()), None)
        );
        assert_eq!(
            settings.resolve_triple_with(&raw, Some("nope"), "K", "K_FILE", "K_COMMAND"),
            (None, None, None)
        );
    }

    #[test]
    fn resolve_triple_empty_process_env_value_neutralises_settings() {
        // Matches `resolve_with`: an exported `K=` shadows the settings layer.
        let settings = settings_with_env(&[("K", "from-settings")], &[]);
        let raw = MapEnv::new().with("K", "");
        assert_eq!(
            settings.resolve_triple_with(&raw, None, "K", "K_FILE", "K_COMMAND"),
            (Some(String::new()), None, None)
        );
    }

    #[test]
    fn secret_resolver_over_settings_layers() {
        use crate::utils::secret_env::{secret_var, SecretEnvError};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        std::fs::write(&path, "from-file\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let path = path.to_str().unwrap();

        struct Layered<'a>(&'a Settings, MapEnv);
        impl EnvSource for Layered<'_> {
            fn var(&self, key: &str) -> Option<String> {
                self.0.resolve_with(&self.1, None, key)
            }
            fn var_triple(&self, key: &str, file_key: &str, command_key: &str) -> SecretTriple {
                self.0
                    .resolve_triple_with(&self.1, None, key, file_key, command_key)
            }
        }

        // Env file overrides a settings value.
        let settings = settings_with_env(&[("DATADOG_API_KEY", "from-settings")], &[]);
        let env = Layered(&settings, MapEnv::new().with("DATADOG_API_KEY_FILE", path));
        let got = secret_var(&env, "DATADOG_API_KEY").unwrap().unwrap();
        assert_eq!(got.expose_secret(), "from-file");

        // A settings `_FILE` works on its own.
        let settings = settings_with_env(&[("DATADOG_API_KEY_FILE", path)], &[]);
        let env = Layered(&settings, MapEnv::new());
        let got = secret_var(&env, "DATADOG_API_KEY").unwrap().unwrap();
        assert_eq!(got.expose_secret(), "from-file");

        // Both in settings is a conflict.
        let settings = settings_with_env(
            &[("DATADOG_API_KEY", "v"), ("DATADOG_API_KEY_FILE", path)],
            &[],
        );
        let env = Layered(&settings, MapEnv::new());
        assert!(matches!(
            secret_var(&env, "DATADOG_API_KEY").unwrap_err(),
            SecretEnvError::Conflict { .. }
        ));
        // secret_var only ever reads var_triple; var itself must still resolve
        // through the same settings/profile chain for other EnvSource callers.
        assert_eq!(env.var("DATADOG_API_KEY"), Some("v".to_string()));
    }

    #[test]
    fn settings_env_ref_var_falls_back_to_the_settings_layer() {
        // SettingsEnvRef::var is EnvSource's required method; secret_var and
        // secret_var_is_set (its only production callers) read var_triple alone,
        // so this exercises it directly against the same fallback chain
        // SettingsEnv::var uses.
        let settings = settings_with_env(
            &[("OMNI_DEV_TEST_SETTINGS_ENV_REF_K", "from-settings")],
            &[],
        );
        let env_ref = settings.env_source();
        assert_eq!(
            env_ref.var("OMNI_DEV_TEST_SETTINGS_ENV_REF_K"),
            Some("from-settings".to_string())
        );
        assert_eq!(env_ref.var("OMNI_DEV_TEST_SETTINGS_ENV_REF_MISSING"), None);
    }

    #[test]
    fn settings_env_from_settings_wraps_loaded_settings_without_a_disk_read() {
        let mut base = HashMap::new();
        base.insert(
            "OMNI_DEV_TEST_FROM_SETTINGS_K".to_string(),
            "from-base".to_string(),
        );
        let mut work_env = HashMap::new();
        work_env.insert(
            "OMNI_DEV_TEST_FROM_SETTINGS_K".to_string(),
            "from-work".to_string(),
        );
        let mut profiles = HashMap::new();
        profiles.insert("work".to_string(), Profile { env: work_env });
        let settings = Settings {
            env: base,
            profiles,
            ..Settings::default()
        };

        let no_profile = SettingsEnv::from_settings(settings, None);
        assert_eq!(
            no_profile.var("OMNI_DEV_TEST_FROM_SETTINGS_K"),
            Some("from-base".to_string())
        );
        assert_eq!(no_profile.var("OMNI_DEV_TEST_FROM_SETTINGS_MISSING"), None);
    }

    #[test]
    fn settings_env_from_settings_honours_the_given_profile() {
        let mut work_env = HashMap::new();
        work_env.insert(
            "OMNI_DEV_TEST_FROM_SETTINGS_PROFILE_K".to_string(),
            "from-work".to_string(),
        );
        let mut profiles = HashMap::new();
        profiles.insert("work".to_string(), Profile { env: work_env });
        let settings = Settings {
            profiles,
            ..Settings::default()
        };

        let env = SettingsEnv::from_settings(settings, Some("work"));
        assert_eq!(
            env.var("OMNI_DEV_TEST_FROM_SETTINGS_PROFILE_K"),
            Some("from-work".to_string())
        );
    }

    // ── sourced resolution (issue #1143: provenance for warnings) ──

    #[test]
    fn resolve_with_source_process_env_is_process_env() {
        let settings = settings_with_profile();
        let raw = MapEnv::new().with("ATLASSIAN_EMAIL", "cli@x.com");
        assert_eq!(
            settings.resolve_with_source(&raw, None, "ATLASSIAN_EMAIL"),
            Some(("cli@x.com".to_string(), EnvValueSource::ProcessEnv))
        );
    }

    #[test]
    fn resolve_with_source_base_env_is_settings_env() {
        let settings = settings_with_profile();
        let raw = MapEnv::new();
        assert_eq!(
            settings.resolve_with_source(&raw, None, "ATLASSIAN_EMAIL"),
            Some(("base@x.com".to_string(), EnvValueSource::SettingsEnv))
        );
    }

    #[test]
    fn resolve_with_source_profile_env_names_profile() {
        let settings = settings_with_profile();
        let raw = MapEnv::new();
        assert_eq!(
            settings.resolve_with_source(&raw, Some("work"), "ATLASSIAN_EMAIL"),
            Some((
                "me@work.com".to_string(),
                EnvValueSource::SettingsProfile("work".to_string())
            ))
        );
    }

    #[test]
    fn resolve_with_source_missing_key_is_none() {
        let settings = settings_with_profile();
        let raw = MapEnv::new();
        assert_eq!(settings.resolve_with_source(&raw, None, "MISSING"), None);
    }

    #[test]
    fn env_value_source_display_names_each_layer() {
        assert_eq!(EnvValueSource::CliFlag.to_string(), "command-line flag");
        assert_eq!(
            EnvValueSource::ProcessEnv.to_string(),
            "process environment variable (e.g. a shell export)"
        );
        assert_eq!(
            EnvValueSource::SettingsEnv.to_string(),
            "the env map in $HOME/.omni-dev/settings.json"
        );
        assert_eq!(
            EnvValueSource::SettingsProfile("work".to_string()).to_string(),
            "the profile 'work' env map in $HOME/.omni-dev/settings.json"
        );
    }

    #[test]
    fn active_profile_from_reads_and_trims_empty() {
        assert_eq!(active_profile_from(&MapEnv::new()), None);
        assert_eq!(
            active_profile_from(&MapEnv::new().with(PROFILE_ENV_VAR, "")),
            None
        );
        assert_eq!(
            active_profile_from(&MapEnv::new().with(PROFILE_ENV_VAR, "work")).as_deref(),
            Some("work")
        );
    }

    #[test]
    fn profile_suffix_names_profile_or_is_empty() {
        assert_eq!(profile_suffix(None), "");
        assert_eq!(profile_suffix(Some("work")), " (profile 'work')");
    }

    #[test]
    fn validate_profile_accepts_known() {
        assert!(settings_with_profile().validate_profile("work").is_ok());
    }

    #[test]
    fn validate_profile_rejects_unknown_and_lists_sorted() {
        let mut settings = settings_with_profile();
        settings
            .profiles
            .insert("personal".to_string(), Profile::default());
        let err = settings.validate_profile("wrok").unwrap_err().to_string();
        assert_eq!(
            err,
            "unknown profile 'wrok'; known profiles: personal, work"
        );
    }

    #[test]
    fn validate_profile_reports_none_when_empty() {
        let settings = Settings::default();
        let err = settings.validate_profile("work").unwrap_err().to_string();
        assert_eq!(err, "unknown profile 'work'; known profiles: (none)");
    }

    #[test]
    fn settings_parse_profiles_from_json() {
        let json = r#"{
            "env": { "BASE": "b" },
            "profiles": {
                "work": { "env": { "ATLASSIAN_EMAIL": "me@work.com" } }
            }
        }"#;
        let settings: Settings = serde_json::from_str(json).unwrap();
        assert_eq!(settings.env.get("BASE").unwrap(), "b");
        assert_eq!(
            settings
                .profiles
                .get("work")
                .unwrap()
                .env
                .get("ATLASSIAN_EMAIL")
                .unwrap(),
            "me@work.com"
        );
    }

    #[test]
    fn settings_without_profiles_key_defaults_empty() {
        let settings: Settings = serde_json::from_str(r#"{ "env": {} }"#).unwrap();
        assert!(settings.profiles.is_empty());
    }

    #[test]
    fn settings_parse_mcp_section_from_json() {
        let json = r#"{
            "mcp": {
                "default_model": "claude-sonnet-4-6",
                "log_level": "info",
                "max_response_bytes": 204800
            }
        }"#;
        let settings: Settings = serde_json::from_str(json).unwrap();
        assert_eq!(
            settings.mcp.default_model.as_deref(),
            Some("claude-sonnet-4-6")
        );
        assert_eq!(settings.mcp.log_level.as_deref(), Some("info"));
        assert_eq!(settings.mcp.max_response_bytes, Some(204_800));
    }

    #[test]
    fn settings_without_mcp_key_defaults_all_none() {
        // An absent `mcp` block must leave every field unset so callers fall
        // back to the built-in defaults (byte-for-byte behaviour, issue #620).
        let settings: Settings = serde_json::from_str(r#"{ "env": {} }"#).unwrap();
        assert!(settings.mcp.default_model.is_none());
        assert!(settings.mcp.log_level.is_none());
        assert!(settings.mcp.max_response_bytes.is_none());
    }

    #[test]
    fn settings_mcp_partial_section_leaves_others_none() {
        // A block that sets only one field leaves the rest at their defaults.
        let settings: Settings =
            serde_json::from_str(r#"{ "mcp": { "log_level": "debug" } }"#).unwrap();
        assert_eq!(settings.mcp.log_level.as_deref(), Some("debug"));
        assert!(settings.mcp.default_model.is_none());
        assert!(settings.mcp.max_response_bytes.is_none());
    }

    // ── free get_env_var seam (pure: injected raw env + lazy settings loader) ──

    #[test]
    fn get_env_var_with_returns_raw_hit_without_loading() {
        let env = MapEnv::new().with("K", "v");
        let value = get_env_var_with(&env, || panic!("must not load settings"), "K").unwrap();
        assert_eq!(value, "v");
    }

    #[test]
    fn get_env_var_with_falls_back_to_base_settings() {
        let settings = settings_with_profile();
        let env = MapEnv::new();
        let value = get_env_var_with(&env, || Ok(settings), "ATLASSIAN_EMAIL").unwrap();
        assert_eq!(value, "base@x.com");
    }

    #[test]
    fn get_env_var_with_honours_active_profile() {
        let settings = settings_with_profile();
        let env = MapEnv::new().with(PROFILE_ENV_VAR, "work");
        let value = get_env_var_with(&env, || Ok(settings), "ATLASSIAN_EMAIL").unwrap();
        assert_eq!(value, "me@work.com");
    }

    #[test]
    fn get_env_var_with_missing_key_is_not_found() {
        let env = MapEnv::new();
        let err = get_env_var_with(&env, || Ok(Settings::default()), "MISSING")
            .unwrap_err()
            .to_string();
        assert!(err.contains("Environment variable not found: MISSING"));
    }

    #[test]
    fn get_env_vars_with_returns_the_first_key_that_resolves() {
        let env = MapEnv::new().with("SECOND", "two").with("THIRD", "three");
        let value = get_env_vars_with(
            &env,
            || Ok(Settings::default()),
            &["FIRST", "SECOND", "THIRD"],
        )
        .unwrap();
        assert_eq!(value, "two");
    }

    #[test]
    fn get_env_vars_with_falls_back_to_settings_for_a_later_key() {
        let env = MapEnv::new();
        let value = get_env_vars_with(
            &env,
            || Ok(settings_with_profile()),
            &["MISSING", "ATLASSIAN_EMAIL"],
        )
        .unwrap();
        assert_eq!(value, "base@x.com");
    }

    #[test]
    fn get_env_vars_with_names_every_key_when_none_resolves() {
        let env = MapEnv::new();
        let err = get_env_vars_with(&env, || Ok(Settings::default()), &["A", "B"])
            .unwrap_err()
            .to_string();
        assert!(err.contains("None of the environment variables found"));
        assert!(err.contains("\"A\"") && err.contains("\"B\""));
    }

    #[test]
    fn get_env_var_with_load_error_maps_to_not_found() {
        let env = MapEnv::new();
        let err =
            get_env_var_with(&env, || Err(anyhow::anyhow!("disk boom")), "MISSING").unwrap_err();
        // The load failure is the top-level context; the not-found error is its
        // source. The full chain (`{:#}`) carries both.
        assert_eq!(err.to_string(), "disk boom");
        let chain = format!("{err:#}");
        assert!(chain.contains("Environment variable not found: MISSING"));
    }

    // ── sourced get_env_var seam (issue #1143) ──

    #[test]
    fn get_env_var_sourced_with_raw_hit_is_process_env() {
        let env = MapEnv::new().with("K", "v");
        let resolved =
            get_env_var_sourced_with(&env, || panic!("must not load settings"), false, "K")
                .unwrap();
        assert_eq!(resolved, ("v".to_string(), EnvValueSource::ProcessEnv));
    }

    #[test]
    fn get_env_var_sourced_with_flag_export_is_cli_flag() {
        let env = MapEnv::new().with("K", "true");
        let resolved =
            get_env_var_sourced_with(&env, || panic!("must not load settings"), true, "K").unwrap();
        assert_eq!(resolved, ("true".to_string(), EnvValueSource::CliFlag));
    }

    #[test]
    fn get_env_var_sourced_with_falls_back_to_settings_sources() {
        let settings = settings_with_profile();
        let env = MapEnv::new();
        let resolved =
            get_env_var_sourced_with(&env, || Ok(settings), false, "ATLASSIAN_EMAIL").unwrap();
        assert_eq!(
            resolved,
            ("base@x.com".to_string(), EnvValueSource::SettingsEnv)
        );

        let settings = settings_with_profile();
        let env = MapEnv::new().with(PROFILE_ENV_VAR, "work");
        let resolved =
            get_env_var_sourced_with(&env, || Ok(settings), false, "ATLASSIAN_EMAIL").unwrap();
        assert_eq!(
            resolved,
            (
                "me@work.com".to_string(),
                EnvValueSource::SettingsProfile("work".to_string())
            )
        );
    }

    #[test]
    fn cli_flag_export_registry_roundtrip() {
        // Unique key: the registry is a process-global, additive-only set, so
        // this test must not share keys with other tests (or production code).
        const KEY: &str = "OMNI_DEV_TEST_1143_REGISTRY_ROUNDTRIP";
        assert!(!exported_by_cli_flag(KEY));
        note_cli_flag_export(KEY);
        assert!(exported_by_cli_flag(KEY));
    }

    // ── env-write helpers (injected paths, no HOME mutation — issue #1030) ──

    /// Creates a tempdir under `tmp/` (avoids TMPDIR issues in tarpaulin) and
    /// returns it with a `<dir>/.omni-dev/settings.json` path inside it.
    fn temp_settings_path() -> (TempDir, std::path::PathBuf) {
        let temp_dir = {
            std::fs::create_dir_all("tmp").ok();
            TempDir::new_in("tmp").unwrap()
        };
        let path = temp_dir.path().join(".omni-dev").join("settings.json");
        (temp_dir, path)
    }

    fn read_json(path: &Path) -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn upsert_env_vars_creates_file_and_dir_with_secure_permissions() {
        let (_tmp, path) = temp_settings_path();

        Settings::upsert_env_vars(&path, &[("A_KEY", "a"), ("B_KEY", "b")]).unwrap();

        let val = read_json(&path);
        assert_eq!(val["env"]["A_KEY"], "a");
        assert_eq!(val["env"]["B_KEY"], "b");

        // Credential store hardening (issue #1128): dir 0700, file 0600.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(dir_mode & 0o777, 0o700);
            let file_mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(file_mode & 0o777, 0o600);
        }
    }

    /// A settings file as gwi leaves it in a shared home: the `gmail`, `drive` and
    /// `lease` blocks, a field no omni-dev type models, and an unrelated block
    /// from a product omni-dev has never heard of.
    ///
    /// A literal rather than typed structs: the Google types moved to gwi
    /// (#2203, ADR-0095), so omni-dev no longer models these blocks but must
    /// still carry them through its own writes (gwi's import reads them).
    const GOOGLE_BLOCKS_SETTINGS: &str = r#"{
        "env": {"KEEP": "me"},
        "gmail": {
            "default_account": "work",
            "accounts": {
                "work": {"client_id": "cid", "refresh_token_file": "/secrets/gmail-token", "scope": "gmail.readonly"}
            }
        },
        "drive": {
            "default_account": "work",
            "accounts": {
                "work": {
                    "client_id": "cid",
                    "backup_folder_id": "backup1",
                    "write_permissions": {
                        "rules": [{"folder_id": "f1", "operations": ["rename"]}],
                        "future_field": "not modelled anywhere"
                    }
                }
            }
        },
        "lease": {"expiry_minutes": 15, "biometrics_only": true},
        "futureproduct": {"nested": {"list": [1, 2, 3]}}
    }"#;

    #[test]
    fn google_blocks_survive_every_non_google_settings_writer() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, GOOGLE_BLOCKS_SETTINGS).unwrap();
        let original: serde_json::Value = serde_json::from_str(GOOGLE_BLOCKS_SETTINGS).unwrap();
        let untouched = ["gmail", "drive", "lease", "futureproduct"];
        let assert_untouched = |step: &str| {
            let now = read_json(&path);
            for key in untouched {
                assert_eq!(now[key], original[key], "{key} changed after {step}");
            }
        };

        Settings::upsert_env_vars(&path, &[("A_KEY", "a")]).unwrap();
        assert_untouched("upsert_env_vars");

        Settings::upsert_env_vars_in(&path, Some("work"), &[("B_KEY", "b")]).unwrap();
        assert_untouched("upsert_env_vars_in(profile)");

        assert!(Settings::remove_env_vars(&path, &["A_KEY"]).unwrap());
        assert_untouched("remove_env_vars");

        assert!(Settings::remove_env_vars_in(&path, Some("work"), &["B_KEY"]).unwrap());
        assert_untouched("remove_env_vars_in(profile)");

        // The writers did their own job too, so the checks above were not vacuous.
        assert_eq!(read_json(&path)["env"]["KEEP"], "me");
    }

    #[test]
    fn settings_with_a_block_omni_dev_does_not_model_still_load() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, GOOGLE_BLOCKS_SETTINGS).unwrap();

        let settings = Settings::load_from_path(&path).unwrap();

        assert_eq!(settings.env.get("KEEP").map(String::as_str), Some("me"));
    }

    #[test]
    fn upsert_env_vars_merges_and_preserves_unknown_fields() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"env": {"OTHER_KEY": "keep_me"}, "extra": true}"#).unwrap();

        Settings::upsert_env_vars(&path, &[("A_KEY", "new")]).unwrap();

        let val = read_json(&path);
        assert_eq!(val["env"]["OTHER_KEY"], "keep_me");
        assert_eq!(val["extra"], true);
        assert_eq!(val["env"]["A_KEY"], "new");
    }

    #[test]
    fn upsert_env_vars_replaces_non_object_env() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"env": "not-an-object"}"#).unwrap();

        Settings::upsert_env_vars(&path, &[("A_KEY", "a")]).unwrap();

        assert_eq!(read_json(&path)["env"]["A_KEY"], "a");
    }

    #[cfg(unix)]
    #[test]
    fn upsert_env_vars_retightens_loose_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"env": {}}"#).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        Settings::upsert_env_vars(&path, &[("A_KEY", "a")]).unwrap();

        let file_mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(file_mode & 0o777, 0o600);
    }

    #[test]
    fn remove_env_vars_removes_listed_keys_and_preserves_rest() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"env": {"A_KEY": "a", "B_KEY": "b", "OTHER_KEY": "keep"}, "extra": true}"#,
        )
        .unwrap();

        let removed = Settings::remove_env_vars(&path, &["A_KEY", "B_KEY", "ABSENT"]).unwrap();
        assert!(removed);

        let val = read_json(&path);
        assert!(val["env"].get("A_KEY").is_none());
        assert!(val["env"].get("B_KEY").is_none());
        assert_eq!(val["env"]["OTHER_KEY"], "keep");
        assert_eq!(val["extra"], true);
    }

    #[test]
    fn remove_env_vars_false_when_file_missing() {
        let (_tmp, path) = temp_settings_path();
        assert!(!Settings::remove_env_vars(&path, &["A_KEY"]).unwrap());
        assert!(!path.exists());
    }

    #[test]
    fn remove_env_vars_false_when_env_missing_or_not_an_object() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        // No "env" key at all.
        fs::write(&path, r#"{"extra": true}"#).unwrap();
        assert!(!Settings::remove_env_vars(&path, &["A_KEY"]).unwrap());

        // "env" present but not an object.
        fs::write(&path, r#"{"env": "not-an-object"}"#).unwrap();
        assert!(!Settings::remove_env_vars(&path, &["A_KEY"]).unwrap());
    }

    #[test]
    fn upsert_env_vars_bare_filename_skips_dir_creation() {
        // A bare relative filename has an empty parent — the dir-creation
        // branch must be skipped, not fail on `create_dir_all("")`.
        let name = format!("tmp-upsert-bare-{}.json", std::process::id());
        let path = Path::new(&name);

        Settings::upsert_env_vars(path, &[("A_KEY", "a")]).unwrap();

        assert_eq!(read_json(path)["env"]["A_KEY"], "a");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn remove_env_vars_false_when_keys_absent_leaves_file_untouched() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = r#"{"env": {"OTHER_KEY": "keep"}}"#;
        fs::write(&path, original).unwrap();

        let removed = Settings::remove_env_vars(&path, &["A_KEY"]).unwrap();
        assert!(!removed);
        // Not rewritten: the raw bytes are exactly as written.
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    // ── profile-targeted env writes (issue #1116) ────────────────────

    #[test]
    fn upsert_env_vars_in_profile_creates_profile_env() {
        let (_tmp, path) = temp_settings_path();

        Settings::upsert_env_vars_in(&path, Some("work"), &[("A_KEY", "a")]).unwrap();

        let val = read_json(&path);
        assert_eq!(val["profiles"]["work"]["env"]["A_KEY"], "a");
        // The base env map is not touched (read-side isolation mirrored).
        assert!(val.get("env").is_none());

        // Credential store hardening (issue #1128) applies to profile
        // writes too: dir 0700, file 0600.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(dir_mode & 0o777, 0o700);
            let file_mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(file_mode & 0o777, 0o600);
        }
    }

    #[test]
    fn upsert_env_vars_in_profile_preserves_base_and_other_profiles() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{
                "env": {"SHARED": "base"},
                "profiles": {
                    "work": {"env": {"OLD": "keep"}},
                    "home": {"env": {"SHARED": "home"}}
                },
                "extra": true
            }"#,
        )
        .unwrap();

        Settings::upsert_env_vars_in(&path, Some("work"), &[("A_KEY", "a")]).unwrap();

        let val = read_json(&path);
        assert_eq!(val["profiles"]["work"]["env"]["A_KEY"], "a");
        assert_eq!(val["profiles"]["work"]["env"]["OLD"], "keep");
        assert_eq!(val["profiles"]["home"]["env"]["SHARED"], "home");
        assert_eq!(val["env"]["SHARED"], "base");
        assert_eq!(val["extra"], true);
    }

    #[test]
    fn upsert_env_vars_in_profile_replaces_non_object_nodes() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        // "profiles" itself is not an object.
        fs::write(&path, r#"{"profiles": "bogus"}"#).unwrap();
        Settings::upsert_env_vars_in(&path, Some("work"), &[("A_KEY", "a")]).unwrap();
        assert_eq!(read_json(&path)["profiles"]["work"]["env"]["A_KEY"], "a");

        // The profile node is not an object.
        fs::write(&path, r#"{"profiles": {"work": []}}"#).unwrap();
        Settings::upsert_env_vars_in(&path, Some("work"), &[("A_KEY", "a")]).unwrap();
        assert_eq!(read_json(&path)["profiles"]["work"]["env"]["A_KEY"], "a");
    }

    #[test]
    fn remove_env_vars_in_profile_removes_only_profile_keys() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{
                "env": {"A_KEY": "base"},
                "profiles": {"work": {"env": {"A_KEY": "work", "OTHER": "keep"}}}
            }"#,
        )
        .unwrap();

        let removed = Settings::remove_env_vars_in(&path, Some("work"), &["A_KEY"]).unwrap();
        assert!(removed);

        let val = read_json(&path);
        assert!(val["profiles"]["work"]["env"].get("A_KEY").is_none());
        assert_eq!(val["profiles"]["work"]["env"]["OTHER"], "keep");
        // The base copy of the same key survives.
        assert_eq!(val["env"]["A_KEY"], "base");
    }

    #[test]
    fn remove_env_vars_in_profile_false_when_profile_missing() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = r#"{"env": {"A_KEY": "base"}}"#;
        fs::write(&path, original).unwrap();

        let removed = Settings::remove_env_vars_in(&path, Some("work"), &["A_KEY"]).unwrap();
        assert!(!removed);
        // Not rewritten: the raw bytes are exactly as written.
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn remove_env_vars_in_none_targets_base_env() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"env": {"A_KEY": "base"}, "profiles": {"work": {"env": {"A_KEY": "work"}}}}"#,
        )
        .unwrap();

        let removed = Settings::remove_env_vars_in(&path, None, &["A_KEY"]).unwrap();
        assert!(removed);

        let val = read_json(&path);
        assert!(val["env"].get("A_KEY").is_none());
        assert_eq!(val["profiles"]["work"]["env"]["A_KEY"], "work");
    }

    // ── generalized path-segment walkers (issue #1500) ────────────────

    #[test]
    fn ensure_object_at_creates_nested_path_at_arbitrary_depth() {
        let mut root = serde_json::json!({});
        {
            let map = ensure_object_at(&mut root, &["service", "accounts", "work"]).unwrap();
            map.insert("client_id".to_string(), serde_json::json!("id"));
        }
        assert_eq!(root["service"]["accounts"]["work"]["client_id"], "id");
    }

    #[test]
    fn ensure_object_at_replaces_non_object_nodes_along_path() {
        let mut root = serde_json::json!({"service": "bogus"});
        {
            let map = ensure_object_at(&mut root, &["service", "accounts", "work"]).unwrap();
            map.insert("client_id".to_string(), serde_json::json!("id"));
        }
        assert_eq!(root["service"]["accounts"]["work"]["client_id"], "id");
    }

    #[test]
    fn object_at_mut_none_when_any_segment_absent() {
        let mut root = serde_json::json!({"service": {"accounts": {}}});
        assert!(object_at_mut(&mut root, &["service", "accounts", "work"]).is_none());
        assert!(object_at_mut(&mut root, &["missing", "accounts"]).is_none());
    }
}
