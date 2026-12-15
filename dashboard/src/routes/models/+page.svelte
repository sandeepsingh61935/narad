<script module lang="ts">
  let cachedStatus: {
    daemonOnline: boolean;
    activeModelId: string;
    activeModelLoaded: boolean;
    models: { id: string; name: string; architecture: string; sizeBytes: number; isActive: boolean }[];
    telemetry: {
      modelId: string;
      modelLoaded: boolean;
      architecture: string;
      lastDecodeMs: number;
      lastAudioMs: number;
      rtf: number;
      rssMb: number;
      peakRssMb: number;
      threads: number;
      measurements: number;
      measuredAtMs: number;
    } | null;
    partialDownloads: {
      modelId: string;
      repoId: string;
      bytesDownloaded: number;
      totalBytes: number;
      pct: number;
      updatedAt: number;
    }[];
  } | null = null;
  let cachedWebCatalog: {
    id: string;
    repoId: string;
    name: string;
    description: string;
    architecture: string;
    sizeMb: number;
    isDownloaded: boolean;
    isActive: boolean;
    hasPartial?: boolean;
    partialBytes?: number;
    totalBytes?: number;
  }[] | null = null;
</script>

<script lang="ts">
  import { onMount } from "svelte";
  import { invoke, isTauri } from "@tauri-apps/api/core";
  import { listen, type UnlistenFn } from "@tauri-apps/api/event";
  import { toast } from "$lib/toast.svelte";

  type ModelInfo = {
    id: string;
    name: string;
    architecture: string;
    sizeBytes: number;
    isActive: boolean;
  };

  type ModelTelemetry = {
    modelId: string;
    modelLoaded: boolean;
    architecture: string;
    lastDecodeMs: number;
    lastAudioMs: number;
    rtf: number;
    rssMb: number;
    peakRssMb: number;
    threads: number;
    measurements: number;
    measuredAtMs: number;
  };

  type PartialDownloadInfo = {
    modelId: string;
    repoId: string;
    bytesDownloaded: number;
    totalBytes: number;
    pct: number;
    updatedAt: number;
  };

  type DaemonModelStatus = {
    daemonOnline: boolean;
    activeModelId: string;
    activeModelLoaded: boolean;
    models: ModelInfo[];
    telemetry: ModelTelemetry | null;
    partialDownloads: PartialDownloadInfo[];
  };

  type RemoteModel = {
    id: string;
    repoId: string;
    name: string;
    description: string;
    architecture: string;
    sizeMb: number;
    isDownloaded: boolean;
    isActive: boolean;
    hasPartial?: boolean;
    partialBytes?: number;
    totalBytes?: number;
  };

  type DownloadProgress = {
    modelId: string;
    repoId: string;
    status: string;
    currentFile: string;
    fileIndex: number;
    totalFiles: number;
    bytesDownloaded: number;
    totalBytes: number;
    speedBytesPerSec: number;
    etaSeconds: number | null;
    pct: number;
    message: string;
  };

  type QuickCatalogItem = {
    id: string;
    repoId: string;
    size: string;
    note: string;
    architecture: string;
  };

  // Preserved baseline Whisper weights mapped to real Sherpa-ONNX Hugging Face packs
  const WHISPER_QUICK_CATALOG: QuickCatalogItem[] = [
    {
      id: "whisper-tiny",
      repoId: "csukuangfj/sherpa-onnx-whisper-tiny",
      size: "104 MB",
      note: "tiny · fastest Whisper weight to download",
      architecture: "Whisper",
    },
    {
      id: "whisper-base",
      repoId: "csukuangfj/sherpa-onnx-whisper-base",
      size: "142 MB",
      note: "base · balanced multilingual Whisper weight",
      architecture: "Whisper",
    },
    {
      id: "whisper-small",
      repoId: "csukuangfj/sherpa-onnx-whisper-small",
      size: "466 MB",
      note: "small · high accuracy multilingual Whisper",
      architecture: "Whisper",
    },
    {
      id: "whisper-medium",
      repoId: "csukuangfj/sherpa-onnx-whisper-medium",
      size: "1.5 GB",
      note: "medium · studio accuracy",
      architecture: "Whisper",
    },
    {
      id: "whisper-large-v3",
      repoId: "csukuangfj/sherpa-onnx-whisper-large-v3",
      size: "3.1 GB",
      note: "large-v3 · heavy on CPU-only machines",
      architecture: "Whisper",
    },
  ];

  const CURATED_WEB_MODELS: RemoteModel[] = [
    {
      id: "nemo-parakeet_tdt_ctc_110m-en-36000-int8",
      repoId: "csukuangfj/sherpa-onnx-nemo-parakeet_tdt_ctc_110m-en-36000-int8",
      name: "Parakeet CTC 110M English (INT8)",
      description: "Ultra-fast English CTC model with very low CPU usage.",
      architecture: "Parakeet CTC",
      sizeMb: 126,
      isDownloaded: false,
      isActive: false,
    },
    {
      id: "sense-voice-zh-en-ja-ko-yue-2024-07-17",
      repoId: "csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17",
      name: "SenseVoice Multilingual (Fast)",
      description: "Ultra-low latency ASR with automatic punctuation.",
      architecture: "SenseVoice",
      sizeMb: 230,
      isDownloaded: false,
      isActive: false,
    },
    {
      id: "moonshine-tiny-en-int8",
      repoId: "csukuangfj/sherpa-onnx-moonshine-tiny-en-int8",
      name: "Moonshine Tiny English (INT8)",
      description: "Compact encoder-decoder optimized for fast edge dictation.",
      architecture: "Moonshine",
      sizeMb: 60,
      isDownloaded: false,
      isActive: false,
    },
    {
      id: "whisper-tiny",
      repoId: "csukuangfj/sherpa-onnx-whisper-tiny",
      name: "Whisper Tiny",
      description: "Fast Whisper weight for low-resource machines.",
      architecture: "Whisper",
      sizeMb: 104,
      isDownloaded: false,
      isActive: false,
    },
    {
      id: "whisper-base",
      repoId: "csukuangfj/sherpa-onnx-whisper-base",
      name: "Whisper Base",
      description: "Balanced multilingual Whisper model.",
      architecture: "Whisper",
      sizeMb: 142,
      isDownloaded: false,
      isActive: false,
    },
    {
      id: "streaming-zipformer-en-2023-06-26",
      repoId: "csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26",
      name: "Streaming Zipformer English",
      description: "Live streaming transducer engine for real-time pre-edit.",
      architecture: "Zipformer Transducer",
      sizeMb: 319,
      isDownloaded: false,
      isActive: false,
    },
    {
      id: "whisper-small",
      repoId: "csukuangfj/sherpa-onnx-whisper-small",
      name: "Whisper Small",
      description: "Accurate multilingual transcription with punctuation.",
      architecture: "Whisper",
      sizeMb: 466,
      isDownloaded: false,
      isActive: false,
    },
  ];

  const ARCH_FILTERS = ["All", "Whisper", "Parakeet CTC", "Zipformer Transducer", "Moonshine", "SenseVoice"];

  const INITIAL_WEB_LIMIT = 12;

  let daemonOnline = $state(cachedStatus?.daemonOnline ?? false);
  let active = $state(cachedStatus?.activeModelId ?? "parakeet-ctc-110m-int8");
  let activeLoaded = $state(cachedStatus?.activeModelLoaded ?? false);
  let installedModels = $state<ModelInfo[]>(cachedStatus?.models ?? []);
  let telemetry = $state<ModelTelemetry | null>(cachedStatus?.telemetry ?? null);
  let partials = $state<PartialDownloadInfo[]>(cachedStatus?.partialDownloads ?? []);
  let switchingId = $state<string | null>(null);
  let measuring = $state(false);
  let focusIndex = $state(0);

  // Live download state tracked by real Tauri progress events
  let activeDownload = $state<DownloadProgress | null>(null);
  let jobTimer: ReturnType<typeof setInterval> | null = null;

  // Autocomplete & Hugging Face Hub search
  let searchQuery = $state("");
  let archFilter = $state("All");
  let showAllWeb = $state(false);
  let webModels = $state<RemoteModel[]>(cachedWebCatalog ?? CURATED_WEB_MODELS);
  let allKnownWeb = $state<RemoteModel[]>(cachedWebCatalog ?? CURATED_WEB_MODELS);
  let searching = $state(false);
  let autocompleteOpen = $state(false);
  let autocompleteIdx = $state(-1);
  let searchDebounce: ReturnType<typeof setTimeout> | null = null;

  let installedMap = $derived.by(() => {
    const map: Record<string, ModelInfo> = {};
    for (const m of installedModels) {
      map[m.id] = m;
      if (m.name && m.name !== m.id) map[m.name] = m;
    }
    return map;
  });

  let activeModelInfo = $derived.by(() => {
    return (
      installedModels.find((m) => m.id === active || m.name === active || m.isActive) ?? null
    );
  });

  let quickCatalogFiltered = $derived.by(() => {
    return WHISPER_QUICK_CATALOG.filter((item) => {
      const short = item.id.replace(/^whisper-/, "");
      return !installedMap[item.id] && !installedMap[short];
    });
  });

  let filteredWebModels = $derived.by(() => {
    return webModels.filter((m) => {
      if (archFilter !== "All" && !m.architecture.toLowerCase().includes(archFilter.toLowerCase().split(" ")[0])) {
        return false;
      }
      return true;
    });
  });

  let displayedWebModels = $derived.by(() => {
    if (showAllWeb || searchQuery.trim().length > 0 || archFilter !== "All") {
      return filteredWebModels;
    }
    return filteredWebModels.slice(0, INITIAL_WEB_LIMIT);
  });

  let autocompleteSuggestions = $derived.by(() => {
    const q = searchQuery.trim().toLowerCase();
    const pool = [...allKnownWeb];
    for (const item of WHISPER_QUICK_CATALOG) {
      if (!pool.some((p) => p.id === item.id)) {
        pool.push({
          id: item.id,
          repoId: item.repoId,
          name: item.id,
          description: item.note,
          architecture: item.architecture,
          sizeMb: 0,
          isDownloaded: Boolean(installedMap[item.id]),
          isActive: active === item.id,
        });
      }
    }
    if (!q) return pool.slice(0, 6);
    const terms = q.split(/[\s\-_]+/).filter(Boolean);
    return pool
      .filter((m) => {
        const hay = `${m.id} ${m.repoId} ${m.name} ${m.architecture} ${m.description}`.toLowerCase();
        return terms.every((t) => hay.includes(t));
      })
      .slice(0, 7);
  });

  function formatBytes(bytes: number): string {
    if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
    const gb = 1024 * 1024 * 1024;
    const mb = 1024 * 1024;
    const kb = 1024;
    if (bytes >= gb) return `${(bytes / gb).toFixed(2)} GB`;
    if (bytes >= mb) return `${(bytes / mb).toFixed(1)} MB`;
    if (bytes >= kb) return `${(bytes / kb).toFixed(0)} KB`;
    return `${bytes} B`;
  }

  function formatSpeed(bytesPerSec: number): string {
    if (!Number.isFinite(bytesPerSec) || bytesPerSec <= 0) return "—";
    const mb = 1024 * 1024;
    const kb = 1024;
    if (bytesPerSec >= mb) return `${(bytesPerSec / mb).toFixed(1)} MB/s`;
    if (bytesPerSec >= kb) return `${(bytesPerSec / kb).toFixed(0)} KB/s`;
    return `${Math.round(bytesPerSec)} B/s`;
  }

  function formatEta(secs: number | null): string {
    if (secs === null || !Number.isFinite(secs) || secs <= 0) return "";
    if (secs < 60) return `${secs}s left`;
    const mins = Math.floor(secs / 60);
    const rem = secs % 60;
    return `${mins}m ${rem}s left`;
  }

  function speedRatingLabel(rtf: number): string {
    if (rtf <= 0) return "";
    if (rtf <= 0.1) return "Instantaneous";
    if (rtf <= 0.35) return "Fast";
    if (rtf <= 0.8) return "Moderate";
    return "Heavy on CPU";
  }

  function normalizeModelId(id: string): string {
    return id.split("/").pop()?.replace(/^sherpa-onnx-/, "") ?? id;
  }

  function isModelInstalled(id: string, repoId?: string): boolean {
    const short = normalizeModelId(id);
    if (installedMap[id] || installedMap[short]) return true;
    if (repoId) {
      const repoLast = repoId.split("/").pop() ?? repoId;
      if (installedMap[repoId] || installedMap[repoLast]) return true;
    }
    return false;
  }

  function isModelActive(id: string, repoId?: string): boolean {
    const short = normalizeModelId(id);
    if (active === id || active === short) return true;
    if (repoId) {
      const repoLast = repoId.split("/").pop() ?? repoId;
      if (active === repoId || active === repoLast) return true;
    }
    return false;
  }

  async function loadState() {
    if (isTauri()) {
      try {
        const status = await invoke<DaemonModelStatus>("get_daemon_model_status");
        cachedStatus = status;
        const prevActive = active;
        daemonOnline = status.daemonOnline;
        active = status.activeModelId;
        activeLoaded = status.activeModelLoaded;
        installedModels = status.models ?? [];
        telemetry = status.telemetry;
        partials = status.partialDownloads ?? [];

        if (active && active !== prevActive) {
          window.dispatchEvent(new CustomEvent("narad-active-model-changed", { detail: active }));
        }

        const idx = installedModels.findIndex((m) => m.id === active || m.isActive);
        if (idx >= 0) focusIndex = idx;
      } catch (e) {
        console.warn("Failed to load daemon model status:", e);
      }
    } else {
      daemonOnline = true;
      activeLoaded = true;
      try {
        const storedActive = localStorage.getItem("narad.model") || "parakeet-ctc-110m-int8";
        active = storedActive;
      } catch {}
      installedModels = [
        {
          id: active,
          name: active,
          architecture: "Speech Recognition",
          sizeBytes: 126 * 1024 * 1024,
          isActive: true,
        },
      ];
    }
  }

  async function loadInitialCatalog() {
    if (!isTauri()) return;
    if (cachedWebCatalog && cachedWebCatalog.length > CURATED_WEB_MODELS.length) {
      return;
    }
    try {
      const res = await invoke<RemoteModel[]>("search_web_models", { query: "" });
      if (res && res.length > 0) {
        cachedWebCatalog = res;
        webModels = res;
        allKnownWeb = res;
      }
    } catch {
      // Keep CURATED_WEB_MODELS when offline
    }
  }

  async function searchWeb(queryOverride?: string) {
    const q = (queryOverride ?? searchQuery).trim();
    if (!isTauri()) {
      const terms = q.toLowerCase().split(/[\s\-_]+/).filter(Boolean);
      webModels = terms.length === 0
        ? CURATED_WEB_MODELS
        : CURATED_WEB_MODELS.filter((m) => {
            const hay = `${m.id} ${m.name} ${m.architecture} ${m.description}`.toLowerCase();
            return terms.every((t) => hay.includes(t));
          });
      return;
    }

    searching = true;
    try {
      const res = await invoke<RemoteModel[]>("search_web_models", { query: q });
      if (res) {
        webModels = res;
        if (q === "" && res.length > 0) {
          allKnownWeb = res;
        } else if (res.length > 0) {
          const merged = [...allKnownWeb];
          for (const item of res) {
            if (!merged.some((x) => x.repoId === item.repoId)) {
              merged.push(item);
            }
          }
          allKnownWeb = merged;
        }
      }
    } catch (e) {
      console.warn("Web search failed:", e);
    } finally {
      searching = false;
    }
  }

  function handleSearchInput() {
    autocompleteOpen = true;
    autocompleteIdx = -1;
    if (searchDebounce) clearTimeout(searchDebounce);
    // Instant local filter while debouncing network query
    const q = searchQuery.trim().toLowerCase();
    if (!q) {
      webModels = allKnownWeb;
      return;
    }
    const terms = q.split(/[\s\-_]+/).filter(Boolean);
    const localHits = allKnownWeb.filter((m) => {
      const hay = `${m.id} ${m.repoId} ${m.name} ${m.architecture} ${m.description}`.toLowerCase();
      return terms.every((t) => hay.includes(t));
    });
    if (localHits.length > 0) {
      webModels = localHits;
    }
    searchDebounce = setTimeout(() => {
      void searchWeb(searchQuery);
    }, 240);
  }

  function selectAutocomplete(item: RemoteModel) {
    searchQuery = item.id;
    autocompleteOpen = false;
    autocompleteIdx = -1;
    void searchWeb(item.id);
  }

  async function setActive(id: string) {
    if (switchingId) return;
    switchingId = id;
    if (isTauri()) {
      try {
        await invoke("set_active_model", { id });
        await loadState();
        toast(`${active} is now active`);
      } catch (e) {
        const msg = e instanceof Error ? e.message : String(e);
        toast(`Could not activate ${id}: ${msg}`);
      } finally {
        switchingId = null;
      }
    } else {
      active = id;
      try {
        localStorage.setItem("narad.model", id);
      } catch {}
      switchingId = null;
      toast(`${id} is the active model`);
    }
  }

  async function removeModel(id: string) {
    if (isModelActive(id)) {
      toast(`Set another model active before removing ${id}`);
      return;
    }
    if (isTauri()) {
      try {
        await invoke("remove_model", { id });
        await loadState();
        toast(`Removed ${id}`);
      } catch (e) {
        const msg = e instanceof Error ? e.message : String(e);
        toast(`Failed to remove ${id}: ${msg}`);
      }
    } else {
      installedModels = installedModels.filter((m) => m.id !== id);
      toast(`Removed ${id}`);
    }
  }

  async function measureActive() {
    if (!isTauri() || measuring) return;
    measuring = true;
    try {
      const res = await invoke<ModelTelemetry>("measure_active_model");
      telemetry = res;
      if (cachedStatus) {
        cachedStatus = { ...cachedStatus, telemetry: res };
      }
      const ms = Number.isFinite(res.lastDecodeMs) ? `${Math.round(res.lastDecodeMs)} ms` : "measured";
      const rtf = Number.isFinite(res.rtf) ? ` (${res.rtf.toFixed(3)}x RTF)` : "";
      toast(`Measured ${res.modelId}: ${ms}${rtf}`);
    } catch (e) {
      const msg = e instanceof Error ? e.message : String(e);
      toast(`Measurement failed: ${msg}`);
    } finally {
      measuring = false;
    }
  }

  async function startDownload(id: string, repoId?: string) {
    const cleanId = normalizeModelId(repoId || id);
    if (activeDownload && activeDownload.status === "downloading") {
      toast("Pause or finish the active download first");
      return;
    }
    activeDownload = {
      modelId: cleanId,
      repoId: repoId || id,
      status: "resolving",
      currentFile: "",
      fileIndex: 0,
      totalFiles: 0,
      bytesDownloaded: 0,
      totalBytes: 0,
      speedBytesPerSec: 0,
      etaSeconds: null,
      pct: 0,
      message: `Connecting to Hugging Face for ${cleanId}...`,
    };

    if (isTauri()) {
      try {
        await invoke("install_model", { id, repoId: repoId ?? null });
        activeDownload = null;
        toast(`${cleanId} downloaded and verified`);
        await loadState();
        await searchWeb(searchQuery);
      } catch (e) {
        const msg = e instanceof Error ? e.message : String(e);
        if (activeDownload) {
          activeDownload = {
            ...activeDownload,
            status: "paused",
            speedBytesPerSec: 0,
            message: msg,
          };
        }
        await loadState();
        if (!msg.toLowerCase().includes("paused")) {
          toast(`Download interrupted (${cleanId}) — progress saved`);
        } else {
          toast(`Paused ${cleanId} — bytes preserved on disk`);
        }
      }
      return;
    }

    // Non-Tauri mock progress fallback
    jobTimer = setInterval(() => {
      if (!activeDownload) return;
      const nextPct = Math.min(100, activeDownload.pct + 10);
      activeDownload = {
        ...activeDownload,
        status: "downloading",
        pct: nextPct,
        bytesDownloaded: Math.round((nextPct / 100) * 104_000_000),
        totalBytes: 104_000_000,
        speedBytesPerSec: 8_400_000,
        message: "Downloading weights...",
      };
      if (nextPct >= 100) {
        if (jobTimer) clearInterval(jobTimer);
        jobTimer = null;
        installedModels = [
          ...installedModels,
          { id: cleanId, name: cleanId, architecture: "Whisper", sizeBytes: 104_000_000, isActive: false },
        ];
        activeDownload = null;
        toast(`${cleanId} downloaded`);
      }
    }, 180);
  }

  async function pauseDownload(id: string) {
    if (jobTimer) {
      clearInterval(jobTimer);
      jobTimer = null;
      activeDownload = null;
      return;
    }
    if (!isTauri()) return;
    try {
      await invoke("pause_model_download", { id });
    } catch (e) {
      console.warn("Pause failed:", e);
    }
  }

  async function discardPartial(id: string) {
    if (!isTauri()) return;
    try {
      await invoke("discard_partial_download", { id });
      if (activeDownload?.modelId === normalizeModelId(id)) {
        activeDownload = null;
      }
      await loadState();
      toast(`Discarded partial files for ${id}`);
    } catch (e) {
      console.warn("Discard failed:", e);
    }
  }

  function findPartialFor(id: string): PartialDownloadInfo | undefined {
    const short = normalizeModelId(id);
    return partials.find((p) => p.modelId === id || p.modelId === short);
  }

  function handleKeydown(e: KeyboardEvent) {
    const tag = (e.target as HTMLElement)?.tagName;
    if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return;
    if (e.key === "j" || e.key === "ArrowDown") {
      e.preventDefault();
      focusIndex = Math.min(Math.max(0, installedModels.length - 1), focusIndex + 1);
    } else if (e.key === "k" || e.key === "ArrowUp") {
      e.preventDefault();
      focusIndex = Math.max(0, focusIndex - 1);
    } else if (e.key === "Enter") {
      const m = installedModels[focusIndex];
      if (m && !isModelActive(m.id)) {
        e.preventDefault();
        void setActive(m.id);
      }
    }
  }

  onMount(() => {
    let unlisten: UnlistenFn | null = null;
    void loadState();
    void loadInitialCatalog();

    if (isTauri()) {
      listen<DownloadProgress>("model-download-progress", (event) => {
        activeDownload = event.payload;
      }).then((fn) => {
        unlisten = fn;
      });
    }

    function onVisibilityChange() {
      if (!document.hidden && !activeDownload) {
        void loadState();
      }
    }

    document.addEventListener("visibilitychange", onVisibilityChange);
    window.addEventListener("keydown", handleKeydown);
    return () => {
      if (jobTimer) clearInterval(jobTimer);
      if (searchDebounce) clearTimeout(searchDebounce);
      document.removeEventListener("visibilitychange", onVisibilityChange);
      unlisten?.();
      window.removeEventListener("keydown", handleKeydown);
    };
  });
