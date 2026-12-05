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
  isSupportedLoginShell,
  loginShellProbeSpec,
  nextAntigravityTerminalName,
  pathExecutableCandidates,
  resolveAntigravityCommand,
} from "./antigravity";

function makeProbes(overrides: Partial<AntigravityProbes> = {}): AntigravityProbes {
  return {
    home: "/Users/me",
    platform: "darwin",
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

test("extractCommandTargets handles default, flags, env/keyword prefixes, quotes, paths, and chaining", () => {
  assert.deepEqual(extractCommandTargets("agy", "/Users/me", "darwin"), [
    { kind: "bare", name: "agy" },
  ]);
  assert.deepEqual(extractCommandTargets("agy --model pro --effort high", "/Users/me", "darwin"), [
    { kind: "bare", name: "agy" },
  ]);
  assert.deepEqual(extractCommandTargets("FOO=1 BAR='a b' agy --continue", "/Users/me", "darwin"), [
    { kind: "bare", name: "agy" },
  ]);
  assert.deepEqual(extractCommandTargets("env -u FOO BAR=1 agy", "/Users/me", "darwin"), [
    { kind: "bare", name: "agy" },
  ]);
  assert.deepEqual(
    extractCommandTargets("command -p agy && time -p agy || exec -a alias agy; nohup agy | tee log", "/Users/me", "darwin"),
    [
      { kind: "bare", name: "agy" },
      { kind: "bare", name: "tee" },
    ],
  );
  assert.deepEqual(extractCommandTargets("~/bin/agy --mode plan", "/Users/me", "darwin"), [
    { kind: "path", path: "/Users/me/bin/agy", display: "~/bin/agy" },
  ]);
  // Quoted tilde is kept literal instead of being expanded.
  assert.deepEqual(extractCommandTargets("'~/bin/agy' --mode plan", "/Users/me", "darwin"), [
    { kind: "path", path: "~/bin/agy", display: "~/bin/agy" },
  ]);
  assert.deepEqual(extractCommandTargets("'/opt/My Tools/agy' --continue", "/Users/me", "darwin"), [
    { kind: "path", path: "/opt/My Tools/agy", display: "/opt/My Tools/agy" },
  ]);
  assert.deepEqual(extractCommandTargets('"/opt/My Tools/agy" --continue', "/Users/me", "darwin"), [
    { kind: "path", path: "/opt/My Tools/agy", display: "/opt/My Tools/agy" },
  ]);
  assert.deepEqual(extractCommandTargets("proxy && agy --model pro", "/Users/me", "darwin"), [
    { kind: "bare", name: "proxy" },
    { kind: "bare", name: "agy" },
  ]);
  // Repeated targets are deduplicated.
  assert.deepEqual(extractCommandTargets("agy && agy --continue", "/Users/me", "darwin"), [
    { kind: "bare", name: "agy" },
  ]);
  // Windows backslash paths are preserved unquoted and double-quoted.
  assert.deepEqual(extractCommandTargets("C:\\tools\\agy.exe --continue", "C:\\Users\\me", "win32"), [
    { kind: "path", path: "C:\\tools\\agy.exe", display: "C:\\tools\\agy.exe" },
  ]);
  assert.deepEqual(
    extractCommandTargets('"C:\\Program Files\\agy.exe" --continue', "C:\\Users\\me", "win32"),
    [{ kind: "path", path: "C:\\Program Files\\agy.exe", display: "C:\\Program Files\\agy.exe" }],
  );
});

test("isSupportedLoginShell identifies supported shells by basename", () => {
  assert.equal(isSupportedLoginShell("/bin/zsh"), true);
  assert.equal(isSupportedLoginShell("/opt/homebrew/bin/fish"), true);
  assert.equal(isSupportedLoginShell("/usr/local/bin/nu"), false);
  assert.equal(isSupportedLoginShell(undefined), false);
});

test("loginShellProbeSpec picks shell flags by shell type and quotes metacharacters safely", () => {
  assert.equal(loginShellProbeSpec("win32", undefined, undefined, "agy"), undefined);
  assert.equal(loginShellProbeSpec("darwin", "/bin/zsh", "/bin/zsh", ""), undefined);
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
    args: ["-lic", "type -q -- 'agy'"],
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
  // Metacharacters and injection payloads stay single-quoted after `--`.
  assert.deepEqual(
    loginShellProbeSpec("darwin", "/bin/zsh", "/bin/zsh", "-v; $(id) `rm` 'x'"),
    {
      shellPath: "/bin/zsh",
      args: ["-lic", "command -v -- '-v; $(id) `rm` '\\''x'\\''' >/dev/null"],
    },
  );
  assert.deepEqual(
    loginShellProbeSpec("darwin", "/opt/homebrew/bin/fish", "/bin/zsh", "a\\b'c;$(id)"),
    {
      shellPath: "/opt/homebrew/bin/fish",
      args: ["-lic", "type -q -- 'a\\\\b\\'c;$(id)'"],
    },
  );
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

test("checkAntigravityLaunch rewrites bare `agy` in custom commands when only found in fallback dir", async () => {
  const customFlags = await checkAntigravityLaunch(
    "agy --model pro",
    makeProbes({
      findInFallbackPaths: async () => "/Users/me/.local/bin/agy",
      canRunInLoginShell: async () => false,
    }),
  );
  assert.deepEqual(customFlags, { kind: "ready", command: "/Users/me/.local/bin/agy --model pro" });

  const chainedWithoutShellAgy = await checkAntigravityLaunch(
    "proxy && agy --model pro && agy --continue",
    makeProbes({
      findInFallbackPaths: async () => "/Users/me/.local/bin/agy",
      canRunInLoginShell: async (name) => name === "proxy",
    }),
  );
  assert.deepEqual(chainedWithoutShellAgy, {
    kind: "ready",
    command: "proxy && /Users/me/.local/bin/agy --model pro && /Users/me/.local/bin/agy --continue",
  });

  const chainedWithShellAgy = await checkAntigravityLaunch(
    "proxy && agy --model pro",
    makeProbes({
      findInFallbackPaths: async () => "/Users/me/.local/bin/agy",
      canRunInLoginShell: async (name) => name === "proxy" || name === "agy",
    }),
  );
  assert.deepEqual(chainedWithShellAgy, { kind: "ready", command: "proxy && agy --model pro" });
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

test("checkAntigravityLaunch reports missing when agy is unavailable or command has no executable", async () => {
  assert.deepEqual(await checkAntigravityLaunch(undefined, makeProbes()), {
    kind: "missing",
    missing: "agy",
  });
  assert.deepEqual(await checkAntigravityLaunch("FOO=1", makeProbes()), {
    kind: "missing",
    missing: "FOO=1",
  });
  assert.deepEqual(await checkAntigravityLaunch("''", makeProbes()), {
    kind: "missing",
    missing: "''",
  });
});

test("checkAntigravityLaunch propagates login-shell errors when no on-disk binary was found", async () => {
  await assert.rejects(
    checkAntigravityLaunch(
      undefined,
      makeProbes({
        canRunInLoginShell: async () => {
          throw new Error("login shell startup exceeded 5 seconds");
        },
      }),
    ),
    /login shell startup exceeded 5 seconds/,
  );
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

  const chainedMissingPrefix = await checkAntigravityLaunch(
    "proxy && agy",
    makeProbes({
      findInFallbackPaths: async () => "/Users/me/.local/bin/agy",
    }),
  );
  assert.deepEqual(chainedMissingPrefix, { kind: "missing", missing: "proxy" });
});
