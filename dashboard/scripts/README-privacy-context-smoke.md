# Privacy context Chrome smoke

Headless Chrome smoke for `/settings/privacy` with a mock Tauri `invoke`.

## What it proves

1. After `load_config`, the harvest switch is enabled.
2. Toggling harvest off calls `save_config` with `context.harvest_enabled: false`.
3. Adding project folder `/tmp/narad-smoke-proj` and blurring saves that path in `context.project_dirs`.

Stub binds `window.__TAURI_INTERNALS__.invoke` (Tauri v2 / `@tauri-apps/api/core`).

## Run

```bash
# terminal 1
cd dashboard && bun run dev -- --host 127.0.0.1

# terminal 2 (repo root or dashboard)
bun dashboard/scripts/privacy-context-smoke.mjs
# or: bun scripts/privacy-context-smoke.mjs
```

Expect `OK` and exit 0. Playwright is not a package.json dependency; the script imports `playwright` or falls back to bun’s install cache. Uses system Chrome when present (`/usr/bin/google-chrome`).

Optional: `NARAD_SMOKE_BASE`, `CHROME_PATH`.
