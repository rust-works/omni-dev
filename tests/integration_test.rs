#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::PathBuf;

use anyhow::Result;
use git2::{Repository, Signature};
use tempfile::TempDir;

use omni_dev::cli::git::AmendCommand;
use omni_dev::data::amendments::{Amendment, AmendmentFile};

/// Test setup that creates a temporary git repository with test commits
struct TestRepo {
    _temp_dir: TempDir,
    repo_path: PathBuf,
    repo: Repository,
    commits: Vec<git2::Oid>,
}

impl TestRepo {
    fn new() -> Result<Self> {
        // Use an absolute base so TempDir::path() (and therefore repo_path)
        // is absolute.  A relative "tmp" would make repo_path relative to
        // the process CWD at creation time; if another test changes CWD
        // concurrently, libgit2 can no longer locate the repository.
        let tmp_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp");
        let temp_dir = {
            std::fs::create_dir_all(&tmp_root)?;
            tempfile::tempdir_in(&tmp_root)?
        };
        let repo_path = temp_dir.path().to_path_buf();

        // Initialize git repository
        let repo = Repository::init(&repo_path)?;

        // Configure git user for commits
        let mut config = repo.config()?;
        config.set_str("user.name", "Test User")?;
        config.set_str("user.email", "test@example.com")?;

        Ok(Self {
            _temp_dir: temp_dir,
            repo_path,
            repo,
            commits: Vec::new(),
        })
    }

    fn add_commit(&mut self, message: &str, content: &str) -> Result<git2::Oid> {
        // Create a test file
        let file_path = self.repo_path.join("test.txt");
        fs::write(&file_path, content)?;

        // Add file to index
        let mut index = self.repo.index()?;
        index.add_path(std::path::Path::new("test.txt"))?;
        index.write()?;

        // Create commit
        let signature = Signature::now("Test User", "test@example.com")?;
        let tree_id = index.write_tree()?;
        let tree = self.repo.find_tree(tree_id)?;

        let parent_commit = if let Some(last_commit_id) = self.commits.last() {
            Some(self.repo.find_commit(*last_commit_id)?)
        } else {
            None
        };

        let parents: Vec<&git2::Commit> = if let Some(ref parent) = parent_commit {
            vec![parent]
        } else {
            vec![]
        };

        let commit_id = self.repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            message,
            &tree,
            &parents,
        )?;

        self.commits.push(commit_id);
        Ok(commit_id)
    }

    fn get_commit_hash(&self, index: usize) -> Option<String> {
        self.commits.get(index).map(git2::Oid::to_string)
    }

    fn create_amendment_file(&self, amendments: Vec<(usize, &str)>) -> Result<PathBuf> {
        let amendment_file = AmendmentFile {
            amendments: amendments
                .iter()
                .filter_map(|(index, message)| {
                    self.get_commit_hash(*index)
                        .map(|hash| Amendment::new(hash, (*message).to_string()))
                })
                .collect(),
        };

        // Create the amendments file outside the repository (so it doesn't show
        // up as untracked) under a name unique to this repo's tempdir, so tests
        // that share the parent `tmp/` directory can't overwrite each other's
        // file and race.
        let unique = self.repo_path.file_name().unwrap().to_string_lossy();
        let yaml_path = self
            .repo_path
            .parent()
            .unwrap()
            .join(format!("{unique}-amendments.yaml"));
        amendment_file.save_to_file(&yaml_path)?;
        Ok(yaml_path)
    }
}

#[test]
fn amend_command_with_temporary_repo() -> Result<()> {
    // Set up temporary repository with test commits
    let mut test_repo = TestRepo::new()?;

    // Add some test commits
    let _commit1 = test_repo.add_commit("Initial commit", "Hello, world!")?;
    let _commit2 = test_repo.add_commit("Add feature", "Hello, world!\nNew feature added.")?;
    let _commit3 =
        test_repo.add_commit("Fix bug", "Hello, world!\nNew feature added.\nBug fixed.")?;

    println!("Created test repository at: {:?}", test_repo.repo_path);
    println!("Commits created:");
    for (i, commit_id) in test_repo.commits.iter().enumerate() {
        println!("  {i}: {commit_id}");
    }

    // Create amendment file to modify HEAD commit (tested and working)
    let amendments = vec![(2, "Fix critical bug in the new feature")];

    let amendment_file_path = test_repo.create_amendment_file(amendments)?;
    println!("Created amendment file at: {amendment_file_path:?}");

    // The repository is injected explicitly via `--repo`, so the amend command
    // runs entirely against `test_repo.repo_path` — no process-CWD manipulation
    // and no shared mutex are needed.
    let amend_cmd = AmendCommand {
        yaml_file: amendment_file_path.to_string_lossy().to_string(),
        allow_pushed: false,
    };
    amend_cmd
        .execute(Some(test_repo.repo_path.as_path()))
        .expect("Amend command should succeed");

    // Verify that amendments were actually made.  Use the absolute repo_path
    // directly so this does not depend on process CWD.
    let repo = Repository::open(&test_repo.repo_path)?;
    let head = repo.head()?.target().unwrap();
    let commit = repo.find_commit(head)?;
    let head_message = commit.message().unwrap_or("").trim();
    assert_eq!(
        head_message, "Fix critical bug in the new feature",
        "HEAD commit should have been amended with new message"
    );

    Ok(())
}

/// "No silent mix" guard: the clean-worktree preflight checks the INJECTED
/// repository, not the process CWD. Repo A has a dirty worktree, so amend must
/// bail citing A's uncommitted changes even though the process CWD (the
/// omni-dev checkout) is a different repository.
#[test]
fn amend_preflight_checks_injected_repo_worktree() -> Result<()> {
    let mut repo_a = TestRepo::new()?;
    repo_a.add_commit("a: initial", "content")?;
    let amendment_file = repo_a.create_amendment_file(vec![(0, "a: amended")])?;

    // Dirty the injected repo's worktree with an untracked file.
    fs::write(repo_a.repo_path.join("dirty.txt"), "uncommitted")?;

    let err = AmendCommand {
        yaml_file: amendment_file.to_string_lossy().to_string(),
        allow_pushed: false,
    }
    .execute(Some(repo_a.repo_path.as_path()))
    .expect_err("amend must bail on the injected repo's dirty worktree");
    let msg = format!("{err:#}").to_lowercase();
    // Assert on the injected repo's specific untracked file: a regressed
    // CWD-anchored check would report a different (or no) file, so this can't
    // pass for the wrong reason.
    assert!(
        msg.contains("dirty.txt"),
        "expected dirty-worktree error naming the injected repo's file, got: {msg}"
    );

    Ok(())
}

#[test]
fn amendment_file_parsing() -> Result<()> {
    // Test that amendment file parsing works correctly
    let tmp_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp");
    let temp_dir = {
        std::fs::create_dir_all(&tmp_root)?;
        tempfile::tempdir_in(&tmp_root)?
    };
    let yaml_path = temp_dir.path().join("test_amendments.yaml");

    // Create a test amendment file
    let test_yaml = r#"
amendments:
  - commit: "1234567890abcdef1234567890abcdef12345678"
    message: "Updated commit message 1"
  - commit: "abcdef1234567890abcdef1234567890abcdef12"
    message: "Updated commit message 2"
"#;

    fs::write(&yaml_path, test_yaml)?;

    // Test loading the amendment file
    let amendment_file = AmendmentFile::load_from_file(&yaml_path)?;
    assert_eq!(amendment_file.amendments.len(), 2);

    println!("✅ Amendment file parsing test passed");
    Ok(())
}

#[test]
fn amendment_validation() -> Result<()> {
    // Test amendment validation
    let tmp_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp");
    let temp_dir = {
        std::fs::create_dir_all(&tmp_root)?;
        tempfile::tempdir_in(&tmp_root)?
    };
    let yaml_path = temp_dir.path().join("invalid_amendments.yaml");

    // Test with invalid commit hash (too short)
    let invalid_yaml = r#"
amendments:
  - commit: "12345"
    message: "Short hash should fail"
"#;

    fs::write(&yaml_path, invalid_yaml)?;

    // This should fail validation
    let result = AmendmentFile::load_from_file(&yaml_path);
    assert!(result.is_err());
    println!("✅ Amendment validation test passed - invalid hash rejected");

    Ok(())
}

#[test]
fn help_all_golden() -> Result<()> {
    // Capture the help-all output using the help generator directly
    use omni_dev::cli::help::HelpGenerator;

    let generator = HelpGenerator::new();
    let help_output = generator.generate_all_help()?;

    // Use insta for snapshot testing - this creates a .snap file with the expected output
    insta::assert_snapshot!("help_all_output", help_output);

    println!("✅ Golden test for help-all command completed");
    Ok(())
}

// ── CLI binary invocation tests ─────────────────────────────────

#[test]
fn binary_help_flag_succeeds() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .arg("--help")
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("AI-powered git commit rewriter"));
}

#[test]
fn binary_version_flag_succeeds() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .arg("--version")
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("omni-dev"));
}

#[test]
fn binary_unknown_command_fails() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .arg("nonexistent")
        .output()
        .expect("failed to run binary");
    assert!(!output.status.success());
}

#[test]
fn binary_config_models_show_succeeds() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args(["config", "models", "show"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    // The models.yaml template should contain model definitions
    assert!(stdout.contains("claude"));
}

// NOTE: prior to issue #1468, the first test below encoded this repo's
// *then-broken* scopes state (src/transcript/**, src/coverage/**,
// src/worktrees.rs had no covering scope, and the "resources" scope's
// `src/resources/**` pattern was dead). #1468 fixed scopes.yaml, so it now
// asserts a clean run instead — inverted rather than deleted, so a future
// regression is still caught here.
//
// This is the guard #1469 asked for (STYLE-0007 tree-coverage clause): every tracked
// file under `src/`, `editors/` and `.github/` is matched by some project
// scope's `file_patterns` or by the `allow:` list in scopes.yaml. It runs
// the lint with project scopes only (the default), because the ecosystem
// `lib` scope's `src/**` catch-all would make the check vacuously true.
//
// The honest trade-off: the `allow:` list can itself rot — an entry added
// to silence this failure looks, at a glance, just like one that is
// genuinely right. The mitigations are that it stays small, that every
// entry in scopes.yaml carries a written justification, and that growing it
// is a visible diff in review rather than a silent resolution inside an AI
// prompt. That is still strictly better than a `src/**` catch-all absorbing
// new subsystems automatically.
#[test]
fn binary_config_scopes_lint_reports_a_clean_run() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args([
            "config",
            "scopes",
            "--repo",
            env!("CARGO_MANIFEST_DIR"),
            "lint",
            "--root",
            "src",
            "--root",
            "editors",
            "--root",
            ".github",
            "-o",
            "json",
        ])
        .output()
        .expect("failed to run binary");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let report: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON report");
    let unscoped = report["unscoped_files"]
        .as_array()
        .expect("unscoped_files array");
    let dead = report["dead_patterns"]
        .as_array()
        .expect("dead_patterns array");
    assert!(
        output.status.success() && unscoped.is_empty() && dead.is_empty(),
        "`config scopes lint` found drift between .omni-dev/scopes.yaml and the tree.\n\
         Unscoped files: {unscoped:#?}\n\
         Dead patterns: {dead:#?}\n\
         Fix each by adding a scope, extending an existing scope's `file_patterns`, or — only \
         for shared code with no subsystem owner — adding the path to `allow:` in scopes.yaml \
         with a one-line justification (STYLE-0007)."
    );
}

