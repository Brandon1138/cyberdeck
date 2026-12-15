// Preload in the TS *child* only. The stock executable has no --socket switch, and
// HOME is intentionally irrelevant to its socket. Redirect just the path constant in
// memory. Do not impersonate a different uid or change the launcher's filesystem.
import { registerHooks } from "node:module";

const home = process.env.HOME;
const socket = process.env.CYBERDECK_BROKER_SOCKET;
if (!/^\/tmp\/cd-parity-[a-zA-Z0-9]{6}$/.test(home) || socket !== home + "/broker.sock"
  || process.env.XDG_STATE_HOME !== home + "/.local/state") throw new Error("Missing isolated HOME");
registerHooks({
  load(url, context, nextLoad) {
    const loaded = nextLoad(url, context);
    if (!/\/broker\/app-paths\.[jt]s$/.test(new URL(url).pathname)) return loaded;
    const source = Buffer.from(loaded.source).toString("utf8");
    const assignment = /\bbrokerSocketPath\s*=\s*paths\.brokerSocketPath\b/g;
    if (source.match(assignment)?.length !== 1) throw new Error("Check TS private socket override against app-paths");
    return { ...loaded, source: source.replace(assignment, "brokerSocketPath=" + JSON.stringify(socket)) };
  },
});
