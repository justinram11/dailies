// Takes the README screenshots from the browser preview (synthetic data, no footage).
//
//   pnpm -C app dev                                  # in one terminal (http://127.0.0.1:1420)
//   node scripts/readme-screenshots.mjs [browser.exe] # in another
//
// Needs Microsoft Edge or Google Chrome. Writes PNGs to docs/images/.
import { spawn } from "node:child_process";
import { mkdirSync, writeFileSync, mkdtempSync, existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const out = join(root, "docs", "images");
const base = process.env.DAILIES_PREVIEW_URL ?? "http://127.0.0.1:1420/";
const candidates = [
  process.argv[2],
  "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe",
  "C:/Program Files/Google/Chrome/Application/chrome.exe",
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  "/usr/bin/google-chrome",
].filter(Boolean);
const browserExe = candidates.find((p) => existsSync(p));
if (!browserExe) throw new Error("no Edge or Chrome found; pass its path");

const W = 1440;
const H = 900;
const port = 9333;
const profile = mkdtempSync(join(tmpdir(), "dailies-shots-"));
const browser = spawn(browserExe, [
  "--headless=new",
  `--remote-debugging-port=${port}`,
  `--user-data-dir=${profile}`,
  `--window-size=${W},${H}`,
  "--hide-scrollbars",
  "--force-dark-mode",
  "about:blank",
]);

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function target() {
  for (let i = 0; i < 50; i++) {
    try {
      const list = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
      const page = list.find((t) => t.type === "page");
      if (page) return page.webSocketDebuggerUrl;
    } catch {}
    await sleep(200);
  }
  throw new Error("browser did not start");
}

const ws = new WebSocket(await target());
await new Promise((r) => ws.addEventListener("open", r, { once: true }));
let nextId = 1;
const pending = new Map();
ws.addEventListener("message", (e) => {
  const msg = JSON.parse(e.data);
  if (msg.id && pending.has(msg.id)) {
    const { resolve, reject } = pending.get(msg.id);
    pending.delete(msg.id);
    msg.error ? reject(new Error(msg.error.message)) : resolve(msg.result);
  }
});
const send = (method, params = {}) =>
  new Promise((resolve, reject) => {
    const id = nextId++;
    pending.set(id, { resolve, reject });
    ws.send(JSON.stringify({ id, method, params }));
  });
const evaluate = async (expression) => {
  const r = await send("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true });
  return r.result?.value;
};

await send("Page.enable");
await send("Emulation.setDeviceMetricsOverride", { width: W, height: H, deviceScaleFactor: 2, mobile: false });
await send("Emulation.setEmulatedMedia", { features: [{ name: "prefers-color-scheme", value: "dark" }] });

// Click the first visible element whose text (or aria-label) matches.
const click = (selector, text) =>
  evaluate(`(() => {
    const els = [...document.querySelectorAll(${JSON.stringify(selector)})];
    const el = els.find((e) => ${text ? `(e.innerText || e.getAttribute("aria-label") || "").trim().startsWith(${JSON.stringify(text)})` : "true"});
    if (!el) return false;
    el.scrollIntoView({ block: "center" });
    el.click();
    return true;
  })()`);

async function open() {
  await send("Page.navigate", { url: base });
  await sleep(2500);
}

async function shot(name) {
  await sleep(1200);
  const { data } = await send("Page.captureScreenshot", { format: "png" });
  writeFileSync(join(out, `${name}.png`), Buffer.from(data, "base64"));
  console.log("wrote", `docs/images/${name}.png`);
}

// Type into the search bar and press Enter.
const search = (q) =>
  evaluate(`(() => {
    const box = document.querySelector('[aria-label="Search the library"]');
    box.focus();
    const set = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set;
    set.call(box, ${JSON.stringify(q)});
    box.dispatchEvent(new Event("input", { bubbles: true }));
    box.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
  })()`);

mkdirSync(out, { recursive: true });

const shots = [
  ["library", async () => {}],
  ["days", async () => click("nav button", "Days")],
  [
    "clip",
    async () => {
      await search("walk down to the harbour");
      await sleep(1500);
      await evaluate(`document.activeElement.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }))`);
    },
  ],
  ["search", async () => search("sunset at the harbour")],
  ["people", async () => click("nav button", "People")],
  ["sequences", async () => click("nav button", "Sequences")],
];

for (const [name, act] of shots) {
  await open();
  await act();
  await shot(name);
}

ws.close();
browser.kill();
