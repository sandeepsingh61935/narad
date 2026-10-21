#!/usr/bin/env bun
/**
 * Privacy Context Chrome smoke — mock Tauri invoke via __TAURI_INTERNALS__.
 *
 * Proves: harvest switch enables after load_config; toggle off → save with
 * harvest_enabled: false; add absolute project dir → save includes it.
 *
 * Usage (Vite must already be on http://127.0.0.1:1420):
 *   bun dashboard/scripts/privacy-context-smoke.mjs
 *   # or: node dashboard/scripts/privacy-context-smoke.mjs  (needs playwright resolvable)
 *
 * Exit 0 + prints OK when both save assertions hold; else exit ≠0.
 */

import { readdirSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { access } from "node:fs/promises";

const BASE = process.env.NARAD_SMOKE_BASE ?? "http://127.0.0.1:1420";
const PRIVACY_URL = `${BASE}/settings/privacy`;
const PROJECT_DIR = "/tmp/narad-smoke-proj";
const TIMEOUT_MS = 30_000;

/** Mirror dashboard/src/lib/config.ts defaultConfig() — full DashboardConfig shape. */
function defaultConfig() {
  return {
    activation: {
      dictate_hotkey: "Ctrl+Alt+Space",
      paste_last_hotkey: "Ctrl+Alt+V",
      undo_last_hotkey: "Ctrl+Alt+Z",
      selection_hotkey: "Ctrl+Alt+R",
      mode_hotkeys_enabled: true,
      hold_tap_threshold_ms: 250,
      wake_word_enabled: false,
      wake_word_phrase: "hey narad",
    },
    audio: {
      sounds_enabled: true,
      auto_stop_silence_secs: 2,
      max_duration_secs: 300,
      input_target: "",
      noise_suppression: false,
    },
    general: {
      active_mode: "plain",
    },
    models: {
      asr_english: "parakeet-ctc-110m-int8",
    },
    history: {
      retain_audio: false,
      text_retention_days: null,
      audio_retention_days: null,
    },
    replacements: [],
    vocabulary: [],
    profiles: [],
    context: {
      harvest_enabled: true,
      project_dirs: [],
    },
  };
}

async function loadPlaywright() {
  try {
    return await import("playwright");
  } catch {
    // Script lives under dashboard/ (has package.json) — resolve bun global cache.
    const cache = join(homedir(), ".bun/install/cache");
    let entries;
    try {
      entries = readdirSync(cache).filter(
        (e) =>
          e.startsWith("playwright@") &&
          !e.startsWith("playwright-core") &&
          !e.startsWith("playwright-chromium"),
      );
    } catch {
      entries = [];
    }
    entries.sort();
    const latest = entries.at(-1);
    if (!latest) {
      throw new Error(
        "playwright not found. One-shot: bunx playwright install chromium\n" +
          "Then re-run, or ensure playwright is in bun's install cache.",
      );
    }
    return await import(join(cache, latest, "index.js"));
  }
}

async function chromeExecutable() {
  for (const path of [
    process.env.CHROME_PATH,
    "/usr/bin/google-chrome",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
  ]) {
    if (!path) continue;
    try {
      await access(path);
      return path;
    } catch {
      /* try next */
    }
  }
  return undefined;
}

function configFromSave(payload) {
  if (payload == null) return null;
  if (typeof payload === "object" && payload.config != null) return payload.config;
  return payload;
}

async function waitForSaves(page, predicate, label) {
  const deadline = Date.now() + TIMEOUT_MS;
  while (Date.now() < deadline) {
    const saves = await page.evaluate(() => window.__NARAD_SMOKE_SAVES__ ?? []);
    const configs = saves.map(configFromSave).filter(Boolean);
    if (predicate(configs, saves)) return { saves, configs };
    await page.waitForTimeout(100);
  }
  const saves = await page.evaluate(() => window.__NARAD_SMOKE_SAVES__ ?? []);
  throw new Error(
    `${label}: timed out. saves=${JSON.stringify(saves, null, 2)}`,
  );
}

async function main() {
  const { chromium } = await loadPlaywright();
  const executablePath = await chromeExecutable();

  const browser = await chromium.launch({
    headless: true,
    executablePath,
  });

  try {
    const page = await browser.newPage();

    // @tauri-apps/api/core invoke → window.__TAURI_INTERNALS__.invoke (Tauri v2)
    await page.addInitScript((cfg) => {
      window.__NARAD_SMOKE_SAVES__ = [];
      window.__TAURI_INTERNALS__ = {
        invoke: async (cmd, args) => {
          if (cmd === "load_config") return structuredClone(cfg);
          if (cmd === "session_status") return { paused: false };
          if (cmd === "save_config") {
            window.__NARAD_SMOKE_SAVES__.push(args?.config ?? args);
            return null;
          }
          if (cmd === "set_paused") return null;
          if (cmd === "delete_all_history") return null;
          throw new Error(`unexpected invoke: ${cmd}`);
        },
      };
    }, defaultConfig());

    await page.goto(PRIVACY_URL, { waitUntil: "networkidle", timeout: TIMEOUT_MS });

    const harvestSwitch = page.getByRole("switch", {
      name: "Harvest on-screen context",
    });
    await harvestSwitch.waitFor({ state: "visible", timeout: TIMEOUT_MS });
    await page.waitForFunction(
      () => {
        const el = document.querySelector(
          'button[role="switch"][aria-label="Harvest on-screen context"]',
        );
        return el != null && !el.disabled;
      },
      { timeout: TIMEOUT_MS },
    );

    const checked = await harvestSwitch.getAttribute("aria-checked");
    if (checked !== "true") {
      throw new Error(`expected harvest aria-checked=true after load, got ${checked}`);
    }

    // 1) Toggle harvest off → save with harvest_enabled: false
    await harvestSwitch.click();
    const afterToggle = await waitForSaves(
      page,
      (configs) => configs.some((c) => c.context?.harvest_enabled === false),
      "harvest toggle save",
    );
    const harvestSave = afterToggle.configs.find(
      (c) => c.context?.harvest_enabled === false,
    );
    console.log(
      "save[harvest_off]",
      JSON.stringify({
        harvest_enabled: harvestSave.context.harvest_enabled,
        project_dirs: harvestSave.context.project_dirs,
      }),
    );

    // 2) Add absolute project dir → save includes it
    await page.getByRole("button", { name: "Add", exact: true }).click();
    const folderInput = page.getByRole("textbox", { name: "Project folder 1" });
    await folderInput.waitFor({ state: "visible", timeout: TIMEOUT_MS });
    await folderInput.fill(PROJECT_DIR);
    await folderInput.blur();

    const afterDir = await waitForSaves(
      page,
      (configs) =>
        configs.some(
          (c) =>
            Array.isArray(c.context?.project_dirs) &&
            c.context.project_dirs.includes(PROJECT_DIR),
        ),
      "project dir save",
    );
    const dirSave = afterDir.configs.find((c) =>
      c.context?.project_dirs?.includes(PROJECT_DIR),
    );
    console.log(
      "save[project_dir]",
      JSON.stringify({
        harvest_enabled: dirSave.context.harvest_enabled,
        project_dirs: dirSave.context.project_dirs,
      }),
    );

    const allSaves = await page.evaluate(() => window.__NARAD_SMOKE_SAVES__ ?? []);
    const hasHarvestOff = allSaves.some((s) => {
      const c = s?.context ?? s;
      return c?.harvest_enabled === false;
    });
    // Saves store config object directly (args.config pushed in stub)
    const hasProjectDir = allSaves.some((s) => {
      const c = s?.context ? s : s;
      return Array.isArray(c?.project_dirs) && c.project_dirs.includes(PROJECT_DIR)
        || Array.isArray(c?.context?.project_dirs) &&
          c.context.project_dirs.includes(PROJECT_DIR);
    });

    if (!hasHarvestOff || !hasProjectDir) {
      throw new Error(
        `assertions failed harvestOff=${hasHarvestOff} projectDir=${hasProjectDir} saves=${JSON.stringify(allSaves)}`,
      );
    }

    console.log("OK");
    console.log(
      `evidence: ${allSaves.length} save_config call(s); harvest_enabled:false observed; project_dirs includes ${PROJECT_DIR}`,
    );
  } finally {
    await browser.close();
  }
}

main().catch((err) => {
  console.error("FAIL", err instanceof Error ? err.message : err);
  process.exit(1);
});
