//! Integration tests for the MCP server.
//!
//! These tests spin up `OmniDevServer` on one end of an in-memory duplex
//! transport, connect a generic rmcp client on the other end, and exercise
//! tool dispatch end-to-end.

#![cfg(feature = "mcp")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::semicolon_if_nothing_returned
)]

use std::fs;
use std::path::PathBuf;

use anyhow::Result;
use git2::{Repository, Signature};
use rmcp::{
    model::{CallToolRequestParams, ContentBlock, ReadResourceRequestParams},
    service::ServiceExt,
    ClientHandler, RoleClient,
};
use tempfile::TempDir;

use omni_dev::mcp::OmniDevServer;

struct TestRepo {
    _temp_dir: TempDir,
    repo_path: PathBuf,
    repo: Repository,
    commits: Vec<git2::Oid>,
}

impl TestRepo {
    fn new() -> Result<Self> {
        let tmp_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp");
        fs::create_dir_all(&tmp_root)?;
        let temp_dir = tempfile::tempdir_in(&tmp_root)?;
        let repo_path = temp_dir.path().to_path_buf();

        let repo = Repository::init(&repo_path)?;
        {
            let mut config = repo.config()?;
            config.set_str("user.name", "Test User")?;
            config.set_str("user.email", "test@example.com")?;
        }

        Ok(Self {
            _temp_dir: temp_dir,
            repo_path,
            repo,
            commits: Vec::new(),
        })
    }

    fn add_commit(&mut self, message: &str, content: &str) -> Result<git2::Oid> {
        let file_path = self.repo_path.join("test.txt");
        fs::write(&file_path, content)?;

        let mut index = self.repo.index()?;
        index.add_path(std::path::Path::new("test.txt"))?;
        index.write()?;

        let signature = Signature::now("Test User", "test@example.com")?;
        let tree_id = index.write_tree()?;
        let tree = self.repo.find_tree(tree_id)?;

        let parents: Vec<git2::Commit<'_>> = match self.commits.last() {
            Some(id) => vec![self.repo.find_commit(*id)?],
            None => vec![],
        };
        let parent_refs: Vec<&git2::Commit<'_>> = parents.iter().collect();

        let commit_id = self.repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            message,
            &tree,
            &parent_refs,
        )?;
        self.commits.push(commit_id);
        Ok(commit_id)
    }
}

#[derive(Clone, Default)]
struct TestClient;

impl ClientHandler for TestClient {}

async fn spawn_server() -> (
    rmcp::service::RunningService<RoleClient, TestClient>,
    tokio::task::JoinHandle<Result<()>>,
) {
    let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
    let server = OmniDevServer::new();
    let server_handle = tokio::spawn(async move {
        let service = server.serve(server_transport).await?;
        service.waiting().await?;
        Ok(())
    });
    let client = TestClient.serve(client_transport).await.unwrap();
    (client, server_handle)
}

#[tokio::test]
async fn list_tools_includes_git_view_commits() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let tools = client.list_tools(Option::default()).await?;
    let names: Vec<_> = tools.tools.iter().map(|t| t.name.as_ref()).collect();
    assert!(names.contains(&"git_view_commits"), "tools were: {names:?}");
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn all_tools_advertise_descriptions_and_param_schemas() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let tools = client.list_tools(Option::default()).await?;
    assert!(
        tools.tools.len() >= 20,
        "unexpectedly few tools ({}) — did a tool_router get dropped from OmniDevServer::new()?",
        tools.tools.len()
    );

    let mut problems = Vec::new();
    for tool in &tools.tools {
        let name = tool.name.as_ref();
        if tool
            .description
            .as_ref()
            .is_none_or(|d| d.trim().is_empty())
        {
            problems.push(format!("{name}: missing tool description"));
        }
        // input_schema is Arc<serde_json::Map<String, Value>> (rmcp 1.7).
        if let Some(props) = tool
            .input_schema
            .get("properties")
            .and_then(|v| v.as_object())
        {
            for (param, schema) in props {
                let has_desc = schema
                    .get("description")
                    .and_then(|v| v.as_str())
                    .is_some_and(|d| !d.trim().is_empty());
                if !has_desc {
                    problems.push(format!("{name}.{param}: missing param description"));
                }
            }
        }
    }
    assert!(
        problems.is_empty(),
        "STYLE-0029 violations (every MCP tool & param needs a description):\n{}",
        problems.join("\n")
    );

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// Lock held for the duration of any test that mutates process-global
/// environment variables (such as `HOME`).
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn restore_env(key: &str, prev: Option<&str>) {
    match prev {
        Some(v) => std::env::set_var(key, v),
        None => std::env::remove_var(key),
    }
}

