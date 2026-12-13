#!/usr/bin/env node
/* dockrs end-to-end UI tests.
 *
 * Starts a real dockrs server on a free port against the repo's stacks/
 * directory and drives the UI in a real Chromium (playwright-core). Specs
 * that need a running example container skip themselves when it is not up,
 * so the suite is useful on a machine without docker too — the routing
 * guard, layout, and chrome checks need only the stacks on disk.
 *
 *   make e2e                                  (cargo build + this script)
 *   E2E_CHROME=/path/to/chrome node run.mjs   (pick the browser explicitly)
 *   node run.mjs routing terminal             (run a subset of specs)
 *
 * Exit code: 0 when every check passed (skips do not fail the run).
 */
import { spawn } from "node:child_process";
import net from "node:net";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { chromium } from "playwright-core";
import { findChrome, makeSuite } from "./lib.mjs";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(HERE, "..");
const ALL_SPECS = ["routing", "chrome", "logs-panes", "files", "layout", "terminal"];

function freePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.unref();
    srv.on("error", reject);
    srv.listen(0, "127.0.0.1", () => {
      const { port } = srv.address();
      srv.close(() => resolve(port));
    });
  });
}

async function startServer(port) {
  const bin = path.join(ROOT, "target", "debug", "dockrs");
  if (!fs.existsSync(bin)) {
    throw new Error("target/debug/dockrs not found — run `cargo build` first (`make e2e` does it)");
  }
  const out = [];
  const child = spawn(bin, {
    cwd: ROOT, // stacks/ resolves against the repo root, like the dev server
    env: { ...process.env, DOCKRS_PORT: String(port), RUST_LOG: "warn" },
    stdio: ["ignore", "pipe", "pipe"],
  });
  child.stdout.on("data", (d) => out.push(String(d)));
  child.stderr.on("data", (d) => out.push(String(d)));
  const health = `http://127.0.0.1:${port}/api/health`;
  for (let i = 0; i < 150; i++) {
    if (child.exitCode !== null) break;
    try {
      const r = await fetch(health);
      if (r.ok) return { child, log: out.join("") };
    } catch {
      // not up yet
    }
    await new Promise((r) => setTimeout(r, 100));
  }
  try {
    child.kill("SIGKILL");
  } catch {}
  throw new Error(`server did not become healthy on :${port}\n${out.join("").slice(-2000)}`);
}

async function main() {
  const args = process.argv.slice(2).filter((a) => !a.startsWith("-"));
  const specs = args.length ? args : ALL_SPECS;
  for (const s of specs) {
    if (!ALL_SPECS.includes(s)) {
      console.error(`unknown spec "${s}" — known: ${ALL_SPECS.join(", ")}`);
      process.exit(2);
    }
  }

  const chromePath = findChrome();
  if (!chromePath) {
    console.error(
      "no Chromium found: set E2E_CHROME=/path/to/chrome,\n" +
        "or run `npx playwright install chromium` from the e2e/ directory."
    );
    process.exit(2);
  }

  const port = await freePort();
  const { child, log } = await startServer(port);
  let exited = false;
  const shutdown = (code) => {
    if (exited) return;
    exited = true;
    try {
      child.kill("SIGTERM");
    } catch {}
    process.exit(code);
  };
  process.on("SIGINT", () => shutdown(130));
  process.on("SIGTERM", () => shutdown(143));

  const base = `http://127.0.0.1:${port}`;
  console.log(`dockrs e2e — server on :${port} (pid ${child.pid}), chromium: ${chromePath}`);
  const browser = await chromium.launch({ executablePath: chromePath, args: ["--no-sandbox"] });

  const all = [];
  try {
    for (const name of specs) {
      const mod = await import(new URL(`./specs/${name}.mjs`, import.meta.url));
      const suite = makeSuite();
      console.log(`\n=== ${name} ===`);
      try {
        await mod.run({ browser, base, suite });
      } catch (e) {
        suite.check("spec ran to completion", false, String((e && e.message) || e));
      }
      suite.check("no JS errors", suite.errors.length === 0, suite.errors.join(" | "));
      all.push(...suite.results);
    }
  } finally {
    await browser.close().catch(() => {});
  }

  const failed = all.filter((r) => r.ok === false);
  const skipped = all.filter((r) => r.ok === null);
  const passed = all.filter((r) => r.ok === true);
  console.log(
    `\nSUMMARY: ${passed.length} passed, ${failed.length} failed, ${skipped.length} skipped`
  );
  if (failed.length) {
    console.log("failed checks:");
    for (const f of failed) console.log(`  - ${f.name}${f.info ? `  [${f.info}]` : ""}`);
  }
  if (skipped.length && !failed.length) {
    console.log("(skips are prerequisites the machine does not meet — e.g. no example stack)");
  }
  void log; // kept for the health-failure path; nothing else to report on success
  shutdown(failed.length ? 1 : 0);
}

main().catch((e) => {
  console.error(String((e && e.stack) || e));
  process.exit(2);
});
