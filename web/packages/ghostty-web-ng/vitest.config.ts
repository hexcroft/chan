import { defineConfig } from "vitest/config";

// The binding and widget tests use the vendored core.
export default defineConfig({
  test: {
    include: ["vt/**/*.test.ts", "lib/**/*.test.ts"],
    environment: "jsdom",
    testTimeout: 30_000,
    hookTimeout: 30_000,
  },
});
