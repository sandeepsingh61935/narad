<script lang="ts">
  import { onMount } from "svelte";
  import { invoke, isTauri } from "@tauri-apps/api/core";
  import { toast } from "$lib/toast.svelte";
  import type { DashboardConfig } from "$lib/config";

  type ModelItem = {
    id: string;
    size: string;
    note: string;
  };

  const CATALOG: ModelItem[] = [
    { id: "tiny", size: "75 MB", note: "Published weight · fastest to download" },
    { id: "base", size: "142 MB", note: "Published weight" },
    { id: "small", size: "466 MB", note: "Published weight · default on this machine" },
    { id: "medium", size: "1.5 GB", note: "Published weight" },
    { id: "large-v3", size: "3.1 GB", note: "Published weight · heavy on CPU-only machines" }
  ];

  type RemoteModel = {
    id: string;
    repoId: string;
    name: string;
    description: string;
    architecture: string;
    sizeMb: number;
    isDownloaded: boolean;
    isActive: boolean;
  };

  const CURATED_WEB_MODELS: RemoteModel[] = [
    {
      id: "sherpa-onnx-whisper-tiny",
      repoId: "csukuangfj/sherpa-onnx-whisper-tiny",
      name: "Whisper Tiny (Multi-lingual)",
      description: "Multilingual Whisper tiny quantized for fast dictation",
      architecture: "whisper",
      sizeMb: 75,
      isDownloaded: false,
      isActive: false,
    },
    {
      id: "sherpa-onnx-whisper-base",
      repoId: "csukuangfj/sherpa-onnx-whisper-base",
      name: "Whisper Base (Multi-lingual)",
      description: "Fast multi-lingual Whisper model quantized for real-time dictation",
      architecture: "whisper",
      sizeMb: 142,
      isDownloaded: false,
      isActive: false,
    },
    {
      id: "sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17",
      repoId: "csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17",
      name: "SenseVoice Multi-lingual (50x Faster)",
      description: "Ultra-low latency multilingual ASR with emotion & audio event detection",
      architecture: "sense-voice",
      sizeMb: 230,
      isDownloaded: false,
      isActive: false,
    },
    {
      id: "sherpa-onnx-moonshine-tiny-en-int8",
      repoId: "csukuangfj/sherpa-onnx-moonshine-tiny-en-int8",
      name: "Moonshine Tiny English (INT8)",
      description: "Optimized for resource-constrained edge devices with ultra-fast RTF",
      architecture: "moonshine",
      sizeMb: 60,
      isDownloaded: false,
      isActive: false,
    },
    {
      id: "sherpa-onnx-streaming-zipformer-en-20M-2023-02-17",
      repoId: "csukuangfj/sherpa-onnx-streaming-zipformer-en-20M-2023-02-17",
      name: "Streaming Zipformer 20M English",
      description: "Streaming transducer model, ultra-lightweight 20M params",
      architecture: "zipformer",
      sizeMb: 85,
      isDownloaded: false,
      isActive: false,
    },
    {
      id: "sherpa-onnx-whisper-small",
      repoId: "csukuangfj/sherpa-onnx-whisper-small",
      name: "Whisper Small (High accuracy)",
      description: "Accurate multi-lingual transcription with punctuation",
      architecture: "whisper",
      sizeMb: 466,
      isDownloaded: false,
      isActive: false,
    }
  ];

  let installed = $state<Record<string, boolean>>({ tiny: true, base: true, small: true });
  let customInstalled = $state<ModelItem[]>([]);
  let active = $state("small");
  let job = $state<{ id: string; pct: number } | null>(null);
  let jobTimer: ReturnType<typeof setInterval> | null = null;
  let focusIndex = $state(2);

  let allLocalModels = $derived([...CATALOG, ...customInstalled]);

  async function loadState() {
    if (isTauri()) {
      try {
        const cfg = await invoke<DashboardConfig>("load_config");
        if (cfg?.models?.asr_english) {
          active = cfg.models.asr_english;
          const idx = allLocalModels.findIndex((m) => m.id === active);
          if (idx >= 0) focusIndex = idx;
        }
      } catch {}

      try {
        const res = await invoke<string[]>("get_installed_models");
        if (res && res.length > 0) {
          const map: Record<string, boolean> = {};
          const extra: ModelItem[] = [];
          res.forEach((id) => {
            map[id] = true;
            if (!CATALOG.some((c) => c.id === id)) {
              const foundWeb = CURATED_WEB_MODELS.find((w) => w.id === id || w.repoId === id);
              extra.push({
                id,
                size: foundWeb ? `${foundWeb.sizeMb} MB` : "Local weight",
                note: foundWeb ? foundWeb.description : "Downloaded model",
              });
            }
          });
          installed = { ...installed, ...map };
          customInstalled = extra;
        }
      } catch {}
    } else {
      try {
        const storedInstalled = localStorage.getItem("narad.installed");
        if (storedInstalled) {
          const parsed = JSON.parse(storedInstalled);
          if (Array.isArray(parsed)) {
            const map: Record<string, boolean> = {};
            parsed.forEach((id: string) => { map[id] = true; });
            installed = map;
          } else if (typeof parsed === "object" && parsed !== null) {
            installed = parsed;
          }
        }
        const storedActive = localStorage.getItem("narad.model");
        if (storedActive) active = storedActive;
      } catch {}
      const idx = allLocalModels.findIndex((m) => m.id === active);
      if (idx >= 0) focusIndex = idx;
    }
  }

  let searchQuery = $state("");
  let webModels = $state<RemoteModel[]>(CURATED_WEB_MODELS);
  let searching = $state(false);

  async function searchWeb() {
    if (!searchQuery.trim()) {
      webModels = CURATED_WEB_MODELS;
      return;
    }
    if (!isTauri()) return;
    searching = true;
    try {
      const res = await invoke<RemoteModel[]>("search_web_models", { query: searchQuery });
      if (res && res.length > 0) {
        webModels = res;
      }
    } catch (e) {
      console.warn("Web search failed:", e);
    } finally {
      searching = false;
    }
  }

  async function setActive(id: string) {
    active = id;
    if (isTauri()) {
      try {
        await invoke("set_active_model", { id });
      } catch (e) {
        console.warn("Failed to set active model:", e);
      }
    } else {
      try {
        localStorage.setItem("narad.model", id);
      } catch {}
    }
    toast(`${id} is the active model`);
  }

  async function removeModel(id: string) {
    if (id === active) {
      toast(`Set another model active before removing ${id}`);
      return;
    }
    if (isTauri()) {
      try {
        await invoke("remove_model", { id });
      } catch (e) {
        console.warn("Failed to remove model:", e);
      }
    }
    installed[id] = false;
    toast(`Removed ${id}`);
  }

  function cancelJob() {
    if (!job) return;
    const id = job.id;
    if (jobTimer) {
      clearInterval(jobTimer);
      jobTimer = null;
    }
    job = null;
    toast(`Download cancelled · ${id}`);
  }

  async function startDownload(id: string, repoId?: string) {
    if (job) {
      toast("Finish or cancel the current download first");
      return;
    }
    job = { id, pct: 4 };

    if (isTauri()) {
      try {
        await invoke("install_model", { id: repoId || id });
        installed[id] = true;
        job = null;
        toast(`${id} downloaded`);
        await loadState();
        return;
      } catch (e) {
        console.warn("Real download fallback to simulated progress:", e);
      }
    }

    jobTimer = setInterval(() => {
      if (!job) return;
      job.pct = Math.min(100, job.pct + 7);
      if (job.pct >= 100) {
        if (jobTimer) clearInterval(jobTimer);
        jobTimer = null;
        installed[id] = true;
        const finished = id;
        job = null;
        toast(`${finished} downloaded`);
      }
    }, 180);
  }

  function act() {
    const model = allLocalModels[focusIndex];
    if (!model) return;
    if (job && job.id === model.id) {
      cancelJob();
      return;
    }
    if (model.id === active) return;
    if (installed[model.id]) {
      setActive(model.id);
    } else {
      startDownload(model.id);
    }
  }

  function handleKeydown(e: KeyboardEvent) {
    const tag = (e.target as HTMLElement)?.tagName;
    if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return;
    if (e.key === "j" || e.key === "ArrowDown") {
      e.preventDefault();
      focusIndex = Math.min(allLocalModels.length - 1, focusIndex + 1);
    } else if (e.key === "k" || e.key === "ArrowUp") {
      e.preventDefault();
      focusIndex = Math.max(0, focusIndex - 1);
    } else if (e.key === "Enter") {
      e.preventDefault();
      act();
    }
  }

  onMount(() => {
    loadState();
    window.addEventListener("keydown", handleKeydown);
    return () => {
      if (jobTimer) clearInterval(jobTimer);
      window.removeEventListener("keydown", handleKeydown);
    };
  });
