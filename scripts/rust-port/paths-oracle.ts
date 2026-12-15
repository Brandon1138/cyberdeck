import { join } from "node:path";
import { resolveAppPaths } from "../../src/broker/app-paths.js";

// No host defaults or filesystem I/O. Run with node --import tsx scripts/rust-port/paths-oracle.ts
// and redirect stdout to native/broker/tests/fixtures/paths-oracle.json.
type Input = Parameters<typeof resolveAppPaths>[0];
const desktopPaths = { XDG_RUNTIME_DIR: "/run/user/1000", TMPDIR: "/other/tmp" };
const linux = { platform: "linux", homeDirectory: "/home/operator" } as const;
const inputs: Input[] = [
  {
    platform: "darwin",
    homeDirectory: "/Users/operator",
    environment: { ...desktopPaths, XDG_STATE_HOME: "/state" },
    uid: 501,
  },
  { platform: "darwin", homeDirectory: "/Users/./operator//../other/", environment: {} },
  { ...linux, environment: desktopPaths, uid: 1000 },
  ...["/private/state", "/private/state/", "/state with spaces", "/", "/private/state/../other", "//a/../../b/./c"]
    .map((XDG_STATE_HOME) => ({ ...linux, environment: { XDG_STATE_HOME }, uid: 0 })),
  ...["", "relative/state", "~/state", "../state", "C:\\state"]
    .map((XDG_STATE_HOME) => ({ ...linux, environment: { XDG_STATE_HOME } })),
];

const answers = inputs.map((input) => {
  const paths = resolveAppPaths(input);
  const state = paths.appStateDirectory;
  return { input, expected: {
    ...paths,
    brokerLogPath: join(state, "broker.log"),
    brokerLockPath: join(state, "broker.lock.sqlite"),
    eventsPath: join(state, "events.jsonl"),
    activityDirectory: join(state, "activity"),
    nativeCursorsDirectory: join(state, "activity", "native-cursors"),
    telemetryBudgetPath: join(state, "activity", "telemetry-budget.json"),
    containersDirectory: join(state, "containers"),
  } };
});
process.stdout.write(`${JSON.stringify(answers, null, 2)}\n`);
