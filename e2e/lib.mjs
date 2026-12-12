/* Shared helpers for the dockrs end-to-end UI tests.
 *
 * The suite drives a real dockrs server (started by run.mjs) in a real
 * Chromium via playwright-core — no mocks, no jsdom: the point is to catch
 * the breakages a unit test cannot see (the routing guard's history dance,
 * WebSocket stdin, layout overflow, computed styles).
 *
 * Browser resolution order: $E2E_CHROME → the ms-playwright cache
 * (`npx playwright install chromium`) → a system chromium. Headless by
 * default; pass { headless: false } when debugging a spec by hand.
 */
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { execSync } from "node:child_process";

export function findChrome() {
  if (process.env.E2E_CHROME) return process.env.E2E_CHROME;
  const cache = path.join(os.homedir(), ".cache", "ms-playwright");
  if (fs.existsSync(cache)) {
    const dirs = fs
      .readdirSync(cache)
      .filter((d) => d.startsWith("chromium"))
      .sort()
      .reverse(); // newest build first (string sort is fine for a dev tool)
    for (const d of dirs) {
      const bin = d.startsWith("chromium_headless_shell")
        ? path.join(cache, d, "chrome-headless-shell-linux64", "chrome-headless-shell")
        : path.join(cache, d, "chrome-linux", "chrome");
      if (fs.existsSync(bin)) return bin;
    }
  }
  for (const c of ["chromium-browser", "chromium", "google-chrome", "google-chrome-stable"]) {
    try {
      const found = execSync(`command -v ${c}`, { stdio: ["ignore", "pipe", "ignore"] })
        .toString()
        .trim();
      if (found) return found;
    } catch {
      // not on PATH — try the next candidate
    }
  }
  return null;
}

/* One spec's report. `check` records a pass/fail (a fail never throws — the
   spec keeps going so one break doesn't hide the next); `skip` records a
   check that could not run (missing prerequisite, e.g. no example stack).
   `errors` collects pageerror events from every page the spec opened. */
export function makeSuite() {
  const results = [];
  const errors = [];
  return {
    results,
    errors,
    check(name, ok, info = "") {
      results.push({ name, ok: Boolean(ok), info });
      console.log(`${ok ? "PASS" : "FAIL"}  ${name}${info ? `  [${info}]` : ""}`);
    },
    skip(name, reason) {
      results.push({ name, ok: null, info: reason });
      console.log(`SKIP  ${name}  [${reason}]`);
    },
  };
}

/* A browser context with the app's phone defaults, wired to record every
   page's JS errors into the suite. Override anything via opts (desktop
   contexts pass their own viewport/touch flags). */
export async function newContext(browser, suite, opts = {}) {
  const ctx = await browser.newContext({
    viewport: { width: 390, height: 844 },
    hasTouch: true,
    isMobile: true,
    colorScheme: "dark", // the app's default palette; toggles are tested explicitly
    ...opts,
  });
  ctx.on("page", (p) => p.on("pageerror", (e) => suite.errors.push(String(e))));
  return ctx;
}

/* Records what the page sends over WebSockets before any script runs:
   binary frames are terminal stdin (recorded as byte arrays), and every
   /attach? connection is counted (the race tests assert on that count).
   The Proxy keeps WebSocket's statics (WebSocket.OPEN) and instanceof
   intact. Call before the first navigation. */
export async function armRecorder(page) {
  await page.addInitScript(() => {
    window.__sent = [];
    window.__wsAttach = 0;
    const OrigWS = window.WebSocket;
    window.WebSocket = new Proxy(OrigWS, {
      construct(target, args) {
        if (String(args[0]).includes("/attach?")) window.__wsAttach++;
        return new target(...args);
      },
    });
    const orig = OrigWS.prototype.send;
    OrigWS.prototype.send = function (data) {
      if (data && typeof data !== "string" && data.buffer) {
        window.__sent.push(Array.from(new Uint8Array(data.buffer, data.byteOffset, data.byteLength)));
      }
      return orig.apply(this, arguments);
    };
  });
}

/* Frames sent since a mark (see sentMark), for byte-level assertions. */
export async function framesSince(page, mark) {
  return page.evaluate((m) => window.__sent.slice(m).filter((f) => Array.isArray(f)), mark);
}

export const sentMark = (page) => page.evaluate(() => window.__sent.length);

/* The terminal button's selector for the current layout: the head's bar
   on desktop, the thumb bar on phones (the same action, at thumb
   height). Picks whichever is actually on screen. */
async function termButtonSelector(page) {
  return page.evaluate(() => {
    const head = document.querySelector('#detail-actions [data-act="term"]');
    if (head && head.offsetParent !== null) return '#detail-actions [data-act="term"]';
    return '#thumb-actions [data-act="term"]';
  });
}

export async function clickTermButton(page) {
  await page.click(await termButtonSelector(page));
}

/* The example stack's detail page, settled. */
export async function openDetail(page, base) {
  await page.goto(`${base}/#/stack/example`);
  await page.reload({ waitUntil: "networkidle" });
  await page.waitForTimeout(2200);
}

/* Opens the terminal flow and waits until a live shell has painted. Throws
   when the example stack is not running — callers turn that into a skip. */
export async function openRunningTerminal(page, base, shell = "/bin/sh") {
  await openDetail(page, base);
  await clickTermButton(page);
  await page.waitForTimeout(400);
  if (
    await page.evaluate(() => !document.getElementById("term-svc-overlay").classList.contains("hidden"))
  ) {
    await page.click("#term-svc-list button");
    await page.waitForTimeout(300);
  }
  await page.fill("#term-shell", shell);
  await page.click("#term-pick-connect");
  await page.waitForSelector("#term-overlay.term-running", { timeout: 15000 });
  await page.waitForFunction(
    () => (document.querySelector(".xterm-rows")?.textContent || "").trim().length > 0,
    { timeout: 15000 }
  );
  await page.waitForTimeout(400);
}

/* The editor with unsaved changes: open the files pane, pick the compose
   file, enter edit mode, type one character. Works on both layouts — the
   mobile accordion's toggle only exists on narrow/short screens, and the
   click happens only when the pane is actually collapsed (a previous
   phase may have left it open; the collapsed head's toolbar stays hidden,
   so Edit is only reachable from the open pane). */
export async function makeDirty(page) {
  const collapsed = await page.evaluate(() => {
    const pane = document.getElementById("files-pane");
    return Boolean(pane) && pane.classList.contains("pane-collapsed");
  });
  if (collapsed) {
    await page.click("#files-toggle");
    await page.waitForTimeout(350);
  }
  await page.evaluate(() => {
    const fi = [...document.querySelectorAll(".file-item")].find((x) => /compose/.test(x.textContent));
    if (fi) fi.click();
  });
  await page.waitForTimeout(500);
  await page.click("#files-edit");
  await page.waitForTimeout(350);
  await page.keyboard.type("x");
  await page.waitForTimeout(250);
}

export const isDirty = (page) =>
  page.evaluate(() => {
    const el = document.getElementById("files-dirty");
    return Boolean(el) && !el.classList.contains("hidden");
  });

export const dialogUp = (page) =>
  page.evaluate(() => {
    const el = document.getElementById("confirm-overlay");
    return Boolean(el) && !el.classList.contains("hidden");
  });

export const currentHash = (page) => page.evaluate(() => location.hash);

export const onOverview = (page) =>
  page.evaluate(() => {
    const el = document.getElementById("overview-view");
    return Boolean(el) && !el.classList.contains("hidden");
  });
