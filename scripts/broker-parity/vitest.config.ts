import { defineConfig } from "vitest/config";

// The repository's default include is limited to tests/**. B2 lives under scripts/.
export default defineConfig({ test: { include: ["scripts/broker-parity/*.test.ts"], testTimeout: 15_000, cache: false } });
