import { defineConfig, type Plugin } from "vite";
import react from "@vitejs/plugin-react";
import { renameSync } from "node:fs";
import { dirname, join } from "node:path";

// The phone PWA (P12-T4): a second bundle from `mobile.html`, served under /m/ by the
// service's phone listener (embedded from dist-mobile/). `pnpm dev:mobile` runs it on
// mock data at http://127.0.0.1:1421/m/; `PHONE_API=http://127.0.0.1:8787` proxies the
// API and media to a running phone listener instead.
const phoneApi = process.env.PHONE_API;
// Mock mode only: an .mp4 every clip plays (served through Vite's /@fs/).
const sample = process.env.PHONE_SAMPLE;

// The page is mobile.html (index.html is the desktop's); the phone listener and the service
// worker know it as /m/, so dev rewrites /m/ to it and the build names it index.html.
const phonePage: Plugin = {
  name: "phone-page",
  configureServer(server) {
    server.middlewares.use((req, _res, next) => {
      if (req.url === "/m/" || req.url?.startsWith("/m/?") || req.url === "/m/index.html") {
        req.url = "/m/mobile.html";
      }
      next();
    });
  },
  writeBundle(opts) {
    const dir = opts.dir ?? "dist-mobile";
    renameSync(join(dir, "mobile.html"), join(dir, "index.html"));
  },
};

export default defineConfig({
  plugins: [react(), phonePage],
  base: "/m/",
  publicDir: "public-mobile",
  clearScreen: false,
  define: {
    "import.meta.env.VITE_PHONE_LIVE": JSON.stringify(phoneApi ? "1" : ""),
    "import.meta.env.VITE_PHONE_SAMPLE": JSON.stringify(sample ?? ""),
  },
  server: {
    port: 1421,
    strictPort: true,
    host: "127.0.0.1",
    watch: { ignored: ["**/src-tauri/**"] },
    fs: { allow: sample ? [".", dirname(sample)] : ["."] },
    proxy: phoneApi
      ? {
          "/m/api": {
            target: phoneApi,
            // The listener wants the identity header `tailscale serve` adds (D79); this
            // proxy only listens on loopback, like the listener itself.
            headers: { "Tailscale-User-Login": process.env.PHONE_LOGIN ?? "" },
          },
          "/m/media": {
            target: phoneApi,
            headers: { "Tailscale-User-Login": process.env.PHONE_LOGIN ?? "" },
          },
        }
      : undefined,
  },
  build: {
    target: ["es2022", "safari16"],
    outDir: "dist-mobile",
    emptyOutDir: true,
    rollupOptions: { input: "mobile.html" },
  },
});
