import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

export default defineConfig({
  plugins: [react()],
  server: {
    host: "127.0.0.1",
    port: 1430,
    strictPort: true,
    fs: {
      allow: [
        "node_modules",
        "apps/service",
        "src/components",
        "src/assets/mark.svg",
        "src/assets/wordmark.svg",
      ],
    },
    watch: { ignored: ["**/src-tauri/**", "**/target/**"] },
  },
});
