import assert from "node:assert/strict";
import { test } from "node:test";
import {
  ANTIGRAVITY_TERMINAL_NAME,
  AntigravityProbes,
  DEFAULT_ANTIGRAVITY_COMMAND,
  antigravityFallbackPaths,
  checkAntigravityLaunch,
  extractCommandTargets,
  formatExecutableForShell,
  loginShellProbeSpec,
  nextAntigravityTerminalName,
  pathExecutableCandidates,
  resolveAntigravityCommand,
} from "./antigravity";

function makeProbes(overrides: Partial<AntigravityProbes> = {}): AntigravityProbes {
  return {
    home: "/Users/me",
    findInPath: async () => undefined,
    findInFallbackPaths: async () => undefined,
    isExecutableFile: async () => false,
    canRunInLoginShell: async () => false,
    ...overrides,
  };
}

test("resolveAntigravityCommand defaults blank/unset values to `agy`", () => {
  assert.equal(resolveAntigravityCommand(undefined), DEFAULT_ANTIGRAVITY_COMMAND);
  assert.equal(resolveAntigravityCommand(""), DEFAULT_ANTIGRAVITY_COMMAND);
  assert.equal(resolveAntigravityCommand("   "), DEFAULT_ANTIGRAVITY_COMMAND);
});

test("resolveAntigravityCommand trims and preserves custom commands", () => {
  assert.equal(resolveAntigravityCommand("agy"), "agy");
  assert.equal(resolveAntigravityCommand("  agy --effort high  "), "agy --effort high");
  assert.equal(resolveAntigravityCommand("proxy && agy"), "proxy && agy");
});

test("nextAntigravityTerminalName uses and reuses the lowest available name", () => {
  assert.equal(nextAntigravityTerminalName([]), ANTIGRAVITY_TERMINAL_NAME);
  assert.equal(nextAntigravityTerminalName([ANTIGRAVITY_TERMINAL_NAME]), "Antigravity 2");
  assert.equal(
    nextAntigravityTerminalName([ANTIGRAVITY_TERMINAL_NAME, "Antigravity 3"]),
    "Antigravity 2",
  );
  assert.equal(
    nextAntigravityTerminalName(["Claude Code", "Antigravity 2"]),
    ANTIGRAVITY_TERMINAL_NAME,
  );
});

test("pathExecutableCandidates resolves Unix and Windows PATH entries", () => {
  assert.deepEqual(pathExecutableCandidates("agy", "darwin", "/a/bin:/b/bin:/a/bin"), [
    "/a/bin/agy",
    "/b/bin/agy",
  ]);
  assert.deepEqual(pathExecutableCandidates("agy", "win32", "C:\\tools;D:\\bin"), [
    "C:\\tools\\agy.exe",
    "C:\\tools\\agy.cmd",
    "C:\\tools\\agy.bat",
    "C:\\tools\\agy",
    "D:\\bin\\agy.exe",
    "D:\\bin\\agy.cmd",
    "D:\\bin\\agy.bat",
    "D:\\bin\\agy",
  ]);
  assert.deepEqual(pathExecutableCandidates("agy.exe", "win32", "C:\\tools"), [
    "C:\\tools\\agy.exe",
  ]);
});

test("antigravityFallbackPaths checks user-local and standard Unix install directories", () => {
  const paths = antigravityFallbackPaths("darwin", "/Users/me");
  assert.equal(paths[0], "/Users/me/.local/bin/agy");
  assert.ok(paths.includes("/opt/homebrew/bin/agy"));
  assert.ok(paths.includes("/usr/local/bin/agy"));
  assert.ok(paths.includes("/home/linuxbrew/.linuxbrew/bin/agy"));
  assert.ok(paths.includes("/usr/bin/agy"));
  assert.ok(paths.includes("/bin/agy"));
  assert.deepEqual(antigravityFallbackPaths("win32", "C:\\Users\\me"), []);
});