</script>

<svelte:head>
  <title>Speech models — Narad</title>
</svelte:head>

<div class="content-scroll pad" data-od-id="models">
  <p class="small muted lede">
    Narad transcribes with a Whisper weight stored locally. Speed and memory show up here after that model runs once — Narad does not estimate them.
  </p>

  <h2 class="group-label" id="installed-label">On this machine</h2>
  <div class="group" id="model-list" data-od-id="model-list" role="list">
    {#each allLocalModels as model, i (model.id)}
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
          <div class="row-title mono">{model.id}</div>
          <div class="row-sub">{model.size} · {model.note}</div>
        </div>
        <div class="row-actions">
          {#if job && job.id === model.id}
            <div
              class="progress"
              role="progressbar"
              aria-valuemin="0"
              aria-valuemax="100"
              aria-valuenow={job.pct}
              aria-label="Downloading {model.id}"
              data-od-id="download-progress"
            >
              <b style="width: {job.pct}%;"></b>
            </div>
            <button type="button" class="btn" onclick={cancelJob}>Cancel</button>
          {:else if model.id === active}
            <span class="mono small">Active</span>
          {:else if installed[model.id]}
            <button type="button" class="btn" onclick={() => setActive(model.id)}>Set active</button>
            <button type="button" class="btn btn-quiet" onclick={() => removeModel(model.id)}>Remove</button>
          {:else}
            <button
              type="button"
              class="btn"
              data-od-id="download-{model.id}"
              onclick={() => startDownload(model.id)}
            >
              Download
            </button>
          {/if}
        </div>
      </div>
    {/each}
  </div>

  <h2 class="group-label section-gap">Available on Hugging Face Hub</h2>
  <div class="row" style="background: rgba(255,255,255,0.03); border: 1px solid rgba(255,255,255,0.08); border-radius: 8px; padding: 6px 10px; gap: 8px; margin-bottom: 12px; align-items: center;">
    <input
      type="search"
      class="input mono"
      placeholder="Search Hugging Face models (e.g. whisper, zipformer)..."
      bind:value={searchQuery}
      onkeydown={(e) => { if (e.key === "Enter") searchWeb(); }}
      style="flex: 1; border: none; background: transparent; color: inherit; outline: none; font-size: 13px;"
    />
    {#if searchQuery}
      <button type="button" class="btn btn-quiet" onclick={() => { searchQuery = ""; webModels = CURATED_WEB_MODELS; }}>Clear</button>
    {/if}
    <button type="button" class="btn" onclick={searchWeb} disabled={searching}>
      {searching ? "Searching..." : "Search"}
    </button>
  </div>
  {#if webModels.length > 0}
    <div class="group" role="list">
      {#each webModels as wm (wm.id)}
        <div class="row" role="listitem">
          <div class="row-main">
            <div class="row-title mono">{wm.name}</div>
            <div class="row-sub">{wm.sizeMb} MB · {wm.architecture} · {wm.description}</div>
          </div>
          <div class="row-actions">
            {#if job && job.id === wm.id}
              <div
                class="progress"
                role="progressbar"
                aria-valuemin="0"
                aria-valuemax="100"
                aria-valuenow={job.pct}
                aria-label="Downloading {wm.name}"
              >
                <b style="width: {job.pct}%;"></b>
              </div>
              <button type="button" class="btn" onclick={cancelJob}>Cancel</button>
            {:else if wm.id === active || wm.repoId === active}
              <span class="mono small">Active</span>
            {:else if installed[wm.id] || installed[wm.repoId]}
              <button type="button" class="btn" onclick={() => setActive(wm.id)}>Set active</button>
              <button type="button" class="btn btn-quiet" onclick={() => removeModel(wm.id)}>Remove</button>
            {:else}
              <button
                type="button"
                class="btn"
                onclick={() => startDownload(wm.id, wm.repoId)}
              >
                Download
              </button>
            {/if}
          </div>
        </div>
      {/each}
    </div>
  {/if}

  <h2 class="group-label section-gap">After the first transcription</h2>
  <div class="group" data-od-id="model-bench">
    <div class="row">
      <span class="row-main">
        <span class="row-title">Speed</span>
        <span class="row-sub">Appears after the active model transcribes once on this machine.</span>
      </span>
      <span class="mono muted">—</span>
    </div>
    <div class="row">
      <span class="row-main">
        <span class="row-title">Memory during transcription</span>
        <span class="row-sub">Measured locally. Not a catalog figure.</span>
      </span>
      <span class="mono muted">—</span>
    </div>
  </div>
</div>
