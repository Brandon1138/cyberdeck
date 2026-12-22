import { accessSync, constants, statSync } from "node:fs";
import { delimiter, isAbsolute, join } from "node:path";

// A unified installation can point three different command names at agent-host.
// The older provider has different flags, permissions and Scout egress grants.
export function assertLegacyCursorExecutable(env: Readonly<NodeJS.ProcessEnv>): void {
  const identity = (name: string) => {
    for (const root of (env["PATH"] ?? "").split(delimiter)) {
      if (!isAbsolute(root)) continue;
      const path = join(root, name);
      try {
        accessSync(path, constants.X_OK);
        const info = statSync(path, { bigint: true });
        if (info.isFile()) return String(info.dev) + "/" + String(info.ino);
      } catch { /* Continue normal PATH resolution. */ }
    }
    return undefined;
  };
  const id = identity("agent");
  if (id && id === identity("grok")) {
    throw Object.assign(new Error("agent resolves to Grok Build. Choose grok with a current model ID. Cursor pins and Scout grants cannot be reused."),
      { code: "PROVIDER_EXECUTABLE_MISMATCH" });
  }
}
