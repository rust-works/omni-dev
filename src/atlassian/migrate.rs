//! Copies Atlassian connection settings from omni-dev's configuration into
//! [jiraiya](https://github.com/rust-works/jiraiya)'s
//! `~/.jiraiya/settings.json` (issue #2285).
//!
//! The work is split so the same decisions serve the prompts, `--dry-run` and
//! the final write:
//!
//! 1. [`collect`] reads what omni-dev has for each `env` map (base and
//!    profiles). The settings file wins over the environment, the reverse of
//!    runtime resolution.
//! 2. [`plan_map`] compares one such map with the target's and says what to
//!    write, what to remove and whether the result would be a usable login.
//! 3. [`write_target`] replaces the target atomically, under the lock jiraiya
//!    itself takes ([`lock_target`]).
//!
//! No secret is resolved on the way: a `_FILE` is not read and a `_COMMAND` is
//! not run. Values are held as [`Secret`]s, and nothing here formats one.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::atlassian::auth::{
    ATLASSIAN_API_TOKEN, ATLASSIAN_EMAIL, ATLASSIAN_INSTANCE_OVERRIDE_ENV, ATLASSIAN_INSTANCE_URL,
    ATLASSIAN_PAT,
};
use crate::atlassian::instance_url::{validate_instance_url, ALLOW_INSECURE_HTTP_ENV};
use crate::utils::env::{truthy_var, EnvSource};
use crate::utils::secret::Secret;
use crate::utils::secret_env::{jiraiya_spelling_names, secret_spellings};
use crate::utils::settings::{describe_parse_error, Profile, Settings};

/// jiraiya's name for [`ALLOW_INSECURE_HTTP_ENV`].
pub(crate) const JIRAIYA_ALLOW_INSECURE_HTTP: &str = "JIRAIYA_ALLOW_INSECURE_HTTP";

/// The prefix of the keys that hold jiraiya's OAuth login.
pub(crate) const OAUTH_PREFIX: &str = "ATLASSIAN_OAUTH_";

/// The two OAuth keys whose presence makes jiraiya treat a map as signed in
/// with OAuth.
const OAUTH_TOKENS: [&str; 2] = [
    "ATLASSIAN_OAUTH_ACCESS_TOKEN",
    "ATLASSIAN_OAUTH_REFRESH_TOKEN",
];

/// How long a write waits for jiraiya's lock, as jiraiya itself does.
const LOCK_WAIT: Duration = Duration::from_secs(30);

/// How often a held lock is asked for again.
const LOCK_POLL: Duration = Duration::from_millis(20);

/// One `env` map of a settings file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MapId {
    /// The base `env`.
    Base,
    /// `profiles.<name>.env`.
    Profile(String),
}

impl fmt::Display for MapId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Base => f.write_str("base"),
            Self::Profile(name) => write!(f, "profile '{name}'"),
        }
    }
}

/// Where a value to be migrated came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Origin {
    /// omni-dev's settings file.
    File,
    /// The named process environment variable.
    Env(String),
}

/// One value to migrate, under the key jiraiya reads it from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Setting {
    /// The target key.
    pub key: String,
    /// The value, copied verbatim.
    pub value: Secret,
    /// Where it came from.
    pub origin: Origin,
}

impl Setting {
    /// Whether this is a token written out in full, as opposed to a `_FILE`
    /// or `_COMMAND` reference.
    pub(crate) fn is_literal_token(&self) -> bool {
        self.key == ATLASSIAN_API_TOKEN || self.key == ATLASSIAN_PAT
    }
}

/// What omni-dev's configuration supplies for one map.
#[derive(Debug, Clone)]
pub(crate) struct SourceMap {
    /// Which map this is, in both files.
    pub id: MapId,
    /// The values to migrate.
    pub settings: Vec<Setting>,
    /// Why the source itself is not a usable login.
    pub problems: Vec<String>,
    /// Exported variables that differ from what is being copied. Names only.
    pub notes: Vec<String>,
}

impl SourceMap {
    /// Whether there is a map to migrate. A stray export that names neither a
    /// site nor a token (an email, the opt-in) does not make one by itself.
    fn is_worth_migrating(&self) -> bool {
        !self.problems.is_empty()
            || self.settings.iter().any(|s| {
                s.origin == Origin::File || s.key == ATLASSIAN_INSTANCE_URL || is_token_key(&s.key)
            })
    }
}

/// Whether `key` is any spelling jiraiya reads a token from.
pub(crate) fn is_token_key(key: &str) -> bool {
    [ATLASSIAN_API_TOKEN, ATLASSIAN_PAT]
        .iter()
        .any(|name| jiraiya_spelling_names(name).iter().any(|s| s == key))
}

/// A single `env` map as an [`EnvSource`]; a missing one holds nothing.
struct Layer<'a>(Option<&'a HashMap<String, String>>);

impl EnvSource for Layer<'_> {
    fn var(&self, key: &str) -> Option<String> {
        self.0?.get(key).cloned()
    }
}

/// `source`'s value for `key`, unless it is blank.
fn non_blank(source: &impl EnvSource, key: &str) -> Option<String> {
    source.var(key).filter(|v| !v.trim().is_empty())
}

/// Reads what there is to migrate.
///
/// With `profile`, that profile alone, with the environment filling what its
/// map lacks. Otherwise the base map (with the environment fallback) and every
/// profile (from the file alone, so one exported token never fills several).
/// A map that supplies nothing is left out.
pub(crate) fn collect(
    settings: &Settings,
    env: &impl EnvSource,
    profile: Option<&str>,
) -> Vec<SourceMap> {
    let mut maps = Vec::new();
    if let Some(name) = profile {
        let file = settings.profiles.get(name).map(|p| &p.env);
        maps.push(collect_map(
            MapId::Profile(name.to_string()),
            file,
            env,
            true,
        ));
    } else {
        maps.push(collect_map(MapId::Base, Some(&settings.env), env, true));
        let mut names: Vec<&String> = settings.profiles.keys().collect();
        names.sort_unstable();
        for name in names {
            let file = settings.profiles.get(name).map(|p| &p.env);
            maps.push(collect_map(MapId::Profile(name.clone()), file, env, false));
        }
    }
    maps.retain(SourceMap::is_worth_migrating);
    maps
}