#[test]
fn binary_config_scopes_lint_project_only_matters() {
    // The regression #1475 exists to prevent, demonstrated end-to-end
    // against a synthetic repo — not this crate's own scopes.yaml, which
    // #1468 keeps clean under both modes, so it can no longer demonstrate
    // the contrast: the ecosystem `lib` = `src/**` catch-all makes the
    // "every file is scoped" check vacuously true, since every file also
    // matches `lib`'s `src/**` — proving --project-only (the default) is
    // what actually catches drift. Checked via the `unscoped_files` field
    // specifically, not the overall exit code, since a project-only run
    // failing and a project+ecosystem run passing is the interesting
    // contrast, not either exit code alone.
    let tmp_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp");
    std::fs::create_dir_all(&tmp_root).unwrap();
    let temp_dir = tempfile::tempdir_in(&tmp_root).unwrap();
    let p = temp_dir.path();

    assert!(std::process::Command::new("git")
        .current_dir(p)
        .args(["init"])
        .status()
        .unwrap()
        .success());
    // Cargo.toml selects the Rust ecosystem defaults, whose `lib` scope
    // (`["src/lib.rs", "src/**"]`) is the catch-all this test is about.
    std::fs::write(p.join("Cargo.toml"), "[package]").unwrap();
    std::fs::create_dir_all(p.join("src/newmod")).unwrap();
    std::fs::write(p.join("src/newmod/helper.rs"), "// unscoped by design").unwrap();
    let context_dir = p.join(".omni-dev");
    std::fs::create_dir_all(&context_dir).unwrap();
    std::fs::write(
        context_dir.join("scopes.yaml"),
        "scopes:\n  - name: cli\n    description: CLI\n    examples: []\n    file_patterns: [\"src/cli/**\"]\n",
    )
    .unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(p)
        .args(["add", "."])
        .status()
        .unwrap()
        .success());

    let default_run = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args([
            "config",
            "scopes",
            "--repo",
            p.to_str().unwrap(),
            "lint",
            "-o",
            "json",
        ])
        .output()
        .expect("failed to run binary");
    let default_stdout = String::from_utf8_lossy(&default_run.stdout);
    let default_report: serde_json::Value =
        serde_json::from_str(&default_stdout).expect("valid JSON report");
    assert!(!default_report["unscoped_files"]
        .as_array()
        .expect("unscoped_files array")
        .is_empty());

    let no_project_only_run = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args([
            "config",
            "scopes",
            "--repo",
            p.to_str().unwrap(),
            "lint",
            "--no-project-only",
            "-o",
            "json",
        ])
        .output()
        .expect("failed to run binary");
    let no_project_only_stdout = String::from_utf8_lossy(&no_project_only_run.stdout);
    let no_project_only_report: serde_json::Value =
        serde_json::from_str(&no_project_only_stdout).expect("valid JSON report");
    assert!(no_project_only_report["unscoped_files"]
        .as_array()
        .expect("unscoped_files array")
        .is_empty());
}

/// `git commit message lint --stdin` reads the message from the process's
/// real stdin — a code path `LintCommand::execute`'s own unit tests can't
/// drive without hijacking `cargo test`'s stdin, so it's covered here via
/// the spawned binary instead. The message has a valid-shaped subject but
/// an unknown type, which the lint reports as an error; on a non-strict
/// invocation an error alone drives `exit_code` to 1 and `execute()` calls
/// `std::process::exit(1)`, so this also exercises that exit path (which
/// would abort the whole test binary if triggered in-process).
#[test]
fn binary_lint_stdin_reads_message_and_exits_nonzero_on_error() {
    use std::io::Write;

    let tmp_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp");
    std::fs::create_dir_all(&tmp_root).unwrap();
    let temp_dir = tempfile::tempdir_in(&tmp_root).unwrap();

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .current_dir(temp_dir.path())
        .args(["git", "commit", "message", "lint", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("failed to spawn binary");

    child
        .stdin
        .take()
        .expect("stdin pipe")
        .write_all(b"feature(bogus): Bad Message.")
        .expect("failed to write to stdin");

    let output = child.wait_with_output().expect("failed to wait on child");
    assert_eq!(output.status.code(), Some(1), "expected exit code 1");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("feature(bogus): Bad Message."),
        "expected the linted message in output, got: {stdout}"
    );
}

#[test]
fn binary_resources_show_jfm_is_removed() {
    for arg in ["specs/jfm", "omni-dev://specs/jfm"] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
            .args(["resources", "show", arg])
            .output()
            .expect("failed to run binary");
        assert!(!output.status.success(), "{arg} should no longer exist");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("unknown resource"), "stderr: {stderr}");
    }
}

#[test]
fn binary_resources_list_does_not_include_specs_jfm() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args(["resources", "list"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.lines().any(|l| l == "specs/jfm"));
}

#[test]
fn binary_resources_show_unknown_id_fails() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args(["resources", "show", "specs/does-not-exist"])
        .output()
        .expect("failed to run binary");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unknown resource"), "stderr: {stderr}");
}

#[test]
fn binary_help_all_succeeds() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .arg("help-all")
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("omni-dev git"));
    assert!(stdout.contains("omni-dev ai"));
}

#[test]
fn binary_completions_bash_succeeds() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args(["completions", "bash"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("complete -F _omni__dev"),
        "missing bash completion marker; stdout: {stdout}"
    );
}

#[test]
fn binary_completions_zsh_succeeds() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args(["completions", "zsh"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("#compdef omni-dev"),
        "missing zsh compdef marker; stdout: {stdout}"
    );
}

#[test]
fn binary_completions_fish_succeeds() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args(["completions", "fish"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("complete -c omni-dev"),
        "missing fish completion marker; stdout: {stdout}"
    );
}

#[test]
fn binary_completions_powershell_succeeds() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args(["completions", "powershell"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Register-ArgumentCompleter"),
        "missing PowerShell completion marker; stdout: {stdout}"
    );
}

#[test]
fn binary_completions_unknown_shell_fails() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args(["completions", "banana"])
        .output()
        .expect("failed to run binary");
    assert!(!output.status.success());
}

#[test]
fn binary_git_help_succeeds() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args(["git", "--help"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("commit"));
    assert!(stdout.contains("branch"));
}

#[test]
fn binary_commands_generate_in_temp_dir() {
    let tmp_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp");
    let temp_dir = {
        std::fs::create_dir_all(&tmp_root).ok();
        tempfile::tempdir_in(&tmp_root).unwrap()
    };
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args(["commands", "generate", "all"])
        .current_dir(temp_dir.path())
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());

    // Verify templates were written
    assert!(temp_dir
        .path()
        .join(".claude/commands/commit-twiddle.md")
        .exists());
    assert!(temp_dir
        .path()
        .join(".claude/commands/pr-create.md")
        .exists());
    assert!(temp_dir
        .path()
        .join(".claude/commands/pr-update.md")
        .exists());
}

// ── TestRepo builder coverage ───────────────────────────────────

#[test]
fn test_repo_multiple_commits() -> Result<()> {
    let mut repo = TestRepo::new()?;
    repo.add_commit("first", "content1")?;
    repo.add_commit("second", "content2")?;
    repo.add_commit("third", "content3")?;

    assert_eq!(repo.commits.len(), 3);
    assert!(repo.get_commit_hash(0).is_some());
    assert!(repo.get_commit_hash(1).is_some());
    assert!(repo.get_commit_hash(2).is_some());
    assert!(repo.get_commit_hash(3).is_none());

    // Hashes should be 40-character hex
    let hash = repo.get_commit_hash(0).unwrap();
    assert_eq!(hash.len(), 40);
    assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));

    Ok(())
}

#[test]
fn test_repo_create_amendment_file_roundtrip() -> Result<()> {
    let mut repo = TestRepo::new()?;
    repo.add_commit("initial", "hello")?;
    repo.add_commit("second", "world")?;

    // Verify commits were actually created before relying on them
    assert_eq!(repo.commits.len(), 2, "should have 2 commits");
    let hash0 = repo
        .get_commit_hash(0)
        .expect("commit 0 must exist after add_commit");
    let hash1 = repo
        .get_commit_hash(1)
        .expect("commit 1 must exist after add_commit");

    // Build the AmendmentFile directly (avoid filter_map silently dropping items)
    let amendment_file = AmendmentFile {
        amendments: vec![
            Amendment::new(hash0, "improved initial".to_string()),
            Amendment::new(hash1, "improved second".to_string()),
        ],
    };

    // Use a unique filename to avoid collisions with other tests
    let yaml_path = repo
        .repo_path
        .parent()
        .unwrap()
        .join("roundtrip_amendments.yaml");
    amendment_file.save_to_file(&yaml_path)?;

    let loaded = AmendmentFile::load_from_file(&yaml_path)?;
    assert_eq!(loaded.amendments.len(), 2);
    assert_eq!(loaded.amendments[0].message, "improved initial");
    assert_eq!(loaded.amendments[1].message, "improved second");

    Ok(())
}

// ── Async dispatch coverage ──────────────────────────────────────
//
// These tests exercise the async execute() dispatch chain introduced in #222.
// They run in the omni-dev repo itself (a valid git repository), so commands
// that require a git repo succeed without needing a temporary repo setup.

