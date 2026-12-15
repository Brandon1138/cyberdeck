import { homedir } from "node:os";
import { isAbsolute, join } from "node:path";

interface AppPathOptions {
  platform: NodeJS.Platform;
  homeDirectory: string;
  environment: Readonly<NodeJS.ProcessEnv>;
  uid?: number;
}

interface AppPaths {
  brokerSocketPath: string;
  appStateDirectory: string;
  brokerConfigPath: string;
}

/** Resolve paths without touching state; relative XDG values are invalid per the XDG spec. */
export function resolveAppPaths(options: AppPathOptions): AppPaths {
  const xdgStateHome = options.environment.XDG_STATE_HOME;
  const stateHome = xdgStateHome && isAbsolute(xdgStateHome)
    ? xdgStateHome
    : join(options.homeDirectory, ".local", "state");
  const appStateDirectory = options.platform === "linux"
    ? join(stateHome, "cyberdeck")
    : join(options.homeDirectory, "Library", "Application Support", "Cyberdeck");

  return {
    // Keep the short, per-user socket address independent of durable state and desktop sessions.
    brokerSocketPath: `/tmp/cyberdeck-${options.uid ?? "user"}.sock`,
    appStateDirectory,
    brokerConfigPath: join(appStateDirectory, "config.json"),
  };
}

const paths = resolveAppPaths({
  platform: process.platform,
  homeDirectory: homedir(),
  environment: process.env,
  ...(process.getuid === undefined ? {} : { uid: process.getuid() }),
});

/**
 * An absolute CYBERDECK_BROKER_SOCKET isolates a whole broker (CLI, clients and the spawned broker,
 * TS or Rust) from the operator's. Changing HOME alone moves state but not the socket, so a trial
 * broker on a temp HOME would otherwise answer — or stop — the live one.
 */
export function brokerSocketOverride(environment: Readonly<NodeJS.ProcessEnv>): string | undefined {
  const value = environment.CYBERDECK_BROKER_SOCKET;
  return value && isAbsolute(value) ? value : undefined;
}

export const brokerSocketPath = brokerSocketOverride(process.env) ?? paths.brokerSocketPath;
export const appStateDirectory = paths.appStateDirectory;
export const brokerConfigPath = paths.brokerConfigPath;