</script>

<svelte:head>
  <title>Speech models — Narad</title>
</svelte:head>

<div class="content-scroll pad" data-od-id="models">
  <p class="small muted lede">
    Narad runs all speech recognition locally with no audio leaving this machine. Speed and memory show up here after the active model transcribes once — measured directly on your CPU.
  </p>

  <!-- 1. Active Speech Model Card -->
  <div class="active-card" data-od-id="active-model-card">
    <div class="active-card-top">
      <div class="active-card-meta">
        <div class="active-eyebrow">ACTIVE SPEECH MODEL</div>
        <div class="active-name-row">
          <span class="active-name mono">{active}</span>
          {#if !daemonOnline}
            <span class="badge badge-warn">Daemon offline</span>
          {:else if activeLoaded}
            <span class="badge badge-ok">Loaded &amp; ready</span>
          {:else}
            <span class="badge badge-warn">Not loaded — choose an installed model</span>
          {/if}
        </div>
        <div class="active-sub">
          <span>{telemetry?.architecture || activeModelInfo?.architecture || "Speech Recognition"}</span>
          {#if activeModelInfo && activeModelInfo.sizeBytes > 0}
            <span>· {formatBytes(activeModelInfo.sizeBytes)} on disk</span>
          {/if}
          {#if telemetry?.threads}
            <span>· {telemetry.threads} CPU threads</span>
          {/if}
        </div>
      </div>
      <div class="active-card-actions">
        <button
          type="button"
          class="btn"
          onclick={measureActive}
          disabled={!daemonOnline || !activeLoaded || measuring}
        >
          {measuring ? "Measuring…" : "Measure now"}
        </button>
      </div>
    </div>

    {#if daemonOnline && !activeLoaded}
      <div class="alert-banner">
        The configured model <span class="mono">{active}</span> could not be loaded (missing or corrupted weights). Select a working model below so dictation works.
      </div>
    {/if}
  </div>

  <!-- 2. Performance & Resource Telemetry -->
  <h2 class="group-label section-gap">Speed &amp; memory during transcription</h2>
  <p class="small muted section-hint">
    Live hardware measurements for <span class="mono">{active}</span>. Lower RTF gives faster dictation; lower RAM leaves more memory for other apps.
  </p>
  <div class="group telemetry-grid" data-od-id="model-bench">
    <div class="row telemetry-row">
      <div class="row-main">
        <div class="row-title">
          Speed
          {#if telemetry && telemetry.measurements > 0 && Number.isFinite(telemetry.rtf)}
            <span class="badge badge-neutral">{speedRatingLabel(telemetry.rtf)}</span>
          {/if}
        </div>
        <div class="row-sub">
          {#if telemetry && telemetry.measurements > 0 && Number.isFinite(telemetry.lastDecodeMs)}
            <span>
              Decode latency: <strong class="mono">{Math.round(telemetry.lastDecodeMs)} ms</strong>
              {#if Number.isFinite(telemetry.lastAudioMs) && telemetry.lastAudioMs > 0}
                for {(telemetry.lastAudioMs / 1000).toFixed(1)}s audio ·
              {:else}
                ·
              {/if}
              Real-time factor: <strong class="mono">{telemetry.rtf.toFixed(3)}x</strong>
              {#if telemetry.rtf > 0}
                ({(1 / telemetry.rtf).toFixed(1)}x faster than real-time)
              {/if}
            </span>
          {:else}
            Appears automatically after the active model transcribes once, or click <strong>Measure now</strong> above.
          {/if}
        </div>
      </div>
      <span class="mono telemetry-val">
        {#if telemetry && telemetry.measurements > 0 && Number.isFinite(telemetry.lastDecodeMs)}
          {Math.round(telemetry.lastDecodeMs)} ms
        {:else}
          Pending
        {/if}
      </span>
    </div>

    <div class="row telemetry-row">
      <div class="row-main">
        <div class="row-title">Memory during transcription</div>
        <div class="row-sub">
          {#if telemetry && Number.isFinite(telemetry.rssMb) && telemetry.rssMb > 0}
            <span>
              Resident RAM (RSS): <strong class="mono">{Math.round(telemetry.rssMb)} MB</strong>
              {#if Number.isFinite(telemetry.peakRssMb) && telemetry.peakRssMb > 0}
                · Peak RAM: <strong class="mono">{Math.round(telemetry.peakRssMb)} MB</strong>
              {/if}
              {#if telemetry.threads > 0}
                · Threads: <strong class="mono">{telemetry.threads}</strong>
              {/if}
            </span>
          {:else}
            Measured locally from naradd process memory while the engine runs.
          {/if}
        </div>
      </div>
      <span class="mono telemetry-val">
        {#if telemetry && Number.isFinite(telemetry.rssMb) && telemetry.rssMb > 0}
          {Math.round(telemetry.rssMb)} MB
        {:else}
          —
        {/if}
      </span>
    </div>
  </div>

  <!-- 3. Active or Interrupted Downloads (Resumable byte-range manager) -->
  {#if activeDownload || partials.length > 0}
    <h2 class="group-label section-gap">Downloads</h2>
    <div class="group" data-od-id="download-manager">
      {#if activeDownload}
        <div class="dl-card">
          <div class="dl-head">
            <div>
              <div class="row-title mono">{activeDownload.modelId}</div>
              <div class="row-sub">{activeDownload.message}</div>
            </div>
            <div class="row-actions">
              {#if activeDownload.status === "downloading" || activeDownload.status === "resolving"}
                <button
                  type="button"
                  class="btn"
                  onclick={() => pauseDownload(activeDownload!.modelId)}
                >
                  Pause
                </button>
              {:else if activeDownload.status === "paused" || activeDownload.status === "failed"}
                <button
                  type="button"
                  class="btn btn-primary"
                  onclick={() => startDownload(activeDownload!.modelId, activeDownload!.repoId)}
                >
                  Resume
                </button>
                <button
                  type="button"
                  class="btn btn-quiet btn-danger"
                  onclick={() => discardPartial(activeDownload!.modelId)}
                >
                  Discard
                </button>
              {/if}
            </div>
          </div>
          <div
            class="dl-progress"
            role="progressbar"
            aria-valuemin="0"
            aria-valuemax="100"
            aria-valuenow={Math.round(activeDownload.pct)}
            aria-label="Downloading {activeDownload.modelId}"
            data-od-id="download-progress"
          >
            <b style="width: {Math.max(1, activeDownload.pct)}%;"></b>
          </div>
          <div class="dl-stats mono small muted">
            <span>
              {formatBytes(activeDownload.bytesDownloaded)}
              {#if activeDownload.totalBytes > 0}
                / {formatBytes(activeDownload.totalBytes)} ({activeDownload.pct.toFixed(1)}%)
              {/if}
            </span>
            <span>
              {#if activeDownload.speedBytesPerSec > 0}
                {formatSpeed(activeDownload.speedBytesPerSec)}
                {#if activeDownload.etaSeconds}
                  · {formatEta(activeDownload.etaSeconds)}
                {/if}
              {:else if activeDownload.status === "paused"}
                Bytes preserved — safe to resume anytime
              {:else}
                {activeDownload.status}
              {/if}
            </span>
          </div>
        </div>
      {/if}

      {#each partials.filter((p) => !activeDownload || p.modelId !== activeDownload.modelId) as part (part.modelId)}
        <div class="dl-card">
          <div class="dl-head">
            <div>
              <div class="row-title mono">
                {part.modelId}
                <span class="badge badge-warn">Paused ({part.pct.toFixed(1)}%)</span>
              </div>
              <div class="row-sub">
                {formatBytes(part.bytesDownloaded)} of {formatBytes(part.totalBytes)} preserved on disk — resumes from exact stop byte
              </div>
            </div>
            <div class="row-actions">
              <button
                type="button"
                class="btn btn-primary"
                onclick={() => startDownload(part.modelId, part.repoId)}
              >
                Resume
              </button>
              <button
                type="button"
                class="btn btn-quiet btn-danger"
                onclick={() => discardPartial(part.modelId)}
              >
                Discard
              </button>
            </div>
          </div>
          <div class="dl-progress">
            <b style="width: {Math.max(2, part.pct)}%;"></b>
          </div>
        </div>
      {/each}
    </div>
  {/if}

  <!-- 4. Installed on This Machine -->
  <h2 class="group-label section-gap" id="installed-label">On this machine</h2>
  <div class="group" id="model-list" data-od-id="model-list" role="list">
    {#each installedModels as model, i (model.id)}
      <div
        class="row {i === focusIndex ? 'is-selected' : ''}"
        role="listitem"
        data-od-id="model-{model.id}"
        onclick={(e) => {
          if ((e.target as HTMLElement)?.closest("button")) return;
          focusIndex = i;
        }}
      >
        <div class="row-main">
          <div class="row-title mono">
            {model.id}
            {#if isModelActive(model.id)}
              <span class="badge badge-ok">Active</span>
            {/if}
          </div>
          <div class="row-sub">
            {model.architecture}
            {#if model.sizeBytes > 0}
              · {formatBytes(model.sizeBytes)}
            {/if}
          </div>
        </div>
        <div class="row-actions">
          {#if isModelActive(model.id)}
            <span class="mono small muted">In use</span>
          {:else}
            <button
              type="button"
              class="btn"
              disabled={switchingId !== null}
              onclick={() => setActive(model.id)}
            >
              {switchingId === model.id ? "Loading…" : "Set active"}
            </button>
            {#if model.id !== "parakeet-ctc-110m-int8"}
              <button type="button" class="btn btn-quiet" onclick={() => removeModel(model.id)}>
                Remove
              </button>
            {/if}
          {/if}
        </div>
      </div>
    {/each}

    {#each quickCatalogFiltered as qm (qm.id)}
      {@const part = findPartialFor(qm.id)}
      <div class="row" role="listitem" data-od-id="model-{qm.id}">
        <div class="row-main">
          <div class="row-title mono">{qm.id}</div>
          <div class="row-sub">{qm.size} · {qm.note}</div>
        </div>
        <div class="row-actions">
          {#if part}
            <button
              type="button"
              class="btn btn-primary"
              onclick={() => startDownload(qm.id, qm.repoId)}
            >
              Resume ({part.pct.toFixed(0)}%)
            </button>
          {:else}
            <button
              type="button"
              class="btn"
              data-od-id="download-{qm.id}"
              disabled={Boolean(activeDownload && activeDownload.status === "downloading")}
              onclick={() => startDownload(qm.id, qm.repoId)}
            >
              Download
            </button>
          {/if}
        </div>
      </div>
    {/each}
  </div>

  <!-- 5. Hugging Face Hub Autocomplete Discovery -->
  <h2 class="group-label section-gap">Available on Hugging Face Hub</h2>
  <div class="search-wrap">
    <div class="search-bar">
      <svg class="icon muted" viewBox="0 0 24 24" aria-hidden="true">
        <circle cx="11" cy="11" r="7" />
        <path d="m20 20-3.5-3.5" />
      </svg>
      <input
        type="search"
        class="search-input mono"
        placeholder="Type to search models (e.g. whisper, zipformer, sense-voice, moonshine)..."
        aria-label="Search Hugging Face speech models"
        aria-autocomplete="list"
        aria-expanded={autocompleteOpen && autocompleteSuggestions.length > 0}
        bind:value={searchQuery}
        oninput={handleSearchInput}
        onfocus={() => { autocompleteOpen = true; }}
        onblur={() => { setTimeout(() => { autocompleteOpen = false; }, 160); }}
        onkeydown={(e) => {
          if (e.key === "ArrowDown" && autocompleteSuggestions.length > 0) {
            e.preventDefault();
            autocompleteOpen = true;
            autocompleteIdx = (autocompleteIdx + 1) % autocompleteSuggestions.length;
          } else if (e.key === "ArrowUp" && autocompleteSuggestions.length > 0) {
            e.preventDefault();
            autocompleteIdx =
              autocompleteIdx <= 0 ? autocompleteSuggestions.length - 1 : autocompleteIdx - 1;
          } else if (e.key === "Enter") {
            e.preventDefault();
            if (autocompleteOpen && autocompleteIdx >= 0 && autocompleteSuggestions[autocompleteIdx]) {
              selectAutocomplete(autocompleteSuggestions[autocompleteIdx]);
            } else {
              autocompleteOpen = false;
              void searchWeb(searchQuery);
            }
          } else if (e.key === "Escape") {
            autocompleteOpen = false;
          }
        }}
      />
      {#if searchQuery}
        <button
          type="button"
          class="btn btn-quiet"
          onclick={() => {
            searchQuery = "";
            autocompleteOpen = false;
            webModels = allKnownWeb;
          }}
        >
          Clear
        </button>
      {/if}
      <button type="button" class="btn" onclick={() => { autocompleteOpen = false; void searchWeb(); }} disabled={searching}>
        {searching ? "Searching…" : "Search"}
      </button>
    </div>

    {#if autocompleteOpen && searchQuery.trim().length > 0 && autocompleteSuggestions.length > 0}
      <div class="autocomplete-menu" role="listbox" aria-label="Model suggestions">
        {#each autocompleteSuggestions as sug, idx (sug.repoId)}
          <button
            type="button"
            class="autocomplete-item {idx === autocompleteIdx ? 'is-highlighted' : ''}"
            role="option"
            aria-selected={idx === autocompleteIdx}
            onmousedown={(e) => {
              e.preventDefault();
              selectAutocomplete(sug);
            }}
          >
            <span class="mono">{sug.id}</span>
            <span class="autocomplete-meta">{sug.architecture}</span>
          </button>
        {/each}
      </div>
    {/if}
  </div>

  <div class="chip-row" role="tablist" aria-label="Filter by architecture">
    {#each ARCH_FILTERS as arch}
      <button
        type="button"
        class="chip {archFilter === arch ? 'is-selected' : ''}"
        onclick={() => { archFilter = arch; }}
      >
        {arch}
      </button>
    {/each}
  </div>

  {#if filteredWebModels.length > 0}
    <div class="group" role="list">
      {#each displayedWebModels as wm (wm.repoId)}
        {@const dlHere = activeDownload?.modelId === wm.id}
        {@const part = findPartialFor(wm.id)}
        {@const local = isModelInstalled(wm.id, wm.repoId)}
        {@const isAct = isModelActive(wm.id, wm.repoId)}
        <div class="row" role="listitem">
          <div class="row-main">
            <div class="row-title">
              <span>{wm.name}</span>
              <span class="badge badge-neutral">{wm.architecture}</span>
            </div>
            <div class="row-sub">
              <span class="mono">{wm.repoId}</span> · ~{wm.sizeMb} MB · {wm.description}
            </div>
          </div>
          <div class="row-actions">
            {#if dlHere && activeDownload}
              <span class="mono small muted">{activeDownload.pct.toFixed(0)}%</span>
              {#if activeDownload.status === "downloading"}
                <button type="button" class="btn" onclick={() => pauseDownload(wm.id)}>Pause</button>
              {:else}
                <button
                  type="button"
                  class="btn btn-primary"
                  onclick={() => startDownload(wm.id, wm.repoId)}
                >
                  Resume
                </button>
              {/if}
            {:else if isAct}
              <span class="badge badge-ok">Active</span>
            {:else if local}
              <button
                type="button"
                class="btn"
                disabled={switchingId !== null}
                onclick={() => setActive(wm.id)}
              >
                {switchingId === wm.id ? "Loading…" : "Set active"}
              </button>
            {:else if part}
              <button
                type="button"
                class="btn btn-primary"
                onclick={() => startDownload(wm.id, wm.repoId)}
              >
                Resume ({part.pct.toFixed(0)}%)
              </button>
            {:else}
              <button
                type="button"
                class="btn"
                disabled={Boolean(activeDownload && activeDownload.status === "downloading")}
                onclick={() => startDownload(wm.id, wm.repoId)}
              >
                Download
              </button>
            {/if}
          </div>
        </div>
      {/each}
      {#if displayedWebModels.length < filteredWebModels.length}
        <div class="row">
          <div class="row-main">
            <div class="row-sub">
              Showing {displayedWebModels.length} of {filteredWebModels.length} models
            </div>
          </div>
          <div class="row-actions">
            <button type="button" class="btn btn-quiet" onclick={() => { showAllWeb = true; }}>
              Show all {filteredWebModels.length}
            </button>
          </div>
        </div>
      {/if}
    </div>
  {:else}
    <div class="group">
      <div class="row">
        <div class="row-main">
          <div class="row-title">No matching models</div>
          <div class="row-sub">Try clearing the filter or typing a Hugging Face owner/repo ID.</div>
        </div>
      </div>
    </div>
  {/if}
</div>

<style>
  .active-card {
    border: 1px solid var(--border);
    border-radius: 12px;
    background: var(--surface);
    padding: 16px;
    display: flex;
    flex-direction: column;
    gap: 12px;
  }

  .active-card-top {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 16px;
    flex-wrap: wrap;
  }

  .active-card-meta {
    display: flex;
    flex-direction: column;
    gap: 4px;
    min-width: 0;
  }

  .active-eyebrow {
    font-size: 11px;
    font-weight: 600;
    letter-spacing: 0.08em;
    color: var(--muted);
  }

  .active-name-row {
    display: flex;
    align-items: center;
    gap: 10px;
    flex-wrap: wrap;
  }

  .active-name {
    font-size: 16px;
    font-weight: 600;
    color: var(--fg);
  }

  .active-sub {
    display: flex;
    gap: 6px;
    flex-wrap: wrap;
    font-size: 13px;
    color: var(--muted);
  }

  .alert-banner {
    padding: 10px 12px;
    border-radius: 8px;
    background: oklch(60% 0.16 25 / 0.14);
    border: 1px solid oklch(65% 0.16 25 / 0.35);
    color: var(--fg);
    font-size: 13px;
  }

  .badge {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    padding: 2px 8px;
    border-radius: 99px;
    font-size: 11px;
    font-weight: 600;
    letter-spacing: 0.02em;
    vertical-align: middle;
  }

  .badge-ok {
    background: oklch(65% 0.15 150 / 0.18);
    color: oklch(78% 0.14 150);
    border: 1px solid oklch(65% 0.15 150 / 0.35);
  }

  .badge-warn {
    background: oklch(72% 0.15 70 / 0.16);
    color: oklch(84% 0.13 70);
    border: 1px solid oklch(72% 0.15 70 / 0.35);
  }

  .badge-neutral {
    background: var(--raised);
    color: var(--muted);
    border: 1px solid var(--border);
  }

  .section-hint {
    margin: -2px 0 8px;
  }

  .telemetry-val {
    font-size: 14px;
    font-weight: 600;
    color: var(--fg);
    white-space: nowrap;
  }

  .dl-card {
    padding: 12px 14px;
    display: flex;
    flex-direction: column;
    gap: 8px;
    border-top: 1px solid var(--border);
  }

  .dl-card:first-child {
    border-top: 0;
  }

  .dl-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    flex-wrap: wrap;
  }

  .dl-progress {
    width: 100%;
    height: 8px;
    border-radius: 99px;
    background: var(--bg);
    border: 1px solid var(--border);
    overflow: hidden;
  }

  .dl-progress b {
    display: block;
    height: 100%;
    background: var(--accent);
    transition: width 140ms ease-out;
  }

  .dl-stats {
    display: flex;
    justify-content: space-between;
    gap: 12px;
    flex-wrap: wrap;
  }

  .search-wrap {
    position: relative;
    margin-bottom: 10px;
  }

  .search-bar {
    display: flex;
    align-items: center;
    gap: 8px;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 10px;
    padding: 6px 8px 6px 12px;
  }

  .search-bar:focus-within {
    border-color: var(--accent);
  }

  .search-input {
    flex: 1;
    min-width: 0;
    border: 0;
    background: transparent;
    color: var(--fg);
    font-size: 13px;
    outline: none;
  }

  .autocomplete-menu {
    position: absolute;
    left: 0;
    right: 0;
    top: calc(100% + 4px);
    z-index: 30;
    background: var(--raised);
    border: 1px solid var(--border);
    border-radius: 10px;
    box-shadow: 0 8px 20px rgba(0, 0, 0, 0.38);
    overflow: hidden;
  }

  .autocomplete-item {
    width: 100%;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 9px 12px;
    border: 0;
    border-top: 1px solid var(--border);
    background: transparent;
    color: var(--fg);
    font-size: 13px;
    text-align: left;
    cursor: pointer;
  }

  .autocomplete-item:first-child {
    border-top: 0;
  }

  .autocomplete-item:hover,
  .autocomplete-item.is-highlighted {
    background: rgba(53, 132, 228, 0.16);
  }

  .autocomplete-meta {
    font-size: 11px;
    color: var(--muted);
    white-space: nowrap;
  }

  .chip-row {
    display: flex;
    gap: 6px;
    flex-wrap: wrap;
    margin-bottom: 12px;
  }

  .chip {
    padding: 5px 11px;
    border-radius: 99px;
    border: 1px solid var(--border);
    background: var(--surface);
    color: var(--muted);
    font-size: 12px;
    font-weight: 500;
    cursor: pointer;
    transition: background-color 90ms ease-out, color 90ms ease-out, border-color 90ms ease-out;
  }

  .chip:hover {
    color: var(--fg);
    background: var(--raised);
  }

  .chip.is-selected {
    background: rgba(53, 132, 228, 0.2);
    border-color: rgba(53, 132, 228, 0.55);
    color: var(--fg);
  }
</style>
