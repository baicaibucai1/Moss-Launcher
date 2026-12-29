import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
export default defineConfig({
  base: "./",
  plugins: [react()],
  server: {
    host: "127.0.0.1",
    port: 1432,
    strictPort: true,
    fs: {
      allow: [
        "apps/servicelink",
        "node_modules",
        "src/assets/bridge.png",
        "crates/servicelink-core/examples/observations.json",
        "src/assets/mark.svg",
      ],
    },
  },
  build: {
    outDir: "../../target/servicelink-preview",
    emptyOutDir: true,
    assetsInlineLimit: 2_000_000,
    modulePreload: false,
  },
});
