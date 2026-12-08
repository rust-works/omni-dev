# MCP Server Reference

omni-dev ships an optional **Model Context Protocol** server, `omni-dev-mcp`,
that lets AI assistants (Claude Desktop, Claude Code, Cursor, the MCP
Inspector, custom agents) call omni-dev over stdio instead of shelling out to
the CLI. Tools and resources mirror the CLI surface so anything you can do
with `omni-dev` you can also do over MCP.

The server is delivered as a **second binary** alongside the regular
`omni-dev` CLI. See [ADR-0021](adrs/adr-0021.md) for the architectural
rationale. The default `cargo install omni-dev` build is unchanged — no MCP
dependencies are linked unless the `mcp` Cargo feature is enabled.

## Install

```bash
cargo install omni-dev --features mcp
```

This produces both `omni-dev` (the CLI) and `omni-dev-mcp` (the MCP server).

## Setup

### Claude Desktop

Edit `~/Library/Application Support/Claude/claude_desktop_config.json` on
macOS (or `%APPDATA%\Claude\claude_desktop_config.json` on Windows):

```json
{
  "mcpServers": {
    "omni-dev": {
      "command": "omni-dev-mcp"
    }
  }
}
```

### Claude Code

Per-project — create `.mcp.json` at the repo root:

```json
{
  "mcpServers": {
    "omni-dev": {
      "command": "omni-dev-mcp"
    }
  }
}
```

Or register globally with the Claude Code CLI:

```bash
claude mcp add omni-dev omni-dev-mcp
```

### Smoke-test with the MCP Inspector

```bash
npx @modelcontextprotocol/inspector omni-dev-mcp
```

The Inspector opens a browser UI where you can list tools and resources, call
any tool interactively, and fetch resources against the working directory.

## Configuration (`settings.json`)

Server defaults can be set once in the `mcp` section of
`~/.omni-dev/settings.json` rather than through per-invocation env vars or the
MCP client's `env` block. All three fields are optional, and an absent `mcp`
block preserves the default behaviour byte-for-byte:

```json
{
  "mcp": {
    "default_model": "claude-sonnet-4-6",
    "log_level": "info",
    "max_response_bytes": 102400
  }
}
```

