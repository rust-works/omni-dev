import assert from "node:assert/strict";
import { test } from "node:test";
import {
  ZSH_TERMINAL_NAME,
  checkZshLaunch,
  nextZshTerminalName,
  zshSearchPaths,
} from "./zsh";

test("zshSearchPaths finds Windows zsh.exe on PATH", () => {
  assert.deepEqual(zshSearchPaths("win32", "C:\\msys64\\usr\\bin;D:\\tools"), [
    "C:\\msys64\\usr\\bin\\zsh.exe",
    "D:\\tools\\zsh.exe",
  ]);
});

test("zshSearchPaths uses absolute Unix paths and standard fallbacks", () => {
  const candidates = zshSearchPaths("darwin", "/custom/bin:/bin");
  assert.equal(candidates[0], "/custom/bin/zsh");
  assert.equal(candidates.filter((candidate) => candidate === "/bin/zsh").length, 1);
  assert.ok(candidates.includes("/usr/bin/zsh"));
  assert.ok(candidates.includes("/usr/local/bin/zsh"));
  assert.ok(candidates.includes("/opt/homebrew/bin/zsh"));
});

test("nextZshTerminalName uses and reuses the lowest available name", () => {
  assert.equal(nextZshTerminalName([]), ZSH_TERMINAL_NAME);
  assert.equal(nextZshTerminalName([ZSH_TERMINAL_NAME]), "zsh 2");
  assert.equal(nextZshTerminalName([ZSH_TERMINAL_NAME, "zsh 3"]), "zsh 2");
  assert.equal(nextZshTerminalName(["Claude Code", "zsh 2"]), ZSH_TERMINAL_NAME);
});

test("checkZshLaunch returns missing-zsh when zsh cannot be found", async () => {
  assert.deepEqual(await checkZshLaunch(async () => undefined), { kind: "missing-zsh" });
});

test("checkZshLaunch returns the resolved zsh path when available", async () => {
  assert.deepEqual(await checkZshLaunch(async () => "/bin/zsh"), {
    kind: "ready",
    zshPath: "/bin/zsh",
  });
});
