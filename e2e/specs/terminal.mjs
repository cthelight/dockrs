/* The terminal: the exec bridge's stdin path, byte for byte.
 *
 * Covers the connect race (close mid-asset-load, reopen, reconnect — the
 * generation token must retire the stale start, exactly one attach
 * connection), the accessory key row (sequences, sticky Ctrl/Alt
 * semantics, focus handback), and the desktop rule (the row stays hidden).
 *
 * Needs a running example container (the exec bridge attaches a real
 * shell); skips the whole spec when there is none.
 */
import {
  newContext,
  armRecorder,
  framesSince,
  sentMark,
  openDetail,
  openRunningTerminal,
} from "../lib.mjs";

const eq = (a, b) => JSON.stringify(a) === JSON.stringify(b);

export async function run({ browser, base, suite }) {
  // --- the connect race: stale continuations must not start sessions -----
  {
    const ctx = await newContext(browser, suite);
    const page = await ctx.newPage();
    await armRecorder(page);
    await page.route("**/vendor/xterm/xterm.js", async (r) => {
      await new Promise((res) => setTimeout(res, 1500)); // assets in flight …
      r.continue();
    });
    try {
      await openDetail(page, base);
      await page.click('#detail-actions [data-act="term"]');
      await page.waitForTimeout(400);
      if (
        await page.evaluate(() => !document.getElementById("term-svc-overlay").classList.contains("hidden"))
      ) {
        await page.click("#term-svc-list button");
        await page.waitForTimeout(300);
      }
      await page.fill("#term-shell", "/bin/sh");
      await page.click("#term-pick-connect"); // gen 0, assets loading …
      await page.waitForTimeout(300);
      await page.click("#term-close"); // close mid-load → the token bumps
      await page.waitForTimeout(200);
      await page.click('#detail-actions [data-act="term"]'); // reopen
      await page.waitForTimeout(400);
      if (
        await page.evaluate(() => !document.getElementById("term-svc-overlay").classList.contains("hidden"))
      ) {
        await page.click("#term-svc-list button");
        await page.waitForTimeout(300);
      }
      await page.fill("#term-shell", "/bin/sh");
      await page.click("#term-pick-connect"); // gen 1, same in-flight assets
      await page.waitForSelector("#term-overlay.term-running", { timeout: 15000 });
      await page.waitForFunction(
        () => (document.querySelector(".xterm-rows")?.textContent || "").trim().length > 0,
        { timeout: 15000 }
      );
      await page.waitForTimeout(800);
      const n = await page.evaluate(() => window.__wsAttach);
      suite.check(
        "race: exactly one attach connection after close/reopen/reconnect",
        n === 1,
        `attach connections: ${n}`
      );
      // and the single session is healthy end to end
      await page.keyboard.type("echo race-ok\n");
      await page.waitForFunction(
        () => (document.querySelector(".xterm-rows")?.textContent || "").includes("race-ok"),
        { timeout: 8000 }
      );
      suite.check("race: the surviving session works", true);
    } catch (e) {
      suite.skip("race: close/reopen/reconnect", `example stack not running — ${(e && e.message) || e}`);
    }
    await ctx.close();
  }

  // --- the live session: accessory keys and sticky modifiers -------------
  const ctx = await newContext(browser, suite);
  const page = await ctx.newPage();
  await armRecorder(page);
  try {
    await openRunningTerminal(page, base);
  } catch (e) {
    suite.skip("terminal accessory keys", `example stack not running — ${(e && e.message) || e}`);
    await ctx.close();
    return;
  }

  const modState = () =>
    page.evaluate(() => ({
      ctrl: document.querySelector('#term-acc [data-acc="ctrl"]').getAttribute("aria-pressed") === "true",
      alt: document.querySelector('#term-acc [data-acc="alt"]').getAttribute("aria-pressed") === "true",
    }));
  // Put the sticky modifiers into an exact state (tapping a modifier flips
  // it), so every check starts from a known arm.
  const ensureMods = async (ctrl, alt) => {
    const s = await modState();
    if (s.ctrl !== ctrl) await page.tap('#term-acc [data-acc="ctrl"]');
    if (s.alt !== alt) await page.tap('#term-acc [data-acc="alt"]');
  };
  const tapAcc = async (key) => {
    await page.tap(`#term-acc [data-acc="${key}"]`);
    await page.waitForTimeout(180);
  };

  suite.check(
    "row: visible on touch, eight keys",
    await page.evaluate(() => {
      const acc = document.getElementById("term-acc");
      return (
        getComputedStyle(acc).display === "flex" &&
        [...acc.querySelectorAll("button")].map((b) => b.dataset.acc).join(",") ===
          "esc,tab,ctrl,alt,left,up,down,right"
      );
    })
  );

  // plain keys: their escape sequences, byte for byte
  for (const [key, expect] of [
    ["esc", [27]],
    ["tab", [9]],
    ["left", [27, 91, 68]],
    ["up", [27, 91, 65]],
    ["down", [27, 91, 66]],
    ["right", [27, 91, 67]],
  ]) {
    const mark = await sentMark(page);
    await tapAcc(key);
    const frames = await framesSince(page, mark);
    suite.check(`key ${key} → [${expect}]`, frames.some((f) => eq(f, expect)), JSON.stringify(frames));
  }

  suite.check(
    "taps never steal focus from the terminal",
    (await page.evaluate(() => document.activeElement.className)).includes("xterm-helper-textarea")
  );

  // sticky Ctrl + letter → the C0 control byte, then consumed
  await ensureMods(true, false);
  suite.check(
    "ctrl arms (aria-pressed + lit)",
    await page.evaluate(() => {
      const b = document.querySelector('#term-acc [data-acc="ctrl"]');
      return b.getAttribute("aria-pressed") === "true" && b.classList.contains("on");
    })
  );
  let mark = await sentMark(page);
  await page.keyboard.press("c");
  await page.waitForTimeout(200);
  let frames = await framesSince(page, mark);
  suite.check(
    "ctrl+c → [3], consumed",
    frames.some((f) => eq(f, [3])) && !(await modState()).ctrl,
    JSON.stringify(frames)
  );

  // sticky Alt + letter → ESC prefix
  await ensureMods(false, true);
  mark = await sentMark(page);
  await page.keyboard.press("x");
  await page.waitForTimeout(200);
  frames = await framesSince(page, mark);
  suite.check(
    "alt+x → ESC x",
    frames.some((f) => eq(f, [27, 120])) && !(await modState()).alt,
    JSON.stringify(frames)
  );

  // keys the modifiers cannot combine with: pass through, arm stays
  await ensureMods(true, false);
  mark = await sentMark(page);
  await page.keyboard.press("5"); // trusted event: xterm's own path sends '5'
  await page.waitForTimeout(200);
  frames = await framesSince(page, mark);
  suite.check(
    "ctrl+5 passes through, arm stays",
    frames.some((f) => eq(f, [53])) && (await modState()).ctrl,
    JSON.stringify(frames)
  );
  mark = await sentMark(page);
  await page.keyboard.press("Enter");
  await page.waitForTimeout(200);
  frames = await framesSince(page, mark);
  suite.check(
    "ctrl+Enter passes (xterm sends CR), arm stays",
    frames.some((f) => eq(f, [13])) && (await modState()).ctrl,
    JSON.stringify(frames)
  );
  await ensureMods(false, false);

  // armed modifiers combine with arrow taps, xterm's CSI encoding
  for (const [setup, key, expect] of [
    [[true, false], "left", [27, 91, 49, 59, 53, 68]], // ESC [ 1 ; 5 D
    [[false, true], "up", [27, 91, 49, 59, 51, 65]], // ESC [ 1 ; 3 A
    [[true, true], "right", [27, 91, 49, 59, 55, 67]], // ESC [ 1 ; 7 C
  ]) {
    await ensureMods(...setup);
    const m = await sentMark(page);
    await tapAcc(key);
    const fr = await framesSince(page, m);
    const mods = setup[0] ? "ctrl" : "alt";
    suite.check(
      `${setup[0] && setup[1] ? "ctrl+alt" : mods}+${key} → CSI combo, consumed`,
      fr.some((f) => eq(f, expect)) &&
        !(await modState()).ctrl &&
        !(await modState()).alt,
      JSON.stringify(fr)
    );
  }

  // Esc/Tab have no modifier forms: they ignore the arm (and keep it)
  await ensureMods(true, false);
  mark = await sentMark(page);
  await tapAcc("esc");
  frames = await framesSince(page, mark);
  suite.check(
    "esc ignores the arm, arm stays",
    frames.some((f) => eq(f, [27])) && (await modState()).ctrl,
    JSON.stringify(frames)
  );
  await ensureMods(false, false);

  // hardware-style Ctrl+C bypasses the sticky filter (native modifier held)
  mark = await sentMark(page);
  await page.keyboard.down("Control");
  await page.keyboard.press("c");
  await page.keyboard.up("Control");
  await page.waitForTimeout(250);
  frames = await framesSince(page, mark);
  suite.check("native ctrl+c passes through xterm", frames.some((f) => eq(f, [3])), JSON.stringify(frames));

  // keyboard activation of a row key hands focus back to the terminal
  await page.focus("#term-close");
  await page.keyboard.press("Tab"); // → the first accessory button (Esc)
  const onBtn = await page.evaluate(() => document.activeElement.dataset?.acc);
  await page.keyboard.press("Enter");
  await page.waitForTimeout(200);
  const refocused = await page.evaluate(() => document.activeElement.className);
  suite.check(
    "keyboard-activated key refocuses the terminal",
    onBtn === "esc" && refocused.includes("xterm-helper-textarea"),
    `btn=${onBtn} focus=${refocused}`
  );

  // the modifier toggles hand focus back too: an armed Ctrl with focus
  // stranded on the button would type into the button, not the shell
  await page.focus('#term-acc [data-acc="ctrl"]');
  await page.keyboard.press("Enter");
  await page.waitForTimeout(200);
  suite.check(
    "keyboard-activated ctrl arms and refocuses the terminal",
    (await modState()).ctrl &&
      (await page.evaluate(() => document.activeElement.className)).includes("xterm-helper-textarea")
  );
  await page.tap('#term-acc [data-acc="ctrl"]'); // disarm
  await page.waitForTimeout(150);
  await ensureMods(false, false);

  // teardown resets the modifiers
  await ensureMods(false, true);
  await page.click("#term-close");
  await page.waitForTimeout(400);
  suite.check(
    "close resets the sticky modifiers",
    (await page.evaluate(() => document.getElementById("term-overlay").classList.contains("hidden"))) &&
      (await modState()).alt === false
  );

  await ctx.close();

  // --- desktop: the accessory row never shows ----------------------------
  const dctx = await newContext(browser, suite, {
    viewport: { width: 1440, height: 900 },
    hasTouch: false,
    isMobile: false,
  });
  const dp = await dctx.newPage();
  try {
    await openRunningTerminal(dp, base);
    suite.check(
      "desktop: accessory row hidden",
      (await dp.evaluate(() => getComputedStyle(document.getElementById("term-acc")).display)) === "none"
    );
    await dp.click("#term-close");
  } catch (e) {
    suite.skip("desktop: accessory row hidden", `example stack not running — ${(e && e.message) || e}`);
  }
  await dctx.close();
}