| Field | Effect | Precedence / fallback |
|-------|--------|-----------------------|
| `default_model` | Model used by `ai_chat` when its own `model` parameter is omitted. | The tool's `model` parameter wins when supplied; otherwise this value; otherwise the model registry default. |
| `log_level` | Tracing filter directive for the server (e.g. `info`, `omni_dev::mcp=debug`). | `RUST_LOG` wins when set; otherwise this value; otherwise `warn`. |
| `max_response_bytes` | Byte cap applied to a tool response before truncation (see [Response size cap](#response-size-cap)). `0` disables truncation. | This value; otherwise 100 KB. |

The block is loaded once at process start for `log_level`, and per call for
`default_model` and `max_response_bytes` — so credential-style changes take
effect without restarting the server, but a new `log_level` needs a restart
(the tracing subscriber is installed once).

Because the file can carry credentials in its `env` map, place it inside a
`0700` `~/.omni-dev/` (the `auth login` flows already harden it to `0600`).

It can also be combined with an MCP client `env` block — e.g. setting
`RUST_LOG` in Claude Desktop's config still overrides `settings.mcp.log_level`.

```json
{
  "mcpServers": {
    "omni-dev": {
      "command": "omni-dev-mcp",
      "env": { "RUST_LOG": "debug" }
    }
  }
}
```

## Tool catalog

All tools serialise responses as YAML to match the CLI's `-o yaml` output.
Read tools accept an optional `output_file` parameter, and write tools accept
a `*_path` alternative to their inline body (see [Cross-cutting
parameters](#cross-cutting-parameters)). Destructive tools require an
explicit `confirm: true`.

Every tool's `description` and parameter doc comments follow the checklist in
[STYLE-0029](STYLE_GUIDE.md#style-0029-mcp-tool--parameter-description-checklist):
a one-line summary, concrete example values, allowed enum values, the expected
wire format, directional semantics where order matters, and a `Mirrors
\`omni-dev <subcommand>\`` cross-reference. Each equivalent CLI subcommand
carries the reverse reference (`mirrors the \`<tool>\` MCP tool`) in its
`--help`, so the two surfaces stay discoverable from each other.

### Git (6 tools)

| Tool | Purpose | CLI equivalent |
|------|---------|----------------|
| `git_branch_info` | Branch + remote + PR information | `omni-dev git branch info` |
| `git_check_commits` | Validate commit messages against guidelines | `omni-dev git commit message check` |
| `git_view_commits` | YAML commit analysis for a range | `omni-dev git commit message view` |
| `git_twiddle_commits` | AI-powered commit message improvement | `omni-dev git commit message twiddle` |
| `git_amend_commits` | Apply commit-message amendments deterministically from inline YAML (the apply counterpart to `git_twiddle_commits`) | `omni-dev git commit message amend` |
| `git_create_pr` | AI-drafted PR title + body, optionally pushed | `omni-dev git branch create pr` |

### Atlassian (moved to jiraiya)

All Jira, Confluence, and Atlassian MCP tools (`jira_*`, `confluence_*`,
`atlassian_*`) and resources (`jira://`, `confluence://`, `omni-dev://specs/jfm`)
are no longer served by `omni-dev-mcp`. They moved to `jiraiya-mcp`, the MCP
server of [rust-works/jiraiya](https://github.com/rust-works/jiraiya). Install
jiraiya (`cargo install jiraiya --features mcp`), run
`omni-dev atlassian migrate secrets` to copy your connection settings from
`~/.omni-dev/settings.json` to `~/.jiraiya/settings.json`, and add
`jiraiya-mcp` to your MCP client as its own server. See jiraiya's
[migrating from omni-dev guide](https://github.com/rust-works/jiraiya/blob/main/docs/migrating-from-omni-dev.md).

### Datadog (14 tools)

Read-only access to Datadog v1/v2 endpoints. Authentication uses
`DATADOG_API_KEY` + `DATADOG_APP_KEY` + `DATADOG_SITE` (or values stored via
`omni-dev datadog auth login`).

| Tool | Purpose |
|------|---------|
| `datadog_auth_status` | Credential-presence flags only |
| `datadog_metrics_query` | Point-in-time timeseries query (`/api/v1/query`) |
| `datadog_metrics_catalog_list` | List available metric names (`/api/v1/metrics`) |
| `datadog_monitor_list` | Filter monitors by name/tag/limit |
| `datadog_monitor_get` | Fetch a single monitor by id |
| `datadog_monitor_search` | Faceted monitor search |
| `datadog_dashboard_list` | List dashboards |
| `datadog_dashboard_get` | Fetch a single dashboard (widgets preserved as raw JSON) |
| `datadog_logs_search` | Logs search (`POST /api/v2/logs/events/search`); auto-paginates (default `limit=100`; `0` = all up to 10 000) |
| `datadog_events_list` | Events feed; auto-paginates (default `limit=100`; `0` = all up to 10 000) |
| `datadog_slo_list` | List SLOs (auto-paginates, hard cap 10 000) |
| `datadog_slo_get` | Fetch a single SLO by id |
| `datadog_hosts_list` | List active hosts |
| `datadog_downtime_list` | List downtimes; supports `active_only` |

### Gmail and Drive (moved to gwi)

The `gmail_*` and `drive_*` tools are no longer served by `omni-dev-mcp`. They moved to
`gwi-mcp`, the MCP server of [rust-works/gwi](https://github.com/rust-works/gwi); add it to
your MCP client as a second server ([ADR-0095](adrs/adr-0095.md)); `gwi import` copies your
accounts from `~/.omni-dev`.

### AI / Config (5 tools)

| Tool | Purpose |
|------|---------|
| `ai_chat` | One-shot chat with the configured Claude model. Supports `system_prompt` override (CLI doesn't). See [user guide](user-guide.md#ai-chat--conversational-ai) |
| `claude_skills_sync` | Push omni-dev skills into the project's `.claude/skills/` via symlinks. See [user guide](user-guide.md#ai-claude-skills--distribute-skills-across-repositories) |
| `claude_skills_clean` | Remove omni-dev-managed skill symlinks and exclude-block entries |
| `claude_skills_status` | Report which omni-dev skill symlinks are present and current |
| `config_models_show` | List supported AI models and token limits |

### Snowflake (3 tools)

Read-only SQL access, multiplexed through the daemon's authenticate-once
Snowflake sessions — so these tools require a running daemon (`omni-dev daemon
start`). First-time use of an `(account, user)` authenticates via
external-browser SSO **on the daemon host**. **Unix-only** (the daemon uses a
Unix control socket) — these tools are not compiled on Windows, matching the
`omni-dev snowflake` CLI. See [Snowflake service](snowflake-service.md).

| Tool | Purpose | CLI equivalent |
|------|---------|----------------|
| `snowflake_query` | Run SQL and return the result set as YAML | `omni-dev snowflake query` |
| `snowflake_sessions` | List active multiplexed sessions | `omni-dev snowflake sessions` |
| `snowflake_disconnect` | Evict one session by `account` + `user` | `omni-dev snowflake disconnect` |

### Request log (1 tool)

| Tool | Purpose | CLI equivalent |
|------|---------|----------------|
| `log_search` | Search the local invocation + HTTP request log (filters + `oneline`/`json`/`full`; `--follow` has no MCP form) | `omni-dev log` |

### Transcript (3 tools)

Read-only YouTube content fetch. The mutating `sync` subcommand has no MCP form.

| Tool | Purpose | CLI equivalent |
|------|---------|----------------|
| `transcript_youtube_fetch` | Fetch a transcript rendered as `txt` (default) / `srt` / `vtt` / `json` | `omni-dev transcript youtube fetch` |
| `transcript_youtube_info` | Video metadata (title, author, duration, tracks) as YAML | `omni-dev transcript youtube info` |
| `transcript_youtube_list_langs` | List available caption tracks as YAML | `omni-dev transcript youtube list-langs` |

### Browser bridge (1 tool)

Drives one HTTP request through a running, authenticated browser tab (requires a
running bridge and a session token). **Not read-only** — a non-GET method can
mutate remote state. `serve` / `harvest` are not MCP-appropriate. See [browser
bridge](browser-bridge.md).

| Tool | Purpose | CLI equivalent |
|------|---------|----------------|
| `browser_bridge_request` | Send a request through the tab; returns the buffered response envelope as YAML (streaming unsupported) | `omni-dev browser bridge request` |

## Resources

The `jira://`, `confluence://`, and `omni-dev://specs/jfm` resources moved to
`jiraiya-mcp` ([rust-works/jiraiya](https://github.com/rust-works/jiraiya)).
`omni-dev-mcp` currently advertises no resources; `list_resources` and
`list_resource_templates` return empty lists.

## Cross-cutting parameters

### `content_path` on write tools

Where a text body can be supplied inline or via a filesystem path, the path
sibling (`X_path`) lets the assistant avoid emitting a large body byte-for-byte
through its output stream. The inline and path forms are **mutually exclusive**
(supplying both is an error):

| Tool | Inline | Path alternative |
| --- | --- | --- |
| `ai_chat` | `message` | `message_path` |

### Per-call client construction

Datadog tools build a fresh client per invocation, so credential changes (e.g.
`omni-dev datadog auth login`) take effect without restarting the MCP server.

### Response size cap

Tools that can emit large output (git analyses, log searches, Datadog queries, …)
cap their response so a multi-megabyte payload cannot blow out the assistant's
context window. When a response exceeds the cap it is truncated on a UTF-8
boundary, a `\n\n[output truncated]` marker is appended, and a second JSON
payload — `{"truncated": true, "original_bytes": N, "limit_bytes": L}` — is
returned so the caller can react (narrow the range or filter).

The cap defaults to 100 KB and is configurable via
`settings.mcp.max_response_bytes` (see [Configuration](#configuration-settingsjson));
a value of `0` disables truncation entirely.

## Troubleshooting

- **Logs go to stderr.** MCP uses stdin/stdout for protocol framing, so
  tracing output is routed to stderr — tail your client's MCP log pane or
  run the binary in a terminal to see it.
- **Verbose tracing:** `RUST_LOG=debug omni-dev-mcp` turns on debug-level
  logs. Module-scoped filters work too, e.g.
  `RUST_LOG=omni_dev::mcp=trace`. To set a persistent default without exporting
  `RUST_LOG`, use `settings.mcp.log_level` (see
  [Configuration](#configuration-settingsjson)); `RUST_LOG` still wins when set.
- **"Failed to open git repository":** the assistant runs `omni-dev-mcp` with
  its own working directory. Tools that open a git repository use that
  directory unless an explicit `repo_path` parameter overrides it. Confirm the
  assistant launched the server from inside the repo you expected.
- **Tool not found:** confirm the binary was built with `--features mcp`.
  `omni-dev-mcp --help` should print without error if the build succeeded.
- **Datadog tools return auth errors:** run `datadog_auth_status` first to
  confirm credentials are visible to the process. Environment variables exported
  in your shell are not inherited unless the MCP client launched the server from
  that shell.

## See also

- [ADR-0021](adrs/adr-0021.md) — MCP server via second binary
- [User Guide — Atlassian (moved to jiraiya)](user-guide.md#atlassian-moved-to-jiraiya)
- [User Guide — Datadog Integration](user-guide.md#datadog-integration)
