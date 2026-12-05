// Pure helpers for the "Launch Antigravity" Agent menu item. Nothing here
// imports `vscode` or touches the filesystem, so every naming, search-path,
// command-parsing, and preflight branch runs under plain Node (`node --test`).

import * as path from "path";
import { nextNumberedTerminalName } from "./agentTerminal";
import { quoteForZsh } from "./pi";

/** Fallback launch command when `omniDevWorktrees.antigravityCommand` is unset/blank. */
export const DEFAULT_ANTIGRAVITY_COMMAND = "agy";

/** The base name used for editor-area Antigravity terminals. */
export const ANTIGRAVITY_TERMINAL_NAME = "Antigravity";

/**
 * Picks the lowest available Antigravity terminal name (`Antigravity`,
 * `Antigravity 2`, …) so concurrent editor tabs stay distinguishable and
 * closing one frees its number for reuse.
 */
export function nextAntigravityTerminalName(existing: readonly string[]): string {
  return nextNumberedTerminalName(ANTIGRAVITY_TERMINAL_NAME, existing);
}

/**
 * Normalizes the configured launch command: trims surrounding whitespace and
 * falls back to {@link DEFAULT_ANTIGRAVITY_COMMAND} when unset or blank.
 */
export function resolveAntigravityCommand(raw: string | undefined): string {
  const trimmed = raw?.trim();
  return trimmed ? trimmed : DEFAULT_ANTIGRAVITY_COMMAND;
}

/** Absolute executable paths to probe across `PATH` entries. */
export function pathExecutableCandidates(
  executable: string,
  platform: NodeJS.Platform,
  pathValue: string | undefined,
): string[] {
  const paths = platform === "win32" ? path.win32 : path.posix;
  const directories = (pathValue ?? "").split(paths.delimiter).filter(Boolean);
  const names =
    platform === "win32"
      ? /\.(exe|cmd|bat|com)$/i.test(executable)
        ? [executable]
        : [`${executable}.exe`, `${executable}.cmd`, `${executable}.bat`, executable]
      : [executable];

  const candidates: string[] = [];
  for (const directory of directories) {
    for (const name of names) {
      candidates.push(paths.resolve(directory, name));
    }
  }
  return [...new Set(candidates)];
}

/**
 * Standard Unix install locations for `agy` outside a GUI-launched editor's
 * minimal `PATH` (for example `~/.local/bin/agy` and Homebrew).
 */
export function antigravityFallbackPaths(platform: NodeJS.Platform, home: string): string[] {
  if (platform === "win32") {
    return [];
  }
  const directories = [
    ...(home ? [path.posix.join(home, ".local", "bin")] : []),
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/home/linuxbrew/.linuxbrew/bin",
    "/usr/bin",
    "/bin",
  ];
  return [
    ...new Set(
      directories.map((directory) =>
        path.posix.resolve(directory, DEFAULT_ANTIGRAVITY_COMMAND),
      ),
    ),
  ];
}

/**
 * Formats an executable path for `terminal.sendText`: leaves shell-safe paths
 * unquoted (working identically in zsh, bash, sh, fish, etc.) and single-quotes
 * paths containing spaces or shell metacharacters.
 */
export function formatExecutableForShell(filePath: string): string {
  if (/^[A-Za-z0-9_./:@+-]+$/.test(filePath)) {
    return filePath;
  }
  return quoteForZsh(filePath);
}

export type CommandTarget =
  | { readonly kind: "path"; readonly path: string; readonly display: string }
  | { readonly kind: "bare"; readonly name: string };

const ENV_ASSIGNMENT = /^[A-Za-z_][A-Za-z0-9_]*=/;
const ENV_FLAGS_WITH_ARG = new Set(["-u", "--unset", "-C", "--chdir", "-S", "--split-string"]);
const SHELL_PREFIX_KEYWORDS = new Set(["!", "time", "builtin", "command", "exec", "nohup"]);

