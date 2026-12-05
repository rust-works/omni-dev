// Pure helpers for the pi.dev launcher. Keeping the preflight policy out of the
// VS Code layer makes terminal naming and missing-tool handling testable under
// plain Node.

import { nextNumberedTerminalName } from "./agentTerminal";
export { zshSearchPaths } from "./zsh";

/** The base name used for editor-area pi.dev terminals. */
export const PI_TERMINAL_NAME = "pi.dev";

/**
 * Picks the lowest available pi.dev terminal name so concurrent editor tabs stay
 * distinguishable and closing one makes its number available again.
 */
export function nextPiTerminalName(existing: readonly string[]): string {
  return nextNumberedTerminalName(PI_TERMINAL_NAME, existing);
}

/** `omniDevWorktrees.piTabTitle`: the `/name` value only, or pi's own title. */
export type PiTitleMode = "name" | "native";

/** Reads the setting, treating anything unrecognised as the default. */
export function resolvePiTitleMode(value: unknown): PiTitleMode {
  return value === "native" ? "native" : "name";
}

/** Single-quotes a word for zsh; `'` becomes `'\''`. */
export function quoteForZsh(word: string): string {
  return `'${word.replace(/'/g, `'\\''`)}'`;
}

/**
 * The line typed into the pi terminal. `name` mode loads the bundled title
 * extension (dist/pi-title.mjs); `native` runs plain `pi`, exactly as before
 * #1899, so pi's own `pi - <name> - <cwd>` title is untouched.
 */
export function piLaunchCommand(mode: PiTitleMode, titleExtensionPath: string): string {
  return mode === "native" ? "pi" : `pi -e ${quoteForZsh(titleExtensionPath)}`;
}

export type PiLaunchCheck =
  | { readonly kind: "ready"; readonly zshPath: string }
  | { readonly kind: "missing-zsh" }
  | { readonly kind: "missing-pi" };

/** Resolves zsh, then verifies pi inside that shell's login environment. */
export async function checkPiLaunch(
  findZsh: () => Promise<string | undefined>,
  findPiInZsh: (zshPath: string) => Promise<boolean>,
): Promise<PiLaunchCheck> {
  const zshPath = await findZsh();
  if (!zshPath) {
    return { kind: "missing-zsh" };
  }
  if (!(await findPiInZsh(zshPath))) {
    return { kind: "missing-pi" };
  }
  return { kind: "ready", zshPath };
}
