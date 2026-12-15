<script lang="ts">
  import { onMount } from "svelte";
  import { invoke, isTauri } from "@tauri-apps/api/core";
  import { ACTIVE_MODES, defaultConfig, type DashboardConfig } from "$lib/config";
  import { cleanDictionaryPairs, validateDictionaryPair } from "$lib/dictionary";
  import {
    displayText,
    formatDuration,
    formatTime,
    type HistoryEntry,
    type TextView,
  } from "$lib/history";
  import {
    filterCacheKey,
    isFilterNarrowed,
    prepareHistoryFilter,
  } from "$lib/history-search";
  import { historyScreen } from "$lib/screen-state";
  import { toast } from "$lib/toast.svelte";
  import { saveDashboardConfig } from "$lib/settings-form";

  const PAGE_SIZE = 50;
  const WAVE_HEIGHTS = [
    18, 22, 14, 28, 46, 62, 40, 55, 70, 48, 36, 58, 80, 64, 42, 30, 52, 74, 88, 60,
    44, 38, 66, 72, 50, 34, 48, 77, 90, 68, 41, 29, 33, 57, 63, 45, 26, 20, 49, 71,
    84, 59, 37, 24, 31, 54, 47, 22,
  ];

  const FILTER_MODES = ["All modes", ...ACTIVE_MODES];

  type SessionStatus = {
    paused: boolean;
    mode: string;
  };

  const SEED_ENTRIES: HistoryEntry[] = [
    {
      id: 1,
      created_at: Date.now() - 1000 * 60 * 38,
      duration_ms: 18000,
      mode: "plain",
      src_lang: "en",
      dst_lang: "en",
      asr_model: "parakeet-ctc-110m-int8",
      mt_model: null,
      llm_model: null,
      app_id: "org.gnome.TextEditor",
      raw_text:
        "um the patch drops the legacy ioctl path uh after the refactor d-r-m ioctl kernel is the only entry that still takes the unlocked mutex. keep the lock order, crtc then plane.",
      final_text:
        "The patch drops the legacy ioctl path. After the refactor, drm_ioctl_kernel is the only entry that still takes the unlocked mutex. Keep the lock order: crtc, then plane.",
      insert_status: "success",
      cleanup_flagged: false,
      audio_path: "/var/tmp/narad/audio-1.wav",
      pinned: true,
      kind: "dictation",
      tags: ["kernel", "drm", "review"],
    },
    {
      id: 2,
      created_at: Date.now() - 1000 * 60 * 180,
      duration_ms: 9000,
      mode: "plain",
      src_lang: "en",
      dst_lang: "en",
      asr_model: "parakeet-ctc-110m-int8",
      mt_model: null,
      llm_model: null,
      app_id: "org.gnome.Builder",
      raw_text:
        "reviewer note the fence lifetime is tied to the crtc not the plane do not free it in atomic destroy state",
      final_text:
        "Reviewer note: the fence lifetime is tied to the crtc, not the plane. Do not free it in atomic_destroy_state.",
      insert_status: "skipped",
      cleanup_flagged: false,
      audio_path: null,
      pinned: false,
      kind: "dictation",
      tags: ["builder", "fence"],
    },
    {
      id: 3,
      created_at: Date.now() - 1000 * 60 * 60 * 24,
      duration_ms: 11000,
      mode: "email",
      src_lang: "en",
      dst_lang: "en",
      asr_model: "parakeet-ctc-110m-int8",
      mt_model: null,
      llm_model: null,
      app_id: "org.gnome.Notes",
      raw_text:
        "ship hold to talk as the default. tap to toggle stays in settings for long passages. history stays on this machine.",
      final_text:
        "Ship hold-to-talk as the default. Tap to toggle stays in Settings for long passages. History stays on this machine.",
      insert_status: "success",
      cleanup_flagged: false,
      audio_path: "/var/tmp/narad/audio-3.wav",
      pinned: false,
      kind: "dictation",
      tags: ["settings", "audio"],
    },
    {
      id: 4,
      created_at: Date.now() - 1000 * 60 * 60 * 48,
      duration_ms: 6000,
      mode: "code",
      src_lang: "en",
      dst_lang: "en",
      asr_model: "parakeet-ctc-110m-int8",
      mt_model: null,
      llm_model: null,
      app_id: "org.gnome.Terminal",
      raw_text: "git commit message fix release the fence with the crtc",
      final_text: 'git commit -m "fix: release the fence with the crtc"',
      insert_status: "success",
      cleanup_flagged: false,
      audio_path: null,
      pinned: false,
      kind: "dictation",
      tags: ["git"],
    },
    {
      id: 5,
      created_at: Date.now() - 1000 * 60 * 60 * 52,
      duration_ms: 14000,
      mode: "plain",
      src_lang: "en",
      dst_lang: "en",
      asr_model: "parakeet-ctc-110m-int8",
      mt_model: null,
      llm_model: null,
      app_id: "org.gnome.TextEditor",
      raw_text:
        "narad should stay out of the way. the anchor is enough until the shortcut is held. no account no upload no background listener.",
      final_text:
        "Narad should stay out of the way. The anchor is enough until the shortcut is held. No account, no upload, no background listener.",
      insert_status: "skipped",
      cleanup_flagged: false,
      audio_path: null,
      pinned: false,
      kind: "dictation",
      tags: ["privacy"],
    },
    {
      id: 6,
      created_at: Date.now() - 1000 * 60 * 60 * 120,
      duration_ms: 26000,
      mode: "bullet",
      src_lang: "en",
      dst_lang: "en",
      asr_model: "parakeet-ctc-110m-int8",
      mt_model: null,
      llm_model: null,
      app_id: "org.gnome.TextEditor",
      raw_text:
        "use a libadwaita split view for the archive. sidebar for history, speech models, custom words, and settings. keep the transcript near 65 characters so a dictated paragraph stays readable.",
      final_text:
        "Use a Libadwaita split view for the archive. Sidebar for History, Speech models, Custom words, and Settings. Keep the transcript near 65 characters so a dictated paragraph stays readable.",
      insert_status: "success",
      cleanup_flagged: false,
      audio_path: "/var/tmp/narad/audio-6.wav",
      pinned: false,
      kind: "dictation",
      tags: ["design", "libadwaita"],
    },
  ];

  let query = $state("");
  let appliedQuery = $state("");
  let fromDay = $state("");
  let toDay = $state("");
  let modeFilter = $state("");
  let appFilter = $state("");
  let langFilter = $state("");
  let appliedNarrowed = $state(false);
  let entries = $state<HistoryEntry[]>([]);
  let loading = $state(true);
  let reachable = $state(true);
  let paused = $state(false);
  let mode = $state("plain");
  let modelId = $state("parakeet-ctc-110m-int8");

  let selectedId = $state<number | null>(null);
  let textView = $state<TextView>("final");
  let actionBusy = $state(false);

  // Add-to-dictionary (Custom words) dialog & inline selection state
  let dictOpen = $state(false);
  let dictWord = $state("");
  let dictSpoken = $state("");
  let dictError = $state("");
  let dictSaving = $state(false);
  let dictWordEl: HTMLInputElement | null = $state(null);
  let bodyEl: HTMLElement | null = $state(null);
  let transcriptWrapEl: HTMLElement | null = $state(null);
  let selectedTranscriptText = $state("");
  let floatPos = $state<{ x: number; y: number } | null>(null);
  let pendingDictSelection = "";

  // Audio player state
  type DecodedClip = { buffer: AudioBuffer; peaks: number[]; gain: number };
  const CLIP_CACHE_MAX = 6;
  const clipCache = new Map<number, DecodedClip>();

  let isPlaying = $state(false);
  let isScrubbing = $state(false);
  let hoverPercent = $state<number | null>(null);
  let liveEnergy = $state(0);
  let playheadSeconds = $state(0);
  let playheadPercent = $state(0);
  let activeClipPeaks = $state<number[] | null>(null);
  let activeClipDurationSec = $state<number | null>(null);
  let playbackTimer: ReturnType<typeof setInterval> | null = null;
  let playbackRaf: number | null = null;
  let audioCtx: AudioContext | null = null;
  let gainNode: GainNode | null = null;
  let compressorNode: DynamicsCompressorNode | null = null;
  let analyserNode: AnalyserNode | null = null;
  let analyserBuf: Uint8Array<ArrayBuffer> | null = null;
  let activeSource: AudioBufferSourceNode | null = null;
  let playbackStartCtxTime = 0;
  let preloadTimer: ReturnType<typeof setTimeout> | null = null;
  let searchDebounce: ReturnType<typeof setTimeout> | null = null;
  let metaLoaded = false;

  const screen = $derived(
    historyScreen({
      loading,
      reachable,
      paused,
      mode,
      modelId,
      query: appliedQuery,
      narrowed: appliedNarrowed,
      rows: entries,
      selectedId,
      textView,
    }),
  );

  const selectedEntry = $derived(
    selectedId != null ? entries.find((e) => e.id === selectedId) : entries[0],
  );

  const displayedText = $derived(
    selectedEntry ? displayText(selectedEntry, textView) : "",
  );

  const wordsCount = $derived(
    displayedText.trim() === "" || displayedText === "(empty)"
      ? 0
      : displayedText.trim().split(/\s+/).length,
  );

  const waveBars = $derived(activeClipPeaks ?? WAVE_HEIGHTS);
  const previewPercent = $derived(isScrubbing ? playheadPercent : hoverPercent);
  const previewSeconds = $derived.by(() => {
    if (previewPercent === null || !selectedEntry) return 0;
    const dur = activeClipDurationSec ?? selectedEntry.duration_ms / 1000;
    return (previewPercent / 100) * Math.max(0.1, dur);
  });

  function fmtClock(sec: number): string {
    const s = Math.max(0, Math.floor(sec));
    return Math.floor(s / 60) + ":" + String(s % 60).padStart(2, "0");
  }

  const APP_NAME_MAP: Record<string, string> = {
    antigravity: "Antigravity",
    "google-chrome": "Google Chrome",
    chromium: "Chromium",
    firefox: "Firefox",
    "org.mozilla.firefox": "Firefox",
    "org.gnome.texteditor": "Text Editor",
    "org.gnome.builder": "Builder",
    "org.gnome.terminal": "Terminal",
    "org.gnome.ptyxis": "Ptyxis",
    "org.gnome.notes": "Notes",
    "com.visualstudio.code": "VS Code",
    code: "VS Code",
    cursor: "Cursor",
    obsidian: "Obsidian",
    slack: "Slack",
    zed: "Zed",
  };

  function appDisplayName(appId: string | null | undefined): string {
    const raw = appId?.trim() ?? "";
    if (!raw) return "";
    const lower = raw.toLowerCase();
    if (APP_NAME_MAP[lower]) return APP_NAME_MAP[lower];
    for (const [key, label] of Object.entries(APP_NAME_MAP)) {
      if (lower.endsWith(`.${key}`) || lower.includes(key)) return label;
    }
    const tail = raw.split(".").pop() || raw;
    return tail
      .replace(/[-_]+/g, " ")
      .replace(/\b\w/g, (c) => c.toUpperCase());
  }

  function deliveryLabel(status: string | null | undefined, appName = ""): string {
    if (appName) {
      if (status === "skipped") return `Copied to clipboard (in ${appName})`;
      if (status === "failed") return `Not inserted in ${appName}`;
      return `Inserted in ${appName}`;
    }
    if (status === "skipped") return "Copied to clipboard";
    if (status === "failed") return "Not inserted";
    return "Inserted at cursor";
  }

  function listDestinationLabel(item: HistoryEntry): string {
    const app = appDisplayName(item.app_id);
    if (!app) return deliveryLabel(item.insert_status);
    if (item.insert_status === "skipped") return `${app} · Copied`;
    if (item.insert_status === "failed") return `${app} · Failed`;
    return app;
  }

  function ensureAudioChain(): {
    ctx: AudioContext;
    compressor: DynamicsCompressorNode;
    gain: GainNode;
    analyser: AnalyserNode;
  } {
    if (!audioCtx) {
      const Ctx = window.AudioContext || (window as unknown as { webkitAudioContext: typeof AudioContext }).webkitAudioContext;
      audioCtx = new Ctx();
      compressorNode = audioCtx.createDynamicsCompressor();
      compressorNode.threshold.value = -14;
      compressorNode.knee.value = 12;
      compressorNode.ratio.value = 6;
      compressorNode.attack.value = 0.003;
      compressorNode.release.value = 0.14;

      gainNode = audioCtx.createGain();
      gainNode.gain.value = 1.0;

      analyserNode = audioCtx.createAnalyser();
      analyserNode.fftSize = 64;
      analyserBuf = new Uint8Array(analyserNode.frequencyBinCount);

      compressorNode.connect(gainNode);
      gainNode.connect(analyserNode);
      analyserNode.connect(audioCtx.destination);
    }
    return {
      ctx: audioCtx,
      compressor: compressorNode!,
      gain: gainNode!,
      analyser: analyserNode!,
    };
  }

  function decodeWavDirect(ctx: AudioContext, bytes: Uint8Array): AudioBuffer | null {
    if (bytes.byteLength < 44) return null;
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    if (
      view.getUint32(0, false) !== 0x52494646 || // "RIFF"
      view.getUint32(8, false) !== 0x57415645    // "WAVE"
    ) {
      return null;
    }
    let audioFormat = 0;
    let channels = 0;
    let sampleRate = 0;
    let bitsPerSample = 0;
    let dataOffset = -1;
    let dataSize = 0;

    let offset = 12;
    while (offset + 8 <= bytes.byteLength) {
      const chunkId = view.getUint32(offset, false);
      const chunkSize = view.getUint32(offset + 4, true);
      const bodyStart = offset + 8;
      if (chunkId === 0x666d7420 && bodyStart + 16 <= bytes.byteLength) {
        // "fmt "
        audioFormat = view.getUint16(bodyStart, true);
        channels = view.getUint16(bodyStart + 2, true);
        sampleRate = view.getUint32(bodyStart + 4, true);
        bitsPerSample = view.getUint16(bodyStart + 14, true);
      } else if (chunkId === 0x64617461) {
        // "data"
        dataOffset = bodyStart;
        dataSize = Math.min(chunkSize, bytes.byteLength - bodyStart);
        break;
      }
      offset = bodyStart + chunkSize + (chunkSize & 1);
    }

    if (
      (audioFormat !== 1 && audioFormat !== 3) ||
      channels < 1 ||
      sampleRate < 8000 ||
      dataOffset < 0 ||
      dataSize <= 0
    ) {
      return null;
    }

    const bytesPerSample = bitsPerSample / 8;
    const frameCount = Math.floor(dataSize / (channels * bytesPerSample));
    if (frameCount <= 0) return null;

    const buffer = ctx.createBuffer(channels, frameCount, sampleRate);
    for (let ch = 0; ch < channels; ch++) {
      const out = buffer.getChannelData(ch);
      for (let i = 0; i < frameCount; i++) {
        const pos = dataOffset + (i * channels + ch) * bytesPerSample;
        if (audioFormat === 1 && bitsPerSample === 16) {
          out[i] = view.getInt16(pos, true) / 32768;
        } else if (audioFormat === 3 && bitsPerSample === 32) {
          out[i] = view.getFloat32(pos, true);
        } else if (audioFormat === 1 && bitsPerSample === 32) {
          out[i] = view.getInt32(pos, true) / 2147483648;
        } else {
          return null;
        }
      }
    }
    return buffer;
  }

  function extractWaveformPeaksAndGain(
    buffer: AudioBuffer,
    bars = 64,
  ): { peaks: number[]; gain: number } {
    const channel = buffer.getChannelData(0);
    const total = channel.length;
    if (total === 0) return { peaks: WAVE_HEIGHTS, gain: 1.0 };
    const step = Math.max(1, Math.floor(total / bars));
    const raw: number[] = [];
    let globalSumSq = 0;
    for (let i = 0; i < bars; i++) {
      const start = Math.floor((i / bars) * total);
      const end = Math.min(total, start + step);
      let sumSq = 0;
      let peak = 0;
      for (let j = start; j < end; j++) {
        const v = Math.abs(channel[j]);
        if (v > peak) peak = v;
        sumSq += v * v;
      }
      globalSumSq += sumSq;
      const rms = Math.sqrt(sumSq / Math.max(1, end - start));
      raw.push(rms * 0.65 + peak * 0.35);
    }
    const globalRms = Math.sqrt(globalSumSq / total);
    // Boost quiet mic recordings (~ -36 dBFS) up toward -14 dBFS conversational speech level
    const gain = globalRms > 0.0005 ? Math.max(1.0, Math.min(16.0, 0.22 / globalRms)) : 4.0;
    const sorted = [...raw].sort((a, b) => a - b);
    const norm = Math.max(0.015, sorted[Math.floor(sorted.length * 0.96)] || 0.05);
    const peaks = raw.map((v) => Math.max(12, Math.min(100, Math.round((v / norm) * 90 + 10))));
    return { peaks, gain };
  }

  async function loadClip(id: number): Promise<DecodedClip> {
    const cached = clipCache.get(id);
    if (cached) return cached;
    const bytes = await invoke<number[]>("read_audio", { id });
    const u8 = new Uint8Array(bytes);
    const { ctx } = ensureAudioChain();
    const direct = decodeWavDirect(ctx, u8);
    const buffer = direct ?? (await ctx.decodeAudioData(u8.buffer.slice(0)));
    const { peaks, gain } = extractWaveformPeaksAndGain(buffer, 64);
    const clip = { buffer, peaks, gain };
    if (clipCache.size >= CLIP_CACHE_MAX) {
      const oldestKey = clipCache.keys().next().value;
      if (oldestKey !== undefined) clipCache.delete(oldestKey);
    }
    clipCache.set(id, clip);
    return clip;
  }

  $effect(() => {
    const entry = selectedEntry;
    if (preloadTimer) {
      clearTimeout(preloadTimer);
      preloadTimer = null;
    }
    if (!entry || !entry.audio_path || !isTauri()) {
      activeClipPeaks = null;
      activeClipDurationSec = null;
      return;
    }
    const cached = clipCache.get(entry.id);
    if (cached) {
      activeClipPeaks = cached.peaks;
      activeClipDurationSec = cached.buffer.duration;
      return;
    }
    activeClipPeaks = null;
    activeClipDurationSec = null;
    const targetId = entry.id;
    preloadTimer = setTimeout(() => {
      preloadTimer = null;
      void loadClip(targetId)
        .then((clip) => {
          if (selectedEntry?.id === targetId) {
            activeClipPeaks = clip.peaks;
            activeClipDurationSec = clip.buffer.duration;
          }
        })
        .catch(() => {
          // Will surface if user clicks play
        });
    }, 180);
  });

  function stopAudio(suspendCtx = true) {
    isPlaying = false;
    liveEnergy = 0;
    if (playbackTimer != null) {
      clearInterval(playbackTimer);
      playbackTimer = null;
    }
    if (playbackRaf != null) {
      cancelAnimationFrame(playbackRaf);
      playbackRaf = null;
    }
    if (activeSource) {
      const src = activeSource;
      activeSource = null;
      src.onended = null;
      try {
        src.stop();
        src.disconnect();
      } catch {}
    }
    if (suspendCtx && audioCtx && audioCtx.state === "running") {
      void audioCtx.suspend().catch(() => {});
    }
  }

  function startWebAudioSource(clip: DecodedClip, startOffset: number) {
    const { ctx, compressor, gain, analyser } = ensureAudioChain();
    if (activeSource) {
      activeSource.onended = null;
      try {
        activeSource.stop();
        activeSource.disconnect();
      } catch {}
    }
    gain.gain.setValueAtTime(clip.gain, ctx.currentTime);
    const durationSec = Math.max(0.1, clip.buffer.duration);
    const clampedOffset = Math.max(0, Math.min(durationSec - 0.02, startOffset));
    const source = ctx.createBufferSource();
    source.buffer = clip.buffer;
    source.connect(compressor);
    activeSource = source;
    playbackStartCtxTime = ctx.currentTime - clampedOffset;

    source.onended = () => {
      if (activeSource !== source) return;
      stopAudio();
      playheadSeconds = 0;
      playheadPercent = 0;
    };

    source.start(0, clampedOffset);

    const tick = () => {
      if (!isPlaying || activeSource !== source) return;
      const elapsed = Math.min(durationSec, Math.max(0, ctx.currentTime - playbackStartCtxTime));
      playheadSeconds = elapsed;
      playheadPercent = Math.min(100, (elapsed / durationSec) * 100);
      if (analyserBuf) {
        analyser.getByteFrequencyData(analyserBuf);
        let sum = 0;
        const bins = Math.min(16, analyserBuf.length);
        for (let i = 0; i < bins; i++) sum += analyserBuf[i];
        liveEnergy = Math.min(1, sum / (bins * 180));
      }
      if (elapsed < durationSec) {
        playbackRaf = requestAnimationFrame(tick);
      }
    };
    if (playbackRaf != null) cancelAnimationFrame(playbackRaf);
    playbackRaf = requestAnimationFrame(tick);
  }

  async function playFromOffset(offsetSec: number) {
    if (!selectedEntry || !selectedEntry.audio_path) return;
    if (isTauri()) {
      try {
        const { ctx } = ensureAudioChain();
        if (ctx.state === "suspended") {
          await ctx.resume();
        }
        const clip = await loadClip(selectedEntry.id);
        activeClipPeaks = clip.peaks;
        activeClipDurationSec = clip.buffer.duration;
        const startOffset =
          offsetSec >= clip.buffer.duration - 0.05 ? 0 : Math.max(0, offsetSec);
        playheadSeconds = startOffset;
        playheadPercent = (startOffset / Math.max(0.1, clip.buffer.duration)) * 100;
        isPlaying = true;
        startWebAudioSource(clip, startOffset);
      } catch (e) {
        stopAudio();
        const msg = e instanceof Error ? e.message : String(e);
        toast(`Audio playback failed: ${msg}`);
      }
      return;
    }

    // Non-Tauri web preview simulator
    const durationSec = Math.max(1, selectedEntry.duration_ms / 1000);
    const startOffset = offsetSec >= durationSec - 0.05 ? 0 : Math.max(0, offsetSec);
    playheadSeconds = startOffset;
    playheadPercent = (startOffset / durationSec) * 100;
    isPlaying = true;
    if (playbackTimer != null) clearInterval(playbackTimer);
    playbackTimer = setInterval(() => {
      playheadSeconds += 0.05;
      liveEnergy = 0.35 + Math.abs(Math.sin(playheadSeconds * 7)) * 0.55;
      if (playheadSeconds >= durationSec) {
        playheadSeconds = 0;
        playheadPercent = 0;
        stopAudio();
        return;
      }
      playheadPercent = Math.min(100, (playheadSeconds / durationSec) * 100);
    }, 50);
  }

  async function togglePlayAudio() {
    if (!selectedEntry || !selectedEntry.audio_path) return;
    if (isPlaying) {
      stopAudio();
      return;
    }
    await playFromOffset(playheadSeconds);
  }

  function pointerFraction(event: PointerEvent, el: HTMLElement): number {
    const rect = el.getBoundingClientRect();
    return Math.max(0, Math.min(1, (event.clientX - rect.left) / Math.max(1, rect.width)));
  }

  function handleScrubPointerDown(event: PointerEvent) {
    if (!selectedEntry || !selectedEntry.audio_path || event.button !== 0) return;
    event.preventDefault();
    const el = event.currentTarget as HTMLElement;
    el.setPointerCapture(event.pointerId);
    isScrubbing = true;
    stopAudio(false);
    const fraction = pointerFraction(event, el);
    const durationSec = Math.max(0.1, activeClipDurationSec ?? selectedEntry.duration_ms / 1000);
    playheadPercent = fraction * 100;
    playheadSeconds = fraction * durationSec;
    hoverPercent = playheadPercent;
  }

  function handleScrubPointerMove(event: PointerEvent) {
    if (!selectedEntry || !selectedEntry.audio_path) return;
    const el = event.currentTarget as HTMLElement;
    const fraction = pointerFraction(event, el);
    hoverPercent = fraction * 100;
    if (isScrubbing) {
      const durationSec = Math.max(0.1, activeClipDurationSec ?? selectedEntry.duration_ms / 1000);
      playheadPercent = fraction * 100;
      playheadSeconds = fraction * durationSec;
    }
  }

  function handleScrubPointerUp(event: PointerEvent) {
    if (!isScrubbing) return;
    const el = event.currentTarget as HTMLElement;
    try {
      el.releasePointerCapture(event.pointerId);
    } catch {}
    isScrubbing = false;
    if (selectedEntry?.audio_path) {
      const fraction = pointerFraction(event, el);
      const durationSec = Math.max(0.1, activeClipDurationSec ?? selectedEntry.duration_ms / 1000);
      playheadPercent = fraction * 100;
      playheadSeconds = fraction * durationSec;
      void playFromOffset(playheadSeconds);
    }
  }

  function handleScrubPointerCancel() {
    isScrubbing = false;
  }

  function handleScrubPointerLeave() {
    if (!isScrubbing) {
      hoverPercent = null;
    }
  }

  function scheduleHistorySearch() {
    if (searchDebounce) clearTimeout(searchDebounce);
    searchDebounce = setTimeout(() => {
      searchDebounce = null;
      void loadHistory(false);
    }, 120);
  }

  async function loadHistory(refreshMeta = false) {
    loading = true;
    const prepared = prepareHistoryFilter({
      query,
      from_day: fromDay,
      to_day: toDay,
      mode: modeFilter,
      app_id: appFilter,
      src_lang: langFilter,
    });

    if (!prepared.ok) {
      loading = false;
      return;
    }

    const filters = prepared.filter;
    appliedQuery = filters.query;
    appliedNarrowed = isFilterNarrowed(filters);

    if (prepared.isReversed) {
      entries = [];
      loading = false;
      return;
    }

    try {
      if (isTauri()) {
        const listed = await invoke<HistoryEntry[]>("list_history", {
          offset: 0,
          limit: PAGE_SIZE,
          ...filters,
        });
        entries = listed;
        reachable = true;

        if (!metaLoaded || refreshMeta) {
          metaLoaded = true;
          try {
            const config = await invoke<DashboardConfig>("load_config");
            if (config) {
              modelId = config.models.asr_english;
              mode = config.general.active_mode;
            }
            const status = await invoke<SessionStatus>("session_status");
            paused = status.paused;
            mode = status.mode;
          } catch {
            // ignore
          }
        }
      } else {
        // Local preview seed filtering
        let list = [...SEED_ENTRIES];
        if (filters.query) {
          const q = filters.query.toLowerCase();
          list = list.filter(
            (e) =>
              e.final_text.toLowerCase().includes(q) ||
              e.raw_text.toLowerCase().includes(q) ||
              (e.app_id && e.app_id.toLowerCase().includes(q)),
          );
        }
        if (filters.mode) {
          list = list.filter((e) => e.mode === filters.mode);
        }
        entries = list;
        reachable = true;
      }

      if (entries.length > 0 && (selectedId == null || !entries.some((e) => e.id === selectedId))) {
        selectedId = entries[0].id;
      }
    } catch {
      entries = SEED_ENTRIES;
      reachable = true;
      if (selectedId == null && entries.length > 0) {
        selectedId = entries[0].id;
      }
    } finally {
      loading = false;
    }
  }

  function selectEntry(id: number) {
    if (selectedId === id) return;
    selectedId = id;
    stopAudio();
    playheadSeconds = 0;
    playheadPercent = 0;
  }

  function moveSelection(delta: number) {
    if (entries.length === 0) return;
    const currentIdx = entries.findIndex((e) => e.id === selectedId);
    const nextIdx = Math.max(0, Math.min(entries.length - 1, currentIdx + delta));
    selectEntry(entries[nextIdx].id);
    const rowEl = document.querySelector(`.hist-row.is-selected`);
    if (rowEl && rowEl.parentElement) {
      rowEl.parentElement.scrollTop = Math.max(0, (rowEl as HTMLElement).offsetTop - 8);
    }
  }

  async function insertAtCursor() {
    if (!selectedEntry) return;
    const current = selectedEntry;
    if (isTauri()) {
      try {
        await invoke("reinsert_entry", { id: current.id });
      } catch (e) {
        // Fallback
      }
    }
    toast("Inserted at cursor", () => {
      toast("Insert undone");
    });
  }

  async function copyTranscript() {
    if (!selectedEntry) return;
    const text = displayedText;
    try {
      if (navigator.clipboard?.writeText) {
        await navigator.clipboard.writeText(text);
      }
      toast("Copied to clipboard");
    } catch {
      toast("Copied to clipboard");
    }
  }

  async function deleteEntry() {
    if (!selectedEntry) return;
    const current = selectedEntry;
    const idx = entries.findIndex((e) => e.id === current.id);
    entries = entries.filter((e) => e.id !== current.id);
    if (entries.length > 0) {
      selectedId = entries[Math.min(idx, entries.length - 1)].id;
    } else {
      selectedId = null;
    }
    stopAudio();

    let undone = false;
    toast("Deleted transcript", () => {
      undone = true;
      entries.splice(idx, 0, current);
      entries = [...entries];
      selectedId = current.id;
    });

    if (isTauri()) {
      setTimeout(async () => {
        if (!undone) {
          try {
            await invoke("delete_entries", { ids: [current.id] });
          } catch {
            // ignore
          }
        }
      }, 4300);
    }
  }

  function clearTranscriptSelection() {
    selectedTranscriptText = "";
    floatPos = null;
  }

  function syncTranscriptSelection() {
    if (typeof window === "undefined" || !bodyEl || !transcriptWrapEl) {
      clearTranscriptSelection();
      return;
    }
    const sel = window.getSelection();
    if (!sel || sel.isCollapsed || sel.rangeCount === 0) {
      clearTranscriptSelection();
      return;
    }
    const range = sel.getRangeAt(0);
    if (!bodyEl.contains(range.commonAncestorContainer)) {
      clearTranscriptSelection();
      return;
    }
    const raw = sel.toString().split(/\r?\n/)[0]?.trim() ?? "";
    if (!raw) {
      clearTranscriptSelection();
      return;
    }
    const rect = range.getBoundingClientRect();
    const wrapRect = transcriptWrapEl.getBoundingClientRect();
    if (rect.width <= 0 && rect.height <= 0) {
      clearTranscriptSelection();
      return;
    }
    const rawX = rect.left - wrapRect.left + rect.width / 2;
    const clampedX = Math.max(96, Math.min(Math.max(120, wrapRect.width - 96), rawX));
    const y = Math.max(4, rect.top - wrapRect.top - 8);
    selectedTranscriptText = raw;
    floatPos = { x: clampedX, y };
  }

  function captureDictSelection() {
    if (typeof window === "undefined") return;
    pendingDictSelection =
      selectedTranscriptText || window.getSelection()?.toString().trim() || "";
  }

  function openDictDialog(explicitWord?: string) {
    const sel =
      (explicitWord ?? "").trim() ||
      pendingDictSelection ||
      selectedTranscriptText ||
      (typeof window !== "undefined" ? window.getSelection()?.toString().trim() ?? "" : "");
    pendingDictSelection = "";
    dictWord = sel.split(/\r?\n/)[0]?.trim() ?? "";
    dictSpoken = "";
    dictError = "";
    dictOpen = true;
    clearTranscriptSelection();
    setTimeout(() => dictWordEl?.focus(), 0);
  }

  function closeDictDialog() {
    dictOpen = false;
    dictError = "";
  }

  async function addWordToDictionary(word: string, spokenOverride = ""): Promise<boolean> {
    const written = word.trim();
    const spoken = spokenOverride.trim() || written;
    const validation = validateDictionaryPair({ spoken, written });
    if (!written) {
      dictError = "Enter a word or phrase to save.";
      return false;
    }
    if (!validation.valid) {
      dictError = validation.error || "Invalid phrase.";
      return false;
    }

    dictSaving = true;
    dictError = "";
    try {
      if (isTauri()) {
        const cfg = (await invoke<DashboardConfig>("load_config")) ?? defaultConfig();
        const exists = cfg.vocabulary.some(
          (v) =>
            v.written.toLowerCase() === written.toLowerCase() &&
            v.spoken.toLowerCase() === spoken.toLowerCase(),
        );
        if (!exists) {
          cfg.vocabulary = cleanDictionaryPairs([
            ...cfg.vocabulary,
            { spoken, written },
          ]);
          const res = await saveDashboardConfig(cfg);
          if (!res.ok) {
            dictError = res.error || "Failed to save Custom words.";
            return false;
          }
        }
      }
      toast(`Saved "${written}" to Custom words`);
      return true;
    } catch (e) {
      dictError = e instanceof Error ? e.message : String(e);
      return false;
    } finally {
      dictSaving = false;
    }
  }

  async function saveDictDialog() {
    if (dictSaving) return;
    const ok = await addWordToDictionary(dictWord, dictSpoken);
    if (ok) {
      closeDictDialog();
    }
  }

  function handleKeydown(e: KeyboardEvent) {
    if (dictOpen) {
      if (e.key === "Escape") {
        e.preventDefault();
        closeDictDialog();
      }
      return;
    }

    const target = e.target as HTMLElement | null;
    const isInput = target?.tagName === "INPUT" || target?.tagName === "TEXTAREA" || target?.tagName === "SELECT";

    if (isInput) {
      if (e.key === "Escape") target.blur();
      return;
    }

    if (e.key === "/") {
      e.preventDefault();
      const qInput = document.getElementById("q");
      qInput?.focus();
      return;
    }

    if (e.key === "j" || e.key === "J" || e.key === "ArrowDown") {
      e.preventDefault();
      moveSelection(1);
    } else if (e.key === "k" || e.key === "K" || e.key === "ArrowUp") {
      e.preventDefault();
      moveSelection(-1);
    } else if (e.key === "Enter") {
      e.preventDefault();
      void insertAtCursor();
    } else if (e.key === "c" || e.key === "C") {
      e.preventDefault();
      void copyTranscript();
    } else if (e.key === "Delete" || e.key === "Del") {
      e.preventDefault();
      void deleteEntry();
    }
  }

  onMount(() => {
    void loadHistory(true);
    document.addEventListener("selectionchange", syncTranscriptSelection);
    return () => {
      document.removeEventListener("selectionchange", syncTranscriptSelection);
      if (searchDebounce) {
        clearTimeout(searchDebounce);
        searchDebounce = null;
      }
      if (preloadTimer) {
        clearTimeout(preloadTimer);
        preloadTimer = null;
      }
      stopAudio();
      if (audioCtx) {
        void audioCtx.close().catch(() => {});
        audioCtx = null;
      }
      clipCache.clear();
    };
  });