/// [`collect`] for one map; `fallback` lets the environment fill gaps.
fn collect_map(
    id: MapId,
    file: Option<&HashMap<String, String>>,
    env: &impl EnvSource,
    fallback: bool,
) -> SourceMap {
    let file = Layer(file);
    let tokens = Tokens::select(&file, env, fallback);
    let plain = |file_key: &str, target: &str, exported: &[&str]| {
        let exported = if fallback { exported } else { &[] };
        plain_setting(&file, env, (file_key, target), exported)
    };
    let urls = [ATLASSIAN_INSTANCE_URL, ATLASSIAN_INSTANCE_OVERRIDE_ENV];
    let url = plain(ATLASSIAN_INSTANCE_URL, ATLASSIAN_INSTANCE_URL, &urls);
    // A PAT needs no email: copy the file's, but add none from outside.
    let email_exports: &[&str] = if tokens.pat.is_empty() || !tokens.token.is_empty() {
        &[ATLASSIAN_EMAIL]
    } else {
        &[]
    };
    let email = plain(ATLASSIAN_EMAIL, ATLASSIAN_EMAIL, email_exports);
    let opt_in = plain(
        ALLOW_INSECURE_HTTP_ENV,
        JIRAIYA_ALLOW_INSECURE_HTTP,
        &[ALLOW_INSECURE_HTTP_ENV],
    );

    let mut notes = Vec::new();
    note_differences(&mut notes, env, url.as_ref(), &urls);
    note_differences(&mut notes, env, email.as_ref(), &[ATLASSIAN_EMAIL]);
    note_differences(&mut notes, env, opt_in.as_ref(), &[ALLOW_INSECURE_HTTP_ENV]);
    if !tokens.from_env {
        note_secret_differences(&mut notes, env, &tokens);
    }

    let problems = tokens.problems();
    let mut settings: Vec<Setting> = url.into_iter().chain(email).collect();
    if problems.is_empty() {
        settings.extend(tokens.into_settings());
    }
    settings.extend(opt_in);
    SourceMap {
        id,
        settings,
        problems,
        notes,
    }
}

/// A value that is not a secret, as the setting to write under `target`: the
/// file's `file_key`, else the first of `exported` the environment sets.
fn plain_setting(
    file: &Layer<'_>,
    env: &impl EnvSource,
    (file_key, target): (&str, &str),
    exported: &[&str],
) -> Option<Setting> {
    let (value, origin) = match non_blank(file, file_key) {
        Some(value) => (value, Origin::File),
        None => exported.iter().find_map(|name| {
            non_blank(env, name).map(|value| (value, Origin::Env((*name).to_string())))
        })?,
    };
    Some(Setting {
        key: target.to_string(),
        value: Secret::new(value),
        origin,
    })
}

/// The spellings of the two tokens one map would be migrated with.
struct Tokens {
    token: Vec<(String, Secret)>,
    pat: Vec<(String, Secret)>,
    from_env: bool,
}

impl Tokens {
    /// The file's, if it has either; else (with `fallback`) the
    /// environment's. So the auth mode is the file's when it has one, and a
    /// token of the other mode is never added from outside.
    fn select(file: &Layer<'_>, env: &impl EnvSource, fallback: bool) -> Self {
        let token = secret_spellings(file, ATLASSIAN_API_TOKEN);
        let pat = secret_spellings(file, ATLASSIAN_PAT);
        if token.is_empty() && pat.is_empty() && fallback {
            Self {
                token: secret_spellings(env, ATLASSIAN_API_TOKEN),
                pat: secret_spellings(env, ATLASSIAN_PAT),
                from_env: true,
            }
        } else {
            Self {
                token,
                pat,
                from_env: false,
            }
        }
    }

    /// Why these cannot be one login.
    fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if !self.token.is_empty() && !self.pat.is_empty() {
            problems.push(format!(
                "both an API token and a PAT are configured ({})",
                names_of(self.token.iter().chain(&self.pat))
            ));
        }
        for spellings in [&self.token, &self.pat] {
            if spellings.len() > 1 {
                problems.push(format!(
                    "{} are all set; set only one of them",
                    names_of(spellings.iter())
                ));
            }
        }
        problems
    }

    /// The settings that write them, under the spellings they have.
    fn into_settings(self) -> impl Iterator<Item = Setting> {
        let from_env = self.from_env;
        self.token
            .into_iter()
            .chain(self.pat)
            .map(move |(var, value)| Setting {
                origin: if from_env {
                    Origin::Env(var.clone())
                } else {
                    Origin::File
                },
                key: var,
                value,
            })
    }
}

/// The variable names of some secret spellings, for a message.
fn names_of<'a>(spellings: impl Iterator<Item = &'a (String, Secret)>) -> String {
    spellings
        .map(|(var, _)| var.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Notes each of `exported` whose value differs from the one being copied.
fn note_differences(
    notes: &mut Vec<String>,
    env: &impl EnvSource,
    setting: Option<&Setting>,
    exported: &[&str],
) {
    let Some(setting) = setting else {
        return;
    };
    for name in exported {
        if non_blank(env, name).is_some_and(|v| v != setting.value.expose_secret()) {
            notes.push(format!(
                "the exported {name} differs from the value being copied"
            ));
        }
    }
}

/// [`note_differences`] for the tokens the file supplies: any exported
/// spelling of either that the file does not have in the same form.
fn note_secret_differences(notes: &mut Vec<String>, env: &impl EnvSource, file: &Tokens) {
    if file.token.is_empty() && file.pat.is_empty() {
        return;
    }
    for name in [ATLASSIAN_API_TOKEN, ATLASSIAN_PAT] {
        for exported in secret_spellings(env, name) {
            if !file.token.contains(&exported) && !file.pat.contains(&exported) {
                notes.push(format!(
                    "the exported {} differs from what the settings file has, which is what \
                     is copied",
                    exported.0
                ));
            }
        }
    }
}

/// The target's `env` map, as JSON.
pub(crate) type EnvMap = Map<String, Value>;

/// The shape jiraiya needs the parts of its file that are written to have.
#[derive(Deserialize)]
struct TargetShape {
    #[serde(default, rename = "env")]
    _env: HashMap<String, String>,
    #[serde(default, rename = "profiles")]
    _profiles: HashMap<String, Profile>,
}

/// Reads the target settings file; a missing one is an empty object.
///
/// # Errors
///
/// The file cannot be read or parsed, jiraiya could not load its `env` maps,
/// or it is a link that leads nowhere. No error quotes the file.
pub(crate) fn read_target(path: &Path) -> Result<Value> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == io::ErrorKind::NotFound && !is_dangling(path) => {
            return Ok(Value::Object(Map::new()));
        }
        Err(e) => {
            return Err(e).with_context(|| format!("Failed to read {}", path.display()));
        }
    };
    let parse_error = |e: &serde_json::Error| {
        anyhow!(describe_parse_error(e)).context(format!("Failed to parse {}", path.display()))
    };
    let value: Value = serde_json::from_str(&content).map_err(|e| parse_error(&e))?;
    // serde would read a struct from an array too, so objects are checked for.
    let profiles_are_objects = value
        .get("profiles")
        .and_then(Value::as_object)
        .is_none_or(|profiles| profiles.values().all(Value::is_object));
    if !value.is_object() || !profiles_are_objects {
        bail!(
            "Failed to parse {}: it and each of its profiles must be a JSON object",
            path.display()
        );
    }
    serde_json::from_str::<TargetShape>(&content).map_err(|e| parse_error(&e))?;
    Ok(value)
}

