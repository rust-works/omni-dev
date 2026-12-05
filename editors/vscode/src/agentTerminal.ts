import type { ExtensionTerminalOptions, TerminalOptions } from "vscode";

const AGENT_ENV = "OMNI_DEV_TERMINAL_AGENT";

/** Launchers that seed editor-tab terminals via {@link agentTerminalOptions}. */
export type AgentTerminalKind = "claude" | "pi" | "antigravity" | "zsh";

/**
 * Picks the lowest free name in `<baseName>`, `<baseName> 2`, `<baseName> 3`, …
 * given the names currently in use. Closing a terminal frees its number for the
 * next launch rather than letting a counter climb forever.
 */
export function nextNumberedTerminalName(
  baseName: string,
  existing: readonly string[],
): string {
  const taken = new Set(existing);
  if (!taken.has(baseName)) {
    return baseName;
  }
  for (let n = 2; ; n += 1) {
    const candidate = `${baseName} ${n}`;
    if (!taken.has(candidate)) {
      return candidate;
    }
  }
}

/**
 * Seed an application-controlled title without TerminalOptions.name: VS Code
 * treats that option as a static title and stops listening for OSC updates.
 * Keep the launcher identity separate from the title for session reporting.
 */
export function agentTerminalOptions(
  agent: AgentTerminalKind,
  initialTitle: string,
): Pick<TerminalOptions, "message" | "env"> {
  const title = initialTitle.replace(/[\x00-\x1f\x7f-\x9f]/g, "");
  return {
    message: `\x1b]0;${title}\x07`,
    env: { [AGENT_ENV]: agent },
  };
}

/** Stable counting identity, even when a session is renamed to e.g. "Blah". */
export function agentTerminalIdentity(
  name: string,
  options: Readonly<TerminalOptions | ExtensionTerminalOptions>,
): string {
  const agent = "env" in options ? options.env?.[AGENT_ENV] : undefined;
  switch (agent) {
    case "claude": return "Claude Code";
    case "pi": return "pi.dev";
    case "antigravity": return "Antigravity";
    case "zsh": return "zsh";
    default: return name;
  }
}
