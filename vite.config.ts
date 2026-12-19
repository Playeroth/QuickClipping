import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";
import { execSync } from "node:child_process";
import { resolve } from "node:path";

function computeAppVersion(): string {
  try {
    const count = execSync("git rev-list --count HEAD", { encoding: "utf8" }).trim();
    const hash = execSync("git rev-parse --short HEAD", { encoding: "utf8" }).trim();
    if (count && hash) return `v0.1.${count} (${hash})`;
  } catch {
    // fallback when built outside a git repo
  }
  return "v0.1.0";
}

export default defineConfig({
  plugins: [react(), tailwindcss()],
  define: {
    __APP_VERSION__: JSON.stringify(computeAppVersion()),
  },
  clearScreen: false,
  server: {
    port: 1420,
    strictPort: true,
    watch: {
      ignored: ["**/src-tauri/**"],
    },
  },
  build: {
    rollupOptions: {
      input: {
        main: resolve(__dirname, "index.html"),
      },
    },
  },
});