/// Whether `path`, which was not found, is missing because a link on the way
/// to it leads nowhere.
fn is_dangling(path: &Path) -> bool {
    path.ancestors()
        .find(|entry| entry.symlink_metadata().is_ok())
        .is_some_and(|entry| entry.is_symlink() && !entry.exists())
}

/// A copy of the `env` map `id` names in `target`; empty when there is none.
pub(crate) fn env_of(target: &Value, id: &MapId) -> EnvMap {
    let env = match id {
        MapId::Base => target.get("env"),
        MapId::Profile(name) => target
            .get("profiles")
            .and_then(|p| p.get(name))
            .and_then(|p| p.get("env")),
    };
    env.and_then(Value::as_object).cloned().unwrap_or_default()
}

/// `env`'s non-empty value for `key`.
fn value_of<'a>(env: &'a EnvMap, key: &str) -> Option<&'a str> {
    env.get(key)
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
}

/// Which keys of `env` hold the secret `name`, in jiraiya's spellings.
fn held_spellings(env: &EnvMap, name: &str) -> Vec<String> {
    jiraiya_spelling_names(name)
        .into_iter()
        .filter(|key| value_of(env, key).is_some())
        .collect()
}

/// Whether `env` holds an OAuth login.
fn has_oauth_login(env: &EnvMap) -> bool {
    OAUTH_TOKENS
        .iter()
        .any(|name| !held_spellings(env, name).is_empty())
}

/// One write to a target map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Change {
    /// The key and value to write, and where they came from.
    pub setting: Setting,
    /// The value being replaced, if the key is there.
    pub old: Option<Secret>,
    /// Keys that must go for the written login to work.
    pub removes: Vec<String>,
}

impl Change {
    /// Whether the key already holds this value.
    pub(crate) fn is_unchanged_value(&self) -> bool {
        self.old.as_ref() == Some(&self.setting.value)
    }
}

/// What migrating one map would do.
#[derive(Debug, Clone)]
pub(crate) struct MapPlan {
    /// The values the source supplies.
    pub source: SourceMap,
    /// The writes to make.
    pub changes: Vec<Change>,
    /// Why this map must be skipped; empty when it may be written.
    pub skip: Vec<String>,
}

/// Plans one map against the target's current `env`.
///
/// A value that is already there is not a change. If it nevertheless has keys
/// in its way, they are removed only with `remove_beside_unchanged`
/// (`--force`); otherwise the map is skipped, since nothing may be removed
/// without being asked for.
pub(crate) fn plan_map(
    source: &SourceMap,
    target: &EnvMap,
    remove_beside_unchanged: bool,
) -> MapPlan {
    let mut changes = Vec::new();
    let mut skip = source.problems.clone();
    for setting in &source.settings {
        let change = Change {
            setting: setting.clone(),
            old: target
                .get(&setting.key)
                .and_then(Value::as_str)
                .map(Secret::new),
            removes: removals_for(&setting.key, target),
        };
        if !change.is_unchanged_value() || (remove_beside_unchanged && !change.removes.is_empty()) {
            changes.push(change);
        } else if !change.removes.is_empty() {
            skip.push(format!(
                "{} already holds this value, but {} would have to be removed too: re-run with \
                 --force, or remove them from the file",
                setting.key,
                change.removes.join(", ")
            ));
        }
    }
    if source.problems.is_empty() {
        if !source.settings.iter().any(|s| is_token_key(&s.key))
            && changes_instance_url(target, &changes)
            && has_credentials(target)
        {
            skip.push(format!(
                "it would change the {ATLASSIAN_INSTANCE_URL} that the credentials already in \
                 the target are sent to, with no token migrated along with it"
            ));
        }
        skip.extend(check_login(&apply_changes(target, &changes)));
    }
    MapPlan {
        source: source.clone(),
        changes,
        skip,
    }
}

/// Whether `env` holds a token or a login of any kind.
fn has_credentials(env: &EnvMap) -> bool {
    has_oauth_login(env)
        || [ATLASSIAN_API_TOKEN, ATLASSIAN_PAT]
            .iter()
            .any(|name| !held_spellings(env, name).is_empty())
}

/// Whether `changes` would give `target` a different instance URL.
fn changes_instance_url(target: &EnvMap, changes: &[Change]) -> bool {
    changes.iter().any(|c| {
        c.setting.key == ATLASSIAN_INSTANCE_URL
            && value_of(target, ATLASSIAN_INSTANCE_URL) != Some(c.setting.value.expose_secret())
    })
}

/// Drops a new instance URL from `changes` if `target`'s OAuth login would
/// outlive them (its token was declined). jiraiya takes the login's site from
/// that URL but sends requests to the login's own cloud ID, so the URL would
/// name one site while another is worked on. Returns whether it dropped one.
pub(crate) fn withhold_url_from_oauth(target: &EnvMap, changes: &mut Vec<Change>) -> bool {
    if !changes_instance_url(target, changes) || !has_oauth_login(&apply_changes(target, changes)) {
        return false;
    }
    changes.retain(|c| c.setting.key != ATLASSIAN_INSTANCE_URL);
    true
}