#[tokio::test]
async fn cli_execute_dispatches_git_commit_message_view() {
    use omni_dev::cli::git::{
        CommitCommand, CommitSubcommands, GitCommand, GitSubcommands, MessageCommand,
        MessageSubcommands, ViewCommand,
    };
    use omni_dev::cli::{Cli, Commands};

    let cli = Cli {
        profile: None,
        command: Commands::Git(GitCommand {
            command: GitSubcommands::Commit(CommitCommand {
                command: CommitSubcommands::Message(MessageCommand {
                    command: MessageSubcommands::View(ViewCommand {
                        commit_range: Some("HEAD".to_string()),
                    }),
                }),
            }),
            repo: omni_dev::cli::repo_arg::RepoArg::default(),
        }),
    };
    let _ = cli.execute().await;
}

/// Exercises the `MessageSubcommands::Lint` dispatch arm (#1474) all the way
/// through `Cli::execute`, not just `LintCommand::execute` directly (already
/// covered at the unit level in `src/cli/git/lint.rs`). `repo: None` makes
/// `LintCommand::execute` fall back to `std::env::current_dir()`, which is
/// this crate's own root under `cargo test` — a valid git repository. The
/// range is deliberately empty (`HEAD..HEAD`) so the report is always clean:
/// a non-zero exit code would call `std::process::exit`, which would abort
/// this entire test binary rather than just failing one test.
#[tokio::test]
async fn cli_execute_dispatches_git_commit_message_lint() {
    use omni_dev::cli::git::{
        CommitCommand, CommitSubcommands, GitCommand, GitSubcommands, LintCommand, MessageCommand,
        MessageSubcommands,
    };
    use omni_dev::cli::{Cli, Commands};
    use omni_dev::data::check::OutputFormat;

    let cli = Cli {
        profile: None,
        command: Commands::Git(GitCommand {
            command: GitSubcommands::Commit(CommitCommand {
                command: CommitSubcommands::Message(MessageCommand {
                    command: MessageSubcommands::Lint(LintCommand {
                        commit_range: Some("HEAD..HEAD".to_string()),
                        context_dir: None,
                        guidelines: None,
                        output: OutputFormat::Text,
                        strict: false,
                        quiet: false,
                        verbose: true,
                        show_passing: false,
                        stdin: false,
                        suggest: false,
                        fix: false,
                        allow_pushed: false,
                    }),
                }),
            }),
            repo: omni_dev::cli::repo_arg::RepoArg::default(),
        }),
    };
    let result = cli.execute().await;
    assert!(result.is_ok(), "expected clean exit, got: {result:?}");
}

#[tokio::test]
async fn cli_execute_dispatches_git_branch_info() {
    use omni_dev::cli::git::{
        BranchCommand, BranchSubcommands, GitCommand, GitSubcommands, InfoCommand,
    };
    use omni_dev::cli::{Cli, Commands};

    let cli = Cli {
        profile: None,
        command: Commands::Git(GitCommand {
            command: GitSubcommands::Branch(BranchCommand {
                command: BranchSubcommands::Info(InfoCommand { base_branch: None }),
            }),
            repo: omni_dev::cli::repo_arg::RepoArg::default(),
        }),
    };
    let _ = cli.execute().await;
}

#[cfg(unix)]
#[tokio::test]
async fn cli_execute_dispatches_claude_wrap() {
    use omni_dev::cli::claude_wrap::ClaudeWrapCommand;
    use omni_dev::cli::{Cli, Commands};

    // An empty command list is the one `claude-wrap` path that returns rather
    // than replacing or ending the process: it fails validation before it can
    // reach the terminal check or `std::process::exit`. That makes it the only
    // way to exercise the dispatch arm from a test at all.
    let cli = Cli {
        profile: None,
        command: Commands::ClaudeWrap(ClaudeWrapCommand {
            socket: None,
            argv: Vec::new(),
        }),
    };
    let error = cli.execute().await.unwrap_err();
    assert!(error.to_string().contains("needs a command to run"));
}

#[tokio::test]
async fn cli_execute_dispatches_ai_chat() {
    use omni_dev::cli::ai::{AiCommand, AiSubcommands, ChatCommand};
    use omni_dev::cli::{Cli, Commands};

    let cli = Cli {
        profile: None,
        command: Commands::Ai(AiCommand {
            command: AiSubcommands::Chat(ChatCommand {
                ai: omni_dev::cli::ai_backend_args::AiBackendArgs::default(),
            }),
        }),
    };
    // Without API credentials this returns Err at the preflight check;
    // with credentials it returns Err in a non-TTY environment.
    // Either way the async dispatch chain is exercised.
    let _ = cli.execute().await;
}

// ── execute() boundary coverage via the spawned binary (#1118) ──────────
//
// These drive the thin interactive `execute()` wrappers (preflight → client
// construction) end-to-end through the real binary. The AI backend is
// pointed at a local wiremock server through per-child env vars
// (`Command::env`), so no process-global environment is mutated
// (STYLE-0028) and no credentials are required (the Ollama backend needs
// none). Everything past client construction is expected to fail — the
// wrappers' logic lives in the already unit-tested `run_*` cores; these
// tests exist to exercise the boundary lines themselves.

/// Hermetic command for the AI-boundary tests: `HOME` and the request log
/// point at `home`, the backend is Ollama at `server_uri`, and any
/// AI-selection vars leaking from the developer's shell are removed.
fn hermetic_ai_cmd(home: &std::path::Path, server_uri: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"));
    cmd.env("HOME", home)
        .env("OMNI_DEV_LOG_FILE", home.join("log.jsonl"))
        .env("USE_OLLAMA", "true")
        .env("OLLAMA_BASE_URL", server_uri)
        .env_remove("OMNI_DEV_AI_BACKEND")
        .env_remove("OMNI_DEV_MODEL")
        .env_remove("OMNI_DEV_BETA_HEADER")
        .env_remove("OLLAMA_MODEL")
        .env_remove("USE_OPENAI")
        .env_remove("CLAUDE_CODE_USE_BEDROCK")
        .stdin(std::process::Stdio::null());
    cmd
}

fn hermetic_home() -> TempDir {
    let tmp_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp");
    std::fs::create_dir_all(&tmp_root).unwrap();
    tempfile::tempdir_in(&tmp_root).unwrap()
}

/// A wiremock server whose LM Studio probe endpoint succeeds (so the
/// factory's probed-context-length `info!` fields are evaluated under
/// `RUST_LOG=omni_dev=info`) and whose chat endpoint fails, stopping each
/// run right after client construction.
async fn probe_ok_chat_fails_server() -> wiremock::MockServer {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v0/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{ "id": "llama2", "state": "loaded", "loaded_context_length": 8192_u64 }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn chat_execute_constructs_env_configured_client() {
    let server = probe_ok_chat_fails_server().await;
    let home = hermetic_home();

    // With stdin null (not a TTY) the chat loop exits at the first read, so
    // the process terminates on its own after connecting.
    let output = hermetic_ai_cmd(home.path(), &server.uri())
        .args(["ai", "chat"])
        .output()
        .expect("failed to run binary");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Connected to Ollama"),
        "expected chat to pass preflight and connect via Ollama, got: {stderr}"
    );
}

#[tokio::test]
async fn check_execute_constructs_env_configured_client() {
    let server = probe_ok_chat_fails_server().await;
    let home = hermetic_home();
    let mut repo = TestRepo::new().unwrap();
    repo.add_commit("feat: one", "content a").unwrap();
    repo.add_commit("feat: two", "content b").unwrap();

    let output = hermetic_ai_cmd(home.path(), &server.uri())
        .args([
            "git",
            "-C",
            repo.repo_path.to_str().unwrap(),
            "commit",
            "message",
            "check",
            "HEAD~1..HEAD",
        ])
        .output()
        .expect("failed to run binary");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("credentials verified"),
        "expected check to pass preflight, got stdout: {stdout}"
    );
    // The AI call hits the failing chat endpoint after the client is built.
    assert!(
        !output.status.success(),
        "expected the failing AI call to surface as a non-zero exit"
    );
}

#[tokio::test]
async fn twiddle_execute_constructs_env_configured_client() {
    let server = probe_ok_chat_fails_server().await;
    let home = hermetic_home();
    let mut repo = TestRepo::new().unwrap();
    repo.add_commit("feat: one", "content a").unwrap();
    repo.add_commit("feat: two", "content b").unwrap();

    let output = hermetic_ai_cmd(home.path(), &server.uri())
        .args([
            "git",
            "-C",
            repo.repo_path.to_str().unwrap(),
            "commit",
            "message",
            "twiddle",
            "HEAD~1..HEAD",
        ])
        .output()
        .expect("failed to run binary");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("credentials verified"),
        "expected twiddle to pass preflight, got stdout: {stdout}"
    );
    assert!(
        stdout.contains("Working directory is clean"),
        "expected the clean-worktree preflight to pass, got stdout: {stdout}"
    );
    assert!(
        !output.status.success(),
        "expected the failing AI call to surface as a non-zero exit"
    );
}

#[tokio::test]
async fn create_pr_execute_runs_pr_preflight() {
    let server = probe_ok_chat_fails_server().await;
    let home = hermetic_home();
    let mut repo = TestRepo::new().unwrap();
    repo.add_commit("feat: one", "content a").unwrap();

    // The temp repo has no remote, so the GitHub CLI check fails after the
    // git and AI preflights pass — whether `gh` is installed ("cannot
    // access this repository") or not ("is not installed"), the combined
    // PR preflight is exercised and the command exits non-zero.
    let output = hermetic_ai_cmd(home.path(), &server.uri())
        .args([
            "git",
            "-C",
            repo.repo_path.to_str().unwrap(),
            "branch",
            "create",
            "pr",
        ])
        .output()
        .expect("failed to run binary");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("GitHub"),
        "expected the GitHub CLI preflight to fail in a remoteless repo, got: {stderr}"
    );
    assert!(!output.status.success());
}

// ── Request log (#1025) ─────────────────────────────────────────────────

/// Runs the binary with `OMNI_DEV_LOG_FILE` pointed at a temp file and the
/// given args, returning the spawned process output.
fn run_with_log(log_file: &std::path::Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args(args)
        .env("OMNI_DEV_LOG_FILE", log_file)
        .output()
        .expect("failed to run binary")
}