test("formatExecutableForShell quotes only paths with spaces or metacharacters", () => {
  assert.equal(formatExecutableForShell("/Users/me/.local/bin/agy"), "/Users/me/.local/bin/agy");
  assert.equal(
    formatExecutableForShell("/Users/Jo Bloggs/.local/bin/agy"),
    "'/Users/Jo Bloggs/.local/bin/agy'",
  );
  assert.equal(
    formatExecutableForShell("/Users/o'neil/bin/agy"),
    "'/Users/o'\\''neil/bin/agy'",
  );
});

test("extractCommandTargets handles default, flags, env prefixes, paths, quotes, and chaining", () => {
  assert.deepEqual(extractCommandTargets("agy", "/Users/me"), [{ kind: "bare", name: "agy" }]);
  assert.deepEqual(extractCommandTargets("agy --model pro --effort high", "/Users/me"), [
    { kind: "bare", name: "agy" },
  ]);
  assert.deepEqual(extractCommandTargets("FOO=1 BAR='a b' agy --continue", "/Users/me"), [
    { kind: "bare", name: "agy" },
  ]);
  assert.deepEqual(extractCommandTargets("env -u FOO BAR=1 agy", "/Users/me"), [
    { kind: "bare", name: "agy" },
  ]);
  assert.deepEqual(extractCommandTargets("~/bin/agy --mode plan", "/Users/me"), [
    { kind: "path", path: "/Users/me/bin/agy", display: "~/bin/agy" },
  ]);
  assert.deepEqual(extractCommandTargets("'/opt/My Tools/agy' --continue", "/Users/me"), [
    { kind: "path", path: "/opt/My Tools/agy", display: "/opt/My Tools/agy" },
  ]);
  assert.deepEqual(extractCommandTargets("proxy && agy --model pro", "/Users/me"), [
    { kind: "bare", name: "proxy" },
    { kind: "bare", name: "agy" },
  ]);
});

test("loginShellProbeSpec picks shell flags by shell type and returns undefined on Windows", () => {
  assert.equal(loginShellProbeSpec("win32", undefined, undefined, "agy"), undefined);
  assert.deepEqual(loginShellProbeSpec("darwin", "/bin/zsh", "/bin/zsh", "agy"), {
    shellPath: "/bin/zsh",
    args: ["-lic", "command -v -- 'agy' >/dev/null"],
  });
  assert.deepEqual(loginShellProbeSpec("linux", "/usr/bin/bash", "/bin/zsh", "agy"), {
    shellPath: "/usr/bin/bash",
    args: ["-lic", "command -v -- 'agy' >/dev/null"],
  });
  assert.deepEqual(loginShellProbeSpec("linux", "/bin/sh", undefined, "agy"), {
    shellPath: "/bin/sh",
    args: ["-lc", "command -v -- 'agy' >/dev/null"],
  });
  assert.deepEqual(loginShellProbeSpec("darwin", "/opt/homebrew/bin/fish", "/bin/zsh", "agy"), {
    shellPath: "/opt/homebrew/bin/fish",
    args: ["-lc", "command -v -- 'agy' >/dev/null"],
  });
  // Unrecognised SHELL falls back to zshPath, then /bin/sh.
  assert.deepEqual(loginShellProbeSpec("darwin", "/usr/local/bin/nu", "/bin/zsh", "agy"), {
    shellPath: "/bin/zsh",
    args: ["-lic", "command -v -- 'agy' >/dev/null"],
  });
  assert.deepEqual(loginShellProbeSpec("linux", undefined, undefined, "agy"), {
    shellPath: "/bin/sh",
    args: ["-lc", "command -v -- 'agy' >/dev/null"],
  });
});

test("checkAntigravityLaunch returns ready immediately when agy is on PATH", async () => {
  let probedShell = false;
  const result = await checkAntigravityLaunch(
    undefined,
    makeProbes({
      findInPath: async (name) => (name === "agy" ? "/usr/local/bin/agy" : undefined),
      canRunInLoginShell: async () => {
        probedShell = true;
        return false;
      },
    }),
  );

  assert.deepEqual(result, { kind: "ready", command: "agy" });
  assert.equal(probedShell, false);
});