/** Splits a shell command line into segments separated by unquoted `&&`, `||`, `;`, or `|`. */
function splitCommandSegments(command: string): string[] {
  const segments: string[] = [];
  let current = "";
  let quote: "'" | '"' | undefined;
  let escaped = false;

  for (let i = 0; i < command.length; i += 1) {
    const ch = command[i];
    if (escaped) {
      current += ch;
      escaped = false;
      continue;
    }
    if (quote === "'") {
      current += ch;
      if (ch === "'") {
        quote = undefined;
      }
      continue;
    }
    if (quote === '"') {
      current += ch;
      if (ch === "\\") {
        escaped = true;
      } else if (ch === '"') {
        quote = undefined;
      }
      continue;
    }
    if (ch === "\\") {
      current += ch;
      escaped = true;
      continue;
    }
    if (ch === "'" || ch === '"') {
      current += ch;
      quote = ch;
      continue;
    }
    if (ch === ";" || ch === "|") {
      segments.push(current);
      current = "";
      if (ch === "|" && command[i + 1] === "|") {
        i += 1;
      }
      continue;
    }
    if (ch === "&" && command[i + 1] === "&") {
      segments.push(current);
      current = "";
      i += 1;
      continue;
    }
    current += ch;
  }
  segments.push(current);
  return segments;
}

/** Splits one segment into shell tokens, unquoting single/double quotes and backslashes. */
function tokenizeSegment(segment: string): { raw: string; value: string }[] {
  const tokens: { raw: string; value: string }[] = [];
  let raw = "";
  let value = "";
  let inToken = false;
  let quote: "'" | '"' | undefined;
  let escaped = false;

  const push = () => {
    if (inToken) {
      tokens.push({ raw, value });
      raw = "";
      value = "";
      inToken = false;
    }
  };

  for (let i = 0; i < segment.length; i += 1) {
    const ch = segment[i];
    if (escaped) {
      raw += ch;
      value += ch;
      escaped = false;
      inToken = true;
      continue;
    }
    if (quote === "'") {
      raw += ch;
      if (ch === "'") {
        quote = undefined;
      } else {
        value += ch;
      }
      continue;
    }
    if (quote === '"') {
      raw += ch;
      if (ch === "\\") {
        escaped = true;
      } else if (ch === '"') {
        quote = undefined;
      } else {
        value += ch;
      }
      continue;
    }
    if (/\s/.test(ch)) {
      push();
      continue;
    }
    if (ch === "\\") {
      raw += ch;
      escaped = true;
      inToken = true;
      continue;
    }
    if (ch === "'" || ch === '"') {
      raw += ch;
      quote = ch;
      inToken = true;
      continue;
    }
    raw += ch;
    value += ch;
    inToken = true;
  }
  push();
  return tokens;
}

/**
 * Extracts the executable target(s) from a configured command string so
 * preflight can verify availability before creating a terminal tab.
 *
 * Handles leading `VAR=val` assignments, `env` prefixes, single/double quotes,
 * `~/` home paths, and chained shell commands (`&&`, `||`, `;`, `|`).
 */
export function extractCommandTargets(command: string, home: string): CommandTarget[] {
  const targets: CommandTarget[] = [];
  const seen = new Set<string>();

  for (const segment of splitCommandSegments(command)) {
    const tokens = tokenizeSegment(segment);
    let idx = 0;
    while (idx < tokens.length) {
      const token = tokens[idx];
      if (ENV_ASSIGNMENT.test(token.raw)) {
        idx += 1;
        continue;
      }
      if (token.value === "env" && idx + 1 < tokens.length) {
        idx += 1;
        while (idx < tokens.length) {
          const arg = tokens[idx];
          if (arg.value === "--") {
            idx += 1;
            break;
          }
          if (ENV_FLAGS_WITH_ARG.has(arg.value)) {
            idx += 2;
            continue;
          }
          if (arg.value.startsWith("-") || ENV_ASSIGNMENT.test(arg.raw)) {
            idx += 1;
            continue;
          }
          break;
        }
        continue;
      }
      if (SHELL_PREFIX_KEYWORDS.has(token.value) && idx + 1 < tokens.length) {
        idx += 1;
        continue;
      }
      break;
    }

    const head = tokens[idx]?.value;
    if (!head) {
      continue;
    }

    let target: CommandTarget;
    if ((head === "~" || head.startsWith("~/")) && home) {
      const expanded = head === "~" ? home : path.posix.join(home, head.slice(2));
      target = { kind: "path", path: expanded, display: head };
    } else if (head.includes("/") || head.includes("\\")) {
      target = { kind: "path", path: head, display: head };
    } else {
      target = { kind: "bare", name: head };
    }

    const key = target.kind === "path" ? `path:${target.path}` : `bare:${target.name}`;
    if (!seen.has(key)) {
      seen.add(key);
      targets.push(target);
    }
  }

  return targets;
}

export interface LoginShellProbeSpec {
  readonly shellPath: string;
  readonly args: string[];
}

const KNOWN_POSIX_SHELLS = new Set(["zsh", "bash", "sh", "dash", "ksh", "fish"]);

