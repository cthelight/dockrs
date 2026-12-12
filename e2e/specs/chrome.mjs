/* The chrome: accessible names, the theme-color handshake, the swipe-row
 * affordance, and theme persistence.
 *
 * These are the small promises the review pass made — each one is cheap
 * to break with a refactor and invisible to the eye in passing, which is
 * exactly why they live here.
 */
import { newContext, openDetail } from "../lib.mjs";

export async function run({ browser, base, suite }) {
  // --- accessible names survive the compact header (labels hidden) -------
  {
    const ctx = await newContext(browser, suite);
    const page = await ctx.newPage();
    await page.goto(`${base}/#/`, { waitUntil: "networkidle" });
    await page.waitForTimeout(900);
    const names = await page.evaluate(() => ({
      refresh: document.getElementById("refresh").getAttribute("aria-label"),
      cleanup: document.getElementById("disk-link").getAttribute("aria-label"),
      add: document.getElementById("add-stack").getAttribute("aria-label"),
      help: document.getElementById("help-open").getAttribute("aria-label"),
    }));
    suite.check(
      "icon-only header controls keep aria-labels",
      names.refresh === "Refresh" && names.cleanup === "Cleanup" && !!names.add && !!names.help,
      JSON.stringify(names)
    );
    await ctx.close();
  }

  // --- theme-color: the inline head script tints the browser UI before
  // first paint — verified with app.js blocked, so only the head script
  // can have set it (no dark address-bar flash for light users).
  for (const [scheme, expect] of [
    ["light", "#f4f4f5"],
    ["dark", "#0e0e10"],
  ]) {
    const ctx = await newContext(browser, suite, { colorScheme: scheme });
    const page = await ctx.newPage();
    await page.route("**/app.js", (r) => r.abort());
    await page.goto(`${base}/#/`, { waitUntil: "commit" });
    await page.waitForFunction(() => document.documentElement.dataset.theme, { timeout: 5000 });
    const got = await page.evaluate(() => ({
      theme: document.documentElement.dataset.theme,
      meta: document.querySelector('meta[name="theme-color"]').content,
    }));
    suite.check(
      `inline theme-color (${scheme})`,
      got.theme === scheme && got.meta === expect,
      JSON.stringify(got)
    );
    await ctx.close();
  }

  // --- theme toggle + persistence -----------------------------------------
  {
    const ctx = await newContext(browser, suite);
    const page = await ctx.newPage();
    await page.goto(`${base}/#/`, { waitUntil: "networkidle" });
    await page.waitForTimeout(900);
    await page.tap("#theme-toggle"); // dark → light
    await page.waitForTimeout(300);
    const t1 = await page.evaluate(() => ({
      theme: document.documentElement.dataset.theme,
      meta: document.querySelector('meta[name="theme-color"]').content,
    }));
    suite.check(
      "toggle switches to light + tints the UI",
      t1.theme === "light" && t1.meta === "#f4f4f5",
      JSON.stringify(t1)
    );
    await page.reload({ waitUntil: "networkidle" });
    await page.waitForTimeout(1200);
    suite.check(
      "theme persists across reload",
      (await page.evaluate(() => document.documentElement.dataset.theme)) === "light"
    );
    await ctx.close();
  }

  // --- reduced motion: sheets open without sliding ---------------------------
  {
    const ctx = await newContext(browser, suite, { reducedMotion: "reduce" });
    const page = await ctx.newPage();
    await page.goto(`${base}/#/`, { waitUntil: "networkidle" });
    await page.waitForTimeout(900);
    await page.tap("#help-open");
    await page.waitForTimeout(300);
    suite.check(
      "reduced motion: sheets don't slide",
      await page.evaluate(
        () =>
          getComputedStyle(document.querySelector("#help-overlay .confirm-panel"))
            .animationName === "none"
      )
    );
    await ctx.close();
  }

  // --- swipe-row fade tracks the real overflow -----------------------------
  {
    const ctx = await newContext(browser, suite);
    const page = await ctx.newPage();
    await openDetail(page, base);
    const state = () =>
      page.evaluate(() => {
        const r = document.getElementById("thumb-actions");
        return {
          cls: r.classList.contains("fade-end"),
          over: r.scrollWidth - r.clientWidth - r.scrollLeft,
        };
      });
    const s1 = await state();
    await page.evaluate(() => {
      const r = document.getElementById("thumb-actions");
      r.scrollLeft = r.scrollWidth;
      r.dispatchEvent(new Event("scroll"));
    });
    await page.waitForTimeout(200);
    const s2 = await state();
    suite.check(
      "swipe fade: on while overflowing, off at the end",
      s1.cls && s1.over > 4 && !s2.cls,
      JSON.stringify({ s1, s2 })
    );
    // the logs toolbar row is consistent too (fade iff it overflows)
    const logsOk = await page.evaluate(() => {
      const r = document.getElementById("logs-actions");
      return r.classList.contains("fade-end") === r.scrollWidth - r.clientWidth - r.scrollLeft > 4;
    });
    suite.check("logs toolbar fade consistent", logsOk);
    await ctx.close();
  }
}