#[test]
fn invocation_appends_at_least_one_line() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");

    let output = run_with_log(&log, &["help-all"]);
    assert!(output.status.success());

    let contents = fs::read_to_string(&log).expect("log file should exist");
    let lines: Vec<&str> = contents.lines().filter(|l| !l.is_empty()).collect();
    assert!(!lines.is_empty(), "expected at least one log line");

    // The last line is this invocation, with the resolved command path.
    let rec: serde_json::Value = serde_json::from_str(lines.last().unwrap()).unwrap();
    assert_eq!(rec["kind"], "invocation");
    assert_eq!(rec["command"], serde_json::json!(["help-all"]));
    assert_eq!(rec["exit_code"], 0);
    assert_eq!(rec["source"], "cli");
}

#[test]
fn omni_dev_log_reads_back_records_byte_identically() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");

    // Populate the log with one invocation, then read it back as JSON.
    assert!(run_with_log(&log, &["help-all"]).status.success());

    let on_disk = fs::read_to_string(&log).unwrap();
    let output = run_with_log(&log, &["log", "-o", "json"]);
    assert!(output.status.success());
    let rendered = String::from_utf8(output.stdout).unwrap();

    // `omni-dev log -o json` reproduces the on-disk NDJSON verbatim,
    // except its own (later) invocation line, which is appended after the read.
    for line in on_disk.lines().filter(|l| !l.is_empty()) {
        assert!(
            rendered.contains(line),
            "json output should contain on-disk line verbatim:\n{line}"
        );
    }
}

#[test]
fn invocation_command_line_redacts_argv_secrets() {
    // Secrets passed on argv must never reach the log file (#1129). The
    // command fails fast (no bridge is running), but the invocation record
    // is written on the error path too.
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");

    run_with_log(
        &log,
        &[
            "browser",
            "bridge",
            "request",
            "--url",
            "/x",
            "--header",
            "Authorization: Bearer sekret123",
            "--header",
            "Content-Type: application/json",
            "--body",
            "supersecretbody",
        ],
    );

    let contents = fs::read_to_string(&log).expect("log file should exist");
    assert!(
        !contents.contains("sekret123") && !contents.contains("supersecretbody"),
        "argv secrets must not appear anywhere in the log:\n{contents}"
    );
    assert!(contents.contains("Authorization: REDACTED"));
    assert!(contents.contains("Content-Type: application/json"));
}

#[test]
fn invocation_command_line_redacts_url_query_secrets() {
    // A secret carried in a `--url` query/fragment (not a secret-ish flag name,
    // so untouched by the flag-value scrub) must not reach the log via the
    // invocation record's argv (#1162). The bridge target is the natural vector.
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");

    run_with_log(
        &log,
        &[
            "browser",
            "bridge",
            "request",
            "--url",
            "/api/export?access_token=hunter2&sig=deadbeef&page=3",
        ],
    );

    let contents = fs::read_to_string(&log).expect("log file should exist");
    assert!(
        !contents.contains("hunter2") && !contents.contains("deadbeef"),
        "url query secrets must not appear anywhere in the log:\n{contents}"
    );
    // The redacted, still-greppable form is what lands on disk; benign params
    // (and the path) survive so substring filtering keeps working.
    assert!(contents.contains("access_token=REDACTED"));
    assert!(contents.contains("sig=REDACTED"));
    assert!(contents.contains("page=3"));
}

#[test]
fn log_disable_appends_nothing() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .arg("help-all")
        .env("OMNI_DEV_LOG_FILE", &log)
        .env("OMNI_DEV_LOG_DISABLE", "1")
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    assert!(!log.exists(), "no log file should be written when disabled");
}

#[test]
fn log_write_failure_does_not_change_exit_code() {
    // A log path under a non-directory cannot be created; the command must
    // still succeed because logging is best-effort.
    let dir = TempDir::new().unwrap();
    let not_a_dir = dir.path().join("file");
    fs::write(&not_a_dir, b"x").unwrap();
    let unwritable = not_a_dir.join("nested").join("log.jsonl");

    let output = run_with_log(&unwritable, &["help-all"]);
    assert!(
        output.status.success(),
        "command must exit 0 even when the log cannot be written"
    );
}