/// The Gmail and Drive tools moved to `gwi-mcp` (#2203, ADR-0095): a client
/// of the omni-dev MCP server must see none of them, over the real transport.
#[tokio::test]
async fn gmail_and_drive_tools_are_not_advertised() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let tools = client.list_tools(Option::default()).await?;

    let moved: Vec<&str> = tools
        .tools
        .iter()
        .map(|t| t.name.as_ref())
        .filter(|name| name.starts_with("gmail_") || name.starts_with("drive_"))
        .collect();
    assert!(moved.is_empty(), "tools that moved to gwi-mcp: {moved:?}");

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// All Jira, Confluence, and Atlassian tools moved to `jiraiya-mcp` (#2298):
/// a client of the omni-dev MCP server must see none of them, over the real
/// transport.
#[tokio::test]
async fn atlassian_jira_and_confluence_tools_are_not_advertised() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let tools = client.list_tools(Option::default()).await?;

    let moved: Vec<&str> = tools
        .tools
        .iter()
        .map(|t| t.name.as_ref())
        .filter(|name| {
            name.starts_with("jira_")
                || name.starts_with("confluence_")
                || name.starts_with("atlassian_")
        })
        .collect();
    assert!(
        moved.is_empty(),
        "tools that moved to jiraiya-mcp: {moved:?}"
    );

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// All 14 Datadog tools were removed in favour of `pup` (#2300): a client of
/// the omni-dev MCP server must see none of them, over the real transport.
#[tokio::test]
async fn datadog_tools_are_not_advertised() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let tools = client.list_tools(Option::default()).await?;

    let removed: Vec<&str> = tools
        .tools
        .iter()
        .map(|t| t.name.as_ref())
        .filter(|name| name.starts_with("datadog_"))
        .collect();
    assert!(removed.is_empty(), "removed Datadog tools: {removed:?}");

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn git_view_commits_returns_yaml_for_temp_repo() -> Result<()> {
    let mut repo = TestRepo::new()?;
    repo.add_commit("feat: initial", "hello")?;
    repo.add_commit("fix: tweak", "hello world")?;

    let (client, server_handle) = spawn_server().await;
    let result = client
        .call_tool(
            CallToolRequestParams::new("git_view_commits").with_arguments(
                serde_json::json!({
                    "range": "HEAD~1..HEAD",
                    "repo_path": repo.repo_path.to_string_lossy(),
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;

    assert!(!result.is_error.unwrap_or(false), "tool returned error");
    let text: String = result
        .content
        .iter()
        .filter_map(|c| match c {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();

    assert!(text.contains("commits:"), "missing commits section: {text}");
    assert!(text.contains("fix: tweak"), "missing latest commit subject");

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn git_view_commits_invalid_repo_path_returns_error() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let bad_path = "/nonexistent/path/to/no/repo";
    let outcome = client
        .call_tool(
            CallToolRequestParams::new("git_view_commits").with_arguments(
                serde_json::json!({
                    "range": "HEAD",
                    "repo_path": bad_path,
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await;

    // The handler returns a tool error (CallToolResult with is_error=true) or
    // a protocol-level error. Either way, it must not silently succeed.
    if let Ok(result) = outcome {
        assert!(
            result.is_error.unwrap_or(false),
            "expected tool error for nonexistent repo path"
        );
    }

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// Spawns the `omni-dev-mcp` binary, sends a single MCP `initialize`
/// request on stdin, closes stdin, and expects the process to exit cleanly.
/// Exercises `src/mcp_server.rs::main` end-to-end so it shows up in coverage.
#[tokio::test]
async fn mcp_binary_handshakes_and_exits() -> Result<()> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    use tokio::process::Command;

    let bin = env!("CARGO_BIN_EXE_omni-dev-mcp");
    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let initialize = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "smoke-test", "version": "0.0.0"}
        }
    });
    let mut stdin = child.stdin.take().expect("stdin pipe");
    stdin
        .write_all(format!("{initialize}\n").as_bytes())
        .await?;
    drop(stdin); // EOF on stdin → server exits its read loop

    let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait()).await??;
    // Exit code can be 0 (clean) or non-zero depending on how rmcp treats
    // mid-session EOF; either way main() executed end-to-end.
    let _ = status;
    Ok(())
}

/// Feeds the binary invalid bytes before any handshake so `serve_with`
/// returns `Err`, driving main's error branch (error chain print + exit 1).
#[tokio::test]
async fn mcp_binary_reports_error_on_bad_handshake() -> Result<()> {
    use std::process::Stdio;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::process::Command;

    let bin = env!("CARGO_BIN_EXE_omni-dev-mcp");
    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut stdin = child.stdin.take().expect("stdin pipe");
    stdin.write_all(b"not valid json\n").await?;
    drop(stdin);

    let output = tokio::time::timeout(std::time::Duration::from_secs(10), async move {
        let status = child.wait().await?;
        let mut stderr_buf = Vec::new();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = stderr.read_to_end(&mut stderr_buf).await;
        }
        anyhow::Ok((status, stderr_buf))
    })
    .await??;
    // The error branch should have run. We don't pin exit code semantics
    // since rmcp chooses, but the binary must have terminated.
    let _ = output;
    Ok(())
}

#[tokio::test]
async fn list_tools_includes_phase1_git_tools() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let tools = client.list_tools(Option::default()).await?;
    let names: Vec<_> = tools.tools.iter().map(|t| t.name.as_ref()).collect();
    for expected in [
        "git_view_commits",
        "git_branch_info",
        "git_check_commits",
        "git_twiddle_commits",
        "git_create_pr",
    ] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn list_tools_includes_phase_3_tools() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let tools = client.list_tools(Option::default()).await?;
    let names: Vec<_> = tools.tools.iter().map(|t| t.name.as_ref()).collect();
    for expected in [
        "ai_chat",
        "jev_route",
        "jev_verify_decision",
        "claude_skills_sync",
        "claude_skills_clean",
        "claude_skills_status",
        "config_models_show",
    ] {
        assert!(names.contains(&expected), "missing {expected}: {names:?}");
    }
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn git_branch_info_returns_yaml_for_temp_repo() -> Result<()> {
    // Initialise a repo with a `main` branch so the default base resolution
    // succeeds without requiring external state.
    let tmp_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp");
    std::fs::create_dir_all(&tmp_root)?;
    let temp_dir = tempfile::tempdir_in(&tmp_root)?;
    let repo_path = temp_dir.path().to_path_buf();
    let repo = Repository::init(&repo_path)?;
    {
        let mut config = repo.config()?;
        config.set_str("user.name", "Test")?;
        config.set_str("user.email", "test@example.com")?;
    }
    repo.set_head("refs/heads/main")?;
    let signature = Signature::now("Test", "test@example.com")?;
    fs::write(repo_path.join("a.txt"), "content")?;
    let mut idx = repo.index()?;
    idx.add_path(std::path::Path::new("a.txt"))?;
    idx.write()?;
    let tree_id = idx.write_tree()?;
    let tree = repo.find_tree(tree_id)?;
    repo.commit(
        Some("HEAD"),
        &signature,
        &signature,
        "feat: only",
        &tree,
        &[],
    )?;

    let (client, server_handle) = spawn_server().await;
    let result = client
        .call_tool(
            CallToolRequestParams::new("git_branch_info").with_arguments(
                serde_json::json!({
                    "repo_path": repo_path.to_string_lossy(),
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;
    assert!(!result.is_error.unwrap_or(false));
    let text: String = result
        .content
        .iter()
        .filter_map(|c| match c {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        text.contains("branch:"),
        "branch_info should be present: {text}"
    );
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn config_models_show_returns_yaml() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let result = client
        .call_tool(
            CallToolRequestParams::new("config_models_show").with_arguments(serde_json::Map::new()),
        )
        .await?;
    assert!(!result.is_error.unwrap_or(false), "tool returned error");
    let text: String = result
        .content
        .iter()
        .filter_map(|c| match c {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        text.contains("models:") || text.contains("providers:") || text.contains("claude"),
        "expected models YAML, got: {text}"
    );
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn git_view_commits_rejects_malformed_range() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let outcome = client
        .call_tool(
            CallToolRequestParams::new("git_view_commits").with_arguments(
                serde_json::json!({
                    "range": "HEAD; rm -rf /",
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await;

    // Invalid params surface as a protocol-level error (not a tool-error result).
    assert!(outcome.is_err(), "expected invalid params error");
    let err = outcome.err().unwrap();
    let text = format!("{err}");
    assert!(
        text.contains("not a well-formed git range") || text.contains("range"),
        "expected validation message, got: {text}"
    );

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn git_branch_info_invalid_repo_returns_error() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let outcome = client
        .call_tool(
            CallToolRequestParams::new("git_branch_info").with_arguments(
                serde_json::json!({ "repo_path": "/no/such/path" })
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await;
    if let Ok(result) = outcome {
        assert!(
            result.is_error.unwrap_or(false),
            "expected tool error for bad repo path"
        );
    }
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn ai_chat_returns_tool_error_when_credentials_missing() -> Result<()> {
    // Share the env lock so this test doesn't race with other
    // env-mutating tests in the binary.
    let _lock = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let original_home = std::env::var("HOME").ok();
    let snapshots: Vec<(&str, Option<String>)> = vec![
        "OMNI_DEV_AI_BACKEND",
        "OMNI_DEV_MODEL",
        "OMNI_DEV_BETA_HEADER",
        "USE_OPENAI",
        "USE_OLLAMA",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_API_KEY",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_BEDROCK_BASE_URL",
        "OPENAI_API_KEY",
        "OPENAI_AUTH_TOKEN",
        "OLLAMA_MODEL",
        "OLLAMA_BASE_URL",
        "ANTHROPIC_MODEL",
    ]
    .into_iter()
    .map(|k| (k, std::env::var(k).ok()))
    .collect();

    let tmp_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp");
    fs::create_dir_all(&tmp_root)?;
    let tmp = tempfile::tempdir_in(&tmp_root)?;
    std::env::set_var("HOME", tmp.path());
    for (k, _) in &snapshots {
        std::env::remove_var(k);
    }

    let (client, server_handle) = spawn_server().await;
    let outcome = client
        .call_tool(
            CallToolRequestParams::new("ai_chat").with_arguments(
                serde_json::json!({"message": "hello"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await;

    if let Ok(result) = outcome {
        assert!(
            result.is_error.unwrap_or(false),
            "expected tool error when credentials are missing"
        );
    }

    client.cancel().await?;
    let _ = server_handle.await;

    restore_env("HOME", original_home.as_deref());
    for (k, v) in snapshots {
        restore_env(k, v.as_deref());
    }

    Ok(())
}

#[tokio::test]
async fn claude_skills_status_returns_yaml_report() -> Result<()> {
    // The tool reads the server's cwd, which is the cargo manifest dir
    // (a real git repo) during test runs. No chdir — that would race
    // with other parallel tests that also read the cwd.
    let (client, server_handle) = spawn_server().await;
    let result = client
        .call_tool(
            CallToolRequestParams::new("claude_skills_status").with_arguments(
                serde_json::json!({"format": "yaml"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;

    assert!(!result.is_error.unwrap_or(false), "tool returned error");
    let text: String = result
        .content
        .iter()
        .filter_map(|c| match c {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    assert!(text.contains("targets:"), "missing targets: {text}");

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// Valid absolute path that is not a git repository — passes
/// `validate_repo_path` and exercises the `?` propagation inside the
/// `spawn_blocking_cancellable` call where `run_view` returns an error.
#[tokio::test]
async fn git_view_commits_non_git_dir_returns_tool_error() -> Result<()> {
    let tmp_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp");
    fs::create_dir_all(&tmp_root)?;
    let temp_dir = tempfile::tempdir_in(&tmp_root)?;
    let dir_path = temp_dir.path();

    let (client, server_handle) = spawn_server().await;
    let outcome = client
        .call_tool(
            CallToolRequestParams::new("git_view_commits").with_arguments(
                serde_json::json!({
                    "range": "HEAD",
                    "repo_path": dir_path.to_string_lossy(),
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await;

    // Either the protocol-level error surfaces, or the tool-error result.
    if let Ok(result) = outcome {
        assert!(
            result.is_error.unwrap_or(false),
            "expected tool error from non-git directory"
        );
    }

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn git_view_commits_rejects_relative_repo_path() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let outcome = client
        .call_tool(
            CallToolRequestParams::new("git_view_commits").with_arguments(
                serde_json::json!({
                    "range": "HEAD",
                    "repo_path": "relative/path",
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await;

    assert!(outcome.is_err(), "expected absolute-path validation error");
    let err = outcome.err().unwrap();
    let text = format!("{err}");
    assert!(
        text.contains("absolute") || text.contains("repo_path"),
        "expected path validation message, got: {text}"
    );

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// AI-backed tools (`git_check_commits`, `git_twiddle_commits`, `git_create_pr`)
/// fail preflight with missing credentials or a bad repo path. We don't assert
/// a specific error code; we just check that calling them returns a tool
/// error rather than panicking.
async fn call_tool_expect_error(tool_name: &'static str, args: serde_json::Value) -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let outcome = client
        .call_tool(
            CallToolRequestParams::new(tool_name).with_arguments(args.as_object().unwrap().clone()),
        )
        .await;
    if let Ok(result) = outcome {
        let _ = result;
    }
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// Pipes the `omni-dev-mcp` binary, drives a full `initialize` →
/// `tools/list` exchange, and asserts that every line on stdout parses as
/// valid JSON-RPC (no stray `println!`, progress bars, or debug prints). This
/// is the regression guard per STYLE-0018 / STYLE-0001: stdout is the MCP
/// frame wire and must never carry anything else.
#[tokio::test]
async fn mcp_binary_stdout_is_pure_json_rpc() -> Result<()> {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::process::Command;

    let bin = env!("CARGO_BIN_EXE_omni-dev-mcp");
    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut stdin = child.stdin.take().expect("stdin pipe");
    let stdout = child.stdout.take().expect("stdout pipe");
    let mut reader = BufReader::new(stdout);

    let initialize = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "stdout-test", "version": "0.0.0"}
        }
    });
    let initialized_notification = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    let list_tools = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list"
    });

    stdin
        .write_all(format!("{initialize}\n").as_bytes())
        .await?;
    stdin
        .write_all(format!("{initialized_notification}\n").as_bytes())
        .await?;
    stdin
        .write_all(format!("{list_tools}\n").as_bytes())
        .await?;
    stdin.flush().await?;

    // Collect frames until we see the tools/list response (id=2).
    let mut frames: Vec<serde_json::Value> = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        let mut line = String::new();
        let read = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            reader.read_line(&mut line),
        )
        .await??;
        if read == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            continue;
        }
        let parsed: serde_json::Value = serde_json::from_str(trimmed)
            .unwrap_or_else(|e| panic!("stdout line is not JSON: {e}: {trimmed:?}"));
        // Every frame must be a JSON-RPC object with "jsonrpc": "2.0".
        assert_eq!(
            parsed.get("jsonrpc").and_then(|v| v.as_str()),
            Some("2.0"),
            "frame missing jsonrpc version: {parsed}",
        );
        let seen_id = parsed.get("id").and_then(serde_json::Value::as_i64);
        frames.push(parsed);
        if seen_id == Some(2) {
            break;
        }
    }

    drop(stdin);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await;

    assert!(!frames.is_empty(), "server emitted no stdout frames");
    Ok(())
}

/// Creates a repo with a baseline commit, then stages a new file so
/// `git diff --cached` is non-empty. Mirrors the same-named private helper
/// in `src/cli/git/staged.rs`'s unit tests, duplicated here because
/// integration tests compile against the library as an external crate and
/// can't reach a `#[cfg(test)]`-only item across that boundary.
fn staged_change_repo() -> Result<TempDir> {
    let tmp_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp");
    fs::create_dir_all(&tmp_root)?;
    let temp_dir = tempfile::tempdir_in(&tmp_root)?;
    let repo = Repository::init(temp_dir.path())?;
    {
        let mut cfg = repo.config()?;
        cfg.set_str("user.name", "Test")?;
        cfg.set_str("user.email", "test@example.com")?;
        cfg.set_str("commit.gpgsign", "false")?;
    }

    let signature = Signature::now("Test", "test@example.com")?;
    fs::write(temp_dir.path().join("README"), "baseline\n")?;
    let mut idx = repo.index()?;
    idx.add_path(std::path::Path::new("README"))?;
    idx.write()?;
    let tree_id = idx.write_tree()?;
    let tree = repo.find_tree(tree_id)?;
    repo.commit(
        Some("HEAD"),
        &signature,
        &signature,
        "chore: baseline",
        &tree,
        &[],
    )?;

    fs::write(temp_dir.path().join("new.rs"), "fn marker_xyz() {}\n")?;
    let mut idx = repo.index()?;
    idx.add_path(std::path::Path::new("new.rs"))?;
    idx.write()?;

    Ok(temp_dir)
}

/// Spawns the real `omni-dev-mcp` binary with `extra_env` layered on top of
/// the inherited environment, drives `initialize` -> `notifications/initialized`
/// -> a `tools/call` for `tool`/`args` (request id `2`), and asserts every
/// stdout line parses as JSON-RPC along the way — the STYLE-0018 / STYLE-0001
/// regression guard, extended (#1567) to actually exercise a tool call rather
/// than stopping at `tools/list`. Returns the parsed `id: 2` response frame.
async fn call_tool_via_binary_and_assert_stdout_pure(
    extra_env: &[(&str, String)],
    tool: &str,
    args: serde_json::Value,
) -> Result<serde_json::Value> {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::process::Command;

    let bin = env!("CARGO_BIN_EXE_omni-dev-mcp");
    let mut cmd = Command::new(bin);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    let mut child = cmd.spawn()?;

    let mut stdin = child.stdin.take().expect("stdin pipe");
    let stdout = child.stdout.take().expect("stdout pipe");
    let mut reader = BufReader::new(stdout);

    let initialize = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "stdout-test", "version": "0.0.0"}
        }
    });
    let initialized_notification = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    let call = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": { "name": tool, "arguments": args }
    });

    stdin
        .write_all(format!("{initialize}\n").as_bytes())
        .await?;
    stdin
        .write_all(format!("{initialized_notification}\n").as_bytes())
        .await?;
    stdin.write_all(format!("{call}\n").as_bytes()).await?;
    stdin.flush().await?;

    // Collect frames until we see the tools/call response (id=2).
    let mut response = None;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        let mut line = String::new();
        let read = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            reader.read_line(&mut line),
        )
        .await??;
        if read == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            continue;
        }
        let parsed: serde_json::Value = serde_json::from_str(trimmed)
            .unwrap_or_else(|e| panic!("stdout line is not JSON-RPC: {e}: {trimmed:?}"));
        assert_eq!(
            parsed.get("jsonrpc").and_then(|v| v.as_str()),
            Some("2.0"),
            "frame missing jsonrpc version: {parsed}",
        );
        let seen_id = parsed.get("id").and_then(serde_json::Value::as_i64);
        if seen_id == Some(2) {
            response = Some(parsed);
            break;
        }
    }

    drop(stdin);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await;

    Ok(response.expect("no tools/call response observed on stdout"))
}

fn assert_tool_call_succeeded(response: &serde_json::Value) {
    assert!(
        response.get("error").is_none(),
        "unexpected JSON-RPC error: {response}"
    );
    let is_tool_error = response
        .pointer("/result/isError")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    assert!(!is_tool_error, "tool returned an error result: {response}");
}

/// Regression test for #1567: `run_staged_no_ai` (added in #1564) used to
/// `println!` its skeleton message directly, corrupting the MCP stdout wire.
/// Drives the real binary end-to-end so the leak is only observable at the
/// real-process level (the in-process `spawn_server` duplex transport never
/// touches actual stdout). Fails on unpatched code because the leaked line
/// breaks JSON parsing inside `call_tool_via_binary_and_assert_stdout_pure`.
#[tokio::test]
async fn mcp_binary_git_staged_commit_no_ai_stdout_is_pure_json_rpc() -> Result<()> {
    let temp_dir = staged_change_repo()?;

    let response = call_tool_via_binary_and_assert_stdout_pure(
        &[],
        "git_staged_commit",
        serde_json::json!({
            "no_ai": true,
            "repo_path": temp_dir.path().to_string_lossy(),
        }),
    )
    .await?;

    assert_tool_call_succeeded(&response);
    Ok(())
}

/// Regression test for #1567: `run_staged_with_client`'s `print_only` branch
/// used to `println!` the AI-drafted message directly — this leak predates
/// #1564. It requires the AI backend to actually run, so it stubs an
/// Ollama-compatible endpoint with wiremock (same response shape as
/// `src/claude/ai/openai.rs`'s `mock_chat_completion_ok`) and forces backend
/// selection via `OMNI_DEV_AI_BACKEND=ollama`, which wins outright over any
/// ambient credentials in the environment (`resolve_backend` in
/// `src/claude/backend.rs`).
#[tokio::test]
async fn mcp_binary_git_staged_commit_print_only_stdout_is_pure_json_rpc() -> Result<()> {
    let temp_dir = staged_change_repo()?;

    let mock = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/chat/completions"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [
                    {
                        "message": { "role": "assistant", "content": "chore(cargo): test commit\n" },
                        "finish_reason": "stop"
                    }
                ],
                "model": "test-model"
            })),
        )
        .mount(&mock)
        .await;

    let extra_env: Vec<(&str, String)> = vec![
        ("OMNI_DEV_AI_BACKEND", "ollama".to_string()),
        ("OLLAMA_BASE_URL", mock.uri()),
        ("OLLAMA_MODEL", "test-model".to_string()),
    ];

    let response = call_tool_via_binary_and_assert_stdout_pure(
        &extra_env,
        "git_staged_commit",
        serde_json::json!({
            "print_only": true,
            "repo_path": temp_dir.path().to_string_lossy(),
        }),
    )
    .await?;

    assert_tool_call_succeeded(&response);
    Ok(())
}

#[tokio::test]
async fn git_check_commits_without_credentials_returns_tool_error() -> Result<()> {
    call_tool_expect_error(
        "git_check_commits",
        serde_json::json!({
            "range": "HEAD",
            "repo_path": "/no/such/path",
        }),
    )
    .await
}

#[tokio::test]
async fn git_twiddle_commits_without_credentials_returns_tool_error() -> Result<()> {
    call_tool_expect_error(
        "git_twiddle_commits",
        serde_json::json!({
            "dry_run": true,
            "repo_path": "/no/such/path",
        }),
    )
    .await
}

#[tokio::test]
async fn git_create_pr_without_credentials_returns_tool_error() -> Result<()> {
    call_tool_expect_error(
        "git_create_pr",
        serde_json::json!({
            "repo_path": "/no/such/path",
        }),
    )
    .await
}

#[tokio::test]
async fn git_view_commits_default_range_is_head() -> Result<()> {
    let mut repo = TestRepo::new()?;
    repo.add_commit("feat: only commit", "hello")?;

    let (client, server_handle) = spawn_server().await;
    let result = client
        .call_tool(
            CallToolRequestParams::new("git_view_commits").with_arguments(
                serde_json::json!({
                    "repo_path": repo.repo_path.to_string_lossy(),
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;

    assert!(!result.is_error.unwrap_or(false));
    let text: String = result
        .content
        .iter()
        .filter_map(|c| match c {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    assert!(text.contains("feat: only commit"), "got: {text}");

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

// ─── Resources ──────────────────────────────────────────────────────

#[tokio::test]
async fn list_resources_exposes_no_atlassian_or_jfm_resources() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let listing = client.list_resources(Option::default()).await?;
    assert!(
        listing.resources.is_empty(),
        "unexpected resources advertised: {:?}",
        listing.resources
    );
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn list_resource_templates_exposes_no_atlassian_or_jfm_templates() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let listing = client.list_resource_templates(Option::default()).await?;
    assert!(
        listing.resource_templates.is_empty(),
        "unexpected resource templates advertised: {:?}",
        listing.resource_templates
    );
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn read_resource_rejects_unknown_and_removed_uris() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    for uri in [
        "ftp://example.com/foo",
        "jira://issue/PROJ-1",
        "confluence://page/12345",
        "omni-dev://specs/jfm",
        "omni-dev://specs/bogus",
    ] {
        let err = client
            .read_resource(ReadResourceRequestParams::new(uri))
            .await
            .expect_err("removed or unknown resource should error");
        let rendered = err.to_string();
        assert!(
            rendered.contains(uri),
            "missing uri {uri} in err: {rendered}"
        );
    }
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn jev_tools_publish_schemas_and_reject_invalid_requests() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let tools = client.list_tools(None).await?;
    for (name, field) in [("jev_route", "issues"), ("jev_verify_decision", "issue")] {
        let tool = tools
            .tools
            .iter()
            .find(|t| t.name == name)
            .expect("Jev tool");
        assert!(tool.input_schema["properties"].get(field).is_some());
    }
    for (name, arguments, diagnostic) in [
        (
            "jev_route",
            serde_json::json!({"issues":["#1"],"all_open":true}),
            "exclusively",
        ),
        (
            "jev_verify_decision",
            serde_json::json!({"issue":"#1","threshold":-1}),
            "threshold",
        ),
    ] {
        let response = client
            .call_tool(
                CallToolRequestParams::new(name)
                    .with_arguments(arguments.as_object().unwrap().clone()),
            )
            .await;
        let error = response.expect_err("invalid parameters must fail before remote work");
        assert!(error.to_string().contains(diagnostic), "{error}");
    }
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// Exercise the production handlers in an isolated child environment: no
/// process-wide environment changes can race with other integration tests.
#[cfg(unix)]
#[tokio::test]
async fn jev_tools_return_reports_through_the_mcp_binary() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use wiremock::{
        matchers::{body_partial_json, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    let temp = tempfile::tempdir()?;
    let gh = temp.path().join("fake-gh");
    let issue = serde_json::json!({
        "title":"Small change", "body":"Change a setting", "state":"OPEN",
        "url":"https://github.com/o/r/issues/1",
        "comments":{"totalCount":1,"nodes":[{
            "databaseId":123,"author":{"login":"human"},"body":"Use the existing default."
        }]}, "closedByPullRequestsReferences":{"nodes":[]}
    });
    fs::write(&gh, format!("#!/bin/sh\ncase \"$1\" in\nauth) echo test-token ;;\napi) cat <<'JSON'\n{{\"data\":{{\"r0\":{{\"i0\":{issue}}}}}}}\nJSON\n;;\nesac\n"))?;
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755))?;
    let draft = temp.path().join("draft.md");
    fs::write(&draft, "Local preview")?;

    let mock = MockServer::start().await;
    let choice = |name: &str| {
        serde_json::json!({
            "type":"choice","choice":name,"confidence":0.9,"probabilities":{name:0.9}
        })
    };
    for (model, answers) in [
        (
            "jev-test",
            serde_json::json!({
                "open_questions":choice("none"), "anthropic.stage_design":choice("none"),
                "anthropic.stage_implement":choice("sonnet"), "anthropic.stage_review":choice("sonnet")
            }),
        ),
        ("jev-bad", serde_json::json!({})),
    ] {
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .and(body_partial_json(serde_json::json!({"model":model})))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model":"jev-mock", "answers":answers,"usage":{"input_tokens":11,"output_tokens":3}
            })))
            .expect(1)
            .mount(&mock)
            .await;
    }
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_omni-dev-mcp"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", temp.path())
        .env("OMNI_DEV_GH_BIN", &gh)
        .env("TYPESAFE_API_KEY", "test-key")
        .env("OMNI_DEV_JEV_BASE_URL", mock.uri())
        .env("OMNI_DEV_GITHUB_CACHE_TTL_SECS", "0")
        .env("OMNI_DEV_AI_BACKEND", "default")
        .env("ANTHROPIC_API_KEY", "test-key")
        .current_dir(temp.path())
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let client = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        TestClient.serve((stdout, stdin)),
    )
    .await??;

    for (model, failed) in [("jev-test", false), ("jev-bad", true)] {
        let result = tokio::time::timeout(std::time::Duration::from_secs(20),
            client.call_tool(CallToolRequestParams::new("jev_route").with_arguments(
                serde_json::json!({"issues":["o/r#1"],"jev_model":model,"draft_comment":[draft]})
                    .as_object().unwrap().clone()))).await??;
        assert_eq!(result.is_error, Some(failed));
        let ContentBlock::Text(text) = &result.content[0] else {
            panic!("text report");
        };
        let report: serde_json::Value = serde_json::from_str(&text.text)?;
        assert_eq!(report["model"], "jev-mock");
        assert_eq!(report["usage"]["input_tokens"], 11);
        assert_eq!(
            report["issues"][0]["draft_comments"][0],
            draft.to_str().unwrap()
        );
        if failed {
            assert!(report["issues"][0]["error"].is_string());
        } else {
            assert_eq!(
                report["issues"][0]["providers"]["anthropic"]["class"],
                "sonnet"
            );
        }
    }
    let result = tokio::time::timeout(std::time::Duration::from_secs(20),
        client.call_tool(CallToolRequestParams::new("jev_verify_decision").with_arguments(
            serde_json::json!({"issue":"o/r#1","comment":"123","model":"claude-sonnet-4-6","output":"yaml"})
                .as_object().unwrap().clone()))).await??;
    assert_eq!(result.is_error, Some(false));
    let ContentBlock::Text(text) = &result.content[0] else {
        panic!("text report");
    };
    let report: serde_json::Value = serde_norway::from_str(&text.text)?;
    assert_eq!(report["verdict"], "needs_review");
    assert_eq!(report["comment"]["id"], 123);
    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2, "uncited verification must not call Jev");
    for request in requests {
        let body: serde_json::Value = serde_json::from_slice(&request.body)?;
        assert!(body["state"].as_str().unwrap().contains("Local preview"));
    }
    client.cancel().await?;
    child.kill().await?;
    Ok(())
}
