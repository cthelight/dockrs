/* The files pane's tree rows.
 *
 * Names ellipsize in the tree, so every row carries its full text as a
 * tooltip: files and directories carry their full stack-relative path,
 * and the inline rows a failed load leaves behind carry their whole
 * message — an error easily outgrows the row's ellipsis, and the tooltip
 * is the only way to read all of it. The error row is exercised for real,
 * not mocked: a probe directory is turned into a file behind the tree's
 * back, so its lazy listing fails with the server's own "not a directory"
 * 400.
 *
 * Needs the example stack on disk. The two probe directories it creates
 * there are removed when the spec ends — even when it fails.
 */
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { newContext, openDetail } from "../lib.mjs";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(HERE, "..", "..");
const EXAMPLE = path.join(ROOT, "stacks", "example");

// Two probe directories in the example stack, created before the detail
// opens (so the root page carries them) and removed afterwards:
//  - NESTED holds a file, so a nested row's tooltip can be checked
//    against the full path (the row itself shows only its name);
//  - BROKEN gets turned into a file mid-spec, so expanding it fails.
const NESTED = "e2e-nested-dir";
const BROKEN = "e2e-broken-dir";

export async function run({ browser, base, suite }) {
  const ctx = await newContext(browser, suite, {
    viewport: { width: 1440, height: 900 },
    hasTouch: false,
    isMobile: false,
  });
  const page = await ctx.newPage();

  // Clear any leftovers of a crashed run first, so a stale probe directory
  // never fails the fresh mkdir below.
  for (const d of [NESTED, BROKEN]) {
    fs.rmSync(path.join(EXAMPLE, d), { recursive: true, force: true });
    fs.mkdirSync(path.join(EXAMPLE, d));
  }
  try {
    fs.writeFileSync(path.join(EXAMPLE, NESTED, "notes.txt"), "hello\n");
    await openDetail(page, base);

    // The tooltip of one row, keyed by its dataset attribute.
    const titleOf = (sel) =>
      page.evaluate((s) => {
        const el = document.querySelector(`#files-list ${s}`);
        return el ? el.title : null;
      }, sel);

    // --- rows carry their full path as a tooltip ---------------------------
    // The nested row only exists once its directory is expanded.
    await page.click(`#files-list [data-dir-path="${NESTED}"]`);
    await page.waitForSelector(`#files-list [data-path="${NESTED}/notes.txt"]`, {
      timeout: 5000,
    });
    const nestedTitle = await titleOf(`[data-path="${NESTED}/notes.txt"]`);
    suite.check(
      "file row's tooltip is the full path",
      nestedTitle === `${NESTED}/notes.txt`,
      String(nestedTitle)
    );
    const dirTitle = await titleOf(`[data-dir-path="${NESTED}"]`);
    suite.check(
      "directory row's tooltip is the full path",
      dirTitle === NESTED,
      String(dirTitle)
    );

    // --- a failed load says so inline, and its tooltip carries the whole
    // message ---------------------------------------------------------------
    // Turn the probe directory into a file behind the tree's back: its
    // lazy listing now fails, and the tree answers with an inline error
    // row under the directory — the row ellipsizes the message, the
    // tooltip must not lose any of it.
    fs.rmSync(path.join(EXAMPLE, BROKEN), { recursive: true, force: true });
    fs.writeFileSync(path.join(EXAMPLE, BROKEN), "x");
    await page.click(`#files-list [data-dir-path="${BROKEN}"]`);
    let err = null;
    try {
      await page.waitForFunction(
        () => !!document.querySelector("#files-list .file-item.file-error"),
        { timeout: 5000 }
      );
      err = await page.evaluate(() => {
        const el = document.querySelector("#files-list .file-item.file-error");
        return { title: el.title, text: el.textContent };
      });
    } catch {
      // The row never appeared — the check below reports it.
    }
    suite.check(
      "error row's tooltip carries the full message",
      !!err &&
        err.title === err.text &&
        err.title.startsWith("couldn't load:") &&
        err.title.includes(BROKEN),
      JSON.stringify(err)
    );
  } finally {
    for (const d of [NESTED, BROKEN]) {
      fs.rmSync(path.join(EXAMPLE, d), { recursive: true, force: true });
    }
  }

  await ctx.close();
}