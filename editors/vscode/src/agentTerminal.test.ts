import assert from "node:assert/strict";
import { test } from "node:test";
import {
  agentTerminalIdentity,
  agentTerminalOptions,
  nextNumberedTerminalName,
} from "./agentTerminal";
import { countClaudeTerminals } from "./claudeEmbeddings";

test("agent launch titles use OSC without pinning the VS Code name", () => {
  for (const agent of ["claude", "pi", "antigravity", "zsh"] as const) {
    const options = agentTerminalOptions(agent, "Session 2");
    assert.equal("name" in options, false);
    assert.equal(options.message, "\x1b]0;Session 2\x07");
  }
});

test("initial titles cannot inject extra terminal control sequences", () => {
  assert.equal(
    agentTerminalOptions("pi", "A\x07\x1b\n\r\x9cB").message,
    "\x1b]0;AB\x07",
  );
  assert.equal(
    agentTerminalOptions("antigravity", "Antigravity\x07\x1b 2").message,
    "\x1b]0;Antigravity 2\x07",
  );
});

test("nextNumberedTerminalName uses the base name and reuses freed numbers", () => {
  assert.equal(nextNumberedTerminalName("Antigravity", []), "Antigravity");
  assert.equal(nextNumberedTerminalName("Antigravity", ["Antigravity"]), "Antigravity 2");
  assert.equal(
    nextNumberedTerminalName("Antigravity", ["Antigravity", "Antigravity 3"]),
    "Antigravity 2",
  );
  assert.equal(nextNumberedTerminalName("zsh", ["zsh 2"]), "zsh");
});

test("session counts survive renames without counting pi, Antigravity, or zsh as Claude", () => {
  const names = [
    agentTerminalIdentity("Blah", agentTerminalOptions("claude", "Claude Code")),
    agentTerminalIdentity("Other session", agentTerminalOptions("claude", "Claude Code 2")),
    agentTerminalIdentity("pi - Claude migration - repo", agentTerminalOptions("pi", "pi.dev")),
    agentTerminalIdentity(
      "Antigravity - Claude review",
      agentTerminalOptions("antigravity", "Antigravity"),
    ),
    agentTerminalIdentity("claude-worktree", agentTerminalOptions("zsh", "zsh")),
    agentTerminalIdentity("Claude Code", {}),
    agentTerminalIdentity("zsh", {}),
  ];
  assert.equal(countClaudeTerminals(names), 3);
});

test("agentTerminalIdentity returns stable names for Antigravity and zsh", () => {
  assert.equal(
    agentTerminalIdentity("Renamed", agentTerminalOptions("antigravity", "Antigravity")),
    "Antigravity",
  );
  assert.equal(
    agentTerminalIdentity("~/claude-repo", agentTerminalOptions("zsh", "zsh")),
    "zsh",
  );
});

test("unmanaged terminals retain legacy custom-title detection", () => {
  const identity = agentTerminalIdentity("My agent", { env: { OTHER: "value" } });
  assert.equal(countClaudeTerminals([identity], "My agent"), 1);
});
