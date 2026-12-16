# Narad dashboard

Tauri v2 + SvelteKit (SPA) desktop shell. Thin client over the `naradd` session D-Bus API (`dev.narad.Daemon`).

Includes master-detail History, Stats, speech Models catalog/downloads, HUD preview, and Settings (Hotkeys, Audio, Profiles, Dictionary, Privacy, About).

## Prerequisites

- Rust toolchain (`cargo`)
- [Bun](https://bun.sh) 1.4+
- Linux Tauri deps: webkit2gtk, rsvg2 — see [Tauri Linux prerequisites](https://tauri.app/start/prerequisites/)
- `naradd` running on the session bus for live history data

## Setup

```bash
cd dashboard
bun install
```

## Develop

```bash
cd dashboard
bun run tauri dev
# or: cargo tauri dev   # after `bun install` so @tauri-apps/cli is available
```

Frontend alone (no native shell / no D-Bus invoke):

```bash
bun run dev
```

## Build

```bash
bun run tauri build
```

## Architecture note

Rust commands connect to the session bus via `narad-dbus` (`list_history`, `reinsert_entry`, `delete_entries`).
Copy uses the webview Clipboard API. Do not invent D-Bus methods here — extend `crates/narad-dbus` first.
