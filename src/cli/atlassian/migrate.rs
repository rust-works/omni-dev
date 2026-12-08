//! `omni-dev atlassian migrate`: moving Atlassian configuration to jiraiya.
//!
//! The engine is [`crate::atlassian::migrate`]; this module asks the
//! questions and reports. Nothing printed here is a token or a `_COMMAND`
//! string: only key names, and the instance URL and email.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};

use crate::atlassian::auth::{
    ATLASSIAN_API_TOKEN, ATLASSIAN_EMAIL, ATLASSIAN_INSTANCE_URL, ATLASSIAN_PAT,
};
use crate::atlassian::instance_url::sanitize_instance_url_for_display;
use crate::atlassian::migrate::{
    apply_changes, apply_to_target, check_login, collect, connection_keys, env_of, is_token_key,
    lock_target, plan_map, read_target, withhold_url_from_oauth, write_target, Change, EnvMap,
    MapPlan, Origin, Setting, SourceMap, JIRAIYA_ALLOW_INSECURE_HTTP, OAUTH_PREFIX,
};
use crate::cli::format::sanitize_for_terminal;
use crate::utils::env::{EnvSource, SystemEnv};
use crate::utils::secret::Secret;
use crate::utils::secret_env::jiraiya_spelling_names;
use crate::utils::settings::{active_profile_from, Settings};

/// Moves Atlassian configuration to another tool.
#[derive(Parser)]
pub struct MigrateCommand {
    /// The migrate subcommand to execute.
    #[command(subcommand)]
    pub command: MigrateSubcommands,
}

/// Migrate subcommands.
#[derive(Subcommand)]
pub enum MigrateSubcommands {
    /// Copies Atlassian connection settings to jiraiya's settings file.
    ///
    /// Reads ~/.omni-dev/settings.json and writes ~/.jiraiya/settings.json: the
    /// instance URL, email, API token or PAT (with their _FILE and _COMMAND forms,
    /// copied as they are: no file is read and no command is run) and the
    /// allow-insecure-HTTP opt-in. The omni-dev file is not modified.
    ///
    /// THE SETTINGS FILE WINS over the environment here, the reverse of how
    /// omni-dev resolves them when it runs. An environment variable only fills a
    /// value the file does not have, and only for the base `env` map, or for the
    /// profile named with --profile (or OMNI_DEV_PROFILE), which then is the only
    /// map migrated. An exported value that differs from the one copied is
    /// reported by name. OMNI_DEV_ATLASSIAN_INSTANCE supplies the instance URL
    /// when nothing else does.
    ///
    /// Each setting is confirmed separately; only `y` or `yes` accepts. A value
    /// already in the target is not asked about. Writing a token may require
    /// removing keys that would break the login (its other forms, the other
    /// token, jiraiya's OAuth login); the same question names them. A map that
    /// would not be a usable login is skipped, with or without --force, and the
    /// command exits non-zero.
    Secrets(SecretsCommand),
}

impl MigrateCommand {
    /// Executes the migrate command.
    // patchcov: coverage ignore reason="process-bound: reads and writes the real user's settings files and stdin; SecretsCommand::run is the tested seam"
    pub fn execute(self) -> Result<()> {
        match self.command {
            MigrateSubcommands::Secrets(cmd) => cmd.execute(),
        }
    }
    // patchcov: coverage end
}

/// Arguments of `atlassian migrate secrets`.
#[derive(Parser)]
pub struct SecretsCommand {
    /// Migrates every setting without asking, overwriting what is there.
    #[arg(long)]
    pub force: bool,

    /// Shows what would change, by key name, and writes nothing.
    #[arg(long)]
    pub dry_run: bool,
}

/// The two settings files.
struct Paths {
    source: PathBuf,
    target: PathBuf,
}

impl SecretsCommand {
    /// Migrates from the user's omni-dev settings to their jiraiya settings.
    // patchcov: coverage ignore reason="process-bound: binds the real home directory, environment, stdin and stdout; run() takes all of them injected and is what the tests drive"
    pub fn execute(self) -> Result<()> {
        let home = dirs::home_dir().context("Failed to determine home directory")?;
        let paths = Paths {
            source: Settings::get_settings_path()?,
            target: home.join(".jiraiya").join("settings.json"),
        };
        self.run(
            &paths,
            &SystemEnv,
            active_profile_from(&SystemEnv).as_deref(),
            &mut io::stdin().lock(),
            &mut io::stdout(),
        )
    }
    // patchcov: coverage end

    /// [`execute`](Self::execute) over injected files, environment, profile
    /// and streams.
    fn run(
        &self,
        paths: &Paths,
        env: &impl EnvSource,
        profile: Option<&str>,
        reader: &mut dyn BufRead,
        out: &mut dyn Write,
    ) -> Result<()> {
        refuse_shared_file(paths)?;
        let settings = Settings::load_from_path(&paths.source)?;
        let sources = collect(&settings, env, profile);
        if sources.is_empty() {
            let selected = profile.map_or_else(String::new, |name| {
                format!(
                    " for profile '{}', the only one looked at (--profile or OMNI_DEV_PROFILE)",
                    sanitize_for_terminal(name)
                )
            });
            bail!(
                "Nothing to migrate: no Atlassian settings in {} or the environment{selected}",
                paths.source.display()
            );
        }
        if let Some(profile) = profile {
            writeln!(
                out,
                "Only profile '{}' is migrated (--profile or OMNI_DEV_PROFILE).",
                sanitize_for_terminal(profile)
            )?;
        }
        let target = read_target(&paths.target)?;
        let plans = plan_all(&sources, &target, self.force);
        if self.dry_run {
            return preview(out, paths, &plans, &target);
        }

        let interactive = !self.force;
        let accepted = if interactive {
            print_findings(out, paths, &plans)?;
            let mut accepted = ask_all(reader, out, paths, &plans)?;
            keep_oauth_sites(out, &plans, &mut accepted, &target)?;
            accepted
        } else {
            all_changes(&plans)
        };
        let mut outcome = Outcome {
            plans,
            accepted,
            before: target,
        };
        if outcome.has_changes() {
            outcome.write(paths, &sources, interactive)?;
        }
        if !interactive {
            print_findings(out, paths, &outcome.plans)?;
        }
        outcome.report(out, paths)?;
        finish(&outcome.plans)
    }
}

