# Product

<!-- impeccable:product-schema 1 -->

## Platform

adaptive

## Users

Primary audience for this design pass: **broader GNOME desktop users** on Linux (Fedora/GNOME Wayland target), who want system-wide voice-to-text without leaving the focused app. Typical situation: typing into mail, chat, docs, or code; hands on keyboard; low patience for setup friction.

Secondary (product owner / power user): heavy hotkey dictation all day; dashboard mainly for history, models, and settings.

## Product Purpose

Narad is a **local, universal voice-to-text** tool: speak anywhere on the desktop; text appears at the cursor of the focused app. Success is text landing before the user notices a wait, with clear feedback that recording started, stopped, and where the text went — without audio or transcripts leaving the machine.

## Positioning

Everything runs on-device. The only network use is an explicit, user-initiated model download. The primary product chrome is a **minimalist floating audio-frequency waveform HUD** (Libadwaita dark + Adwaita Blue), with a quiet Tauri CSD dashboard as archive/control room; most usage never opens the dashboard.

## Surface decision (2026-10-18)

- **Behavior authority:** `docs/REQUIREMENTS.md` and `docs/DESIGN.md`. Phase order: `docs/ROADMAP.md`.
- **Visual authority:** Libadwaita dark tokens (`--bg: oklch(21% 0.01 72)`, `--surface: oklch(24.5% 0.01 72)`), Adwaita Blue accent (`oklch(70% 0.125 250)` / sRGB `#3584e4`), bundled offline IBM Plex typography, and the ~28px circular anchor expanding into a ~140px × 36px 16-band vocal frequency capsule (`brand-spec.md`, `DESIGN-HANDOFF.md`, ADR-006, ADR-0011).
- **Chosen floating surface:** Compact ~28px circular anchor expanding into an ultra-minimalist ~140px × 36px audio-frequency waveform capsule while active (zero text, zero buttons, zero timer). Adwaita Blue accent, warm charcoal. No glow, no glass, 1px planar rules. Text is emitted directly at the cursor via IBus.
- **Impeccable:** Operate mode. `shape` only before a new phase surface. `distill`, `critique`, and `audit` after that surface reads live data. Do not run `bolder`, `delight`, or `overdrive`.

## Operating Context

- OS/desktop: Linux — Fedora 44, GNOME 50 on Wayland (v1); other desktops later.
- Surfaces: GNOME Shell extension (floating HUD, hotkey UX) + Tauri v2 / Svelte CSD dashboard + CLI; Rust daemon owns state and inference over D-Bus.
- UX behavior authority: `docs/DESIGN.md`. Libadwaita dark visual system and ADR-006 define the visual contract.

## Capabilities and Constraints

- Local-only; near-zero idle CPU; memory bounded and user-controllable.
- Hold vs tap dictation; Esc cancels; clipboard fallback when no text field focused.
- Floating HUD states: idle (compact 28px anchor); listening (expanded 140px 16-band vocal frequency response waveform); processing (gentle wave pulse); inserted/copied/cancelled/error outcome pulse. Zero text clutter.
- Dashboard is the archive and control room. Phase 2 shows History, Stats, and Settings. Models ships in Phase 3. Local LLM cleanup waits for Phase 4 (all dictation uses the unified clean + deterministic ITN pipeline).

## Brand Commitments

- Name: Narad.
- Voice: plain, short, sentence case; no hype; buttons are verbs; errors say what happened and what to do (`docs/DESIGN.md` §6).

## Evidence on Hand

- Specs: `docs/REQUIREMENTS.md`, `docs/ARCHITECTURE.md`, `docs/ROADMAP.md`, `docs/DESIGN.md`, `GLOSSARY.md`.
- HUD: `extension/`. Dashboard: `dashboard/` (Tauri + Svelte CSD). History, stats, dictionary, audio, and privacy read the daemon or config.
- Design prototype source of truth: `/home/sandy/Downloads/Narad-voice-utility-UI/` (`brand-spec.md`, `DESIGN-HANDOFF.md`, `DESIGN-MANIFEST.json`, `critique.json`).

## Product Principles

1. The floating HUD is the product; the dashboard is secondary.
2. Feedback before latency — status must be obvious within a blink.
3. Keyboard first; never block the dictation path with modals.
4. Trust is visible: local-only, models, and utterance fate are discoverable.
5. Progressive disclosure: defaults work; advanced options stay out of the way.

## Accessibility & Inclusion

Status never by color alone (icon, shape, or label). Visible focus, comfortable targets including the HUD anchor, reduced-motion alternative for listening waveform/pulse, screen-reader announcements for recording start/stop and insertion result. Content stress cases include Hindi/Devanagari, Hinglish, and long dictations.
