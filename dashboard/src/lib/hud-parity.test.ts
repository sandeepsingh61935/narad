import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const extensionSource = readFileSync(
  join(dirname(fileURLToPath(import.meta.url)), "../../../extension/extension.js"),
  "utf8",
);

const stylesheetSource = readFileSync(
  join(dirname(fileURLToPath(import.meta.url)), "../../../extension/stylesheet.css"),
  "utf8",
);

test("the Shell HUD uses the screen-state outcome sentences", () => {
  const sentences = [
    "Inserted",
    "Copied to clipboard",
    "No text field focused",
    "Cancelled",
    "Microphone unavailable",
    "Check audio settings",
  ];
  for (const sentence of sentences)
    assert.ok(extensionSource.includes(sentence), `missing HUD sentence: ${sentence}`);
});

test("right-click opens the dot menu and does not hide", () => {
  const start = extensionSource.indexOf("button === Clutter.BUTTON_SECONDARY");
  assert.ok(start >= 0, "missing secondary-button branch");
  const end = extensionSource.indexOf("button !== Clutter.BUTTON_PRIMARY", start);
  assert.ok(end > start, "secondary-button branch does not end before primary");
  const branch = extensionSource.slice(start, end);
  assert.equal(branch.includes("_onHideClick"), false);
  assert.match(branch, /_menu\.open\(/);

  const literals = [
    "plain",
    "clean",
    "email",
    "bullet",
    "code",
    "Open dashboard",
    "Pause history",
    "Hide HUD",
    "Quit",
    "gio launch dev.narad.Dashboard",
    "systemctl --user stop narad.service",
  ];
  for (const literal of literals)
    assert.ok(extensionSource.includes(literal), `missing ${literal}`);
  assert.equal(extensionSource.includes("systemctl --user disable"), false);
  assert.match(
    extensionSource,
    /<property name="Mode" type="s" access="readwrite"\/>/,
  );
  assert.match(
    extensionSource,
    /<method name="SelectionCommand"\/>/,
  );
});

test("right-click menu includes keycap accelerators for modes", () => {
  assert.match(extensionSource, /Ctrl\+Alt\+1/);
  assert.match(extensionSource, /Ctrl\+Alt\+2/);
  assert.match(extensionSource, /Ctrl\+Alt\+3/);
  assert.match(extensionSource, /Ctrl\+Alt\+4/);
  assert.match(extensionSource, /Ctrl\+Alt\+5/);
  assert.match(extensionSource, /narad-hud-keycap/);
});

test("clean mode is in right-click menu with accelerator and selection mode is supported", () => {
  assert.match(extensionSource, /clean:\s*'Ctrl\+Alt\+2'/);
  assert.match(extensionSource, /'plain',\s*'clean',\s*'email',\s*'bullet',\s*'code'/);
  assert.match(extensionSource, /<method name="SelectionCommand"\/>/);
});

test("right-click menu dynamically updates Pause history label", () => {
  assert.match(extensionSource, /Resume history/);
  assert.match(extensionSource, /_syncDotMenuPause/);
});

test("processing anchor state does not rely on color alone", () => {
  const procStart = extensionSource.indexOf("case 'processing':");
  assert.ok(procStart >= 0, "missing processing case");
  const procEnd = extensionSource.indexOf("case 'inserted':", procStart);
  assert.ok(procEnd > procStart, "processing case does not end before inserted");
  const procBlock = extensionSource.slice(procStart, procEnd);
  assert.match(procBlock, /emblem-synchronizing-symbolic/);
  assert.match(procBlock, /_setAnchorChild\(this\._anchorIcon\)/);
});

test("HUD instantiates exactly 16 vocal frequency response wave bars (FR-DOT-2, R1)", () => {
  // Loop bounds or constant for 16 bars
  assert.match(
    extensionSource,
    /(?:for\s*\(\s*let\s+i\s*=\s*0;\s*i\s*<\s*(?:16|NUM_WAVE_BARS);\s*i\+\+\)|(?:const|let|var)\s+NUM_(?:WAVE_)?BARS\s*=\s*16)/,
    "missing 16-bar generation loop or NUM_WAVE_BARS constant",
  );
  // Widget class for wave bars
  assert.match(
    extensionSource,
    /style_class:\s*['"][^'"]*narad-hud-wave-bar[^'"]*['"]/,
    "missing narad-hud-wave-bar style class on wave bars",
  );
  // Level signal handler iterates across wave bars
  assert.match(
    extensionSource,
    /_waveBars\.length/,
    "level handler must iterate across _waveBars array",
  );
});

test("active HUD displays zero textual transcription or elapsed timer clutter (FR-DOT-2, FR-DOT-5, R1)", () => {
  const listenStart = extensionSource.indexOf("case 'listening':");
  const procStart = extensionSource.indexOf("case 'processing':");
  assert.ok(listenStart >= 0 && procStart > listenStart);
  const listenBlock = extensionSource.slice(listenStart, procStart);

  // Must not set mode text in listening pill
  assert.equal(
    /this\._pillPrimary\.text\s*=\s*`\$\{this\._mode/.test(listenBlock),
    false,
    "listening state must not display mode string in HUD pill",
  );
  // Must not display elapsed timer in listening pill
  assert.equal(
    listenBlock.includes("0:00"),
    false,
    "listening state must not display '0:00' timer in HUD pill",
  );
  assert.equal(
    listenBlock.includes("_startElapsed()"),
    false,
    "listening state must not invoke _startElapsed() in HUD pill",
  );

  // Partial transcript must not overwrite HUD primary label
  const partialStart = extensionSource.indexOf("_onPartialTranscript(");
  if (partialStart >= 0) {
    const partialEnd = extensionSource.indexOf("}", partialStart);
    const partialBlock = extensionSource.slice(partialStart, partialEnd + 1);
    assert.equal(
      partialBlock.includes("this._pillPrimary.text"),
      false,
      "partial transcript must not be written to HUD pill label",
    );
  }
});

test("active HUD contains zero stop/discard button clutter (FR-DOT-2, R1)", () => {
  // In extension.js
  assert.equal(
    extensionSource.includes("■ Stop & Insert"),
    false,
    "active HUD must not instantiate '■ Stop & Insert' button label",
  );
  assert.equal(
    extensionSource.includes("× Discard"),
    false,
    "active HUD must not instantiate '× Discard' button label",
  );

  const listenStart = extensionSource.indexOf("case 'listening':");
  const procStart = extensionSource.indexOf("case 'processing':");
  assert.ok(listenStart >= 0 && procStart > listenStart);
  const listenBlock = extensionSource.slice(listenStart, procStart);
  assert.equal(
    listenBlock.includes("_stopBtn.visible = true"),
    false,
    "listening state must not show stop button",
  );
  assert.equal(
    listenBlock.includes("_discardBtn.visible = true"),
    false,
    "listening state must not show discard button",
  );

  // In stylesheet.css
  assert.equal(
    stylesheetSource.includes("#narad-stop-btn"),
    false,
    "stylesheet must not define legacy #narad-stop-btn",
  );
  assert.equal(
    stylesheetSource.includes("#narad-discard-btn"),
    false,
    "stylesheet must not define legacy #narad-discard-btn",
  );
});

test("stylesheet adheres to Libadwaita dark visual system and Adwaita Blue accent (ADR-006, R1)", () => {
  // Adwaita Blue accent #3584e4 present for wave bars and active accents
  assert.match(
    stylesheetSource,
    /#3584e4/,
    "stylesheet must include Adwaita Blue accent #3584e4",
  );

  // Verify wave bars use Adwaita Blue
  const waveBarIndex = stylesheetSource.indexOf(".narad-hud-wave-bar");
  assert.ok(waveBarIndex >= 0, "missing .narad-hud-wave-bar selector");
  const waveBarEnd = stylesheetSource.indexOf("}", waveBarIndex);
  const waveBarBlock = stylesheetSource.slice(waveBarIndex, waveBarEnd);
  assert.match(
    waveBarBlock,
    /#3584e4/,
    "wave bars must use Adwaita Blue #3584e4",
  );

  // No legacy saffron accent in HUD
  assert.equal(
    stylesheetSource.includes("#e08a1e"),
    false,
    "stylesheet must not retain legacy saffron #e08a1e accent",
  );

  // Libadwaita dark surface background tokens
  assert.match(stylesheetSource, /#252423|#2d2c2b|#1e1d1c/, "missing Libadwaita dark surface background");
  // Live border rule (not comment-only #4c4a48)
  assert.match(
    stylesheetSource,
    /border(?:-color)?:\s*[^;]*rgba\(\s*255\s*,\s*255\s*,\s*255\s*,\s*0\.08\s*\)/,
    "missing live Libadwaita border token rgba(255, 255, 255, 0.08)",
  );

  // Geometry: 36px height capsule and 28px anchor
  assert.match(stylesheetSource, /height:\s*36px/, "capsule must specify 36px height");
  assert.match(stylesheetSource, /(?:width|min-width):\s*28px/, "anchor must specify 28px dimension");
});

test("HUD manages transitions for idle, listening, processing, and transient outcome states (FR-DOT-2, R1)", () => {
  const applyStateStart = extensionSource.indexOf("_applyState(state)");
  assert.ok(applyStateStart >= 0, "missing _applyState method");
  const applyStateEnd = extensionSource.indexOf("    _scheduleIdle(", applyStateStart);
  assert.ok(applyStateEnd > applyStateStart, "_applyState must precede _scheduleIdle");
  const applyStateBlock = extensionSource.slice(applyStateStart, applyStateEnd);

  // Base reset must restore primary visibility so outcome/paused labels show
  // after listening/processing hid them (review finding).
  const listenCaseIdx = applyStateBlock.indexOf("case 'listening':");
  assert.ok(listenCaseIdx > 0, "listening case missing in _applyState");
  const baseReset = applyStateBlock.slice(0, listenCaseIdx);
  assert.match(
    baseReset,
    /this\._pillPrimary\.visible\s*=\s*true/,
    "_applyState base reset must restore _pillPrimary.visible = true",
  );

  // All required states handled in switch
  const expectedStates = [
    "case 'idle':",
    "case 'listening':",
    "case 'processing':",
    "case 'inserted':",
    "case 'copied':",
    "case 'cancelled':",
    "case 'error':",
  ];
  for (const st of expectedStates) {
    assert.ok(applyStateBlock.includes(st), `_applyState missing state handler: ${st}`);
  }

  // Listening state reveals waveform
  const listenIdx = applyStateBlock.indexOf("case 'listening':");
  const procIdx = applyStateBlock.indexOf("case 'processing':");
  const listenBlock = applyStateBlock.slice(listenIdx, procIdx);
  assert.match(
    listenBlock,
    /this\._wave\.visible\s*=\s*true/,
    "listening state must make waveform visible",
  );

  // Transient outcome states schedule auto-return to idle
  const outcomeStates = ["inserted", "copied", "cancelled"];
  for (const outcome of outcomeStates) {
    const outcomeIdx = applyStateBlock.indexOf(`case '${outcome}':`);
    const nextCase = applyStateBlock.indexOf("case ", outcomeIdx + 10);
    const block = applyStateBlock.slice(outcomeIdx, nextCase > 0 ? nextCase : undefined);
    assert.match(
      block,
      /_scheduleIdle/,
      `outcome state '${outcome}' must call _scheduleIdle for transient pulse`,
    );
  }
});

test("extension enforces input source switching and crash watchdog recovery contract", () => {
  assert.match(extensionSource, /originalInputSource/);
  assert.match(extensionSource, /_activateNaradInputSource/);
  assert.match(extensionSource, /_restoreOriginalInputSource/);
  assert.match(extensionSource, /_syncInputSource/);

  // Activates narad on listening/recording
  const syncStart = extensionSource.indexOf("_syncInputSource(state) {");
  assert.ok(syncStart >= 0, "missing _syncInputSource definition");
  // Robust delimiter using outer method closing brace
  const syncEnd = extensionSource.indexOf("\n    }\n", syncStart);
  assert.ok(syncEnd > syncStart, "_syncInputSource closing brace must be found");
  const syncFn = extensionSource.slice(syncStart, syncEnd);
  assert.match(syncFn, /listening/);
  assert.match(syncFn, /_activateNaradInputSource/);

  // Restores on idle, cancelled, inserted
  assert.match(syncFn, /idle/);
  assert.match(syncFn, /cancelled/);
  assert.match(syncFn, /inserted/);
  assert.match(syncFn, /_restoreOriginalInputSource/);

  // Watchdog restores on daemon vanishing (crash or unexpected disconnect)
  const vanishStart = extensionSource.indexOf("_onDaemonVanished() {");
  const vanishEnd = extensionSource.indexOf("_disconnectProxySignals()", vanishStart);
  assert.ok(vanishStart >= 0 && vanishEnd > vanishStart);
  const vanishBlock = extensionSource.slice(vanishStart, vanishEnd);
  assert.match(vanishBlock, /this\._restoreOriginalInputSource\(\)/);

  // Restores on extension disable
  const disableStart = extensionSource.indexOf("disable()");
  const disableBlock = extensionSource.slice(disableStart, disableStart + 120);
  assert.match(disableBlock, /this\._restoreOriginalInputSource\(\)/);
});

test("preserves existing hotkeys for toggle and cancel", () => {
  assert.match(extensionSource, /Ctrl\+Alt\+Space/);
  assert.match(extensionSource, /_bindEsc/);
  assert.match(extensionSource, /_unbindEsc/);
  assert.match(extensionSource, /_onEscCancel/);
});