/// Reports what a run would do, writing nothing.
fn preview(
    out: &mut dyn Write,
    paths: &Paths,
    plans: &[MapPlan],
    target: &serde_json::Value,
) -> Result<()> {
    print_findings(out, paths, plans)?;
    for plan in plans.iter().filter(|p| p.skip.is_empty()) {
        print_changes(out, paths, plan, &plan.changes, Tense::Would)?;
        print_warnings(out, plan, &plan.changes, &env_of(target, &plan.source.id))?;
    }
    writeln!(out, "Dry run: nothing was written.")?;
    finish(plans)
}

/// What a run that may write has decided, and what it decided it against.
struct Outcome {
    plans: Vec<MapPlan>,
    /// The changes to make, in `plans` order.
    accepted: Vec<Vec<Change>>,
    /// The target the changes are made to.
    before: serde_json::Value,
}

impl Outcome {
    fn has_changes(&self) -> bool {
        self.accepted.iter().any(|changes| !changes.is_empty())
    }

    /// Writes the accepted changes into a fresh read of the target, under the
    /// lock. Answers given to questions hold only if what they were about is
    /// unchanged; without questions, the plan is made again from that read.
    fn write(&mut self, paths: &Paths, sources: &[SourceMap], interactive: bool) -> Result<()> {
        let lock = lock_target(&paths.target)?;
        refuse_shared_file(paths)?;
        let fresh = read_target(&paths.target)?;
        if interactive {
            refuse_changed(&self.plans, &self.before, &fresh)?;
        } else {
            self.plans = plan_all(sources, &fresh, true);
            self.accepted = all_changes(&self.plans);
        }
        let mut updated = fresh.clone();
        for (plan, changes) in self.plans.iter().zip(&self.accepted) {
            if !changes.is_empty() {
                apply_to_target(&mut updated, &plan.source.id, changes)?;
            }
        }
        if updated != fresh {
            write_target(&lock, &paths.target, &updated)?;
        }
        self.before = fresh;
        Ok(())
    }

    /// Reports every key written or removed, or why nothing was.
    fn report(&self, out: &mut dyn Write, paths: &Paths) -> Result<()> {
        if !self.has_changes() {
            let up_to_date = self
                .plans
                .iter()
                .all(|p| p.skip.is_empty() && p.changes.is_empty());
            let reason = if up_to_date {
                "Already up to date"
            } else {
                "Nothing was accepted or could be migrated"
            };
            writeln!(out, "{reason}: {} was not written.", paths.target.display())?;
            return Ok(());
        }
        writeln!(out, "Wrote {}", paths.target.display())?;
        for (plan, changes) in self.plans.iter().zip(&self.accepted) {
            print_changes(out, paths, plan, changes, Tense::Did)?;
            let before = env_of(&self.before, &plan.source.id);
            print_warnings(out, plan, changes, &before)?;
        }
        Ok(())
    }
}

/// Refuses to run when the target is the omni-dev file itself (say through a
/// link), which must never be modified.
fn refuse_shared_file(paths: &Paths) -> Result<()> {
    if let (Ok(source), Ok(target)) = (
        std::fs::canonicalize(&paths.source),
        std::fs::canonicalize(&paths.target),
    ) {
        if source == target {
            bail!(
                "{} and {} are the same file; the omni-dev settings are never modified",
                paths.source.display(),
                paths.target.display()
            );
        }
    }
    Ok(())
}

/// Plans every map against `target`.
fn plan_all(sources: &[SourceMap], target: &serde_json::Value, force: bool) -> Vec<MapPlan> {
    sources
        .iter()
        .map(|source| plan_map(source, &env_of(target, &source.id), force))
        .collect()
}

/// Every change of every map that may be written, in `plans` order.
fn all_changes(plans: &[MapPlan]) -> Vec<Vec<Change>> {
    plans
        .iter()
        .map(|plan| {
            if plan.skip.is_empty() {
                plan.changes.clone()
            } else {
                Vec::new()
            }
        })
        .collect()
}

/// Asks about each change of each map that may be written, and returns the
/// accepted ones in `plans` order.
fn ask_all(
    reader: &mut dyn BufRead,
    out: &mut dyn Write,
    paths: &Paths,
    plans: &[MapPlan],
) -> Result<Vec<Vec<Change>>> {
    let mut accepted = all_changes(plans);
    for (plan, changes) in plans.iter().zip(&mut accepted) {
        let mut yes = Vec::new();
        for change in changes.drain(..) {
            write!(out, "{}? [y/N] ", question(paths, plan, &change))?;
            out.flush()?;
            let mut answer = String::new();
            if reader.read_line(&mut answer)? == 0 {
                writeln!(out)?;
                bail!(
                    "Input ended before every question was answered; nothing was written. \
                     Use --force to migrate without questions."
                );
            }
            if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                yes.push(change);
            }
        }
        *changes = yes;
    }
    Ok(accepted)
}

/// Takes back an accepted instance URL that would sit beside an OAuth login
/// for another site, and says so.
fn keep_oauth_sites(
    out: &mut dyn Write,
    plans: &[MapPlan],
    accepted: &mut [Vec<Change>],
    target: &serde_json::Value,
) -> Result<()> {
    for (plan, changes) in plans.iter().zip(accepted) {
        if withhold_url_from_oauth(&env_of(target, &plan.source.id), changes) {
            writeln!(
                out,
                "Not writing {ATLASSIAN_INSTANCE_URL} ({}): the OAuth login there is for the \
                 current site, and replacing the login was declined.",
                map_name(plan)
            )?;
        }
    }
    Ok(())
}

/// Fails if a map that was asked about no longer signs in the way it did when
/// the questions were put.
fn refuse_changed(
    plans: &[MapPlan],
    asked: &serde_json::Value,
    fresh: &serde_json::Value,
) -> Result<()> {
    for plan in plans {
        if !plan.skip.is_empty() || plan.changes.is_empty() {
            continue;
        }
        let id = &plan.source.id;
        if connection_keys(&env_of(asked, id)) != connection_keys(&env_of(fresh, id)) {
            bail!(
                "The {} map of the target changed while you were answering; nothing was \
                 written. Run the command again.",
                sanitize_for_terminal(&id.to_string())
            );
        }
    }
    Ok(())
}

