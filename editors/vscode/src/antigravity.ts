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

export interface CommandSpan {
  readonly start: number;
  readonly end: number;
}

export type CommandTarget =
  | { readonly kind: "path"; readonly path: string; readonly display: string }
  | { readonly kind: "bare"; readonly name: string };

interface ExtractedTarget {
  readonly target: CommandTarget;
  readonly span: CommandSpan;
}

const ENV_ASSIGNMENT = /^[A-Za-z_][A-Za-z0-9_]*=/;
const ENV_FLAGS_WITH_ARG = new Set(["-u", "--unset", "-C", "--chdir", "-S", "--split-string"]);
const SHELL_PREFIX_KEYWORDS = new Set(["!", "time", "builtin", "command", "exec", "nohup"]);
const DOUBLE_QUOTE_ESCAPABLE = new Set(['"', "\\", "$", "`", "\n"]);

interface CommandSegment {
  readonly text: string;
  readonly offset: number;
}

interface ParsedToken {
  readonly raw: string;
  readonly value: string;
  readonly start: number;
  readonly end: number;
}

/** Splits a shell command line into segments separated by unquoted `&&`, `||`, `;`, or `|`. */
function splitCommandSegments(command: string, allowUnquotedBackslash: boolean): CommandSegment[] {
  const segments: CommandSegment[] = [];
  let segStart = 0;
  let quote: "'" | '"' | undefined;
  let escaped = false;

  for (let i = 0; i < command.length; i += 1) {
    const ch = command[i];
    if (escaped) {
      escaped = false;
      continue;
    }
    if (quote === "'") {
      if (ch === "'") {
        quote = undefined;
      }
      continue;
    }
    if (quote === '"') {
      if (ch === "\\" && i + 1 < command.length && DOUBLE_QUOTE_ESCAPABLE.has(command[i + 1])) {
        escaped = true;
      } else if (ch === '"') {
        quote = undefined;
      }
      continue;
    }
    if (ch === "\\" && allowUnquotedBackslash) {
      escaped = true;
      continue;
    }
    if (ch === "'" || ch === '"') {
      quote = ch;
      continue;
    }
    if (ch === ";" || ch === "|") {
      segments.push({ text: command.slice(segStart, i), offset: segStart });
      if (ch === "|" && command[i + 1] === "|") {
        i += 1;
      }
      segStart = i + 1;
      continue;
    }
    if (ch === "&" && command[i + 1] === "&") {
      segments.push({ text: command.slice(segStart, i), offset: segStart });
      i += 1;
      segStart = i + 1;
    }
  }
  segments.push({ text: command.slice(segStart), offset: segStart });
  return segments;
}

/** Splits one segment into shell tokens with source offsets, respecting POSIX quoting rules. */
function tokenizeSegment(segment: CommandSegment, allowUnquotedBackslash: boolean): ParsedToken[] {
  const tokens: ParsedToken[] = [];
  const text = segment.text;
  let raw = "";
  let value = "";
  let tokenStart = -1;
  let quote: "'" | '"' | undefined;
  let escaped = false;

  const push = (endIndex: number) => {
    if (tokenStart !== -1) {
      tokens.push({
        raw,
        value,
        start: segment.offset + tokenStart,
        end: segment.offset + endIndex,
      });
      raw = "";
      value = "";
      tokenStart = -1;
    }
  };

  for (let i = 0; i < text.length; i += 1) {
    const ch = text[i];
    if (escaped) {
      raw += ch;
      value += ch;
      escaped = false;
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
      if (ch === "\\" && i + 1 < text.length && DOUBLE_QUOTE_ESCAPABLE.has(text[i + 1])) {
        escaped = true;
      } else if (ch === '"') {
        quote = undefined;
      } else {
        value += ch;
      }
      continue;
    }
    if (/\s/.test(ch)) {
      push(i);
      continue;
    }
    if (tokenStart === -1) {
      tokenStart = i;
    }
    if (ch === "\\" && allowUnquotedBackslash) {
      raw += ch;
      escaped = true;
      continue;
    }
    if (ch === "'" || ch === '"') {
      raw += ch;
      quote = ch;
      continue;
    }
    raw += ch;
    value += ch;
  }
  push(text.length);
  return tokens;
}

function extractCommandTargetsWithSpans(
  command: string,
  home: string,
  platform: NodeJS.Platform,
): ExtractedTarget[] {
  const allowUnquotedBackslash = platform !== "win32";
  const extracted: ExtractedTarget[] = [];

  for (const segment of splitCommandSegments(command, allowUnquotedBackslash)) {
    const tokens = tokenizeSegment(segment, allowUnquotedBackslash);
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
        const keyword = token.value;
        idx += 1;
        while (idx < tokens.length) {
          const arg = tokens[idx];
          if (arg.value === "--") {
            idx += 1;
            break;
          }
          if (keyword === "exec" && arg.value === "-a") {
            idx += 2;
            continue;
          }
          if (arg.value.startsWith("-")) {
            idx += 1;
            continue;
          }
          break;
        }
        continue;
      }
      break;
    }

    const headToken = tokens[idx];
    const head = headToken?.value;
    if (!head) {
      continue;
    }

    const unquotedTilde =
      !headToken.raw.startsWith("'") &&
      !headToken.raw.startsWith('"') &&
      !headToken.raw.startsWith("\\");

    let target: CommandTarget;
    if (unquotedTilde && (head === "~" || head.startsWith("~/")) && home) {
      const expanded = head === "~" ? home : path.posix.join(home, head.slice(2));
      target = { kind: "path", path: expanded, display: head };
    } else if (head.includes("/") || head.includes("\\")) {
      target = { kind: "path", path: head, display: head };
    } else {
      target = { kind: "bare", name: head };
    }

    extracted.push({ target, span: { start: headToken.start, end: headToken.end } });
  }

  return extracted;
}