/// The keys in `target` that would break a login whose secret is written
/// under `key`: other spellings of it, the other mode's token, and an OAuth
/// login. Empty when `key` is not a secret.
fn removals_for(key: &str, target: &EnvMap) -> Vec<String> {
    if !is_token_key(key) {
        return Vec::new();
    }
    let mut removes: Vec<String> = [ATLASSIAN_API_TOKEN, ATLASSIAN_PAT]
        .iter()
        .flat_map(|name| held_spellings(target, name))
        .filter(|held| held != key)
        .collect();
    if has_oauth_login(target) {
        removes.extend(
            target
                .keys()
                .filter(|k| k.starts_with(OAUTH_PREFIX) && value_of(target, k).is_some())
                .cloned(),
        );
    }
    removes
}

/// `target` with `changes` made to it: every removal, then every write.
pub(crate) fn apply_changes(target: &EnvMap, changes: &[Change]) -> EnvMap {
    let mut env = target.clone();
    for change in changes {
        for key in &change.removes {
            env.remove(key);
        }
    }
    for change in changes {
        env.insert(
            change.setting.key.clone(),
            Value::String(change.setting.value.expose_secret().to_string()),
        );
    }
    env
}

/// Why jiraiya could not use `env` as a login; empty when it could. Reads no
/// file and runs no command.
pub(crate) fn check_login(env: &EnvMap) -> Vec<String> {
    let mut reasons = Vec::new();
    let token = held_spellings(env, ATLASSIAN_API_TOKEN);
    let pat = held_spellings(env, ATLASSIAN_PAT);
    for spellings in [&token, &pat] {
        if spellings.len() > 1 {
            reasons.push(format!(
                "{} would all be set; only one may be",
                spellings.join(", ")
            ));
        }
    }
    let oauth = has_oauth_login(env);
    match (!token.is_empty(), !pat.is_empty(), oauth) {
        (false, false, false) => reasons.push("there is no API token or PAT".to_string()),
        (false, false, true) => reasons.push(
            "the target uses an OAuth login and no API token or PAT is being migrated".to_string(),
        ),
        (true, true, _) => reasons.push("both token modes would be configured".to_string()),
        (true, false, true) | (false, true, true) => {
            reasons.push("a token and an OAuth login would both be configured".to_string());
        }
        (true, false, false) | (false, true, false) => {}
    }
    for name in [ATLASSIAN_API_TOKEN, ATLASSIAN_PAT] {
        // The message never includes the value.
        if value_of(env, name)
            .is_some_and(|v| v.trim().is_empty() || v.chars().any(char::is_control))
        {
            reasons.push(format!("{name} is blank or contains control characters"));
        }
    }
    if !token.is_empty() && value_of(env, ATLASSIAN_EMAIL).is_none_or(|v| v.trim().is_empty()) {
        reasons.push(format!(
            "there is no {ATLASSIAN_EMAIL}, which an API token needs"
        ));
    }
    match value_of(env, ATLASSIAN_INSTANCE_URL).filter(|v| !v.trim().is_empty()) {
        None => reasons.push(format!("there is no {ATLASSIAN_INSTANCE_URL}")),
        Some(url) => {
            let allow = truthy_var(&OptIn(env), JIRAIYA_ALLOW_INSECURE_HTTP);
            if let Err(e) = validate_instance_url(url, allow) {
                reasons.push(url_reason(&e.to_string()));
            }
        }
    }
    reasons
}

/// [`validate_instance_url`]'s message, with its advice about the opt-in
/// pointed at the map being checked.
fn url_reason(message: &str) -> String {
    if !message.contains(ALLOW_INSECURE_HTTP_ENV) {
        return message.to_string();
    }
    format!(
        "{} (in this map: in jiraiya's file, or as {ALLOW_INSECURE_HTTP_ENV} in omni-dev's, \
         from where it is migrated)",
        message.replace(ALLOW_INSECURE_HTTP_ENV, JIRAIYA_ALLOW_INSECURE_HTTP)
    )
}

/// A target map as an [`EnvSource`], for the boolean opt-in.
struct OptIn<'a>(&'a EnvMap);

impl EnvSource for OptIn<'_> {
    fn var(&self, key: &str) -> Option<String> {
        value_of(self.0, key).map(str::to_string)
    }
}

/// The part of `env` that decides how a map signs in, to tell whether it
/// changed while questions were being answered.
pub(crate) fn connection_keys(env: &EnvMap) -> BTreeMap<String, Value> {
    let mut keys: BTreeSet<String> = [ATLASSIAN_API_TOKEN, ATLASSIAN_PAT]
        .iter()
        .flat_map(|name| jiraiya_spelling_names(name))
        .collect();
    keys.extend(
        [
            ATLASSIAN_INSTANCE_URL,
            ATLASSIAN_EMAIL,
            JIRAIYA_ALLOW_INSECURE_HTTP,
        ]
        .map(str::to_string),
    );
    env.iter()
        .filter(|(key, _)| keys.contains(*key) || key.starts_with(OAUTH_PREFIX))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Makes `changes` to the map `id` names in `target`, creating the objects on
/// the way. Everything else is left as it is.
pub(crate) fn apply_to_target(target: &mut Value, id: &MapId, changes: &[Change]) -> Result<()> {
    let env = apply_changes(&env_of(target, id), changes);
    let mut object = target
        .as_object_mut()
        .context("The target settings are not a JSON object")?;
    if let MapId::Profile(name) = id {
        for segment in ["profiles", name.as_str()] {
            object = object
                .entry(segment)
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .context("A target profile is not a JSON object")?;
        }
    }
    object.insert("env".to_string(), Value::Object(env));
    Ok(())
}

/// The lock on a target file, released when dropped.
#[derive(Debug)]
pub(crate) struct TargetLock(#[allow(dead_code)] fs::File);

/// Takes the lock jiraiya holds while it rewrites `path`
/// (`settings.json.lock`), creating a missing directory (`0700`).
pub(crate) fn lock_target(path: &Path) -> Result<TargetLock> {
    lock_target_for(path, LOCK_WAIT)
}

/// [`lock_target`], waiting up to `wait` for another holder.
fn lock_target_for(path: &Path, wait: Duration) -> Result<TargetLock> {
    use std::fs::TryLockError;

    let parent = parent_of(path);
    if !parent.exists() {
        crate::daemon::paths::ensure_dir_0700(parent)?;
    }
    let mut name = path
        .file_name()
        .map_or_else(|| "settings.json".into(), std::ffi::OsStr::to_os_string);
    name.push(".lock");
    let lock_path = path.with_file_name(name);
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(&lock_path)
        .with_context(|| format!("Failed to open the lock file {}", lock_path.display()))?;
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(TargetLock(file)),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(LOCK_POLL);
            }
            Err(TryLockError::WouldBlock) => bail!(
                "Another process has held the lock {} for {}s; nothing was written",
                lock_path.display(),
                wait.as_secs()
            ),
            Err(TryLockError::Error(e)) => return Err(e).context("Failed to lock the settings"), // patchcov: coverage ignore-line reason="try_lock on a file just opened for writing fails with anything but WouldBlock only on an OS fault such as ENOLCK, which a test cannot provoke"
        }
    }
}

