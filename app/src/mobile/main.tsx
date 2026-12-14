// Phone PWA entry (P12-T4). Served under /m/ by the phone listener; no Tauri here.
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "../theme/tokens.css";
import "./mobile.css";
import { liveBackend, type Backend } from "./api";
import { App } from "./App";

async function backend(): Promise<Backend> {
  // `pnpm dev:mobile` without PHONE_API runs on mock data; the build is always live.
  if (import.meta.env.DEV && !import.meta.env.VITE_PHONE_LIVE) {
    return (await import("./mockBackend")).mockBackend;
  }
  return liveBackend;
}

if (import.meta.env.PROD && "serviceWorker" in navigator) {
  window.addEventListener("load", () => {
    navigator.serviceWorker.register("/m/sw.js", { scope: "/m/" }).catch(() => {});
  });
}

void backend().then((b) =>
  createRoot(document.getElementById("root")!).render(
    <StrictMode>
      <App backend={b} />
    </StrictMode>,
  ),
);