test("checkAntigravityLaunch skips login shell during fast visibility check for fallback agy", async () => {
  let probedShell = false;
  const result = await checkAntigravityLaunch(
    undefined,
    makeProbes({
      findInFallbackPaths: async () => "/Users/me/.local/bin/agy",
      canRunInLoginShell: async () => {
        probedShell = true;
        return false;
      },
    }),
    { resolveFallbackCommand: false },
  );

  assert.deepEqual(result, { kind: "ready", command: "agy" });
  assert.equal(probedShell, false);
});

test("checkAntigravityLaunch prefers clean `agy` when login shell also finds fallback agy", async () => {
  const result = await checkAntigravityLaunch(
    undefined,
    makeProbes({
      findInFallbackPaths: async () => "/Users/me/.local/bin/agy",
      canRunInLoginShell: async (name) => name === "agy",
    }),
  );

  assert.deepEqual(result, { kind: "ready", command: "agy" });
});

test("checkAntigravityLaunch falls back to discovered absolute path when login shell lacks it or errors", async () => {
  const notInShell = await checkAntigravityLaunch(
    undefined,
    makeProbes({
      findInFallbackPaths: async () => "/Users/me/.local/bin/agy",
      canRunInLoginShell: async () => false,
    }),
  );
  assert.deepEqual(notInShell, { kind: "ready", command: "/Users/me/.local/bin/agy" });

  const shellTimedOut = await checkAntigravityLaunch(
    undefined,
    makeProbes({
      findInFallbackPaths: async () => "/Users/Jo Bloggs/.local/bin/agy",
      canRunInLoginShell: async () => {
        throw new Error("shell startup exceeded 5 seconds");
      },
    }),
  );
  assert.deepEqual(shellTimedOut, {
    kind: "ready",
    command: "'/Users/Jo Bloggs/.local/bin/agy'",
  });
});

test("checkAntigravityLaunch detects agy installed only via login shell PATH", async () => {
  const result = await checkAntigravityLaunch(
    undefined,
    makeProbes({
      canRunInLoginShell: async (name) => name === "agy",
    }),
  );
  assert.deepEqual(result, { kind: "ready", command: "agy" });
});

test("checkAntigravityLaunch reports missing when agy is unavailable everywhere", async () => {
  const result = await checkAntigravityLaunch(undefined, makeProbes());
  assert.deepEqual(result, { kind: "missing", missing: "agy" });
});

test("checkAntigravityLaunch validates custom paths and chained commands", async () => {
  const missingPath = await checkAntigravityLaunch(
    "/opt/missing/agy --continue",
    makeProbes(),
  );
  assert.deepEqual(missingPath, { kind: "missing", missing: "/opt/missing/agy" });

  const presentPath = await checkAntigravityLaunch(
    "~/bin/agy --continue",
    makeProbes({
      isExecutableFile: async (p) => p === "/Users/me/bin/agy",
    }),
  );
  assert.deepEqual(presentPath, { kind: "ready", command: "~/bin/agy --continue" });

  const relativePath = await checkAntigravityLaunch(
    "./tools/agy",
    makeProbes({
      cwd: "/repo",
      isExecutableFile: async (p) => p === "/repo/tools/agy",
    }),
  );
  assert.deepEqual(relativePath, { kind: "ready", command: "./tools/agy" });

  const chainedReady = await checkAntigravityLaunch(
    "proxy && agy --model pro",
    makeProbes({
      findInFallbackPaths: async () => "/Users/me/.local/bin/agy",
      canRunInLoginShell: async (name) => name === "proxy",
    }),
  );
  assert.deepEqual(chainedReady, { kind: "ready", command: "proxy && agy --model pro" });

  const chainedMissingPrefix = await checkAntigravityLaunch(
    "proxy && agy",
    makeProbes({
      findInFallbackPaths: async () => "/Users/me/.local/bin/agy",
    }),
  );
  assert.deepEqual(chainedMissingPrefix, { kind: "missing", missing: "proxy" });
});