/// The map's name, safe to print.
fn map_name(plan: &MapPlan) -> String {
    sanitize_for_terminal(&plan.source.id.to_string())
}

/// A value that may be shown: the instance URL, the email and the opt-in.
fn shown(key: &str, value: &Secret) -> Option<String> {
    match key {
        ATLASSIAN_INSTANCE_URL => Some(
            sanitize_instance_url_for_display(value.expose_secret()).map_or_else(
                || "(not shown)".to_string(),
                |url| sanitize_for_terminal(&url),
            ),
        ),
        ATLASSIAN_EMAIL => Some(sanitize_for_terminal(value.expose_secret())),
        // A boolean; anything else is not repeated, in case it is not one.
        JIRAIYA_ALLOW_INSECURE_HTTP => {
            let value = value.expose_secret().trim().to_ascii_lowercase();
            let known = ["1", "true", "yes", "0", "false", "no"].contains(&value.as_str());
            Some(if known {
                value
            } else {
                "(unrecognised value)".to_string()
            })
        }
        _ => None,
    }
}

/// Where a setting comes from, and what writing it means for a literal token.
fn provenance(paths: &Paths, setting: &Setting) -> String {
    match &setting.origin {
        Origin::File => format!("from {}", paths.source.display()),
        Origin::Env(var) if setting.is_literal_token() => format!(
            "from the environment variable {var}; the token itself is stored on disk in plain \
             text"
        ),
        Origin::Env(var) => format!("from the environment variable {var}"),
    }
}

/// What kind of reference `key` is, when it is not the value itself.
fn reference_kind(key: &str) -> Option<&'static str> {
    if ![ATLASSIAN_API_TOKEN, ATLASSIAN_PAT]
        .iter()
        .any(|name| jiraiya_spelling_names(name)[1..].iter().any(|s| s == key))
    {
        return None;
    }
    ["_FILE", "_COMMAND", "_ENV"]
        .into_iter()
        .find(|suffix| key.ends_with(suffix))
}

/// Removed keys, split into the ordinary ones and the OAuth login's.
fn split_removals(removes: &[String]) -> (Vec<String>, Vec<String>) {
    removes
        .iter()
        .map(|key| sanitize_for_terminal(key))
        .partition(|key| !key.starts_with(OAUTH_PREFIX))
}

/// The question put for one change, without its answer prompt.
fn question(paths: &Paths, plan: &MapPlan, change: &Change) -> String {
    let setting = &change.setting;
    let key = &setting.key;
    let new = shown(key, &setting.value);
    let old = change.old.as_ref().and_then(|old| shown(key, old));
    let verb = if change.old.is_some() {
        "Overwrite"
    } else {
        "Add"
    };
    let values = match (old, new) {
        (Some(old), Some(new)) => format!(": {old} -> {new}"),
        (None, Some(new)) => format!(": {new}"),
        _ => String::new(),
    };
    let mut text = format!(
        "{}: {verb} {key}{values} ({})",
        map_name(plan),
        provenance(paths, setting)
    );
    if change.old.is_some() {
        if let Some(kind) = reference_kind(key) {
            text.push_str(&format!(", replacing the {kind} reference there"));
        }
    }
    let (keys, oauth) = split_removals(&change.removes);
    if !keys.is_empty() {
        text.push_str(&format!(", and remove {}", keys.join(", ")));
    }
    if !oauth.is_empty() {
        text.push_str(&format!(
            ", and remove the OAuth login ({}; not revoked at Atlassian)",
            oauth.join(", ")
        ));
    }
    text
}

/// Whether changes are being described before or after the fact.
#[derive(Clone, Copy)]
enum Tense {
    Would,
    Did,
}

/// Reports every key added, overwritten or removed, by name.
fn print_changes(
    out: &mut dyn Write,
    paths: &Paths,
    plan: &MapPlan,
    changes: &[Change],
    tense: Tense,
) -> Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    let (add, overwrite, remove) = match tense {
        Tense::Would => ("would add", "would overwrite", "would remove"),
        Tense::Did => ("added", "overwrote", "removed"),
    };
    writeln!(out, "{}:", map_name(plan))?;
    for change in changes {
        let setting = &change.setting;
        let key = &setting.key;
        if !change.is_unchanged_value() {
            let (verb, note) = match (&change.old, reference_kind(key)) {
                (None, _) => (add, String::new()),
                (Some(_), None) => (overwrite, String::new()),
                (Some(_), Some(kind)) => (overwrite, format!(", replacing a {kind} reference")),
            };
            writeln!(out, "  {verb} {key} ({}){note}", provenance(paths, setting))?;
        }
        let (keys, oauth) = split_removals(&change.removes);
        for removed in keys {
            let note = reference_kind(&removed)
                .map_or_else(String::new, |kind| format!(" (a {kind} reference)"));
            writeln!(out, "  {remove} {removed}{note}")?;
        }
        if !oauth.is_empty() {
            writeln!(
                out,
                "  {remove} the OAuth login: {} (not revoked at Atlassian)",
                oauth.join(", ")
            )?;
        }
    }
    Ok(())
}

/// What is worth knowing before any change: differing exports, token files
/// that live in omni-dev's directory, and the maps being skipped.
fn print_findings(out: &mut dyn Write, paths: &Paths, plans: &[MapPlan]) -> Result<()> {
    let omni_dir = paths.source.parent();
    for plan in plans {
        let map = map_name(plan);
        for note in &plan.source.notes {
            writeln!(out, "Note ({map}): {}.", sanitize_for_terminal(note))?;
        }
        for setting in &plan.source.settings {
            if reference_kind(&setting.key) == Some("_FILE")
                && omni_dir
                    .is_some_and(|dir| Path::new(setting.value.expose_secret()).starts_with(dir))
            {
                writeln!(
                    out,
                    "Warning ({map}): {} points into omni-dev's directory; removing omni-dev's \
                     data would break the login.",
                    setting.key
                )?;
            }
        }
        if !plan.skip.is_empty() {
            writeln!(out, "Skipping {map}:")?;
            for reason in &plan.skip {
                writeln!(out, "  - {}", sanitize_for_terminal(reason))?;
            }
        }
    }
    Ok(())
}

