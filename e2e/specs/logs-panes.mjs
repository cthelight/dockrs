/* The logs pane and the mobile pane accordion.
 *
 * Covers the reading position surviving a collapse/re-expand (the scroller
 * is display:none'd while collapsed — a paused reader's place must come
 * back, a follower must be re-pinned to the newest line), the zero-match
 * filter note (phones hide the head's match count, so a filter that
 * matches nothing must say so in the pane — and keep saying so across a
 * Clear or a stream reset), the accordion's exclusive toggling and ARIA
 * sync, the thumb bar (the phone's bottom bar: the Logs/Files switcher
 * and the stack actions at thumb height), the collapsible service
 * section, the chip strip's log filter (tap a chip, the stream narrows
 * to it), the editor's QoL (wrap preference, Enter auto-indent,
 * copy-to-clipboard), the phone's fullscreen edit takeover, and Edit
 * opening the editor (the collapsed pane head stays slim — its toolbar
 * steps aside).
 *
 * Needs the example stack on disk; the scroll-position checks additionally
 * need a scrollable log buffer (a running container for a while) and skip
 * themselves when it is too short.
 */
import { newContext, openDetail } from "../lib.mjs";

export async function run({ browser, base, suite }) {
  const ctx = await newContext(browser, suite);
  const page = await ctx.newPage();
  // The thumb bar is detail-page-only: hidden on the overview…
  await page.goto(`${base}/#/`, { waitUntil: "networkidle" });
  await page.waitForTimeout(900);
  suite.check(
    "thumb bar hidden outside the detail page",
    await page.evaluate(
      () => getComputedStyle(document.getElementById("thumb-bar")).display === "none"
    )
  );
  await openDetail(page, base);

  const body = () => page.evaluate(() => document.getElementById("logs-body"));
  const scrollMetrics = () =>
    page.evaluate(() => {
      const b = document.getElementById("logs-body");
      return { top: b.scrollTop, room: b.scrollHeight - b.clientHeight };
    });
  const collapsed = (id) =>
    page.evaluate((i) => document.getElementById(i).classList.contains("pane-collapsed"), id);
  const expanded = (id) =>
    page.evaluate((i) => document.getElementById(i).getAttribute("aria-expanded") === "true", id);

  // --- zero-match note ----------------------------------------------------
  // Let the stream seed (a running container prints within seconds; the
  // example also echoes once at startup).
  let haveContent = true;
  try {
    await page.waitForFunction(
      () => document.getElementById("logs-body").textContent.trim().length > 0,
      { timeout: 8000 }
    );
  } catch {
    haveContent = false;
  }

  await page.fill("#logs-filter", "zzznope");
  await page.waitForTimeout(300);
  const note = await page.evaluate(() => document.querySelector("#logs-body .log-none")?.textContent || null);
  suite.check("zero-match note in the pane", note === "no lines match “zzznope”", String(note));

  if (haveContent) {
    await page.fill("#logs-filter", "dockrs"); // matches the example's lines
    await page.waitForTimeout(300);
    suite.check(
      "note clears when the filter matches",
      await page.evaluate(() => !document.querySelector("#logs-body .log-none"))
    );
    await page.fill("#logs-filter", "zzznope");
    await page.waitForTimeout(300);
    suite.check(
      "note returns on a 0-match filter",
      await page.evaluate(() => !!document.querySelector("#logs-body .log-none"))
    );
    await page.fill("#logs-filter", "");
    await page.waitForTimeout(300);
  } else {
    suite.skip("note clears when the filter matches", "no log content yet");
    suite.skip("note returns on a 0-match filter", "no log content yet");
  }

  // --- accordion: exclusive toggling + ARIA sync --------------------------
  // Mobile default: logs open, files collapsed.
  suite.check(
    "mobile default: logs open, files collapsed",
    (await expanded("logs-toggle")) && !(await collapsed("logs-pane")) && (await collapsed("files-pane"))
  );
  await page.tap("#files-toggle");
  await page.waitForTimeout(350);
  suite.check(
    "opening files collapses logs (and ARIA follows)",
    !(await collapsed("files-pane")) &&
      (await collapsed("logs-pane")) &&
      (await expanded("files-toggle")) &&
      !(await expanded("logs-toggle"))
  );
  await page.tap("#files-toggle"); // collapse the open pane too
  await page.waitForTimeout(350);
  suite.check(
    "both panes can collapse",
    (await collapsed("files-pane")) && (await collapsed("logs-pane"))
  );
  await page.tap("#logs-toggle");
  await page.waitForTimeout(350);
  suite.check(
    "reopen logs, files stay collapsed",
    !(await collapsed("logs-pane")) && (await collapsed("files-pane"))
  );

  // --- the thumb bar --------------------------------------------------------
  // Phones move the stack's controls to the bottom: a fixed bar with the
  // Logs/Files switcher (a mirror of the pane accordion) and the same
  // action buttons as the desktop head's bar, icon-only.
  const barState = () =>
    page.evaluate(() => {
      const bar = document.getElementById("thumb-bar");
      const r = bar.getBoundingClientRect();
      return {
        visible: getComputedStyle(bar).display !== "none",
        atBottom: Math.round(r.bottom) === window.innerHeight,
        topBarHidden: document.getElementById("detail-actions").offsetParent === null,
        segs: [...document.querySelectorAll(".thumb-seg")].map((s) => ({
          pane: s.dataset.pane,
          on: s.classList.contains("on"),
          pressed: s.getAttribute("aria-pressed"),
        })),
        actionCount: document.querySelectorAll("#thumb-actions [data-act]").length,
        labelsHidden: [...document.querySelectorAll("#thumb-actions .btn-label")].every(
          (el) => getComputedStyle(el).display === "none"
        ),
      };
    });
  let bar = await barState();
  suite.check(
    "thumb bar owns the controls on phones",
    bar.visible && bar.atBottom && bar.topBarHidden && bar.actionCount > 0 && bar.labelsHidden,
    JSON.stringify(bar)
  );
  // The segments mirror the accordion: logs open → its segment is on.
  suite.check(
    "switcher mirrors the accordion",
    bar.segs.find((s) => s.pane === "logs-pane").on &&
      !bar.segs.find((s) => s.pane === "files-pane").on &&
      bar.segs.find((s) => s.pane === "files-pane").pressed === "false",
    JSON.stringify(bar.segs)
  );
  // Tapping Files runs the files pane's own toggle: the pane opens and
  // the segment follows.
  await page.tap('.thumb-seg[data-pane="files-pane"]');
  await page.waitForTimeout(400);
  suite.check(
    "switcher tap switches pane (and mirrors back)",
    !(await collapsed("files-pane")) &&
      (await collapsed("logs-pane")) &&
      (await barState()).segs.find((s) => s.pane === "files-pane").on
  );
  // Tapping the active segment shuts that pane — the accordion's
  // collapse-both stays reachable from the bar.
  await page.tap('.thumb-seg[data-pane="files-pane"]');
  await page.waitForTimeout(400);
  bar = await barState();
  suite.check(
    "active segment collapses its pane",
    (await collapsed("files-pane")) && bar.segs.every((s) => !s.on)
  );
  await page.tap('.thumb-seg[data-pane="logs-pane"]'); // reopen logs for the checks below
  await page.waitForTimeout(400);

  // --- collapsible service section ------------------------------------------
  await page.tap("#svc-toggle");
  await page.waitForTimeout(300);
  suite.check(
    "svc toggle hides the chip row",
    await page.evaluate(() => {
      const bar = document.getElementById("svc-bar");
      return (
        bar.classList.contains("svc-collapsed") &&
        document.getElementById("detail-services").offsetParent === null &&
        document.getElementById("svc-toggle").getAttribute("aria-expanded") === "false"
      );
    })
  );
  await page.tap("#svc-toggle");
  await page.waitForTimeout(300);
  suite.check(
    "service chips sit on one swipeable row",
    await page.evaluate(() => {
      const chips = [...document.querySelectorAll(".svc-chip")];
      const strip = document.getElementById("detail-services");
      const rows = new Set(chips.map((c) => Math.round(c.getBoundingClientRect().top)));
      return (
        chips.length > 0 &&
        rows.size === 1 &&
        getComputedStyle(strip).flexWrap === "nowrap" &&
        !document.getElementById("svc-bar").classList.contains("svc-collapsed")
      );
    })
  );

  // --- tapping a chip filters the log stream ---------------------------------
  // The strip is the filter's shortcut surface: tapping a service narrows
  // the stream to it (the chip lights up, the head's dropdown follows),
  // tapping it again clears the filter.
  await page.tap('.svc-chip-hit[data-svc="hello"]');
  await page.waitForTimeout(500);
  suite.check(
    "chip tap filters the log stream",
    await page.evaluate(() => {
      const hit = document.querySelector('.svc-chip-hit[data-svc="hello"]');
      return (
        hit.closest(".svc-chip").classList.contains("on") &&
        hit.getAttribute("aria-pressed") === "true" &&
        document.getElementById("logs-service").value === "hello"
      );
    })
  );
  await page.tap('.svc-chip-hit[data-svc="hello"]');
  await page.waitForTimeout(500);
  suite.check(
    "second chip tap clears the filter",
    await page.evaluate(() => {
      const hit = document.querySelector('.svc-chip-hit[data-svc="hello"]');
      return (
        !hit.closest(".svc-chip").classList.contains("on") &&
        document.getElementById("logs-service").value === ""
      );
    })
  );

  // --- a tab click opens a collapsed logs pane -------------------------------
  // The tabs live in the logs head, which stays (slim) while the pane is
  // shut — switching to a hidden view would be a silent no-op, so the
  // click reopens the pane instead.
  await page.tap("#logs-toggle"); // shut the logs pane (both panes now shut)
  await page.waitForTimeout(350);
  await page.tap("#tab-usage");
  await page.waitForTimeout(400);
  suite.check(
    "usage tab click reopens the logs pane",
    (await expanded("logs-toggle")) &&
      !(await collapsed("logs-pane")) &&
      (await page.evaluate(() => document.getElementById("tab-usage").classList.contains("on")))
  );
  await page.tap("#tab-logs"); // back to the log view for the checks below
  await page.waitForTimeout(300);

  // --- Edit opens the editor; the collapsed head stays slim ------------------
  await page.tap("#files-toggle"); // open files (collapses logs)
  await page.waitForTimeout(350);
  await page.evaluate(() => {
    const fi = [...document.querySelectorAll(".file-item")].find((x) => /compose/.test(x.textContent));
    if (fi) fi.click();
  });
  await page.waitForTimeout(500);
  await page.tap("#files-toggle"); // collapse files again — the slim head stays
  await page.waitForTimeout(350);
  suite.check(
    "collapsed files head hides its toolbar",
    await page.evaluate(() => document.getElementById("files-edit").offsetParent === null)
  );
  // A chip tap from the both-shut state brings the logs back to the front —
  // filtering logs nobody can see would be a silent no-op.
  await page.tap('.svc-chip-hit[data-svc="hello"]');
  await page.waitForTimeout(500);
  suite.check(
    "chip tap reopens the logs pane",
    (await expanded("logs-toggle")) && !(await collapsed("logs-pane"))
  );
  await page.tap('.svc-chip-hit[data-svc="hello"]'); // clear the filter again
  await page.waitForTimeout(300);
  await page.tap("#files-toggle"); // reopen — editing starts from the open pane
  await page.waitForTimeout(350);
  await page.tap("#files-edit");
  await page.waitForTimeout(400);
  suite.check(
    "edit opens the editor",
    !(await collapsed("files-pane")) &&
      (await collapsed("logs-pane")) &&
      (await page.evaluate(() => !!document.getElementById("editor-ta").offsetParent))
  );
  // On a phone, editing takes over the whole viewport: the files pane
  // becomes a fullscreen editor — a slim bar (name, dirty dot,
  // wrap/copy/save/cancel) over an editor that owns the screen.
  suite.check(
    "edit takes over the screen on phones",
    await page.evaluate(() => {
      const pane = document.getElementById("files-pane").getBoundingClientRect();
      return (
        document.body.classList.contains("mobile-editing") &&
        pane.width >= window.innerWidth - 1 &&
        pane.height >= window.innerHeight - 1 &&
        document.querySelector(".files-side").offsetParent === null &&
        !!document.getElementById("files-save").offsetParent &&
        !!document.getElementById("files-cancel").offsetParent
      );
    })
  );
  suite.check(
    "thumb bar steps aside while editing",
    await page.evaluate(
      () => getComputedStyle(document.getElementById("thumb-bar")).display === "none"
    )
  );
  await page.tap("#files-cancel"); // nothing typed — exits without a prompt
  await page.waitForTimeout(300);
  suite.check(
    "leaving edit gives the page back",
    await page.evaluate(
      () =>
        !document.body.classList.contains("mobile-editing") &&
        document.querySelector(".files-side").offsetParent !== null
    )
  );

  // --- editor QoL: wrap, auto-indent, copy --------------------------------
  // A fresh context has no stored preference: the phone starts wrapped
  // (a long compose line never fits), the gutter steps aside, and the
  // toggle both flips the layers and persists the choice.
  suite.check(
    "editor wraps by default on phones",
    await page.evaluate(() => {
      const host = document.getElementById("editor-host");
      return (
        host.classList.contains("wrap") &&
        document.getElementById("editor-wrap").getAttribute("aria-pressed") === "true" &&
        getComputedStyle(document.getElementById("editor-gutter")).display === "none"
      );
    })
  );
  await page.tap("#editor-wrap");
  await page.waitForTimeout(250);
  suite.check(
    "wrap toggle flips off and persists",
    await page.evaluate(() => {
      const host = document.getElementById("editor-host");
      return (
        !host.classList.contains("wrap") &&
        getComputedStyle(document.getElementById("editor-gutter")).display !== "none" &&
        localStorage.getItem("dockrs-editor-wrap") === "0"
      );
    })
  );
  await page.tap("#editor-wrap"); // back on — the checks below don't care
  await page.waitForTimeout(250);

  // Auto-indent: Enter opens the next line at the current indent, and a
  // mapping line ("…:") opens one more level. Typed into the real
  // textarea, then discarded through the dirty-edit prompt.
  await page.tap("#files-edit");
  await page.waitForTimeout(400);
  await page.evaluate(() => {
    const ta = document.getElementById("editor-ta");
    ta.value = "services:\n  hello:";
    ta.dispatchEvent(new Event("input"));
    ta.selectionStart = ta.selectionEnd = ta.value.length;
  });
  await page.keyboard.press("Enter");
  await page.type("#editor-ta", "x");
  suite.check(
    "Enter auto-indents (a mapping opens a level)",
    (await page.inputValue("#editor-ta")).includes("hello:\n    x")
  );
  await page.tap("#files-cancel"); // dirty now — the discard prompt shows
  await page.waitForTimeout(300);
  if (
    await page.evaluate(() => !document.getElementById("confirm-overlay").classList.contains("hidden"))
  ) {
    await page.tap("#confirm-ok");
    await page.waitForTimeout(300);
  }

  // Copy: view mode puts the file's text on the clipboard.
  await ctx.grantPermissions(["clipboard-read", "clipboard-write"], { origin: base });
  await page.tap("#files-copy");
  await page.waitForTimeout(400);
  const clip = await page.evaluate(() => navigator.clipboard.readText().catch(() => null));
  suite.check("copy puts the file on the clipboard", (clip || "").includes("services:"));

  // --- reading position across a collapse (paused reader) -----------------
  // The edit test left the files pane open; the scroll checks need logs.
  if (await collapsed("logs-pane")) {
    await page.tap("#logs-toggle");
    await page.waitForTimeout(350);
  }
  const { room } = await scrollMetrics();
  if (room < 160) {
    suite.skip("logs scroll restored across collapse", `log buffer too short (${room}px of scroll)`);
    suite.skip("follower re-pinned across collapse", "log buffer too short");
  } else {
    // scroll up → follow pauses → jump button appears
    await page.evaluate(() => {
      const b = document.getElementById("logs-body");
      b.scrollTop = 120;
      b.dispatchEvent(new Event("scroll"));
    });
    await page.waitForTimeout(300);
    const paused = await page.evaluate(
      () => !document.getElementById("logs-jump").classList.contains("hidden")
    );
    const saved = (await scrollMetrics()).top;
    await page.tap("#logs-toggle"); // collapse
    await page.waitForTimeout(350);
    await page.tap("#logs-toggle"); // expand
    await page.waitForTimeout(350);
    const restored = (await scrollMetrics()).top;
    suite.check(
      "logs scroll restored across collapse",
      paused && saved > 0 && Math.abs(restored - saved) <= 2,
      `paused=${paused} saved=${saved} restored=${restored}`
    );

    // follower: jump to the bottom, collapse, expand → re-pinned
    await page.tap("#logs-jump");
    await page.waitForTimeout(400);
    await page.tap("#logs-toggle");
    await page.waitForTimeout(350);
    await page.tap("#logs-toggle");
    await page.waitForTimeout(350);
    const m = await scrollMetrics();
    suite.check(
      "follower re-pinned to the newest line",
      m.room - m.top < 100,
      `fromBottom=${m.room - m.top}`
    );
  }

  // --- the note survives a Clear while filtering --------------------------
  // LAST: Clear wipes the buffer, which the scroll checks above need.
  // A cleared pane under an active filter must still say why it is blank —
  // the reset-frame path (ring wrap) goes through the same rebuild.
  await page.fill("#logs-filter", "zzznope");
  await page.waitForTimeout(300);
  await page.tap("#logs-clear");
  await page.waitForTimeout(300);
  suite.check(
    "zero-match note survives Clear while filtering",
    (await page.evaluate(() => document.querySelector("#logs-body .log-none")?.textContent || null)) ===
      "no lines match “zzznope”"
  );
  await page.fill("#logs-filter", "");
  await page.waitForTimeout(300);
  suite.check(
    "note gone when the filter clears",
    await page.evaluate(() => !document.querySelector("#logs-body .log-none"))
  );

  await ctx.close();

  // --- desktop: the chips are the filter surface there too ------------------
  const dctx = await newContext(browser, suite, {
    viewport: { width: 1440, height: 900 },
    hasTouch: false,
    isMobile: false,
  });
  const dp = await dctx.newPage();
  await openDetail(dp, base);
  suite.check(
    "desktop: editor starts unwrapped",
    await dp.evaluate(() => !document.getElementById("editor-host").classList.contains("wrap"))
  );
  suite.check(
    "desktop: thumb bar stays hidden",
    await dp.evaluate(
      () => getComputedStyle(document.getElementById("thumb-bar")).display === "none"
    )
  );
  // Desktop keeps the side-by-side layout: Edit opens the editor in
  // place — no takeover, the file list stays put.
  await dp.evaluate(() => {
    const fi = [...document.querySelectorAll(".file-item")].find((x) => /compose/.test(x.textContent));
    if (fi) fi.click();
  });
  await dp.waitForTimeout(500);
  await dp.click("#files-edit");
  await dp.waitForTimeout(400);
  suite.check(
    "desktop: edit stays inline",
    await dp.evaluate(() => {
      const pane = document.getElementById("files-pane").getBoundingClientRect();
      return (
        !document.body.classList.contains("mobile-editing") &&
        pane.width < window.innerWidth - 1 &&
        document.querySelector(".files-side").offsetParent !== null &&
        !!document.getElementById("editor-ta").offsetParent
      );
    })
  );
  await dp.click("#files-cancel");
  await dp.waitForTimeout(300);
  await dp.click('.svc-chip-hit[data-svc="hello"]');
  await dp.waitForTimeout(500);
  suite.check(
    "desktop: chip tap filters the log stream",
    await dp.evaluate(() => {
      const hit = document.querySelector('.svc-chip-hit[data-svc="hello"]');
      return (
        hit.closest(".svc-chip").classList.contains("on") &&
        document.getElementById("logs-service").value === "hello"
      );
    })
  );
  await dp.click('.svc-chip-hit[data-svc="hello"]');
  await dp.waitForTimeout(400);
  suite.check(
    "desktop: second tap clears the filter",
    await dp.evaluate(() =>
      !document
        .querySelector('.svc-chip-hit[data-svc="hello"]')
        .closest(".svc-chip")
        .classList.contains("on")
    )
  );
  await dctx.close();
}