#[test]
fn bodies_flag_creates_parent_and_writes_record() {
    // A nested path whose parent does not exist exercises directory creation,
    // and OMNI_DEV_LOG_BODIES=1 routes the write through the advisory-locked
    // path. (A local command makes no HTTP, so only the invocation is logged.)
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("nested").join("log.jsonl");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .arg("help-all")
        .env("OMNI_DEV_LOG_FILE", &log)
        .env("OMNI_DEV_LOG_BODIES", "1")
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());

    let contents = fs::read_to_string(&log).expect("nested log file should be created");
    assert!(contents
        .lines()
        .any(|l| l.contains(r#""kind":"invocation""#)));
}

// ── Log pruning + rotation (#1121) ──────────────────────────────────────

/// One `kind: "http"` NDJSON line with the given id and RFC3339 timestamp.
fn seed_line(id: &str, ts: &str) -> String {
    format!("{{\"id\":\"{id}\",\"kind\":\"http\",\"timestamp\":\"{ts}\"}}\n")
}

#[test]
fn log_prune_by_age_removes_old_records() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");
    // A record in the distant past and one in the distant future.
    fs::write(
        &log,
        format!(
            "{}{}",
            seed_line("old", "2000-01-01T00:00:00.000Z"),
            seed_line("keep", "2999-01-01T00:00:00.000Z"),
        ),
    )
    .unwrap();

    let output = run_with_log(&log, &["log", "prune", "--older-than", "1d"]);
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.starts_with("Removed 1 record(s); kept 1"),
        "unexpected summary: {stdout}"
    );

    let contents = fs::read_to_string(&log).unwrap();
    assert!(!contents.contains(r#""id":"old""#), "old record pruned");
    assert!(contents.contains(r#""id":"keep""#), "recent record kept");
}

#[test]
fn log_prune_dry_run_reports_without_removing() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");
    fs::write(
        &log,
        format!(
            "{}{}",
            seed_line("old", "2000-01-01T00:00:00.000Z"),
            seed_line("keep", "2999-01-01T00:00:00.000Z"),
        ),
    )
    .unwrap();

    let output = run_with_log(&log, &["log", "prune", "--older-than", "1d", "--dry-run"]);
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.starts_with("Would remove 1 record(s)"), "{stdout}");

    // A dry run leaves the old record in place.
    let contents = fs::read_to_string(&log).unwrap();
    assert!(contents.contains(r#""id":"old""#), "dry run keeps the file");
}

#[test]
fn log_prune_by_size_keeps_newest_within_budget() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");
    // Five future-dated records (so age never removes any); each ~55 bytes.
    let mut body = String::new();
    for i in 0..5 {
        body.push_str(&seed_line(&i.to_string(), "2999-01-01T00:00:00.000Z"));
    }
    fs::write(&log, &body).unwrap();

    // A budget that fits only the two newest records.
    let output = run_with_log(&log, &["log", "prune", "--max-size", "120b"]);
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.starts_with("Removed "), "{stdout}");

    let contents = fs::read_to_string(&log).unwrap();
    assert!(!contents.contains(r#""id":"0""#), "oldest dropped");
    assert!(contents.contains(r#""id":"4""#), "newest kept");
}

#[test]
fn log_prune_rejects_invalid_inputs() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");

    // No bound given.
    assert!(!run_with_log(&log, &["log", "prune"]).status.success());
    // Unparseable duration and size each fail.
    assert!(
        !run_with_log(&log, &["log", "prune", "--older-than", "nope"])
            .status
            .success()
    );
    assert!(!run_with_log(&log, &["log", "prune", "--max-size", "nope"])
        .status
        .success());
}

#[cfg(unix)]
#[test]
fn log_auto_rotates_at_size_cap() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");

    // A cap smaller than a single invocation record forces a rotation on
    // every write past the first; keep only two rotated files.
    for _ in 0..5 {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
            .arg("help-all")
            .env("OMNI_DEV_LOG_FILE", &log)
            .env("OMNI_DEV_LOG_MAX_SIZE", "100")
            .env("OMNI_DEV_LOG_KEEP_FILES", "2")
            .output()
            .expect("failed to run binary");
        assert!(output.status.success());
    }

    let sibling = |suffix: &str| {
        let mut name = log.clone().into_os_string();
        name.push(suffix);
        PathBuf::from(name)
    };
    assert!(log.exists(), "live log present");
    assert!(sibling(".1").exists(), "one rotated file present");
    assert!(sibling(".2").exists(), "second rotated file present");
    assert!(
        !sibling(".3").exists(),
        "keep-files bound drops the oldest beyond 2"
    );
    assert!(sibling(".lock").exists(), "rotation lock file present");
}

// ── Log filter surface (#1122) ──────────────────────────────────────────

/// A pre-populated log with distinct records for exercising the new filter
/// surface (#1122): a failed transcript invocation, its slow transcript HTTP
/// request, and a fast anthropic request on a later day.
fn seeded_log(dir: &std::path::Path) -> std::path::PathBuf {
    let log = dir.join("log.jsonl");
    let lines = [
        r#"{"id":"0001","invocation_id":"inv-a","kind":"invocation","timestamp":"2026-07-01T00:00:00.000Z","command":["transcript","fetch"],"exit_code":1,"duration_ms":100,"source":"cli"}"#,
        r#"{"id":"0002","invocation_id":"inv-a","kind":"http","timestamp":"2026-07-01T00:00:01.000Z","service":"transcript","method":"GET","status_code":200,"elapsed_ms":2500,"url":"https://www.youtube.com/watch?v=x"}"#,
        r#"{"id":"0003","invocation_id":"inv-b","kind":"http","timestamp":"2026-07-03T00:00:00.000Z","service":"anthropic","method":"POST","status_code":200,"elapsed_ms":50,"url":"https://api.anthropic.com/v1/messages"}"#,
    ];
    fs::write(&log, format!("{}\n", lines.join("\n"))).unwrap();
    log
}

#[test]
fn log_filters_slow_requests_and_failed_runs() {
    let dir = TempDir::new().unwrap();
    let log = seeded_log(dir.path());

    // Slow requests: only the 2500ms transcript request, not the 50ms one.
    let out = run_with_log(
        &log,
        &["log", "--query", "elapsed:>1000", "--format", "json"],
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains(r#""id":"0002""#),
        "slow request present:\n{stdout}"
    );
    assert!(!stdout.contains(r#""id":"0003""#), "fast request excluded");

    // Failed runs: the exit_code:1 invocation.
    let out = run_with_log(
        &log,
        &["log", "--query", "exit_code:>0", "--format", "json"],
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains(r#""id":"0001""#),
        "failed run present:\n{stdout}"
    );
    assert!(!stdout.contains(r#""id":"0002""#));
}

#[test]
fn log_query_status_matches_drivemutation_context_not_http_status_code() {
    // The documented form from docs/drive.md (#1624): a `drivemutation`
    // record has no `status_code`, so `status:` there must match the domain
    // status in `context["status"]`, not fall through to the HTTP path.
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");
    let lines = [
        r#"{"id":"0001","invocation_id":"inv-a","kind":"drivemutation","timestamp":"2026-07-01T00:00:00.000Z","service":"drive","command":["drive","move"],"context":{"status":"blocked","file_id":"f1"}}"#,
        r#"{"id":"0002","invocation_id":"inv-b","kind":"drivemutation","timestamp":"2026-07-01T00:00:01.000Z","service":"drive","command":["drive","move"],"context":{"status":"moved","file_id":"f2"}}"#,
        r#"{"id":"0003","invocation_id":"inv-c","kind":"http","timestamp":"2026-07-01T00:00:02.000Z","service":"drive","status_code":200}"#,
    ];
    fs::write(&log, format!("{}\n", lines.join("\n"))).unwrap();

    let out = run_with_log(
        &log,
        &[
            "log",
            "--query",
            "kind:drivemutation status:blocked",
            "-o",
            "json",
        ],
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains(r#""id":"0001""#),
        "blocked drivemutation record present:\n{stdout}"
    );
    assert!(!stdout.contains(r#""id":"0002""#), "moved record excluded");
    assert!(
        !stdout.contains(r#""id":"0003""#),
        "unrelated http record excluded"
    );
}

#[test]
fn log_query_warns_on_unknown_field_and_unseen_status_but_exits_zero() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");
    let http_line = r#"{"id":"0003","invocation_id":"inv-c","kind":"http","timestamp":"2026-07-01T00:00:02.000Z","service":"jira","method":"GET","status_code":503,"url":"https://acme.atlassian.net/rest/api/3/issue/X-1"}"#;
    let lines = [
        r#"{"id":"0001","invocation_id":"inv-a","kind":"drivemutation","timestamp":"2026-07-01T00:00:00.000Z","service":"drive","command":["drive","move"],"context":{"status":"blocked","file_id":"f1","name":"report.pdf"}}"#,
        http_line,
    ];
    fs::write(&log, format!("{}\n", lines.join("\n"))).unwrap();

    // Disable recording the `omni-dev log` invocations themselves so repeated
    // queries observe only the seeded fixture lines.
    let query_log = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
            .args(args)
            .env("OMNI_DEV_LOG_FILE", &log)
            .env("OMNI_DEV_LOG_DISABLE", "1")
            .output()
            .expect("failed to run omni-dev binary")
    };

    // Unknown field warns with a suggestion; stdout stays empty and exit code 0.
    let typo = query_log(&["log", "--query", "servce:jira"]);
    assert!(typo.status.success());
    assert_eq!(typo.stdout, b"");
    let stderr = String::from_utf8_lossy(&typo.stderr);
    assert!(stderr.contains("`servce`"), "{stderr}");
    assert!(stderr.contains("Did you mean `service`?"), "{stderr}");

    // Real context keys, built-in fields, and quoted literals stay quiet.
    for query in ["file_id:f1", "service:jira", "\"12:34:56\""] {
        let output = query_log(&["log", "--query", query]);
        assert!(output.status.success(), "{query}");
        assert_eq!(output.stderr, b"", "{query}");
    }

    // Quoted `"not"` is literal text (not an operator), while unquoted `NOT` is an operator.
    let literal_not = query_log(&["log", "--query", "report \"not\""]);
    assert!(literal_not.status.success());
    assert_eq!(
        literal_not.stdout, b"",
        "no record contains the literal word `not`"
    );
    let op_not = query_log(&["log", "--query", "report NOT jira"]);
    assert!(op_not.status.success());
    assert_eq!(String::from_utf8_lossy(&op_not.stdout).lines().count(), 1);

    // Empty quoted term is rejected.
    let empty_quote = query_log(&["log", "--query", "\"\""]);
    assert!(!empty_quote.status.success());

    // `--status` accepts Drive-mutation statuses identically to `status:`.
    let flag = query_log(&["log", "--status", "blocked"]);
    let query = query_log(&["log", "--query", "status:blocked"]);
    assert!(flag.status.success());
    assert!(query.status.success());
    assert_eq!(flag.stdout, query.stdout);
    assert!(String::from_utf8_lossy(&flag.stdout).contains("drive move"));

    // Unseen status word warns with suggestion for both `--status` and `status:`.
    for args in [
        ["log", "--status", "blokced"],
        ["log", "--query", "status:blokced"],
    ] {
        let typo = query_log(&args);
        assert!(typo.status.success(), "{args:?}");
        assert_eq!(typo.stdout, b"", "{args:?}");
        let stderr = String::from_utf8_lossy(&typo.stderr);
        assert!(stderr.contains("`blokced`"), "{stderr}");
        assert!(stderr.contains("Did you mean `blocked`?"), "{stderr}");
    }

    // Present status and numeric status stay quiet.
    for args in [
        ["log", "--status", "blocked"],
        ["log", "--query", "status:blocked"],
        ["log", "--status", "5xx"],
    ] {
        let output = query_log(&args);
        assert!(output.status.success(), "{args:?}");
        assert_eq!(output.stderr, b"", "{args:?}");
    }

    // Absent valid status warns without a suggestion.
    let absent = query_log(&["log", "--status", "written"]);
    assert!(absent.status.success());
    let stderr = String::from_utf8_lossy(&absent.stderr);
    assert!(stderr.contains("`written`"), "{stderr}");
    assert!(!stderr.contains("Did you mean"), "{stderr}");

    // Both field and status warnings print together even with `--limit`.
    let both = query_log(&[
        "log",
        "--limit",
        "1",
        "--query",
        "servce:drive status:blokced",
    ]);
    assert!(both.status.success());
    let stderr = String::from_utf8_lossy(&both.stderr);
    assert!(stderr.contains("Did you mean `service`?"), "{stderr}");
    assert!(stderr.contains("Did you mean `blocked`?"), "{stderr}");

    // With no `drivemutation` record in the log, an unseen status word stays quiet.
    fs::write(&log, format!("{http_line}\n")).unwrap();
    let quiet = query_log(&["log", "--status", "blokced"]);
    assert!(quiet.status.success());
    assert_eq!(quiet.stderr, b"");
}

#[test]
fn log_filters_by_service_and_bounded_window() {
    let dir = TempDir::new().unwrap();
    let log = seeded_log(dir.path());

    // The new transcript service tag is filterable.
    let out = run_with_log(
        &log,
        &["log", "--service", "transcript", "--format", "json"],
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains(r#""id":"0002""#),
        "transcript record present:\n{stdout}"
    );
    assert!(
        !stdout.contains(r#""id":"0003""#),
        "anthropic record excluded"
    );

    // A bounded window with absolute dates keeps only July 3rd's record.
    let out = run_with_log(
        &log,
        &[
            "log",
            "--since",
            "2026-07-02",
            "--until",
            "2026-07-04",
            "--format",
            "json",
        ],
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains(r#""id":"0003""#),
        "in-window record present:\n{stdout}"
    );
    assert!(
        !stdout.contains(r#""id":"0001""#),
        "before --since excluded"
    );
    assert!(
        !stdout.contains(r#""id":"0002""#),
        "before --since excluded"
    );
}

// ── git worktree (#1392) ────────────────────────────────────────────────

/// Parses the log file and returns the `kind: "worktree"` records, oldest first.
fn worktree_records(log: &std::path::Path) -> Vec<serde_json::Value> {
    fs::read_to_string(log)
        .expect("log file should exist")
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|rec| rec["kind"] == "worktree")
        .collect()
}

#[test]
fn worktree_add_records_branch_and_commit() -> Result<()> {
    let mut repo = TestRepo::new()?;
    repo.add_commit("Initial commit", "hello")?;
    let dir = TempDir::new()?;
    let log = dir.path().join("log.jsonl");
    let wt = dir.path().join("wt-add");

    let output = run_with_log(
        &log,
        &[
            "git",
            "--repo",
            repo.repo_path.to_str().unwrap(),
            "worktree",
            "add",
            wt.to_str().unwrap(),
            "-b",
            "wt-branch",
        ],
    );
    assert!(
        output.status.success(),
        "add failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(wt.is_dir(), "worktree directory should exist");

    let recs = worktree_records(&log);
    assert_eq!(recs.len(), 1, "expected one worktree record: {recs:?}");
    let rec = &recs[0];
    assert_eq!(
        rec["command"],
        serde_json::json!(["git", "worktree", "add"])
    );
    assert_eq!(rec["service"], "worktree");
    assert_eq!(rec["exit_code"], 0);
    assert_eq!(rec["context"]["branch"], "wt-branch");
    assert_eq!(
        rec["context"]["commit"],
        repo.get_commit_hash(0).unwrap(),
        "commit should be the checked-out HEAD"
    );
    assert!(
        rec["context"]["path"].as_str().unwrap().ends_with("wt-add"),
        "path records the worktree target: {rec}"
    );
    assert!(rec["context"]["repo"].is_string(), "repo toplevel recorded");
    Ok(())
}

#[test]
fn worktree_remove_records_recovery_fields_and_is_queryable() -> Result<()> {
    let mut repo = TestRepo::new()?;
    repo.add_commit("Initial commit", "hello")?;
    let dir = TempDir::new()?;
    let log = dir.path().join("log.jsonl");
    let wt = dir.path().join("wt-rm");
    let repo_path = repo.repo_path.to_str().unwrap().to_string();

    assert!(run_with_log(
        &log,
        &[
            "git",
            "--repo",
            &repo_path,
            "worktree",
            "add",
            wt.to_str().unwrap(),
            "-b",
            "doomed-branch",
        ],
    )
    .status
    .success());

    // An untracked file makes the tree dirty — exactly what --force destroys.
    fs::write(wt.join("scratch.txt"), "unsaved work")?;

    let output = run_with_log(
        &log,
        &[
            "git",
            "--repo",
            &repo_path,
            "worktree",
            "remove",
            "--force",
            wt.to_str().unwrap(),
        ],
    );
    assert!(
        output.status.success(),
        "remove failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!wt.exists(), "worktree directory should be gone");

    let recs = worktree_records(&log);
    let rec = recs.last().expect("expected a worktree remove record");
    assert_eq!(
        rec["command"],
        serde_json::json!(["git", "worktree", "remove"])
    );
    assert_eq!(rec["context"]["branch"], "doomed-branch");
    assert_eq!(rec["context"]["had_uncommitted"], "true");
    assert_eq!(rec["context"]["used_force"], "true");
    assert_eq!(
        rec["context"]["commit"],
        repo.get_commit_hash(0).unwrap(),
        "pre-removal HEAD recorded for `git branch <branch> <commit>` recovery"
    );

    // Acceptance: the issue's recovery queries return the record.
    for query_args in [
        vec!["log", "--command", "git worktree remove", "-o", "json"],
        vec!["log", "--service", "worktree", "-o", "json"],
        vec!["log", "--query", "branch:doomed-branch", "-o", "json"],
    ] {
        let out = run_with_log(&log, &query_args);
        assert!(out.status.success());
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(
            stdout.contains("doomed-branch") && stdout.contains(r#""kind":"worktree""#),
            "{query_args:?} should return the recovery record:\n{stdout}"
        );
    }
    Ok(())
}

#[test]
fn worktree_list_output_json_is_machine_readable() -> Result<()> {
    let mut repo = TestRepo::new()?;
    repo.add_commit("Initial commit", "hello")?;
    let dir = TempDir::new()?;
    let log = dir.path().join("log.jsonl");
    let wt = dir.path().join("wt-list");
    let repo_path = repo.repo_path.to_str().unwrap().to_string();

    assert!(run_with_log(
        &log,
        &[
            "git",
            "--repo",
            &repo_path,
            "worktree",
            "add",
            wt.to_str().unwrap(),
            "-b",
            "listed-branch",
        ],
    )
    .status
    .success());

    let output = run_with_log(
        &log,
        &[
            "git",
            "--repo",
            &repo_path,
            "worktree",
            "list",
            "--output-json",
        ],
    );
    assert!(output.status.success());
    let entries: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be JSON");
    let entries = entries.as_array().expect("JSON array");
    assert_eq!(entries.len(), 2, "main + linked worktree: {entries:?}");
    assert!(entries
        .iter()
        .all(|e| e["path"].is_string() && e["head"].is_string() && e["branch"].is_string()));
    assert!(entries.iter().any(
        |e| e["branch"] == "listed-branch" && e["path"].as_str().unwrap().ends_with("wt-list")
    ));

    let recs = worktree_records(&log);
    assert_eq!(recs.last().unwrap()["context"]["count"], "2");
    Ok(())
}

#[test]
fn worktree_prune_records_pruned_paths() -> Result<()> {
    let mut repo = TestRepo::new()?;
    repo.add_commit("Initial commit", "hello")?;
    let dir = TempDir::new()?;
    let log = dir.path().join("log.jsonl");
    let wt = dir.path().join("wt-prune");
    let repo_path = repo.repo_path.to_str().unwrap().to_string();

    assert!(run_with_log(
        &log,
        &[
            "git",
            "--repo",
            &repo_path,
            "worktree",
            "add",
            wt.to_str().unwrap(),
            "-b",
            "pruned-branch",
        ],
    )
    .status
    .success());

    // Delete the working directory behind git's back, then prune.
    fs::remove_dir_all(&wt)?;
    let output = run_with_log(
        &log,
        &[
            "git", "--repo", &repo_path, "worktree", "prune", "--expire", "now",
        ],
    );
    assert!(
        output.status.success(),
        "prune failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let recs = worktree_records(&log);
    let rec = recs.last().expect("expected a worktree prune record");
    assert_eq!(
        rec["command"],
        serde_json::json!(["git", "worktree", "prune"])
    );
    let pruned: serde_json::Value =
        serde_json::from_str(rec["context"]["pruned"].as_str().expect("pruned recorded"))
            .expect("pruned is JSON");
    let pruned = pruned.as_array().expect("pruned is a JSON array");
    assert_eq!(pruned.len(), 1, "one worktree pruned: {pruned:?}");
    assert!(pruned[0]["path"].as_str().unwrap().ends_with("wt-prune"));
    assert_eq!(pruned[0]["branch"], "pruned-branch");
    assert_eq!(pruned[0]["commit"], repo.get_commit_hash(0).unwrap());
    Ok(())
}

/// Like [`run_with_log`], but with an explicit working directory (for paths
/// that must resolve against the cwd rather than `--repo`).
fn run_with_log_in(
    log: &std::path::Path,
    cwd: &std::path::Path,
    args: &[&str],
) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args(args)
        .current_dir(cwd)
        .env("OMNI_DEV_LOG_FILE", log)
        .output()
        .expect("failed to run binary")
}

#[test]
fn worktree_move_records_from_to_and_branch() -> Result<()> {
    let mut repo = TestRepo::new()?;
    repo.add_commit("Initial commit", "hello")?;
    let dir = TempDir::new()?;
    let log = dir.path().join("log.jsonl");
    let wt = dir.path().join("wt-mv");
    let wt2 = dir.path().join("wt-mv-new");
    let repo_path = repo.repo_path.to_str().unwrap().to_string();

    assert!(run_with_log(
        &log,
        &[
            "git",
            "--repo",
            &repo_path,
            "worktree",
            "add",
            wt.to_str().unwrap(),
            "-b",
            "moved-branch",
        ],
    )
    .status
    .success());

    let output = run_with_log(
        &log,
        &[
            "git",
            "--repo",
            &repo_path,
            "worktree",
            "move",
            wt.to_str().unwrap(),
            wt2.to_str().unwrap(),
        ],
    );
    assert!(
        output.status.success(),
        "move failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!wt.exists(), "old path should be gone");
    assert!(wt2.is_dir(), "new path should exist");

    let recs = worktree_records(&log);
    let rec = recs.last().expect("expected a worktree move record");
    assert_eq!(
        rec["command"],
        serde_json::json!(["git", "worktree", "move"])
    );
    assert!(rec["context"]["from_path"]
        .as_str()
        .unwrap()
        .ends_with("wt-mv"));
    assert!(rec["context"]["to_path"]
        .as_str()
        .unwrap()
        .ends_with("wt-mv-new"));
    assert_eq!(rec["context"]["branch"], "moved-branch");
    Ok(())
}

#[test]
fn worktree_repair_relinks_a_manually_moved_worktree() -> Result<()> {
    let mut repo = TestRepo::new()?;
    repo.add_commit("Initial commit", "hello")?;
    let dir = TempDir::new()?;
    let log = dir.path().join("log.jsonl");
    let wt = dir.path().join("wt-rep");
    let wt2 = dir.path().join("wt-rep-moved");
    let repo_path = repo.repo_path.to_str().unwrap().to_string();

    assert!(run_with_log(
        &log,
        &[
            "git",
            "--repo",
            &repo_path,
            "worktree",
            "add",
            wt.to_str().unwrap(),
            "-b",
            "repaired-branch",
        ],
    )
    .status
    .success());

    // Move the worktree behind git's back: the main repo's gitdir pointer now
    // points at the old location and needs `worktree repair` to re-link.
    fs::rename(&wt, &wt2)?;

    let output = run_with_log(
        &log,
        &[
            "git",
            "--repo",
            &repo_path,
            "worktree",
            "repair",
            wt2.to_str().unwrap(),
        ],
    );
    assert!(
        output.status.success(),
        "repair failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let recs = worktree_records(&log);
    let rec = recs.last().expect("expected a worktree repair record");
    assert_eq!(
        rec["command"],
        serde_json::json!(["git", "worktree", "repair"])
    );
    assert_eq!(rec["exit_code"], 0);

    // Functional check: the repaired worktree lists at its new location.
    let out = run_with_log(
        &log,
        &[
            "git",
            "--repo",
            &repo_path,
            "worktree",
            "list",
            "--output-json",
        ],
    );
    let entries: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    assert!(
        entries
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["path"].as_str().unwrap().ends_with("wt-rep-moved")),
        "repaired worktree should list at the new path: {entries}"
    );
    Ok(())
}

#[test]
fn worktree_list_plain_and_porcelain_record_count() -> Result<()> {
    let mut repo = TestRepo::new()?;
    repo.add_commit("Initial commit", "hello")?;
    let dir = TempDir::new()?;
    let log = dir.path().join("log.jsonl");
    let repo_path = repo.repo_path.to_str().unwrap().to_string();

    // Plain form, driven by cwd rather than --repo (the base_dir fallback).
    let output = run_with_log_in(&log, &repo.repo_path, &["git", "worktree", "list"]);
    assert!(output.status.success());
    assert!(!output.stdout.is_empty(), "plain list echoes git's output");
    let recs = worktree_records(&log);
    assert_eq!(recs.last().unwrap()["context"]["count"], "1");

    // Porcelain form passes git's stanza output through verbatim.
    let output = run_with_log(
        &log,
        &[
            "git",
            "--repo",
            &repo_path,
            "worktree",
            "list",
            "--porcelain",
        ],
    );
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("worktree "));
    let recs = worktree_records(&log);
    assert_eq!(recs.last().unwrap()["context"]["count"], "1");
    Ok(())
}

#[test]
fn worktree_failures_still_record() -> Result<()> {
    let mut repo = TestRepo::new()?;
    repo.add_commit("Initial commit", "hello")?;
    let dir = TempDir::new()?;
    let log = dir.path().join("log.jsonl");
    let repo_path = repo.repo_path.to_str().unwrap().to_string();

    // A non-zero git exit: removing a path that is not a worktree. The record
    // is written with the real exit code before omni-dev fails.
    let missing = dir.path().join("not-a-worktree");
    let output = run_with_log(
        &log,
        &[
            "git",
            "--repo",
            &repo_path,
            "worktree",
            "remove",
            missing.to_str().unwrap(),
        ],
    );
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("git worktree remove failed"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let recs = worktree_records(&log);
    let rec = recs.last().expect("expected a failed remove record");
    assert_ne!(rec["exit_code"], 0);
    assert_eq!(rec["context"]["used_force"], "false");
    assert!(
        rec["context"].get("branch").is_none(),
        "no snapshot fields for a non-repo path: {rec}"
    );

    // A spawn failure: with an empty PATH git cannot be found; the record
    // carries the spawn error and no exit code.
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args(["git", "--repo", &repo_path, "worktree", "list"])
        .env("OMNI_DEV_LOG_FILE", &log)
        .env("PATH", "")
        .output()
        .expect("failed to run binary");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Failed to run git worktree list"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let recs = worktree_records(&log);
    let rec = recs.last().expect("expected a spawn-failure record");
    assert!(rec["exit_code"].is_null());
    assert!(rec["error"].is_string());

    // Outside any repository: git itself fails and no repo toplevel is
    // resolvable, so the record has no `repo` context key.
    let non_repo = TempDir::new()?;
    let output = run_with_log_in(&log, non_repo.path(), &["git", "worktree", "list"]);
    assert!(!output.status.success());
    let recs = worktree_records(&log);
    let rec = recs.last().expect("expected a non-repo failure record");
    assert!(rec["context"].get("repo").is_none(), "rec: {rec}");
    Ok(())
}

// ── config scopes usage (#1476) ─────────────────────────────────────────

/// Writes `yaml` as `<repo_path>/.omni-dev/scopes.yaml`.
fn write_scopes_yaml(repo_path: &std::path::Path, yaml: &str) {
    let omni_dir = repo_path.join(".omni-dev");
    fs::create_dir_all(&omni_dir).unwrap();
    fs::write(omni_dir.join("scopes.yaml"), yaml).unwrap();
}

#[test]
fn binary_config_scopes_usage_json_round_trip() -> Result<()> {
    let mut repo = TestRepo::new()?;
    write_scopes_yaml(
        &repo.repo_path,
        r#"
scopes:
  - name: cli
    description: CLI
    examples: []
    file_patterns: ["src/cli/**"]
  - name: unused-scope
    description: Never used
    examples: []
    file_patterns: []
"#,
    );
    repo.add_commit("feat(cli): add flag", "a")?;
    repo.add_commit("fix(mystery): patch bug", "b")?;
    repo.add_commit("docs: update readme", "c")?;

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args([
            "config",
            "scopes",
            "--repo",
            repo.repo_path.to_str().unwrap(),
            "usage",
            "--project-only",
            "-o",
            "json",
        ])
        .output()
        .expect("failed to run binary");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be JSON");
    assert_eq!(report["total_commits"], 3);
    assert_eq!(report["scope_less_count"], 1);

    let declared = report["declared"].as_array().unwrap();
    let cli_count = declared
        .iter()
        .find(|sc| sc["name"] == "cli")
        .and_then(|sc| sc["count"].as_u64());
    assert_eq!(cli_count, Some(1));

    let unknown = report["unknown"].as_array().unwrap();
    assert!(
        unknown.iter().any(|sc| sc["name"] == "mystery"),
        "unknown: {unknown:?}"
    );

    let unused = report["unused"].as_array().unwrap();
    assert!(
        unused.iter().any(|u| u == "unused-scope"),
        "unused: {unused:?}"
    );
    Ok(())
}

#[test]
fn binary_config_scopes_usage_empty_range_exits_zero() -> Result<()> {
    let mut repo = TestRepo::new()?;
    repo.add_commit("feat(cli): add flag", "a")?;

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args([
            "config",
            "scopes",
            "--repo",
            repo.repo_path.to_str().unwrap(),
            "usage",
            "HEAD..HEAD",
            "-o",
            "json",
        ])
        .output()
        .expect("failed to run binary");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be JSON");
    assert_eq!(report["total_commits"], 0);
    assert_eq!(report["declared"], serde_json::json!([]));
    assert_eq!(report["scope_less_count"], 0);
    Ok(())
}

#[test]
fn binary_config_scopes_usage_reads_true_first_line_not_folded_paragraph() -> Result<()> {
    let mut repo = TestRepo::new()?;
    // No blank line before the second line — `git log --format=%s` folds this
    // into one inflated "subject" (the historical bug behind commit
    // 6413fd73); the raw first-line extraction used here must not.
    repo.add_commit(
        "feat(cli): add flag\nfeat(sneaky): this continuation line must never be tallied as its own scope",
        "content",
    )?;

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args([
            "config",
            "scopes",
            "--repo",
            repo.repo_path.to_str().unwrap(),
            "usage",
            "-o",
            "json",
        ])
        .output()
        .expect("failed to run binary");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be JSON");
    assert_eq!(report["total_commits"], 1);
    assert_eq!(report["scope_less_count"], 0);
    let declared = report["declared"].as_array().unwrap();
    assert_eq!(declared.len(), 1, "declared: {declared:?}");
    assert_eq!(declared[0]["name"], "cli");
    assert_eq!(declared[0]["count"], 1);
    assert!(
        !declared.iter().any(|sc| sc["name"] == "sneaky"),
        "must not tally the continuation line's scope: {declared:?}"
    );
    Ok(())
}

#[test]
fn binary_config_scopes_usage_excludes_merge_commits() -> Result<()> {
    let mut repo = TestRepo::new()?;
    let base = repo.add_commit("feat(cli): base commit", "a")?;
    let base_commit = repo.repo.find_commit(base)?;
    let sig = Signature::now("Test User", "test@example.com")?;

    fs::write(repo.repo_path.join("feature.txt"), "feature")?;
    let mut index = repo.repo.index()?;
    index.add_path(std::path::Path::new("feature.txt"))?;
    index.write()?;
    let feature_tree = repo.repo.find_tree(index.write_tree()?)?;
    let feature_commit_id = repo.repo.commit(
        None,
        &sig,
        &sig,
        "feat(feature): add feature file",
        &feature_tree,
        &[&base_commit],
    )?;
    let feature_commit = repo.repo.find_commit(feature_commit_id)?;

    // A real two-parent merge commit — TestRepo::add_commit only builds a
    // linear chain, so this is constructed directly. Its subject deliberately
    // carries a scope that must never surface in the tally.
    repo.repo.commit(
        Some("HEAD"),
        &sig,
        &sig,
        "merge(bogus): merge feature into main",
        &feature_tree,
        &[&base_commit, &feature_commit],
    )?;

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args([
            "config",
            "scopes",
            "--repo",
            repo.repo_path.to_str().unwrap(),
            "usage",
            "-o",
            "json",
        ])
        .output()
        .expect("failed to run binary");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be JSON");
    assert_eq!(report["total_commits"], 2, "report: {report}");
    let declared = report["declared"].as_array().unwrap();
    assert!(
        !declared.iter().any(|sc| sc["name"] == "bogus"),
        "merge commit must be excluded: {declared:?}"
    );
    Ok(())
}

#[test]
fn binary_config_scopes_usage_project_only_flag() -> Result<()> {
    let mut repo = TestRepo::new()?;
    fs::write(
        repo.repo_path.join("Cargo.toml"),
        "[package]\nname = \"x\"\n",
    )?;
    write_scopes_yaml(
        &repo.repo_path,
        r"
scopes:
  - name: custom
    description: Custom
    examples: []
    file_patterns: []
",
    );
    repo.add_commit("chore(lib): tweak internals", "a")?;

    // Without --project-only, `lib` is an accepted ecosystem default.
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args([
            "config",
            "scopes",
            "--repo",
            repo.repo_path.to_str().unwrap(),
            "usage",
            "-o",
            "json",
        ])
        .output()
        .expect("failed to run binary");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be JSON");
    let unknown = report["unknown"].as_array().unwrap();
    assert!(
        !unknown.iter().any(|sc| sc["name"] == "lib"),
        "lib should be accepted as an ecosystem default: {unknown:?}"
    );

    // With --project-only, `lib` is absent from scopes.yaml, so it's unknown.
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args([
            "config",
            "scopes",
            "--repo",
            repo.repo_path.to_str().unwrap(),
            "usage",
            "--project-only",
            "-o",
            "json",
        ])
        .output()
        .expect("failed to run binary");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be JSON");
    let unknown = report["unknown"].as_array().unwrap();
    assert!(
        unknown.iter().any(|sc| sc["name"] == "lib"),
        "--project-only must exclude ecosystem defaults: {unknown:?}"
    );
    Ok(())
}

#[test]
fn binary_route_draft_errors_precede_external_work() {
    let dir = TempDir::new().unwrap();
    let draft = dir.path().join("draft.md");
    let invoke = |issues: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
            .current_dir(dir.path())
            .args(["ai", "jev", "route"])
            .args(issues)
            .args(["--draft-comment", "draft.md"])
            .output()
            .unwrap()
    };
    for issues in [&["#1", "#2"][..], &["#1", "1"][..]] {
        let output = invoke(issues);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("exactly one ISSUE"));
    }
    let output = invoke(&["--all-open"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--all-open"));
    for contents in [None, Some(&b" \n\t"[..]), Some(&[0xff][..])] {
        if let Some(bytes) = contents {
            fs::write(&draft, bytes).unwrap();
        }
        let output = invoke(&["#1"]);
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("draft.md"), "{stderr}");
        assert!(
            stderr.contains("empty") || stderr.contains("Failed to read draft"),
            "{stderr}"
        );
    }
}

/// `omni-dev atlassian` and its help point at jiraiya with `migrate` as the
/// only visible subcommand; removed subcommands print the same notice and exit
/// non-zero regardless of arguments, flags, or `--profile` / `OMNI_DEV_PROFILE`
/// (#2298).
#[test]
fn binary_atlassian_notice_and_removed_subcommands() {
    // Bare `omni-dev atlassian` shows the moved notice with the jiraiya link,
    // even if `OMNI_DEV_PROFILE` names an unknown profile.
    let bare = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .arg("atlassian")
        .env("OMNI_DEV_LOG_DISABLE", "1")
        .env("OMNI_DEV_PROFILE", "nonexistent-profile")
        .output()
        .expect("failed to run binary");
    assert!(bare.status.success());
    let bare_out = String::from_utf8_lossy(&bare.stdout);
    assert!(
        bare_out.contains("https://github.com/rust-works/jiraiya"),
        "stdout: {bare_out}"
    );
    assert!(
        bare_out.contains("omni-dev atlassian migrate secrets"),
        "stdout: {bare_out}"
    );

    // `omni-dev atlassian --help` and `-h` show the notice and list only `migrate`.
    for flag in ["--help", "-h"] {
        let help = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
            .args(["atlassian", flag])
            .env("OMNI_DEV_LOG_DISABLE", "1")
            .output()
            .expect("failed to run binary");
        assert!(help.status.success(), "{flag} failed");
        let help_out = String::from_utf8_lossy(&help.stdout);
        assert!(
            help_out.contains("https://github.com/rust-works/jiraiya"),
            "{flag} stdout: {help_out}"
        );
        assert!(help_out.contains("migrate"), "{flag} stdout: {help_out}");
        for removed in ["jira", "confluence", "convert", "auth"] {
            assert!(
                !help_out
                    .lines()
                    .any(|l| l.trim_start().starts_with(removed)),
                "removed subcommand `{removed}` should not be listed in {flag}:\n{help_out}"
            );
        }
    }

    // `omni-dev atlassian help <removed>` also shows the full notice and link.
    let sub_help = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args(["atlassian", "help", "jira"])
        .env("OMNI_DEV_LOG_DISABLE", "1")
        .output()
        .expect("failed to run binary");
    assert!(sub_help.status.success());
    let sub_help_out = String::from_utf8_lossy(&sub_help.stdout);
    assert!(
        sub_help_out.contains("https://github.com/rust-works/jiraiya"),
        "stdout: {sub_help_out}"
    );
    assert!(
        sub_help_out.contains("omni-dev atlassian migrate secrets"),
        "stdout: {sub_help_out}"
    );

    // Removed subcommands with any args/flags print the moved notice and exit non-zero.
    for args in [
        &["atlassian", "jira", "read", "PROJ-1"][..],
        &[
            "atlassian",
            "jira",
            "--instance",
            "https://example.atlassian.net",
            "search",
        ][..],
        &[
            "atlassian",
            "jira",
            "--profile",
            "nonexistent-profile",
            "read",
            "PROJ-1",
        ][..],
        &[
            "--profile",
            "nonexistent-profile",
            "atlassian",
            "jira",
            "read",
            "PROJ-1",
        ][..],
        &["atlassian", "jira", "--profile"][..],
        &["atlassian", "jira", "--help"][..],
        &["atlassian", "confluence", "read", "12345"][..],
        &["atlassian", "convert", "to-adf", "file.md"][..],
        &["atlassian", "auth", "status"][..],
        &["atlassian", "auth", "--help"][..],
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
            .args(args)
            .env("OMNI_DEV_LOG_DISABLE", "1")
            .env("OMNI_DEV_PROFILE", "nonexistent-profile")
            .output()
            .expect("failed to run binary");
        assert!(!output.status.success(), "{args:?} must exit non-zero");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("https://github.com/rust-works/jiraiya"),
            "{args:?}: {stderr}"
        );
        assert!(
            stderr.contains("omni-dev atlassian migrate secrets"),
            "{args:?}: {stderr}"
        );
    }
}

/// `omni-dev datadog` and its help point at `pup`; every removed subcommand
/// prints the same notice and exits non-zero regardless of arguments, flags, or
/// `--profile` / `OMNI_DEV_PROFILE` (#2300).
#[test]
fn binary_datadog_notice_and_removed_subcommands() {
    // Bare `omni-dev datadog` shows the removed notice with the `pup` link,
    // even if `OMNI_DEV_PROFILE` names an unknown profile.
    let bare = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .arg("datadog")
        .env("OMNI_DEV_LOG_DISABLE", "1")
        .env("OMNI_DEV_PROFILE", "nonexistent-profile")
        .output()
        .expect("failed to run binary");
    assert!(bare.status.success());
    let bare_out = String::from_utf8_lossy(&bare.stdout);
    assert!(
        bare_out.contains("Datadog functionality has been removed from omni-dev."),
        "stdout: {bare_out}"
    );
    assert!(
        bare_out.contains("https://github.com/DataDog/pup"),
        "stdout: {bare_out}"
    );

    // `omni-dev datadog --help` and `-h` show the notice and hide all removed subcommands.
    for flag in ["--help", "-h"] {
        let help = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
            .args(["datadog", flag])
            .env("OMNI_DEV_LOG_DISABLE", "1")
            .output()
            .expect("failed to run binary");
        assert!(help.status.success(), "{flag} failed");
        let help_out = String::from_utf8_lossy(&help.stdout);
        assert!(
            help_out.contains("https://github.com/DataDog/pup"),
            "{flag} stdout: {help_out}"
        );
        for removed in [
            "auth",
            "dashboard",
            "downtime",
            "events",
            "hosts",
            "logs",
            "metrics",
            "monitor",
            "slo",
        ] {
            assert!(
                !help_out
                    .lines()
                    .any(|l| l.trim_start().starts_with(removed)),
                "removed subcommand `{removed}` should not be listed in {flag}:\n{help_out}"
            );
        }
    }

    // `omni-dev datadog help <removed>` also shows the full notice and link.
    let sub_help = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
        .args(["datadog", "help", "monitor"])
        .env("OMNI_DEV_LOG_DISABLE", "1")
        .output()
        .expect("failed to run binary");
    assert!(sub_help.status.success());
    let sub_help_out = String::from_utf8_lossy(&sub_help.stdout);
    assert!(
        sub_help_out.contains("https://github.com/DataDog/pup"),
        "stdout: {sub_help_out}"
    );

    // Removed subcommands with any args/flags print the removed notice and exit non-zero.
    for args in [
        &["datadog", "auth", "status"][..],
        &["datadog", "auth", "--help"][..],
        &["datadog", "dashboard", "list", "--filter-shared"][..],
        &["datadog", "downtime", "list", "--active-only"][..],
        &["datadog", "events", "list", "--from", "1h"][..],
        &["datadog", "hosts", "list", "--filter", "env:prod"][..],
        &["datadog", "logs", "search", "--filter", "status:error"][..],
        &[
            "datadog",
            "metrics",
            "query",
            "--query",
            "avg:system.cpu.user{*}",
            "--from",
            "1h",
        ][..],
        &["datadog", "metrics", "catalog", "list"][..],
        &["datadog", "monitor", "list", "--tags", "env:prod"][..],
        &[
            "datadog",
            "monitor",
            "--profile",
            "nonexistent-profile",
            "list",
        ][..],
        &[
            "--profile",
            "nonexistent-profile",
            "datadog",
            "monitor",
            "list",
        ][..],
        &["datadog", "monitor", "--profile"][..],
        &["datadog", "monitor", "--help"][..],
        &["datadog", "slo", "list", "--tags", "team:platform"][..],
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
            .args(args)
            .env("OMNI_DEV_LOG_DISABLE", "1")
            .env("OMNI_DEV_PROFILE", "nonexistent-profile")
            .output()
            .expect("failed to run binary");
        assert!(!output.status.success(), "{args:?} must exit non-zero");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("Datadog functionality has been removed from omni-dev."),
            "{args:?}: {stderr}"
        );
        assert!(
            stderr.contains("https://github.com/DataDog/pup"),
            "{args:?}: {stderr}"
        );
    }
}

/// `omni-dev ai gateway` and its hidden `serve`/`env`/`fields` stubs point at
/// `airmate`, write to stderr only (so `eval "$(omni-dev ai gateway env)"`
/// evaluates nothing), exit non-zero, and skip `--profile` / `OMNI_DEV_PROFILE`
/// validation (#2302).
#[test]
fn binary_ai_gateway_notice_and_removed_subcommands() {
    // `omni-dev ai gateway --help` and `-h` show the notice and hide all removed subcommands.
    for flag in ["--help", "-h"] {
        let help = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
            .args(["ai", "gateway", flag])
            .env("OMNI_DEV_LOG_DISABLE", "1")
            .output()
            .expect("failed to run binary");
        assert!(help.status.success(), "{flag} failed");
        let help_out = String::from_utf8_lossy(&help.stdout);
        assert!(
            help_out.contains("https://github.com/rust-works/airmate"),
            "{flag} stdout: {help_out}"
        );
        for removed in ["serve", "env", "fields"] {
            assert!(
                !help_out
                    .lines()
                    .any(|l| l.trim_start().starts_with(removed)),
                "removed subcommand `{removed}` should not be listed in {flag}:\n{help_out}"
            );
        }
    }

    // `omni-dev ai gateway help <removed>` also shows the full notice and link.
    for removed in ["serve", "env", "fields"] {
        let sub_help = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
            .args(["ai", "gateway", "help", removed])
            .env("OMNI_DEV_LOG_DISABLE", "1")
            .output()
            .expect("failed to run binary");
        assert!(sub_help.status.success(), "help {removed} failed");
        let sub_help_out = String::from_utf8_lossy(&sub_help.stdout);
        assert!(
            sub_help_out.contains("https://github.com/rust-works/airmate"),
            "help {removed} stdout: {sub_help_out}"
        );
    }

    // Bare `omni-dev ai gateway` (with or without extra args) and all removed
    // subcommands write the notice to stderr ONLY (empty stdout) and exit
    // non-zero, bypassing `--profile` and `OMNI_DEV_PROFILE`.
    for args in [
        &["ai", "gateway"][..],
        &["ai", "gateway", "--port", "9997"][..],
        &["ai", "gateway", "--profile"][..],
        &["--profile", "nonexistent-profile", "ai", "gateway"][..],
        &["ai", "gateway", "serve"][..],
        &[
            "ai",
            "gateway",
            "serve",
            "--port",
            "9997",
            "--upstream-url",
            "http://localhost:11434",
        ][..],
        &["ai", "gateway", "serve", "--help"][..],
        &["ai", "gateway", "serve", "--profile"][..],
        &["--profile", "nonexistent-profile", "ai", "gateway", "serve"][..],
        &["ai", "gateway", "env"][..],
        &["ai", "gateway", "env", "--format", "json", "--port", "9997"][..],
        &["ai", "gateway", "env", "--help"][..],
        &["--profile", "nonexistent-profile", "ai", "gateway", "env"][..],
        &["ai", "gateway", "fields"][..],
        &["ai", "gateway", "fields", "--help"][..],
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_omni-dev"))
            .args(args)
            .env("OMNI_DEV_LOG_DISABLE", "1")
            .env("OMNI_DEV_PROFILE", "nonexistent-profile")
            .output()
            .expect("failed to run binary");
        assert!(!output.status.success(), "{args:?} must exit non-zero");
        assert!(
            output.stdout.is_empty(),
            "{args:?} must write nothing to stdout (got {:?})",
            String::from_utf8_lossy(&output.stdout)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("The Anthropic gateway has been removed from omni-dev."),
            "{args:?}: {stderr}"
        );
        assert!(
            stderr.contains("https://github.com/rust-works/airmate"),
            "{args:?}: {stderr}"
        );
        assert!(
            stderr.contains("cargo install --git https://github.com/rust-works/airmate airmate"),
            "{args:?}: {stderr}"
        );
    }
}