/// Warns when the accepted changes pair a token and a site that did not come
/// together, or leave a login that cannot be used.
fn print_warnings(
    out: &mut dyn Write,
    plan: &MapPlan,
    accepted: &[Change],
    before: &EnvMap,
) -> Result<()> {
    if accepted.is_empty() {
        return Ok(());
    }
    let map = map_name(plan);
    let after = apply_changes(before, accepted);
    let migrated = |setting: &Setting| {
        after.get(&setting.key).and_then(serde_json::Value::as_str)
            == Some(setting.value.expose_secret())
    };
    let source = &plan.source.settings;
    let url_migrated = source
        .iter()
        .any(|s| s.key == ATLASSIAN_INSTANCE_URL && migrated(s));
    let token_migrated = source.iter().any(|s| is_token_key(&s.key) && migrated(s));
    let wrote_url = accepted
        .iter()
        .any(|c| c.setting.key == ATLASSIAN_INSTANCE_URL);
    let wrote_token = accepted.iter().any(|c| is_token_key(&c.setting.key));
    let has_url = after.contains_key(ATLASSIAN_INSTANCE_URL);
    let has_token = after
        .keys()
        .any(|k| is_token_key(k) || k.starts_with(OAUTH_PREFIX));
    if wrote_token && !url_migrated && has_url {
        writeln!(
            out,
            "Warning ({map}): the migrated token is paired with the instance URL already in \
             the target; check that it is the site the token is for."
        )?;
    }
    if wrote_url && !token_migrated && has_token {
        writeln!(
            out,
            "Warning ({map}): the migrated instance URL is paired with the credentials already \
             in the target; check that they are for that site."
        )?;
    }
    let reasons = check_login(&after);
    if !reasons.is_empty() {
        writeln!(
            out,
            "Warning ({map}): the login is left unusable: {}.",
            sanitize_for_terminal(&reasons.join("; "))
        )?;
    }
    Ok(())
}

