/* Routing + the unsaved-editor guard.
 *
 * Every exit from a dirty detail page must ask before the edits vanish:
 * in-app anchors (guardNav), the Esc and d keys, the sidebar, and the
 * browser's own back/forward — the hashchange guard, which re-pushes the
 * hash and holds the gesture until the dialog is answered. Confirmed exits
 * pass through a navAuthorized flag so the guard never double-prompts.
 *
 * Needs only the stacks on disk (the file editor reads them straight from
 * the filesystem) — no running container required.
 */
import {
  newContext,
  makeDirty,
  isDirty,
  dialogUp,
  currentHash,
  onOverview,
} from "../lib.mjs";

export async function run({ browser, base, suite }) {
  const ctx = await newContext(browser, suite);
  const page = await ctx.newPage();

  // Leave any dirty detail page the way a user would — through the
  // guard's Discard. Navigating away unasked is exactly what the guard
  // intercepts, so a setup that does so would hang on the dialog.
  // The tap goes through the DOM, not the viewport: on a phone the dirty
  // editor is the fullscreen takeover, and the sidebar's back link sits
  // behind it (the user's exits there are Cancel, the keys, and the
  // browser gesture — each covered by its own phase). The guard hangs
  // off the anchor's click event, so a synthetic click exercises the
  // same path.
  const clickSideBack = (page) =>
    page.evaluate(() => document.querySelector(".side-back").click());

  const cleanup = async () => {
    if (await isDirty(page)) {
      await clickSideBack(page);
      await page.waitForTimeout(350);
      await page.tap("#confirm-ok");
      await page.waitForTimeout(500);
    }
  };

  // A dirty editor, from a clean overview → detail history (so goBack()
  // has somewhere to go).
  const setup = async () => {
    await cleanup();
    await page.goto(`${base}/#/`, { waitUntil: "networkidle" });
    await page.waitForTimeout(1200);
    await page.tap(".card .stack-name");
    await page.waitForTimeout(2000);
    await makeDirty(page);
  };

  // --- phase A: the browser's back gesture -------------------------------
  await setup();
  suite.check("setup: dirty editor", await isDirty(page));

  await page.goBack();
  await page.waitForTimeout(450);
  const g1 = await page.evaluate(() => ({
    dialog: !document.getElementById("confirm-overlay").classList.contains("hidden"),
    hash: location.hash,
    dirty: !document.getElementById("files-dirty").classList.contains("hidden"),
    detail: !document.getElementById("detail-view").classList.contains("hidden"),
  }));
  suite.check(
    "back intercepted: dialog + hash held + edits intact",
    g1.dialog && g1.hash === "#/stack/example" && g1.dirty && g1.detail,
    JSON.stringify(g1)
  );

  // cancel → stay on the dirty page
  await page.tap("#confirm-cancel");
  await page.waitForTimeout(300);
  suite.check(
    "cancel stays with edits",
    (await currentHash(page)) === "#/stack/example" &&
      (await isDirty(page)) &&
      (await page.evaluate(() => !!document.getElementById("editor-ta").offsetParent))
  );

  // back again → discard → overview, editor reset
  await page.goBack();
  await page.waitForTimeout(450);
  await page.tap("#confirm-ok");
  await page.waitForTimeout(650);
  suite.check(
    "discard navigates on",
    (await currentHash(page)) === "#/" && (await onOverview(page))
  );

  // --- phase B: a ?svc= deep link within the dirty stack is safe ---------
  // Retargeting the log service never touches the editor, so the guard's
  // `stays` condition must classify it as passing — no prompt.
  await setup();
  await page.evaluate(() => {
    location.hash = "#/stack/example?svc=hello";
  });
  await page.waitForTimeout(400);
  suite.check(
    "same-stack ?svc= link passes unguarded",
    !(await dialogUp(page)) &&
      (await isDirty(page)) &&
      (await currentHash(page)) === "#/stack/example?svc=hello"
  );

  // …while a hash change away from the dirty page takes the same intercept
  // as the back gesture — any unauthorized route change (address bar,
  // script, gesture) is held until the dialog is answered.
  await page.evaluate(() => {
    location.hash = "#/";
  });
  await page.waitForTimeout(400);
  suite.check(
    "hash away from dirty intercepted too",
    (await dialogUp(page)) && (await isDirty(page))
  );
  await page.tap("#confirm-cancel");
  await page.waitForTimeout(300);

  // --- phase C: the Esc and d keys (navAuthorized sites) ------------------
  // The global keys ignore keystrokes while an input has focus, so blur
  // the editor first — the realistic "clicked away, then the key" path.
  await setup();
  await page.evaluate(() => document.activeElement.blur());
  await page.keyboard.press("Escape");
  await page.waitForTimeout(400);
  suite.check("Esc guards a dirty editor", await dialogUp(page));
  // On a phone the dialogs are bottom sheets: full width, flush with
  // the bottom edge, rounded on top — the guard's confirm included.
  suite.check(
    "mobile: dialogs are bottom sheets",
    await page.evaluate(() => {
      const panel = document.querySelector("#confirm-overlay .confirm-panel");
      const r = panel.getBoundingClientRect();
      const cs = getComputedStyle(panel);
      return (
        Math.round(r.width) === window.innerWidth &&
        Math.round(r.bottom) === window.innerHeight &&
        parseFloat(cs.borderTopLeftRadius) >= 8 &&
        parseFloat(cs.borderBottomLeftRadius) < 1
      );
    })
  );
  await page.tap("#confirm-ok");
  await page.waitForTimeout(650);
  suite.check(
    "Esc discard navigates once (no double prompt)",
    (await currentHash(page)) === "#/" && (await onOverview(page))
  );

  // A panel taller than the viewport (help on a short screen) must open
  // at its top: the close button sits at the panel's end, and focusing
  // it would otherwise scroll the overlay down and clip the title.
  await page.setViewportSize({ width: 844, height: 390 });
  await page.tap("#help-open");
  await page.waitForTimeout(350);
  suite.check(
    "tall sheet opens at its top (landscape)",
    await page.evaluate(() => {
      const r = document.querySelector("#help-overlay .confirm-panel").getBoundingClientRect();
      return r.top >= -1 && document.getElementById("help-overlay").scrollTop === 0;
    })
  );
  await page.tap("#help-close");
  await page.waitForTimeout(250);
  await page.setViewportSize({ width: 390, height: 844 });
  await page.waitForTimeout(300);

  await setup();
  await page.evaluate(() => document.activeElement.blur());
  await page.keyboard.press("d");
  await page.waitForTimeout(400);
  suite.check("d guards a dirty editor", await dialogUp(page));
  await page.tap("#confirm-cancel");
  await page.waitForTimeout(300);
  suite.check(
    "d cancel stays dirty",
    (await isDirty(page)) && (await currentHash(page)) === "#/stack/example"
  );

  // --- phase D: anchor path — exactly one prompt, then through -----------
  // (Synthetic click — on a phone the anchor sits behind the fullscreen
  // editor; the guard is what's under test, and it owns the click event.)
  await clickSideBack(page);
  await page.waitForTimeout(400);
  suite.check("anchor guards (single prompt)", await dialogUp(page));
  await page.tap("#confirm-ok");
  await page.waitForTimeout(650);
  suite.check(
    "anchor discard navigates once",
    (await currentHash(page)) === "#/" && (await onOverview(page))
  );

  // --- phase E: clean pages pass straight through ------------------------
  await setup();
  await page.tap("#files-cancel"); // leave edit mode…
  await page.waitForTimeout(300);
  await page.tap("#confirm-ok"); // …discarding the edits
  await page.waitForTimeout(400);
  suite.check("cleanup: editor closed, clean page", !(await isDirty(page)));
  await page.goBack();
  await page.waitForTimeout(650);
  suite.check(
    "clean back unguarded",
    !(await dialogUp(page)) && (await currentHash(page)) === "#/" && (await onOverview(page))
  );

  await ctx.close();

  // --- desktop: the guard is viewport-agnostic ---------------------------
  const dctx = await newContext(browser, suite, {
    viewport: { width: 1440, height: 900 },
    hasTouch: false,
    isMobile: false,
  });
  const dp = await dctx.newPage();
  await dp.goto(`${base}/#/`, { waitUntil: "networkidle" });
  await dp.waitForTimeout(1200);
  await dp.click(".card .stack-name");
  await dp.waitForTimeout(2000);
  await makeDirty(dp);
  await dp.goBack();
  await dp.waitForTimeout(450);
  suite.check(
    "desktop back intercepted too",
    (await dialogUp(dp)) && (await currentHash(dp)) === "#/stack/example"
  );
  suite.check(
    "desktop: dialogs stay centered cards",
    await dp.evaluate(() => {
      const r = document.querySelector("#confirm-overlay .confirm-panel").getBoundingClientRect();
      return r.width < window.innerWidth - 100 && r.bottom < window.innerHeight - 1;
    })
  );
  await dp.click("#confirm-cancel");
  await dp.waitForTimeout(300);
  suite.check(
    "desktop cancel stays dirty",
    (await isDirty(dp)) && (await currentHash(dp)) === "#/stack/example"
  );
  await dctx.close();
}