/**
 * Picks the login shell and argv to probe `command -v -- <commandName>`.
 * Uses interactive login (`-lic`) for `zsh`/`bash` so `.zshrc`/`.bashrc` PATH
 * additions and aliases are visible, and `-lc` for `sh`/`dash`/`ksh`/`fish`.
 */
export function loginShellProbeSpec(
  platform: NodeJS.Platform,
  shellEnv: string | undefined,
  zshPath: string | undefined,
  commandName: string,
): LoginShellProbeSpec | undefined {
  if (platform === "win32" || !commandName) {
    return undefined;
  }

  const trimmedShell = shellEnv?.trim();
  const envBase = trimmedShell ? path.posix.basename(trimmedShell) : "";
  const shellPath =
    trimmedShell && KNOWN_POSIX_SHELLS.has(envBase)
      ? trimmedShell
      : zshPath || "/bin/sh";
  const base = path.posix.basename(shellPath);

  if (base === "fish") {
    const fishQuoted = `'${commandName.replace(/\\/g, "\\\\").replace(/'/g, "\\'")}'`;
    return { shellPath, args: ["-lc", `command -v -- ${fishQuoted} >/dev/null`] };
  }

  const flag = base === "zsh" || base === "bash" ? "-lic" : "-lc";
  return { shellPath, args: [flag, `command -v -- ${quoteForZsh(commandName)} >/dev/null`] };
}

export interface AntigravityProbes {
  readonly home: string;
  readonly cwd?: string;
  readonly findInPath: (name: string) => Promise<string | undefined>;
  readonly findInFallbackPaths: () => Promise<string | undefined>;
  readonly isExecutableFile: (filePath: string) => Promise<boolean>;
  readonly canRunInLoginShell: (name: string) => Promise<boolean>;
}

export interface AntigravityCheckOptions {
  /**
   * When `true` (default, launch time), if default `agy` was only found in a
   * fallback directory outside `PATH`, check whether the login shell resolves
   * `agy`; if not, launch using the discovered absolute path. When `false`
   * (activation menu-visibility check), skip that extra shell spawn.
   */
  readonly resolveFallbackCommand?: boolean;
}

export type AntigravityLaunchCheck =
  | { readonly kind: "ready"; readonly command: string }
  | { readonly kind: "missing"; readonly missing: string };

function isAbsolutePath(filePath: string): boolean {
  return path.posix.isAbsolute(filePath) || /^[A-Za-z]:[\\/]/.test(filePath);
}

/**
 * Verifies that Antigravity (or the configured `antigravityCommand`) can run,
 * returning either the command line to send to the terminal or the missing
 * executable name/path.
 */
export async function checkAntigravityLaunch(
  rawCommand: string | undefined,
  probes: AntigravityProbes,
  options: AntigravityCheckOptions = {},
): Promise<AntigravityLaunchCheck> {
  const command = resolveAntigravityCommand(rawCommand);
  const targets = extractCommandTargets(command, probes.home);
  if (targets.length === 0) {
    return { kind: "missing", missing: command };
  }

  const isDefaultCommand = command === DEFAULT_ANTIGRAVITY_COMMAND;
  const resolveFallbackCommand = options.resolveFallbackCommand ?? true;
  let fallbackAgyPath: string | undefined;

  for (const target of targets) {
    if (target.kind === "path") {
      const candidate =
        !isAbsolutePath(target.path) && probes.cwd
          ? path.resolve(probes.cwd, target.path)
          : target.path;
      if (!(await probes.isExecutableFile(candidate))) {
        return { kind: "missing", missing: target.display };
      }
      continue;
    }

    if (await probes.findInPath(target.name)) {
      continue;
    }

    if (target.name === DEFAULT_ANTIGRAVITY_COMMAND) {
      const found = await probes.findInFallbackPaths();
      if (found) {
        fallbackAgyPath = found;
        continue;
      }
    }

    if (await probes.canRunInLoginShell(target.name)) {
      continue;
    }

    return { kind: "missing", missing: target.name };
  }

  if (isDefaultCommand && fallbackAgyPath && resolveFallbackCommand) {
    let shellHasAgy = false;
    try {
      shellHasAgy = await probes.canRunInLoginShell(DEFAULT_ANTIGRAVITY_COMMAND);
    } catch {
      shellHasAgy = false;
    }
    if (!shellHasAgy) {
      return { kind: "ready", command: formatExecutableForShell(fallbackAgyPath) };
    }
  }

  return { kind: "ready", command };
}