/// Fails when any map was skipped, naming them.
fn finish(plans: &[MapPlan]) -> Result<()> {
    let skipped: Vec<String> = plans
        .iter()
        .filter(|p| !p.skip.is_empty())
        .map(map_name)
        .collect();
    if skipped.is_empty() {
        return Ok(());
    }
    bail!("Not migrated: {}", skipped.join(", "))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_support::env::MapEnv;
    use serde_json::{json, Value};
    use std::fs;
    use std::io::{BufReader, Cursor, Read};

    /// A home directory holding both settings files.
    struct Home {
        dir: tempfile::TempDir,
        paths: Paths,
    }

    impl Home {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let paths = Paths {
                source: dir.path().join(".omni-dev").join("settings.json"),
                target: dir.path().join(".jiraiya").join("settings.json"),
            };
            Self { dir, paths }
        }

        fn with_source(source: &Value) -> Self {
            let home = Self::new();
            write(&home.paths.source, source);
            home
        }

        fn target(&self) -> Value {
            serde_json::from_str(&fs::read_to_string(&self.paths.target).unwrap()).unwrap()
        }

        /// Every file under the home directory with its contents.
        fn snapshot(&self) -> Vec<(PathBuf, String)> {
            fn walk(dir: &Path, into: &mut Vec<(PathBuf, String)>) {
                for entry in fs::read_dir(dir).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        into.push((path.clone(), String::new()));
                        walk(&path, into);
                    } else {
                        into.push((path.clone(), fs::read_to_string(&path).unwrap()));
                    }
                }
            }
            let mut all = Vec::new();
            walk(self.dir.path(), &mut all);
            all.sort();
            all
        }
    }

    fn write(path: &Path, value: &Value) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, serde_json::to_string(value).unwrap()).unwrap();
    }

    const FORCE: SecretsCommand = SecretsCommand {
        force: true,
        dry_run: false,
    };
    const ASK: SecretsCommand = SecretsCommand {
        force: false,
        dry_run: false,
    };
    const DRY_RUN: SecretsCommand = SecretsCommand {
        force: false,
        dry_run: true,
    };

    /// Runs the command, returning its output and result.
    fn run_with(
        command: &SecretsCommand,
        home: &Home,
        env: &MapEnv,
        profile: Option<&str>,
        input: &str,
    ) -> (String, Result<()>) {
        let mut reader = Cursor::new(input.as_bytes().to_vec());
        let mut out = Vec::new();
        let result = command.run(&home.paths, env, profile, &mut reader, &mut out);
        (String::from_utf8(out).unwrap(), result)
    }

    fn run(command: &SecretsCommand, home: &Home, input: &str) -> (String, Result<()>) {
        run_with(command, home, &MapEnv::new(), None, input)
    }

    /// Basic in the base map, a PAT in a profile.
    fn two_maps() -> Value {
        json!({
            "env": {
                "ATLASSIAN_INSTANCE_URL": "https://base.atlassian.net",
                "ATLASSIAN_EMAIL": "base@example.com",
                "ATLASSIAN_API_TOKEN": "base-sekret",
                "DATADOG_SITE": "datadoghq.com",
            },
            "profiles": {"dc": {"env": {
                "ATLASSIAN_INSTANCE_URL": "http://jira.internal/jira",
                "ATLASSIAN_PAT_COMMAND": "helper sekret-argument",
                "OMNI_DEV_ATLASSIAN_ALLOW_INSECURE_HTTP": "1",
            }}},
        })
    }

    fn migrated_two_maps() -> Value {
        json!({
            "env": {
                "ATLASSIAN_INSTANCE_URL": "https://base.atlassian.net",
                "ATLASSIAN_EMAIL": "base@example.com",
                "ATLASSIAN_API_TOKEN": "base-sekret",
            },
            "profiles": {"dc": {"env": {
                "ATLASSIAN_INSTANCE_URL": "http://jira.internal/jira",
                "ATLASSIAN_PAT_COMMAND": "helper sekret-argument",
                "JIRAIYA_ALLOW_INSECURE_HTTP": "1",
            }}},
        })
    }

    #[test]
    fn force_migrates_every_map_without_asking_and_is_idempotent() {
        let home = Home::with_source(&two_maps());
        let source = fs::read_to_string(&home.paths.source).unwrap();
        let (out, result) = run(&FORCE, &home, "");
        result.unwrap();
        assert_eq!(home.target(), migrated_two_maps());
        assert!(!out.contains("[y/N]"), "{out}");
        assert!(!out.contains("sekret"), "{out}");
        assert!(out.contains("added ATLASSIAN_PAT_COMMAND"), "{out}");
        assert_eq!(fs::read_to_string(&home.paths.source).unwrap(), source);

        let before = home.snapshot();
        let (out, result) = run(&FORCE, &home, "");
        result.unwrap();
        assert!(out.contains("Already up to date"), "{out}");
        assert_eq!(home.snapshot(), before);
    }

    #[test]
    fn each_setting_is_asked_about_and_only_yes_accepts() {
        let home = Home::with_source(&two_maps());
        // base: url y, email YES, token (default no); dc: url n, PAT y, opt-in "sure".
        let (out, result) = run(&ASK, &home, "y\nYES\n\nn\ny\nsure\n");
        result.unwrap();
        assert_eq!(out.matches("[y/N]").count(), 6, "{out}");
        assert_eq!(
            home.target(),
            json!({
                "env": {
                    "ATLASSIAN_INSTANCE_URL": "https://base.atlassian.net",
                    "ATLASSIAN_EMAIL": "base@example.com",
                },
                "profiles": {"dc": {"env": {"ATLASSIAN_PAT_COMMAND": "helper sekret-argument"}}},
            })
        );
        assert!(
            out.contains("base: Add ATLASSIAN_INSTANCE_URL: https://base.atlassian.net"),
            "{out}"
        );
        assert!(
            out.contains("Warning (base): the login is left unusable"),
            "{out}"
        );
        assert!(
            out.contains("Warning (profile 'dc'): the login is left unusable"),
            "{out}"
        );
        assert!(!out.contains("sekret"), "{out}");
    }

    #[test]
    fn declining_everything_writes_nothing() {
        let home = Home::with_source(&two_maps());
        let before = home.snapshot();
        let (out, result) = run(&ASK, &home, &"n\n".repeat(6));
        result.unwrap();
        assert!(out.contains("was not written"), "{out}");
        assert!(!out.contains("Warning"), "{out}");
        assert_eq!(home.snapshot(), before);
    }

    #[test]
    fn end_of_input_writes_nothing_and_fails() {
        let home = Home::with_source(&two_maps());
        let before = home.snapshot();
        for input in ["", "y\ny\n", "y\ny\ny\ny\ny\n"] {
            let (_, result) = run(&ASK, &home, input);
            let error = result.unwrap_err().to_string();
            assert!(error.contains("nothing was written"), "{error}");
            assert_eq!(home.snapshot(), before);
        }
    }

    #[test]
    fn an_existing_target_keeps_what_the_migration_does_not_need() {
        let home = Home::with_source(&two_maps());
        write(
            &home.paths.target,
            &json!({
                "env": {
                    "ATLASSIAN_INSTANCE_URL": "https://old.atlassian.net",
                    "ATLASSIAN_PAT": "old-sekret",
                    "ATLASSIAN_OAUTH_ACCESS_TOKEN": "oauth-sekret",
                    "ATLASSIAN_OAUTH_CLOUD_ID": "cloud",
                    "JIRAIYA_EDITOR": "vi",
                },
                "profiles": {"keep": {"env": {"A": "1"}}},
                "mcp": {"read_only": true},
                "unknown": {"deep": [1, null, "x"]},
            }),
        );
        let (out, result) = run(&FORCE, &home, "");
        result.unwrap();
        let mut expected = json!({
            "env": {
                "ATLASSIAN_INSTANCE_URL": "https://base.atlassian.net",
                "ATLASSIAN_EMAIL": "base@example.com",
                "ATLASSIAN_API_TOKEN": "base-sekret",
                "JIRAIYA_EDITOR": "vi",
            },
            "profiles": {"keep": {"env": {"A": "1"}}},
            "mcp": {"read_only": true},
            "unknown": {"deep": [1, null, "x"]},
        });
        expected["profiles"]["dc"] = migrated_two_maps()["profiles"]["dc"].clone();
        assert_eq!(home.target(), expected);
        assert!(out.contains("overwrote ATLASSIAN_INSTANCE_URL"), "{out}");
        assert!(out.contains("removed ATLASSIAN_PAT\n"), "{out}");
        assert!(out.contains("removed the OAuth login"), "{out}");
        assert!(!out.contains("sekret"), "{out}");
    }

    #[test]
    fn a_value_already_there_is_not_asked_about() {
        let home = Home::with_source(&two_maps());
        let mut target = migrated_two_maps();
        target["env"]["ATLASSIAN_EMAIL"] = json!("old@example.com");
        write(&home.paths.target, &target);
        let (out, result) = run(&ASK, &home, "y\n");
        result.unwrap();
        assert_eq!(out.matches("[y/N]").count(), 1, "{out}");
        assert!(
            out.contains("Overwrite ATLASSIAN_EMAIL: old@example.com -> base@example.com"),
            "{out}"
        );
        assert_eq!(home.target(), migrated_two_maps());
    }

    #[test]
    fn an_identical_token_is_not_asked_about_even_with_a_key_in_its_way() {
        let home = Home::with_source(&two_maps());
        let mut target = migrated_two_maps();
        target["env"]["ATLASSIAN_PAT"] = json!("old-sekret");
        write(&home.paths.target, &target);
        let before = home.snapshot();
        let (out, result) = run(&ASK, &home, "");
        let error = result.unwrap_err().to_string();
        assert_eq!(error, "Not migrated: base");
        assert!(!out.contains("[y/N]"), "{out}");
        assert!(out.contains("re-run with --force"), "{out}");
        assert_eq!(home.snapshot(), before);

        let (out, result) = run(&FORCE, &home, "");
        result.unwrap();
        assert!(out.contains("removed ATLASSIAN_PAT"), "{out}");
        assert!(!out.contains("overwrote ATLASSIAN_API_TOKEN"), "{out}");
        assert_eq!(home.target(), migrated_two_maps());
    }

    #[test]
    fn the_question_names_removals_and_replaced_references() {
        let home = Home::with_source(&json!({"env": {
            "ATLASSIAN_INSTANCE_URL": "https://s.atlassian.net",
            "ATLASSIAN_EMAIL": "e@x",
            "ATLASSIAN_API_TOKEN_COMMAND": "new-sekret-command",
        }}));
        write(
            &home.paths.target,
            &json!({"env": {
                "ATLASSIAN_API_TOKEN_COMMAND": "old-sekret-command",
                "ATLASSIAN_API_TOKEN_ENV": "VAR",
                "ATLASSIAN_OAUTH_REFRESH_TOKEN": "r-sekret",
            }}),
        );
        let (out, result) = run(&ASK, &home, "y\ny\ny\n");
        result.unwrap();
        assert!(
            out.contains("replacing the _COMMAND reference there"),
            "{out}"
        );
        assert!(out.contains("and remove ATLASSIAN_API_TOKEN_ENV"), "{out}");
        assert!(out.contains("and remove the OAuth login"), "{out}");
        assert!(out.contains("replacing a _COMMAND reference"), "{out}");
        assert!(out.contains("(a _ENV reference)"), "{out}");
        assert!(!out.contains("sekret"), "{out}");
    }

    #[test]
    fn declining_the_url_warns_about_the_pairing() {
        let home = Home::with_source(&two_maps());
        let mut target = migrated_two_maps();
        target["env"] = json!({
            "ATLASSIAN_INSTANCE_URL": "https://other.atlassian.net",
            "ATLASSIAN_EMAIL": "base@example.com",
            "ATLASSIAN_API_TOKEN": "old-sekret",
        });
        write(&home.paths.target, &target);
        let (out, result) = run(&ASK, &home, "n\ny\n");
        result.unwrap();
        assert!(
            out.contains("Warning (base): the migrated token is paired with the instance URL"),
            "{out}"
        );

        write(&home.paths.target, &target);
        let (out, result) = run(&ASK, &home, "y\nn\n");
        result.unwrap();
        assert!(
            out.contains("Warning (base): the migrated instance URL is paired"),
            "{out}"
        );
    }

    #[test]
    fn a_declined_token_keeps_the_oauth_logins_own_site() {
        let home = Home::with_source(&json!({"env": {
            "ATLASSIAN_INSTANCE_URL": "https://b.atlassian.net",
            "ATLASSIAN_EMAIL": "e@x",
            "ATLASSIAN_API_TOKEN": "new-sekret",
        }}));
        let target = json!({"env": {
            "ATLASSIAN_INSTANCE_URL": "https://a.atlassian.net",
            "ATLASSIAN_OAUTH_ACCESS_TOKEN": "oauth-sekret",
            "ATLASSIAN_OAUTH_CLOUD_ID": "cloud-a",
        }});
        write(&home.paths.target, &target);
        // URL and email yes, token no.
        let (out, result) = run(&ASK, &home, "y\ny\nn\n");
        result.unwrap();
        assert!(
            out.contains("Not writing ATLASSIAN_INSTANCE_URL (base)"),
            "{out}"
        );
        let after = home.target();
        assert_eq!(
            after["env"]["ATLASSIAN_INSTANCE_URL"],
            "https://a.atlassian.net"
        );
        assert_eq!(after["env"]["ATLASSIAN_EMAIL"], "e@x");

        // With the token accepted the login is replaced, and so is the URL.
        write(&home.paths.target, &target);
        let (out, result) = run(&ASK, &home, "y\ny\ny\n");
        result.unwrap();
        assert!(!out.contains("Not writing"), "{out}");
        assert_eq!(
            home.target()["env"]["ATLASSIAN_INSTANCE_URL"],
            "https://b.atlassian.net"
        );
    }

    #[test]
    fn the_opt_in_question_shows_the_boolean_but_nothing_else() {
        let home = Home::with_source(&two_maps());
        let mut target = migrated_two_maps();
        target["profiles"]["dc"]["env"]["JIRAIYA_ALLOW_INSECURE_HTTP"] = json!("0");
        write(&home.paths.target, &target);
        let (out, result) = run(&ASK, &home, "y\n");
        result.unwrap();
        assert!(
            out.contains("Overwrite JIRAIYA_ALLOW_INSECURE_HTTP: 0 -> 1"),
            "{out}"
        );

        target["profiles"]["dc"]["env"]["JIRAIYA_ALLOW_INSECURE_HTTP"] = json!("pasted-sekret");
        write(&home.paths.target, &target);
        let (out, result) = run(&ASK, &home, "y\n");
        result.unwrap();
        assert!(out.contains("(unrecognised value) -> 1"), "{out}");
        assert!(!out.contains("sekret"), "{out}");
    }

    #[test]
    fn an_empty_selected_profile_is_named_in_the_error() {
        let home = Home::with_source(&two_maps());
        let (_, result) = run_with(&FORCE, &home, &MapEnv::new(), Some("empty"), "");
        let error = result.unwrap_err().to_string();
        assert!(error.contains("profile 'empty'"), "{error}");
    }

    #[test]
    fn a_dry_run_changes_nothing_and_never_asks() {
        for command in [
            DRY_RUN,
            SecretsCommand {
                force: true,
                dry_run: true,
            },
        ] {
            let home = Home::with_source(&two_maps());
            let before = home.snapshot();
            let (out, result) = run(&command, &home, "");
            result.unwrap();
            assert_eq!(home.snapshot(), before);
            assert!(out.contains("would add ATLASSIAN_API_TOKEN ("), "{out}");
            assert!(out.contains("Dry run: nothing was written."), "{out}");
            assert!(!out.contains("[y/N]"), "{out}");
            assert!(!out.contains("sekret"), "{out}");
        }
    }

    #[test]
    fn a_map_that_fails_its_check_is_skipped_and_the_others_migrate() {
        let mut source = two_maps();
        source["profiles"]["bad"] = json!({"env": {
            "ATLASSIAN_INSTANCE_URL": "https://me:hunter2@jira.example.com",
            "ATLASSIAN_PAT": "bad-sekret",
        }});
        let home = Home::with_source(&source);
        for command in [DRY_RUN, FORCE] {
            let (out, result) = run(&command, &home, "");
            assert_eq!(
                result.unwrap_err().to_string(),
                "Not migrated: profile 'bad'"
            );
            assert!(out.contains("Skipping profile 'bad':"), "{out}");
            assert!(!out.contains("sekret") && !out.contains("hunter2"), "{out}");
        }
        assert_eq!(home.target(), migrated_two_maps());
    }

    #[test]
    fn the_environment_supplies_what_the_missing_file_does_not() {
        let home = Home::new();
        let env = MapEnv::new()
            .with("ATLASSIAN_INSTANCE_URL", "https://e.atlassian.net")
            .with("ATLASSIAN_EMAIL", "e@x")
            .with("ATLASSIAN_API_TOKEN", "env-sekret");
        let (out, result) = run_with(&FORCE, &home, &env, None, "");
        result.unwrap();
        assert_eq!(home.target()["env"]["ATLASSIAN_API_TOKEN"], "env-sekret");
        assert!(
            out.contains("the token itself is stored on disk in plain text"),
            "{out}"
        );
        assert!(!out.contains("env-sekret"), "{out}");
        assert!(!home.paths.source.exists());
    }

    #[test]
    fn a_profile_selection_migrates_that_profile_alone() {
        let home = Home::with_source(&two_maps());
        let (out, result) = run_with(&FORCE, &home, &MapEnv::new(), Some("dc"), "");
        result.unwrap();
        assert!(out.contains("Only profile 'dc' is migrated"), "{out}");
        let mut expected = migrated_two_maps();
        expected.as_object_mut().unwrap().remove("env");
        assert_eq!(home.target(), expected);
    }

    #[test]
    fn file_references_are_copied_unread_and_commands_unrun() {
        let home = Home::new();
        let token_file = home.paths.source.with_file_name("token");
        let marker = home.dir.path().join("ran");
        write(
            &home.paths.source,
            &json!({
                "env": {
                    "ATLASSIAN_INSTANCE_URL": "https://s.atlassian.net",
                    "ATLASSIAN_EMAIL": "e@x",
                    "ATLASSIAN_API_TOKEN_FILE": token_file.to_str().unwrap(),
                },
                "profiles": {"c": {"env": {
                    "ATLASSIAN_INSTANCE_URL": "https://s.atlassian.net",
                    "ATLASSIAN_PAT_COMMAND": format!("/usr/bin/touch {}", marker.display()),
                }}},
            }),
        );
        let (out, result) = run(&FORCE, &home, "");
        result.unwrap();
        assert_eq!(
            home.target()["env"]["ATLASSIAN_API_TOKEN_FILE"],
            token_file.to_str().unwrap()
        );
        assert!(!token_file.exists() && !marker.exists());
        assert!(
            out.contains("Warning (base): ATLASSIAN_API_TOKEN_FILE points into omni-dev"),
            "{out}"
        );
        assert!(!out.contains("touch"), "{out}");
    }

    #[test]
    fn nothing_to_migrate_is_an_error() {
        for source in [json!({}), json!({"env": {"DATADOG_SITE": "x"}})] {
            let home = Home::with_source(&source);
            let (_, result) = run(&FORCE, &home, "");
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("Nothing to migrate"));
            assert!(!home.paths.target.parent().unwrap().exists());
        }
    }

    #[test]
    fn unreadable_settings_fail_without_writing_or_quoting_them() {
        for target_is_bad in [true, false] {
            let home = Home::with_source(&two_maps());
            write(&home.paths.target, &json!({}));
            let bad = if target_is_bad {
                &home.paths.target
            } else {
                &home.paths.source
            };
            fs::write(bad, "{\"env\": {\"ATLASSIAN_PAT\": 8675309}}").unwrap();
            let before = home.snapshot();
            let (out, result) = run(&FORCE, &home, "");
            let error = format!("{:#}", result.unwrap_err());
            assert!(error.contains("Failed to parse"), "{error}");
            assert!(!format!("{out}{error}").contains("8675309"));
            assert_eq!(home.snapshot(), before);
        }
    }

    #[test]
    fn a_differing_export_is_noted_without_its_value() {
        let home = Home::with_source(&two_maps());
        let env = MapEnv::new().with("ATLASSIAN_API_TOKEN", "other-sekret");
        let (out, result) = run_with(&DRY_RUN, &home, &env, None, "");
        result.unwrap();
        assert!(
            out.contains("Note (base): the exported ATLASSIAN_API_TOKEN differs"),
            "{out}"
        );
        assert!(!out.contains("sekret"), "{out}");
    }

    #[test]
    fn a_password_in_the_url_being_replaced_is_not_shown() {
        let home = Home::with_source(&two_maps());
        let mut target = migrated_two_maps();
        target["env"]["ATLASSIAN_INSTANCE_URL"] = json!("https://me:hunter2@old.example.com");
        write(&home.paths.target, &target);
        let (out, result) = run(&ASK, &home, "y\n");
        result.unwrap();
        assert!(
            out.contains("(not shown) -> https://base.atlassian.net"),
            "{out}"
        );
        assert!(!out.contains("hunter2"), "{out}");
    }

    #[test]
    fn a_forced_run_beaten_to_it_leaves_the_target_alone() {
        let home = Home::with_source(&two_maps());
        let settings = Settings::load_from_path(&home.paths.source).unwrap();
        let sources = collect(&settings, &MapEnv::new(), None);
        // Planned against no target; another run finishes before the lock.
        let before = read_target(&home.paths.target).unwrap();
        let plans = plan_all(&sources, &before, true);
        let mut outcome = Outcome {
            accepted: all_changes(&plans),
            plans,
            before,
        };
        write(&home.paths.target, &migrated_two_maps());
        let written = fs::read_to_string(&home.paths.target).unwrap();
        outcome.write(&home.paths, &sources, false).unwrap();
        assert!(!outcome.has_changes());
        assert_eq!(fs::read_to_string(&home.paths.target).unwrap(), written);
    }

    /// Output that breaks at its `fail_at`th write, like a closed pipe.
    struct Breaking {
        writes: usize,
        fail_at: usize,
        broke: bool,
    }

    impl Write for Breaking {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.writes == self.fail_at {
                self.broke = true;
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            self.writes += 1;
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Runs `command` once for each place its output can break, expecting
    /// every one of those runs to report it. `source` builds the omni-dev
    /// settings for the home they are written to.
    fn break_output_everywhere(
        command: &SecretsCommand,
        source: impl Fn(&Home) -> Value,
        target: &Value,
        profile: Option<&str>,
        input: &str,
    ) {
        for fail_at in 0.. {
            let home = Home::new();
            write(&home.paths.source, &source(&home));
            write(&home.paths.target, target);
            let mut out = Breaking {
                writes: 0,
                fail_at,
                broke: false,
            };
            let mut reader = Cursor::new(input.as_bytes().to_vec());
            let result = command.run(&home.paths, &MapEnv::new(), profile, &mut reader, &mut out);
            if command.dry_run {
                assert_eq!(&home.target(), target);
            }
            if !out.broke {
                // The run has fewer writes than this: every one has been tried.
                result.unwrap();
                break;
            }
            let error = format!("{:#}", result.unwrap_err());
            assert!(error.contains("broken pipe"), "{fail_at}: {error}");
        }
    }

    #[test]
    fn a_broken_output_is_always_reported() {
        // A profile, and a URL withheld from an OAuth login.
        let oauth = json!({"profiles": {"dc": {"env": {
            "ATLASSIAN_INSTANCE_URL": "https://a.atlassian.net",
            "ATLASSIAN_OAUTH_ACCESS_TOKEN": "oauth-sekret",
            "ATLASSIAN_OAUTH_CLOUD_ID": "cloud-a",
        }}}});
        break_output_everywhere(&ASK, |_| two_maps(), &oauth, Some("dc"), "y\nn\ny\n");

        // The URL declined, then the token declined: each pairing warning.
        let mut other = migrated_two_maps();
        other["env"]["ATLASSIAN_INSTANCE_URL"] = json!("https://other.atlassian.net");
        other["env"]["ATLASSIAN_API_TOKEN"] = json!("old-sekret");
        for input in ["n\ny\n", "y\nn\n"] {
            break_output_everywhere(&ASK, |_| two_maps(), &other, None, input);
        }

        // An OAuth login to remove, and a token file in omni-dev's directory.
        let source = |home: &Home| {
            json!({"env": {
                "ATLASSIAN_INSTANCE_URL": "https://s.atlassian.net",
                "ATLASSIAN_EMAIL": "e@x",
                "ATLASSIAN_API_TOKEN_FILE": home.paths.source.with_file_name("token"),
            }})
        };
        let leftover = json!({"env": {"ATLASSIAN_OAUTH_ACCESS_TOKEN": "oauth-sekret"}});
        break_output_everywhere(&DRY_RUN, source, &leftover, None, "");
    }

    /// Answers `y` to everything, rewriting the target before the first
    /// answer: another process acting while the user is deciding.
    struct Meddling<'a> {
        target: &'a Path,
        write: Option<Value>,
        answers: Cursor<Vec<u8>>,
    }

    impl Read for Meddling<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.write
                .take()
                .into_iter()
                .for_each(|value| write(self.target, &value));
            self.answers.read(buf)
        }
    }

    fn meddle(home: &Home, meddled: Value) -> Result<()> {
        let mut reader = BufReader::new(Meddling {
            target: &home.paths.target,
            write: Some(meddled),
            answers: Cursor::new(b"y\ny\ny\ny\ny\ny\n".to_vec()),
        });
        ASK.run(
            &home.paths,
            &MapEnv::new(),
            None,
            &mut reader,
            &mut Vec::new(),
        )
    }

    #[test]
    fn a_target_changed_while_answering_is_not_written() {
        let home = Home::with_source(&two_maps());
        let meddled = json!({"env": {"ATLASSIAN_INSTANCE_URL": "https://new.atlassian.net"}});
        let error = meddle(&home, meddled.clone()).unwrap_err().to_string();
        assert!(
            error.contains("changed while you were answering"),
            "{error}"
        );
        assert_eq!(home.target(), meddled);
    }

    #[test]
    fn an_unrelated_change_while_answering_is_kept() {
        let home = Home::with_source(&two_maps());
        meddle(&home, json!({"env": {"OTHER": "1"}, "new": true})).unwrap();
        let target = home.target();
        assert_eq!(target["new"], true);
        assert_eq!(target["env"]["OTHER"], "1");
        assert_eq!(target["env"]["ATLASSIAN_API_TOKEN"], "base-sekret");
    }

    #[cfg(unix)]
    #[test]
    fn a_target_that_is_the_omni_dev_file_is_refused() {
        let home = Home::with_source(&two_maps());
        fs::create_dir_all(home.paths.target.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&home.paths.source, &home.paths.target).unwrap();
        let source = fs::read_to_string(&home.paths.source).unwrap();
        let (_, result) = run(&FORCE, &home, "");
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("are the same file"));
        assert_eq!(fs::read_to_string(&home.paths.source).unwrap(), source);
    }

    #[test]
    fn the_command_parses_with_its_flags_and_the_global_profile() {
        use crate::cli::atlassian::{AtlassianCommand, AtlassianSubcommands};
        use crate::cli::{Cli, Commands};

        let cli = Cli::try_parse_from([
            "omni-dev",
            "atlassian",
            "migrate",
            "secrets",
            "--force",
            "--dry-run",
            "--profile",
            "work",
        ])
        .unwrap();
        assert_eq!(cli.profile.as_deref(), Some("work"));
        assert!(matches!(
            cli.command,
            Commands::Atlassian(AtlassianCommand {
                command: Some(AtlassianSubcommands::Migrate(MigrateCommand {
                    command: MigrateSubcommands::Secrets(SecretsCommand {
                        force: true,
                        dry_run: true,
                    }),
                })),
            })
        ));
    }
}
