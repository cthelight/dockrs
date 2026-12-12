/* The layout matrix: eight viewports × three views, desktop and touch.
 *
 * The promises the mobile audit made, as assertions: no horizontal
 * overflow anywhere, the app actually renders in every view, the search
 * input stays at 16 px on touch (iOS refuses to zoom smaller — smaller
 * fonts bounce the viewport in on focus), and phones keep the 40 px tap
 * targets. Everything else the matrix measures (element sizes) is
 * printed for eyeballing, not asserted.
 */
import { newContext } from "../lib.mjs";

const VIEWPORTS = [
  { w: 390, h: 844, touch: true, label: "phone-portrait" },
  { w: 360, h: 740, touch: true, label: "phone-small" },
  { w: 844, h: 390, touch: true, label: "phone-landscape" },
  { w: 768, h: 1024, touch: true, label: "tablet-portrait" },
  { w: 1024, h: 768, touch: true, label: "tablet-landscape" },
  { w: 1440, h: 900, touch: false, label: "desktop" },
  { w: 1280, h: 500, touch: false, label: "desktop-short" },
  { w: 1024, h: 600, touch: false, label: "desktop-small" },
];

// Runs inside the page: one probe shape per view.
function probe(kind) {
  const q = (s) => document.querySelector(s);
  const r = (el) => {
    if (!el) return null;
    const b = el.getBoundingClientRect();
    return `${Math.round(b.width)}x${Math.round(b.height)}`;
  };
  const out = { overflow: document.documentElement.scrollWidth > window.innerWidth };
  if (kind === "overview") {
    out.cards = document.querySelectorAll(".card:not(.skeleton)").length;
    out.header = r(q("header"));
    out.searchFont = q("#search") ? getComputedStyle(q("#search")).fontSize : null;
  } else if (kind === "detail") {
    out.toggles = !!q("#logs-toggle") && q("#logs-toggle").offsetParent !== null;
    out.logsPane = r(q("#logs-pane"));
    out.filesPane = r(q(".files-pane"));
    out.actions = r(q("#detail-actions"));
    out.thumbBar = r(q("#thumb-bar"));
  } else {
    out.table = r(q(".disk-table"));
    out.header = r(q("header"));
  }
  return out;
}

export async function run({ browser, base, suite }) {
  for (const vp of VIEWPORTS) {
    const ctx = await newContext(browser, suite, {
      viewport: { width: vp.w, height: vp.h },
      hasTouch: vp.touch,
      isMobile: vp.touch,
    });
    const page = await ctx.newPage();

    await page.goto(`${base}/#/`, { waitUntil: "networkidle" });
    await page.waitForTimeout(1100);
    const ov = await page.evaluate(probe, "overview");
    suite.check(
      `${vp.label} overview`,
      !ov.overflow && ov.cards >= 1 && !(vp.touch && ov.searchFont && parseFloat(ov.searchFont) < 16),
      JSON.stringify(ov)
    );

    await page.goto(`${base}/#/stack/example`);
    await page.reload({ waitUntil: "networkidle" });
    await page.waitForTimeout(2800);
    const dt = await page.evaluate(probe, "detail");
    suite.check(`${vp.label} detail`, !dt.overflow && !!dt.logsPane && !!dt.actions, JSON.stringify(dt));

    await page.goto(`${base}/#/disk`);
    await page.reload({ waitUntil: "networkidle" });
    await page.waitForTimeout(1800);
    const dk = await page.evaluate(probe, "disk");
    suite.check(`${vp.label} disk`, !dk.overflow && !!dk.table, JSON.stringify(dk));

    // The touch sizing pass's promises, as the CSS states them: 40 px for
    // buttons (.btn min-height), 40 px for icon buttons (.icon-btn
    // min-width). Row-ish controls (tabs, file rows) sit at 32-38 by
    // design, and the service-row actions are deliberately compact — the
    // audit accepted those, so they are not asserted here.
    if (vp.touch && vp.label === "phone-portrait") {
      await page.goto(`${base}/#/`);
      await page.reload({ waitUntil: "networkidle" });
      await page.waitForTimeout(900);
      const tap = await page.evaluate(() => {
        const r = (id) => {
          const b = document.getElementById(id).getBoundingClientRect();
          return { w: Math.round(b.width), h: Math.round(b.height) };
        };
        return { refresh: r("refresh"), add: r("add-stack") };
      });
      suite.check(
        "phone tap targets (40px buttons)",
        tap.refresh.h >= 40 && tap.add.w >= 40 && tap.add.h >= 40,
        JSON.stringify(tap)
      );
    }

    await ctx.close();
  }
}