/// The directory holding `path`.
fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Replaces `path` with `value` in one step, owner-only (`0600`), following a
/// symbolic link so that the link survives. The caller holds [`lock_target`].
pub(crate) fn write_target(_lock: &TargetLock, path: &Path, value: &Value) -> Result<()> {
    let real: PathBuf = if path.is_symlink() {
        fs::canonicalize(path)
            .with_context(|| format!("Failed to follow the link {}", path.display()))?
    } else {
        path.to_path_buf()
    };
    let formatted =
        serde_json::to_string_pretty(value).context("Failed to serialize the settings")?;
    let failed = || format!("Failed to write {}", real.display());
    let mut temp = tempfile::Builder::new()
        .prefix(".settings.json.")
        .suffix(".tmp")
        .tempfile_in(parent_of(&real))
        .with_context(failed)?;
    temp.write_all(formatted.as_bytes()).with_context(failed)?;
    temp.as_file().sync_all().with_context(failed)?;
    temp.persist(&real)
        .map_err(|e| e.error)
        .with_context(failed)?;
    crate::daemon::paths::set_file_0600(&real)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_support::env::MapEnv;
    use serde_json::json;

    fn settings(value: Value) -> Settings {
        serde_json::from_value(value).unwrap()
    }

    fn env_map(value: Value) -> EnvMap {
        value.as_object().unwrap().clone()
    }

    fn keys(map: &SourceMap) -> Vec<(&str, &str, &Origin)> {
        map.settings
            .iter()
            .map(|s| (s.key.as_str(), s.value.expose_secret(), &s.origin))
            .collect()
    }

    fn env_origin(name: &str) -> Origin {
        Origin::Env(name.to_string())
    }

    #[test]
    fn the_file_wins_over_the_environment_and_differences_are_named() {
        let file = settings(json!({"env": {
            "ATLASSIAN_INSTANCE_URL": "https://file.atlassian.net",
            "ATLASSIAN_EMAIL": "file@example.com",
            "ATLASSIAN_API_TOKEN": "file-sekret",
        }}));
        let env = MapEnv::new()
            .with("ATLASSIAN_INSTANCE_URL", "https://env.atlassian.net")
            .with("OMNI_DEV_ATLASSIAN_INSTANCE", "https://other.atlassian.net")
            .with("ATLASSIAN_EMAIL", "file@example.com")
            .with("ATLASSIAN_API_TOKEN", "env-sekret")
            .with("ATLASSIAN_PAT", "env-pat-sekret");
        let maps = collect(&file, &env, None);
        assert_eq!(
            keys(&maps[0]),
            [
                (
                    "ATLASSIAN_INSTANCE_URL",
                    "https://file.atlassian.net",
                    &Origin::File
                ),
                ("ATLASSIAN_EMAIL", "file@example.com", &Origin::File),
                ("ATLASSIAN_API_TOKEN", "file-sekret", &Origin::File),
            ]
        );
        let notes = maps[0].notes.join("\n");
        for name in [
            "ATLASSIAN_INSTANCE_URL",
            "OMNI_DEV_ATLASSIAN_INSTANCE",
            "ATLASSIAN_API_TOKEN",
            "ATLASSIAN_PAT",
        ] {
            assert!(notes.contains(name), "{name}: {notes}");
        }
        assert!(!notes.contains("ATLASSIAN_EMAIL"), "{notes}");
        assert!(!notes.contains("sekret"), "{notes}");
    }

    #[test]
    fn an_export_that_matches_the_file_is_not_noted() {
        let file = settings(json!({"env": {
            "ATLASSIAN_INSTANCE_URL": "https://s.atlassian.net",
            "ATLASSIAN_PAT": "same-sekret",
        }}));
        let env = MapEnv::new().with("ATLASSIAN_PAT", "same-sekret");
        let maps = collect(&file, &env, None);
        assert!(maps[0].notes.is_empty(), "{:?}", maps[0].notes);
    }

    #[test]
    fn the_environment_fills_the_base_map_when_the_file_is_empty() {
        let env = MapEnv::new()
            .with("OMNI_DEV_ATLASSIAN_INSTANCE", "https://o.atlassian.net")
            .with("ATLASSIAN_EMAIL", "e@example.com")
            .with("ATLASSIAN_API_TOKEN_COMMAND", "helper --x")
            .with("OMNI_DEV_ATLASSIAN_ALLOW_INSECURE_HTTP", "1");
        let maps = collect(&Settings::default(), &env, None);
        assert_eq!(maps.len(), 1);
        assert_eq!(maps[0].id, MapId::Base);
        assert_eq!(
            keys(&maps[0]),
            [
                (
                    "ATLASSIAN_INSTANCE_URL",
                    "https://o.atlassian.net",
                    &env_origin("OMNI_DEV_ATLASSIAN_INSTANCE")
                ),
                (
                    "ATLASSIAN_EMAIL",
                    "e@example.com",
                    &env_origin("ATLASSIAN_EMAIL")
                ),
                (
                    "ATLASSIAN_API_TOKEN_COMMAND",
                    "helper --x",
                    &env_origin("ATLASSIAN_API_TOKEN_COMMAND")
                ),
                (
                    "JIRAIYA_ALLOW_INSECURE_HTTP",
                    "1",
                    &env_origin("OMNI_DEV_ATLASSIAN_ALLOW_INSECURE_HTTP")
                ),
            ]
        );
    }

    #[test]
    fn atlassian_instance_url_outranks_the_override_variable() {
        let env = MapEnv::new()
            .with("ATLASSIAN_INSTANCE_URL", "https://a.atlassian.net")
            .with("OMNI_DEV_ATLASSIAN_INSTANCE", "https://b.atlassian.net");
        let maps = collect(&Settings::default(), &env, None);
        assert_eq!(
            maps[0].settings[0].value.expose_secret(),
            "https://a.atlassian.net"
        );
        assert!(maps[0].notes[0].contains("OMNI_DEV_ATLASSIAN_INSTANCE"));
    }

    #[test]
    fn the_file_decides_the_auth_mode() {
        let env = MapEnv::new()
            .with("ATLASSIAN_PAT", "env-pat")
            .with("ATLASSIAN_EMAIL", "env@example.com");
        let basic = settings(json!({"env": {"ATLASSIAN_API_TOKEN_FILE": "/t"}}));
        let maps = collect(&basic, &env, None);
        assert_eq!(
            keys(&maps[0]),
            [
                (
                    "ATLASSIAN_EMAIL",
                    "env@example.com",
                    &env_origin("ATLASSIAN_EMAIL")
                ),
                ("ATLASSIAN_API_TOKEN_FILE", "/t", &Origin::File),
            ]
        );

        let env = MapEnv::new()
            .with("ATLASSIAN_API_TOKEN", "env-token")
            .with("ATLASSIAN_EMAIL", "env@example.com");
        let pat = settings(json!({"env": {"ATLASSIAN_PAT_COMMAND": "c"}}));
        let maps = collect(&pat, &env, None);
        // A PAT needs no email, so none is added from the environment.
        assert_eq!(
            keys(&maps[0]),
            [("ATLASSIAN_PAT_COMMAND", "c", &Origin::File)]
        );
    }

    #[test]
    fn a_pat_map_keeps_the_email_the_file_has() {
        let file = settings(json!({"env": {"ATLASSIAN_PAT": "p", "ATLASSIAN_EMAIL": "e@x"}}));
        let maps = collect(&file, &MapEnv::new(), None);
        assert_eq!(
            keys(&maps[0]),
            [
                ("ATLASSIAN_EMAIL", "e@x", &Origin::File),
                ("ATLASSIAN_PAT", "p", &Origin::File),
            ]
        );
    }

    #[test]
    fn the_environment_never_fills_several_profiles() {
        let file = settings(json!({"profiles": {
            "b": {"env": {"ATLASSIAN_INSTANCE_URL": "https://b.atlassian.net"}},
            "a": {"env": {"ATLASSIAN_EMAIL": "a@x"}},
            "other": {"env": {"DATADOG_SITE": "x"}},
        }}));
        let env = MapEnv::new().with("ATLASSIAN_API_TOKEN", "t");
        let maps = collect(&file, &env, None);
        let ids: Vec<_> = maps.iter().map(|m| m.id.to_string()).collect();
        assert_eq!(ids, ["base", "profile 'a'", "profile 'b'"]);
        assert_eq!(keys(&maps[1]), [("ATLASSIAN_EMAIL", "a@x", &Origin::File)]);

        // The named profile alone, with the fallback.
        let maps = collect(&file, &env, Some("a"));
        assert_eq!(maps.len(), 1);
        assert_eq!(
            maps[0].settings[1].origin,
            env_origin("ATLASSIAN_API_TOKEN")
        );
    }

    #[test]
    fn conflicting_sources_are_a_problem_that_never_quotes_a_value() {
        let file = settings(json!({"env": {
            "ATLASSIAN_API_TOKEN": "sekret-a",
            "ATLASSIAN_API_TOKEN_FILE": "/t",
            "ATLASSIAN_PAT": "sekret-b",
        }}));
        let maps = collect(&file, &MapEnv::new(), None);
        let problems = maps[0].problems.join("\n");
        assert!(
            problems.contains("both an API token and a PAT"),
            "{problems}"
        );
        assert!(problems.contains("set only one"), "{problems}");
        assert!(!problems.contains("sekret"), "{problems}");
        assert!(maps[0].settings.is_empty());
        let plan = plan_map(&maps[0], &EnvMap::new(), true);
        assert_eq!(plan.skip, maps[0].problems);
    }

    fn basic_source() -> SourceMap {
        let file = settings(json!({"env": {
            "ATLASSIAN_INSTANCE_URL": "https://s.atlassian.net",
            "ATLASSIAN_EMAIL": "e@x",
            "ATLASSIAN_API_TOKEN": "new-sekret",
        }}));
        collect(&file, &MapEnv::new(), None).remove(0)
    }

    #[test]
    fn writing_a_token_removes_what_would_break_it() {
        let target = env_map(json!({
            "ATLASSIAN_API_TOKEN_ENV": "VAR",
            "ATLASSIAN_API_TOKEN_FILE": "/f",
            "ATLASSIAN_PAT_COMMAND": "c",
            "ATLASSIAN_OAUTH_REFRESH_TOKEN": "r",
            "ATLASSIAN_OAUTH_CLOUD_ID": "id",
            "JIRAIYA_OAUTH_CLIENT_ID": "app",
            "UNRELATED": "keep",
            "ATLASSIAN_PAT": "",
        }));
        let plan = plan_map(&basic_source(), &target, false);
        assert!(plan.skip.is_empty(), "{:?}", plan.skip);
        let token = plan
            .changes
            .iter()
            .find(|c| c.setting.key == "ATLASSIAN_API_TOKEN")
            .unwrap();
        assert_eq!(
            token.removes,
            [
                "ATLASSIAN_API_TOKEN_FILE",
                "ATLASSIAN_API_TOKEN_ENV",
                "ATLASSIAN_PAT_COMMAND",
                "ATLASSIAN_OAUTH_CLOUD_ID",
                "ATLASSIAN_OAUTH_REFRESH_TOKEN",
            ]
        );
        let result = apply_changes(&target, &plan.changes);
        let left: Vec<&String> = result.keys().collect();
        assert_eq!(
            left,
            [
                "ATLASSIAN_API_TOKEN",
                "ATLASSIAN_EMAIL",
                "ATLASSIAN_INSTANCE_URL",
                "ATLASSIAN_PAT",
                "JIRAIYA_OAUTH_CLIENT_ID",
                "UNRELATED",
            ]
        );
    }

    #[test]
    fn oauth_leftovers_without_a_token_are_left_alone() {
        let target = env_map(json!({"ATLASSIAN_OAUTH_SCOPES": "s"}));
        let plan = plan_map(&basic_source(), &target, false);
        assert!(plan.changes.iter().all(|c| c.removes.is_empty()));
        assert!(plan.skip.is_empty());
    }

    #[test]
    fn identical_values_are_not_changes() {
        let target = env_map(json!({
            "ATLASSIAN_INSTANCE_URL": "https://s.atlassian.net",
            "ATLASSIAN_EMAIL": "old@x",
            "ATLASSIAN_API_TOKEN": "new-sekret",
        }));
        let plan = plan_map(&basic_source(), &target, false);
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.changes[0].setting.key, "ATLASSIAN_EMAIL");
        assert!(!plan.changes[0].is_unchanged_value());
    }

    #[test]
    fn an_identical_token_with_keys_in_its_way_is_removed_only_when_forced() {
        let target = env_map(json!({
            "ATLASSIAN_INSTANCE_URL": "https://s.atlassian.net",
            "ATLASSIAN_EMAIL": "e@x",
            "ATLASSIAN_API_TOKEN": "new-sekret",
            "ATLASSIAN_PAT": "old-sekret",
        }));
        let plan = plan_map(&basic_source(), &target, false);
        assert!(plan.changes.is_empty());
        let skip = plan.skip.join("\n");
        assert!(skip.contains("ATLASSIAN_PAT would have to be removed"));
        assert!(skip.contains("both token modes"), "{skip}");
        assert!(!skip.contains("sekret"), "{skip}");

        let plan = plan_map(&basic_source(), &target, true);
        assert!(plan.skip.is_empty(), "{:?}", plan.skip);
        assert_eq!(plan.changes.len(), 1);
        assert!(plan.changes[0].is_unchanged_value());
        assert_eq!(plan.changes[0].removes, ["ATLASSIAN_PAT"]);
    }

    #[test]
    fn check_login_names_each_reason() {
        let reasons = |value: Value| check_login(&env_map(value)).join("\n");
        let url = "https://s.atlassian.net";
        assert_eq!(
            reasons(json!({"ATLASSIAN_INSTANCE_URL": url, "ATLASSIAN_PAT_ENV": "V"})),
            ""
        );
        let empty = reasons(json!({}));
        assert!(empty.contains("no API token or PAT"), "{empty}");
        assert!(empty.contains("no ATLASSIAN_INSTANCE_URL"), "{empty}");
        assert!(
            reasons(json!({"ATLASSIAN_INSTANCE_URL": url, "ATLASSIAN_API_TOKEN": "t"}))
                .contains("no ATLASSIAN_EMAIL")
        );
        assert!(reasons(json!({"ATLASSIAN_OAUTH_ACCESS_TOKEN_FILE": "/a"}))
            .contains("uses an OAuth login"));
        assert!(reasons(
            json!({"ATLASSIAN_PAT": "p", "ATLASSIAN_OAUTH_ACCESS_TOKEN_COMMAND": "c"})
        )
        .contains("a token and an OAuth login"));
        let twice = reasons(json!({
            "ATLASSIAN_INSTANCE_URL": url,
            "ATLASSIAN_PAT": "p",
            "ATLASSIAN_PAT_FILE": "/p",
        }));
        assert!(
            twice.contains("ATLASSIAN_PAT, ATLASSIAN_PAT_FILE would all be set"),
            "{twice}"
        );
        for blank in ["  ", "a\nb"] {
            let out = reasons(json!({"ATLASSIAN_INSTANCE_URL": url, "ATLASSIAN_PAT": blank}));
            assert!(out.contains("blank or contains control"), "{out}");
        }
    }

    #[test]
    fn check_login_applies_jiraiyas_url_rules_and_opt_in() {
        let reasons = |url: &str, opt_in: &str| {
            check_login(&env_map(json!({
                "ATLASSIAN_INSTANCE_URL": url,
                "ATLASSIAN_PAT": "p",
                "JIRAIYA_ALLOW_INSECURE_HTTP": opt_in,
            })))
            .join("\n")
        };
        assert_eq!(reasons("http://jira.internal", "1"), "");
        assert!(reasons("http://jira.internal", "").contains("unencrypted"));
        assert!(reasons("https://s.atlassian.net/wiki", "").contains("has a path"));
        assert!(reasons("https://s.atlassian.net/?a=hunter2", "").contains("query string"));
        let user = reasons("https://me:hunter2@jira.example.com", "");
        assert!(user.contains("user name"), "{user}");
        assert!(!user.contains("hunter2"), "{user}");
    }

    #[test]
    fn a_stray_export_does_not_make_a_map() {
        let env = MapEnv::new()
            .with("ATLASSIAN_EMAIL", "e@x")
            .with("OMNI_DEV_ATLASSIAN_ALLOW_INSECURE_HTTP", "1");
        assert!(collect(&Settings::default(), &env, None).is_empty());
        // The same keys written in the file are configuration, and are checked.
        let file = settings(json!({"env": {"ATLASSIAN_EMAIL": "e@x"}}));
        assert_eq!(collect(&file, &MapEnv::new(), None).len(), 1);
    }

    #[test]
    fn a_url_without_a_token_never_redirects_the_targets_credentials() {
        let file = settings(json!({"env": {"ATLASSIAN_INSTANCE_URL": "https://b.atlassian.net"}}));
        let source = collect(&file, &MapEnv::new(), None).remove(0);
        for url in [json!("https://a.atlassian.net"), json!("")] {
            let target = env_map(json!({
                "ATLASSIAN_INSTANCE_URL": url,
                "ATLASSIAN_PAT": "a-sekret",
            }));
            for force in [false, true] {
                let skip = plan_map(&source, &target, force).skip.join("\n");
                assert!(skip.contains("no token migrated along with it"), "{skip}");
            }
        }
        // The URL it already has is not a redirect.
        let target = env_map(json!({
            "ATLASSIAN_INSTANCE_URL": "https://b.atlassian.net",
            "ATLASSIAN_PAT": "a-sekret",
        }));
        assert!(plan_map(&source, &target, true).skip.is_empty());
    }

    #[test]
    fn the_opt_in_advice_names_jiraiyas_key() {
        let reasons = check_login(&env_map(json!({
            "ATLASSIAN_INSTANCE_URL": "http://jira.internal",
            "ATLASSIAN_PAT": "p",
        })))
        .join("\n");
        assert!(
            reasons.contains("set JIRAIYA_ALLOW_INSECURE_HTTP=1"),
            "{reasons}"
        );
        assert!(reasons.contains("from where it is migrated"), "{reasons}");
    }

    #[test]
    fn apply_to_target_changes_only_the_named_map() {
        let mut target = json!({
            "env": {"A": "1"},
            "profiles": {"other": {"env": {"B": "2"}, "note": 3}},
            "mcp": {"read_only": true},
            "unknown": [1, 2],
        });
        let before = target.clone();
        let change = Change {
            setting: Setting {
                key: "ATLASSIAN_EMAIL".to_string(),
                value: Secret::new("e@x"),
                origin: Origin::File,
            },
            old: None,
            removes: Vec::new(),
        };
        apply_to_target(
            &mut target,
            &MapId::Profile("work".to_string()),
            std::slice::from_ref(&change),
        )
        .unwrap();
        assert_eq!(target["profiles"]["work"]["env"]["ATLASSIAN_EMAIL"], "e@x");
        assert_eq!(target["profiles"]["other"], before["profiles"]["other"]);
        for key in ["env", "mcp", "unknown"] {
            assert_eq!(target[key], before[key], "{key}");
        }
        apply_to_target(&mut target, &MapId::Base, &[change]).unwrap();
        assert_eq!(target["env"], json!({"A": "1", "ATLASSIAN_EMAIL": "e@x"}));
    }

    #[test]
    fn read_target_refuses_what_jiraiya_could_not_load_without_quoting_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        assert_eq!(read_target(&path).unwrap(), json!({}));
        for content in [
            "{ \"env\": { \"ATLASSIAN_API_TOKEN\": 8675309 } }",
            "{ \"env\": \"sekret-8675309\" }",
            "{ \"profiles\": { \"p\": [] } }",
            "[]",
            "{ \"env\": {}, \"env\": {} }",
            "not json 8675309",
            "",
        ] {
            fs::write(&path, content).unwrap();
            let error = format!("{:#}", read_target(&path).unwrap_err());
            assert!(error.contains("Failed to parse"), "{content}: {error}");
            assert!(!error.contains("8675309"), "{content}: {error}");
        }
        fs::write(&path, "{\"mcp\": 1, \"other\": null}").unwrap();
        assert!(read_target(&path).is_ok());
        // A directory in the file's place cannot be read.
        let error = read_target(dir.path()).unwrap_err();
        assert!(format!("{error:#}").contains("Failed to read"));
    }

    #[cfg(unix)]
    #[test]
    fn read_target_refuses_a_link_that_leads_nowhere() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("settings.json");
        std::os::unix::fs::symlink(dir.path().join("gone"), &link).unwrap();
        assert!(read_target(&link).is_err());
        let linked_dir = dir.path().join("linked");
        std::os::unix::fs::symlink(dir.path().join("gone"), &linked_dir).unwrap();
        assert!(read_target(&linked_dir.join("settings.json")).is_err());
    }

    #[test]
    fn write_target_is_owner_only_and_leaves_no_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new").join("settings.json");
        let lock = lock_target(&path).unwrap();
        write_target(&lock, &path, &json!({"env": {}})).unwrap();
        assert_eq!(read_target(&path).unwrap(), json!({"env": {}}));
        let mut names: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["settings.json", "settings.json.lock"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(path.parent().unwrap()), 0o700);
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_target_follows_a_symlink_and_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles.json");
        fs::write(&real, "{}").unwrap();
        let link = dir.path().join("settings.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let lock = lock_target(&link).unwrap();
        write_target(&lock, &link, &json!({"env": {}})).unwrap();
        assert!(link.is_symlink());
        assert_eq!(read_target(&real).unwrap(), json!({"env": {}}));
    }

    #[test]
    fn a_bare_file_name_lives_in_the_current_directory() {
        assert_eq!(parent_of(Path::new("settings.json")), Path::new("."));
    }

    #[test]
    fn a_lock_file_that_cannot_be_opened_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("settings.json.lock")).unwrap();
        let error = lock_target(&dir.path().join("settings.json")).unwrap_err();
        assert!(
            error.to_string().contains("Failed to open the lock file"),
            "{error}"
        );
    }

    #[test]
    fn a_failed_write_is_reported_and_leaves_no_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let lock = lock_target(&dir.path().join("settings.json")).unwrap();
        let occupied = dir.path().join("occupied");
        fs::create_dir(&occupied).unwrap();
        // No directory to put the temporary in, then nothing to rename it onto.
        for path in [dir.path().join("gone").join("settings.json"), occupied] {
            let error = write_target(&lock, &path, &json!({})).unwrap_err();
            assert!(error.to_string().contains("Failed to write"), "{error}");
        }
        let mut names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["occupied", "settings.json.lock"]);
    }

    #[cfg(unix)]
    #[test]
    fn writing_through_a_link_that_leads_nowhere_fails() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("settings.json");
        std::os::unix::fs::symlink(dir.path().join("gone"), &link).unwrap();
        let lock = lock_target(&link).unwrap();
        let error = write_target(&lock, &link, &json!({})).unwrap_err();
        assert!(
            error.to_string().contains("Failed to follow the link"),
            "{error}"
        );
        assert!(link.is_symlink() && !link.exists());
    }

    #[test]
    fn a_held_lock_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let first = lock_target(&path).unwrap();
        let error = lock_target_for(&path, Duration::from_millis(60)).unwrap_err();
        assert!(error.to_string().contains("Another process"), "{error}");
        drop(first);
        lock_target_for(&path, Duration::from_millis(60)).unwrap();
    }

    #[test]
    fn connection_keys_ignores_unrelated_settings() {
        let env = env_map(json!({
            "ATLASSIAN_EMAIL": "e",
            "ATLASSIAN_PAT_ENV": "V",
            "ATLASSIAN_OAUTH_EXPIRES_AT": "1",
            "UNRELATED": "x",
        }));
        let kept: Vec<String> = connection_keys(&env).into_keys().collect();
        assert_eq!(
            kept,
            [
                "ATLASSIAN_EMAIL",
                "ATLASSIAN_OAUTH_EXPIRES_AT",
                "ATLASSIAN_PAT_ENV"
            ]
        );
    }
}
