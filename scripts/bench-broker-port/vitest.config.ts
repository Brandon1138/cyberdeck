import { defineConfig } from "vitest/config";

// The repository's default include covers tests/ only. B1 tests live beside the harness.
export default defineConfig({ test: { include: ["scripts/bench-broker-port/*.test.ts"] } });