/**
 * Extracts the unique executable target(s) from a configured command string so
 * preflight can verify availability before creating a terminal tab.
 *
 * Handles leading `VAR=val` assignments, `env` and shell-keyword prefixes,
 * single/double quotes, unquoted `~/` home paths, and chained shell commands
 * (`&&`, `||`, `;`, `|`).
 */
export function extractCommandTargets(
  command: string,
  home: string,
  platform: NodeJS.Platform = process.platform,
): CommandTarget[] {
  const targets: CommandTarget[] = [];
  const seen = new Set<string>();

  for (const { target } of extractCommandTargetsWithSpans(command, home, platform)) {
    const key = target.kind === "path" ? `path:${target.path}` : `bare:${target.name}`;
    if (!seen.has(key)) {
      seen.add(key);
      targets.push(target);
    }
  }

  return targets;
}

/** Replaces the given non-overlapping spans with `replacement` (right-to-left). */
function replaceSpans(text: string, spans: readonly CommandSpan[], replacement: string): string {
  const ordered = [...spans].sort((a, b) => b.start - a.start);
  let out = text;
  for (const span of ordered) {
    out = out.slice(0, span.start) + replacement + out.slice(span.end);
  }
  return out;
}

export interface LoginShellProbeSpec {
  readonly shellPath: string;
  readonly args: string[];
}

const SUPPORTED_LOGIN_SHELLS = new Set(["zsh", "bash", "sh", "dash", "ksh", "fish"]);

/** Whether `shellPath`'s basename is a login shell supported by {@link loginShellProbeSpec}. */
export function isSupportedLoginShell(shellPath: string | undefined): boolean {
  const trimmed = shellPath?.trim();
  return Boolean(trimmed && SUPPORTED_LOGIN_SHELLS.has(path.posix.basename(trimmed)));
}

/**
 * Picks the login shell and argv to probe whether `commandName` can run.
 * Uses interactive login (`-lic`) for `zsh`, `bash`, and `fish` so rc/config
 * PATH additions and aliases/functions are visible, and `-lc` for `sh`/`dash`/`ksh`.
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
  const shellPath =
    trimmedShell && isSupportedLoginShell(trimmedShell)
      ? trimmedShell
      : zshPath || "/bin/sh";
  const base = path.posix.basename(shellPath);

  if (base === "fish") {
    const fishQuoted = `'${commandName.replace(/\\/g, "\\\\").replace(/'/g, "\\'")}'`;
    return { shellPath, args: ["-lic", `type -q -- ${fishQuoted}`] };
  }

  const flag = base === "zsh" || base === "bash" ? "-lic" : "-lc";
  return { shellPath, args: [flag, `command -v -- ${quoteForZsh(commandName)} >/dev/null`] };
}

export interface AntigravityProbes {
  readonly home: string;
  readonly cwd?: string;
  readonly platform?: NodeJS.Platform;
  readonly findInPath: (name: string) => Promise<string | undefined>;
  readonly findInFallbackPaths: () => Promise<string | undefined>;
  readonly isExecutableFile: (filePath: string) => Promise<boolean>;
  readonly canRunInLoginShell: (name: string) => Promise<boolean>;
}

export interface AntigravityCheckOptions {
  /**
   * When `true` (default, launch time), if bare `agy` was only found in a
   * fallback directory outside `PATH`, check whether the login shell resolves
   * `agy`; if not, rewrite bare `agy` command tokens to the discovered absolute
   * path. When `false` (activation menu-visibility check), skip that extra
   * shell spawn once the fallback binary is found on disk.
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
  const platform = probes.platform ?? process.platform;
  const extracted = extractCommandTargetsWithSpans(command, probes.home, platform);
  if (extracted.length === 0) {
    return { kind: "missing", missing: command };
  }

  const resolveFallbackCommand = options.resolveFallbackCommand ?? true;
  const checked = new Set<string>();
  const bareAgySpans: CommandSpan[] = [];
  let fallbackAgyPath: string | undefined;

  for (const { target, span } of extracted) {
    if (target.kind === "bare" && target.name === DEFAULT_ANTIGRAVITY_COMMAND) {
      bareAgySpans.push(span);
    }

    const key = target.kind === "path" ? `path:${target.path}` : `bare:${target.name}`;
    if (checked.has(key)) {
      continue;
    }
    checked.add(key);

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

  if (fallbackAgyPath && bareAgySpans.length > 0 && resolveFallbackCommand) {
    let shellHasAgy = false;
    try {
      shellHasAgy = await probes.canRunInLoginShell(DEFAULT_ANTIGRAVITY_COMMAND);
    } catch {
      shellHasAgy = false;
    }
    if (!shellHasAgy) {
      return {
        kind: "ready",
        command: replaceSpans(command, bareAgySpans, formatExecutableForShell(fallbackAgyPath)),
      };
    }
  }

  return { kind: "ready", command };
}