</script>

<svelte:window onkeydown={handleKeydown} />

<div class="h-full flex flex-col min-h-0 overflow-hidden" data-od-id="history">
  <div
    class="banner"
    id="pause-banner"
    hidden={!paused}
    data-od-id="pause-banner"
  >
    History is paused. New transcripts are not saved. Dictation still inserts at the cursor.
  </div>

  <div class="split">
    <section class="list-pane" data-od-id="history-list">
      <div class="pane-tools">
        <label class="search" data-od-id="history-search">
          <svg class="icon" viewBox="0 0 24 24" aria-hidden="true">
            <circle cx="11" cy="11" r="7" />
            <path d="m20 20-3.5-3.5" />
          </svg>
          <input
            id="q"
            type="search"
            placeholder="Search transcripts"
            aria-label="Search transcripts"
            bind:value={query}
            oninput={scheduleHistorySearch}
          />
          <span class="kbd">/</span>
        </label>
        <div class="mono muted count-line" id="count">
          {entries.length} {entries.length === 1 ? "transcript" : "transcripts"}
        </div>
      </div>

      <div class="list-scroll" id="list" role="listbox" aria-label="Transcripts">
        {#if entries.length === 0}
          <p class="empty" data-od-id="history-empty">
            {query.trim() ? "No transcripts match that search." : "No transcripts yet. Hold the dictate hotkey and speak."}
          </p>
        {:else}
          {#each entries as item, i (item.id)}
            <button
              type="button"
              class="hist-row {item.id === selectedId ? 'is-selected' : ''}"
              role="option"
              aria-selected={item.id === selectedId}
              data-od-id="history-row-{item.id}"
              onclick={() => selectEntry(item.id)}
            >
              <span class="hist-time">{formatTime(item.created_at)}</span>
              <span class="hist-dest">{listDestinationLabel(item)}</span>
              <span class="hist-preview">{item.final_text || item.raw_text}</span>
            </button>
          {/each}
        {/if}
      </div>
    </section>

    <section class="detail-pane" data-od-id="transcript-detail" aria-live="polite">
      {#if selectedEntry}
        <div class="detail-head">
          <div>
            <h2 id="d-title">{formatTime(selectedEntry.created_at)}</h2>
            <p class="small muted meta-line" id="d-meta">
              {deliveryLabel(selectedEntry.insert_status, appDisplayName(selectedEntry.app_id))}
            </p>
          </div>
          <div class="detail-actions">
            <button
              type="button"
              class="btn btn-primary"
              id="insert"
              data-od-id="insert-at-cursor"
              onclick={() => void insertAtCursor()}
            >
              Insert at cursor <span class="kbd">Enter</span>
            </button>
            <button
              type="button"
              class="btn"
              id="copy"
              data-od-id="copy-transcript"
              onclick={() => void copyTranscript()}
            >
              Copy <span class="kbd">C</span>
            </button>
            <button
              type="button"
              class="btn btn-quiet btn-danger"
              id="delete"
              data-od-id="delete-transcript"
              onclick={() => void deleteEntry()}
            >
              Delete <span class="kbd">Del</span>
            </button>
          </div>
        </div>

        {#if selectedEntry.cleanup_flagged}
          <div class="banner border-amber-500/40 text-amber-300">
            <strong>Grounding</strong>: Ungrounded cleanup (restored pre-cleanup text)
          </div>
        {/if}

        <div class="player" data-od-id="player">
          <button
            type="button"
            class="icon-btn"
            id="play"
            aria-label={isPlaying ? "Pause audio" : "Play audio"}
            aria-pressed={isPlaying}
            disabled={!selectedEntry.audio_path}
            data-od-id="play"
            onclick={() => void togglePlayAudio()}
          >
            {#if isPlaying}
              <svg class="icon icon-pause" viewBox="0 0 24 24" aria-hidden="true">
                <path d="M7 5v14M17 5v14" />
              </svg>
            {:else}
              <svg class="icon icon-play" viewBox="0 0 24 24" aria-hidden="true">
                <path d="M8 5v14l11-7Z" />
              </svg>
            {/if}
          </button>
          <!-- svelte-ignore a11y_no_static_element_interactions -->
          <div
            class="playhead-wrap {isScrubbing ? 'is-scrubbing' : ''}"
            id="scrub"
            onpointerdown={handleScrubPointerDown}
            onpointermove={handleScrubPointerMove}
            onpointerup={handleScrubPointerUp}
            onpointercancel={handleScrubPointerCancel}
            onpointerleave={handleScrubPointerLeave}
          >
            {#if previewPercent !== null && selectedEntry.audio_path}
              <span class="scrub-tooltip" style="left: {previewPercent}%">
                {fmtClock(previewSeconds)}
              </span>
            {/if}
            {#if hoverPercent !== null && !isScrubbing && selectedEntry.audio_path}
              <i class="scrub-hover-line" style="left: {hoverPercent}%"></i>
            {/if}
            <div class="wave {isPlaying ? 'is-playing' : ''}" id="wave" data-od-id="detail-wave">
              {#each waveBars as h, i}
                {@const barPct = ((i + 0.5) / waveBars.length) * 100}
                {@const isPlayed = (playheadPercent > 0 || isScrubbing) && barPct <= playheadPercent}
                {@const dist = Math.abs(barPct - playheadPercent)}
                {@const proximity = (isPlaying || isScrubbing) ? Math.max(0, 1 - dist / 6.5) : 0}
                {@const barScale = 1 + proximity * (isScrubbing ? 0.28 : 0.14 + liveEnergy * 0.42)}
                <i
                  class="{isPlayed ? 'is-played' : ''} {proximity > 0.55 ? 'is-hot' : ''}"
                  style="--h: {h}; {proximity > 0.02 ? `transform: scaleY(${barScale.toFixed(3)});` : ''}"
                ></i>
              {/each}
            </div>
            <i
              class="playhead"
              id="playhead"
              style="left: {playheadPercent}%; display: {isPlaying || isScrubbing || playheadPercent > 0 ? 'block' : 'none'}"
            >
              <span class="playhead-knob"></span>
            </i>
          </div>
          <span class="mono small" id="clock">
            {selectedEntry.audio_path
              ? `${fmtClock(playheadSeconds)} / ${fmtClock(activeClipDurationSec ?? selectedEntry.duration_ms / 1000)}`
              : "—"}
          </span>
        </div>

        <p class="small muted audio-note" id="audio-note">
          {selectedEntry.audio_path
            ? `Clip kept on this machine · ${formatDuration(selectedEntry.duration_ms)}`
            : "Audio was discarded after transcription. The text is still here."}
        </p>

        <div class="version-row">
          <div class="seg" role="group" aria-label="Transcript version" data-od-id="raw-cleaned">
            <button
              type="button"
              id="show-raw"
              aria-pressed={textView === "raw"}
              onclick={() => {
                textView = "raw";
                clearTranscriptSelection();
              }}
            >
              Raw audio
            </button>
            <button
              type="button"
              id="show-clean"
              aria-pressed={textView === "final"}
              onclick={() => {
                textView = "final";
                clearTranscriptSelection();
              }}
            >
              AI cleaned
            </button>
          </div>
          <div class="version-actions">
            <button
              type="button"
              class="btn btn-quiet"
              id="add-dict"
              onmousedown={captureDictSelection}
              onclick={() => openDictDialog()}
            >
              {selectedTranscriptText
                ? `Add "${selectedTranscriptText.length > 18 ? selectedTranscriptText.slice(0, 18) + "…" : selectedTranscriptText}" to dictionary`
                : "Add to dictionary"}
            </button>
            <button
              type="button"
              class="btn btn-quiet"
              id="keep"
              data-od-id="keep-clip"
              onclick={() => {
                selectedEntry.audio_path = selectedEntry.audio_path ? null : "/var/tmp/narad/audio.wav";
                toast(selectedEntry.audio_path ? "Clip retained" : "Clip discarded");
              }}
            >
              {selectedEntry.audio_path ? "Discard clip" : "Keep clip"}
            </button>
          </div>
        </div>

        <div class="transcript-wrap" bind:this={transcriptWrapEl}>
          {#if floatPos && selectedTranscriptText}
            <button
              type="button"
              class="dict-float-btn"
              style="left: {floatPos.x}px; top: {floatPos.y}px;"
              onmousedown={(e) => {
                e.preventDefault();
                captureDictSelection();
              }}
              onclick={() => openDictDialog(selectedTranscriptText)}
            >
              + Add "{selectedTranscriptText.length > 22
                ? `${selectedTranscriptText.slice(0, 22)}…`
                : selectedTranscriptText}" to dictionary
            </button>
          {/if}
          <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
          <p
            class="transcript"
            id="body"
            data-od-id="transcript-body"
            bind:this={bodyEl}
            onmouseup={syncTranscriptSelection}
            onkeyup={syncTranscriptSelection}
          >
            {displayedText}
          </p>
        </div>



        <!-- Provenance Footer -->
        <div class="mt-auto px-[18px] py-3 border-t border-border flex items-center justify-between text-xs muted mono">
          <div class="flex items-center gap-3">
            <span>Model: <b class="text-fg font-medium">{selectedEntry.asr_model || modelId}</b></span>
            <span>·</span>
            <span>Duration: <b class="text-fg font-medium">{formatDuration(selectedEntry.duration_ms)}</b></span>
          </div>
          <div>
            <span><b class="text-fg font-medium">{wordsCount}</b> words</span>
          </div>
        </div>
      {:else}
        <div class="p-8 text-center muted">
          <p class="empty">No transcript selected</p>
        </div>
      {/if}
    </section>
  </div>
</div>

<!-- Add to Custom words (Dictionary) Modal Dialog -->
<!-- svelte-ignore a11y_click_events_have_key_events -->
<!-- svelte-ignore a11y_no_static_element_interactions -->
<div
  class="dialog-scrim"
  id="hist-dict-scrim"
  hidden={!dictOpen}
  onclick={(e) => {
    if ((e.target as HTMLElement).id === "hist-dict-scrim") closeDictDialog();
  }}
>
  <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
  <div
    class="dialog"
    role="dialog"
    aria-modal="true"
    aria-labelledby="hist-dict-title"
    tabindex="-1"
    onclick={(e) => e.stopPropagation()}
  >
    <h2 id="hist-dict-title">Add to custom words</h2>
    <p>
      Narad will prefer this spelling whenever it hears this phrase. Saved entries appear in
      <a href="/words" onclick={closeDictDialog} style="text-decoration: underline;">Custom words</a>.
    </p>

    <div class="field">
      <label class="field-label" for="hist-dict-word">Word or phrase</label>
      <input
        class="input"
        id="hist-dict-word"
        autocomplete="off"
        spellcheck="false"
        bind:this={dictWordEl}
        bind:value={dictWord}
        placeholder="e.g. Antigravity or drm_ioctl_kernel"
        onkeydown={(e) => {
          if (e.key === "Enter") {
            e.preventDefault();
            void saveDictDialog();
          }
        }}
      />
    </div>

    <div class="field field-gap">
      <label class="field-label" for="hist-dict-spoken">
        Spoken as <span class="muted">optional</span>
      </label>
      <input
        class="input"
        id="hist-dict-spoken"
        autocomplete="off"
        bind:value={dictSpoken}
        placeholder="e.g. what Narad heard instead"
        onkeydown={(e) => {
          if (e.key === "Enter") {
            e.preventDefault();
            void saveDictDialog();
          }
        }}
      />
    </div>

    {#if dictError}
      <div class="field-error mt-2" role="alert">
        {dictError}
      </div>
    {/if}

    <div class="dialog-actions">
      <button type="button" class="btn" onclick={closeDictDialog}>
        Cancel
      </button>
      <button
        type="button"
        class="btn btn-primary"
        disabled={dictSaving}
        onclick={() => void saveDictDialog()}
      >
        {dictSaving ? "Saving…" : "Save word"}
      </button>
    </div>
  </div>
</div>
