// Pure helpers for the "Launch zsh" Agent menu item. Nothing here imports
// `vscode`, so it runs under a plain Node process (`node --test out/`).

import * as path from "path";
import { nextNumberedTerminalName } from "./agentTerminal";

/** The base name used for editor-area zsh terminals. */
export const ZSH_TERMINAL_NAME = "zsh";

/** Absolute zsh paths to try, including standard Unix locations outside GUI PATH. */
export function zshSearchPaths(platform: NodeJS.Platform, pathValue: string | undefined): string[] {
  const paths = platform === "win32" ? path.win32 : path.posix;
  const directories = (pathValue ?? "").split(paths.delimiter).filter(Boolean);
  if (platform !== "win32") {
    directories.push("/bin", "/usr/bin", "/usr/local/bin", "/opt/homebrew/bin");
  }
  const executable = platform === "win32" ? "zsh.exe" : "zsh";
  return [...new Set(directories.map((directory) => paths.resolve(directory, executable)))];
}

/**
 * Picks the lowest available zsh terminal name (`zsh`, `zsh 2`, …) so
 * concurrent editor tabs stay distinguishable and closing one frees its number.
 */
export function nextZshTerminalName(existing: readonly string[]): string {
  return nextNumberedTerminalName(ZSH_TERMINAL_NAME, existing);
}

export type ZshLaunchCheck =
  | { readonly kind: "ready"; readonly zshPath: string }
  | { readonly kind: "missing-zsh" };

/** Resolves an absolute zsh executable path or reports it missing. */
export async function checkZshLaunch(
  findZsh: () => Promise<string | undefined>,
): Promise<ZshLaunchCheck> {
  const zshPath = await findZsh();
  if (!zshPath) {
    return { kind: "missing-zsh" };
  }
  return { kind: "ready", zshPath };
}
