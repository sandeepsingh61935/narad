<script lang="ts">
  import { onMount } from "svelte";
  import { invoke } from "@tauri-apps/api/core";
  import { defaultConfig, type DashboardConfig } from "$lib/config";
  import { SAVED_NOTICE, saveDashboardConfig } from "$lib/settings-form";
  import { validateAudioConfig } from "$lib/audio-settings";

  let config = $state<DashboardConfig>(defaultConfig());
  let silence = $state("2");
  let cap = $state("300");
  let loaded = $state(false);
  let error = $state<string | null>(null);
  let notice = $state<string | null>(null);
  let saveChain: Promise<void> = Promise.resolve();

  function showSeconds(next: DashboardConfig) {
    silence = String(next.audio.auto_stop_silence_secs);
    cap = String(next.audio.max_duration_secs);
  }

  async function load() {
    error = null;
    try {
      config = await invoke<DashboardConfig>("load_config");
      showSeconds(config);
      loaded = true;
    } catch (caught) {
      loaded = false;
      error = caught instanceof Error ? caught.message : String(caught);
    }
  }

  function commit() {
    if (!loaded) return;
    const validated = validateAudioConfig({
      silenceRaw: silence,
      capRaw: cap,
      inputTarget: config.audio.input_target,
    });
    if (!validated.ok) {
      error = validated.error;
      notice = null;
      return;
    }
    const toSave: DashboardConfig = {
      ...config,
      audio: {
        ...config.audio,
        auto_stop_silence_secs: validated.silenceSecs,
        max_duration_secs: validated.capSecs,
        input_target: validated.inputTarget,
      },
    };
    error = null;
    saveChain = saveChain.then(
      () => persist(toSave),
      () => persist(toSave),
    );
  }

  async function persist(toSave: DashboardConfig) {
    const result = await saveDashboardConfig(toSave);
    if (!result.ok) {
      error = result.error;
      notice = null;
      return;
    }
    config = result.config;
    showSeconds(result.config);
    notice = SAVED_NOTICE;
    error = null;
  }

  onMount(() => {
    void load();
  });
</script>

<section class="flex-1 overflow-y-auto px-6 py-8 flex justify-center bg-surface min-w-0">
  <div class="w-full max-w-[680px] flex flex-col gap-6">
    <div class="flex flex-col gap-1">
      <h1 class="font-headline-lg text-headline-lg text-on-surface tracking-tight">Audio</h1>
      <p class="font-body-default text-body-default text-on-surface-variant">
        Microphone and recording limits. The daemon reads this config on its next start.
      </p>
      {#if error}
        <p class="font-body-muted text-body-muted text-error" role="alert">{error}</p>
      {/if}
      {#if notice}
        <p class="font-body-muted text-body-muted text-on-surface" role="status">{notice}</p>
      {/if}
    </div>

    <div class="bg-surface-container-low rounded-xl overflow-hidden flex flex-col border border-outline-variant/30">
      <div class="p-4 flex items-center justify-between gap-4">
        <div class="flex flex-col min-w-0">
          <label class="font-body-default text-body-default text-on-surface" for="input-target">
            Microphone
          </label>
          <span class="font-body-muted text-body-muted text-on-surface-variant">
            PipeWire source id. Leave empty for the system default.
          </span>
        </div>
        <input
          id="input-target"
          class="w-56 min-h-[36px] bg-surface-container-high text-on-surface font-body-default text-body-default px-3 py-1.5 rounded-lg border border-outline-variant/30 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-offset-1 focus-visible:ring-offset-surface-container disabled:opacity-50 disabled:cursor-not-allowed"
          type="text"
          autocomplete="off"
          spellcheck="false"
          bind:value={config.audio.input_target}
          disabled={!loaded}
          onblur={commit}
        />
      </div>
      <div class="h-px bg-surface-container-high w-full"></div>
      <div class="p-4 flex items-center justify-between gap-4">
        <div class="flex flex-col min-w-0">
          <span class="font-body-default text-body-default text-on-surface">Sound cues</span>
          <span class="font-body-muted text-body-muted text-on-surface-variant">
            Play audio cues on dictation start, stop, cancel, and error.
          </span>
        </div>
        <button
          id="sounds-enabled"
          aria-checked={config.audio.sounds_enabled}
          aria-label="Sound cues"
          class="w-11 h-6 {config.audio.sounds_enabled ? 'bg-primary-container' : 'bg-surface-container-highest'} rounded-full relative p-0.5 transition-colors cursor-pointer flex items-center shrink-0 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-offset-1 focus-visible:ring-offset-surface-container disabled:opacity-50 disabled:cursor-not-allowed"
          role="switch"
          type="button"
          disabled={!loaded}
          onclick={() => {
            config.audio.sounds_enabled = !config.audio.sounds_enabled;
            commit();
          }}
        >
          <span
            class="w-5 h-5 {config.audio.sounds_enabled ? 'bg-on-primary-container translate-x-5' : 'bg-outline translate-x-0'} rounded-full shadow transition-transform flex items-center justify-center"
          >
            {#if config.audio.sounds_enabled}
              <span class="material-symbols-outlined text-[12px] text-primary" aria-hidden="true">check</span>
            {/if}
          </span>
        </button>
      </div>
      <div class="h-px bg-surface-container-high w-full"></div>
      <div class="p-4 flex items-center justify-between gap-4">
        <div class="flex flex-col min-w-0">
          <span class="font-body-default text-body-default text-on-surface">Noise suppression</span>
          <span class="font-body-muted text-body-muted text-on-surface-variant">
            RNNoise before VAD and ASR. Off until you turn it on.
          </span>
        </div>
        <button
          id="noise-suppression"
          aria-checked={config.audio.noise_suppression}
          aria-label="Noise suppression"
          class="w-11 h-6 {config.audio.noise_suppression ? 'bg-primary-container' : 'bg-surface-container-highest'} rounded-full relative p-0.5 transition-colors cursor-pointer flex items-center shrink-0 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-offset-1 focus-visible:ring-offset-surface-container disabled:opacity-50 disabled:cursor-not-allowed"
          role="switch"
          type="button"
          disabled={!loaded}
          onclick={() => {
            config.audio.noise_suppression = !config.audio.noise_suppression;
            commit();
          }}
        >
          <span
            class="w-5 h-5 {config.audio.noise_suppression ? 'bg-on-primary-container translate-x-5' : 'bg-outline translate-x-0'} rounded-full shadow transition-transform flex items-center justify-center"
          >
            {#if config.audio.noise_suppression}
              <span class="material-symbols-outlined text-[12px] text-primary" aria-hidden="true">check</span>
            {/if}
          </span>
        </button>
      </div>
      <div class="h-px bg-surface-container-high w-full"></div>
      <div class="p-4 flex items-center justify-between gap-4">
        <div class="flex flex-col min-w-0">
          <label class="font-body-default text-body-default text-on-surface" for="silence-stop">
            Silence stop
          </label>
          <span class="font-body-muted text-body-muted text-on-surface-variant">
            Seconds without speech before auto-stop. 0 turns silence stop off.
          </span>
        </div>
        <input
          id="silence-stop"
          class="w-24 min-h-[36px] bg-surface-container-high text-on-surface font-body-default text-body-default px-3 py-1.5 rounded-lg border border-outline-variant/30 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-offset-1 focus-visible:ring-offset-surface-container disabled:opacity-50 disabled:cursor-not-allowed"
          type="text"
          inputmode="numeric"
          autocomplete="off"
          bind:value={silence}
          disabled={!loaded}
          onblur={commit}
        />
      </div>
      <div class="h-px bg-surface-container-high w-full"></div>
      <div class="p-4 flex items-center justify-between gap-4">
        <div class="flex flex-col min-w-0">
          <label class="font-body-default text-body-default text-on-surface" for="max-duration">
            Maximum duration
          </label>
          <span class="font-body-muted text-body-muted text-on-surface-variant">
            Hard cap on one recording, in seconds. 0 turns the cap off.
          </span>
        </div>
        <input
          id="max-duration"
          class="w-24 min-h-[36px] bg-surface-container-high text-on-surface font-body-default text-body-default px-3 py-1.5 rounded-lg border border-outline-variant/30 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-offset-1 focus-visible:ring-offset-surface-container disabled:opacity-50 disabled:cursor-not-allowed"
          type="text"
          inputmode="numeric"
          autocomplete="off"
          bind:value={cap}
          disabled={!loaded}
          onblur={commit}
        />
      </div>
    </div>

    <div class="bg-surface-container-low rounded-xl overflow-hidden flex flex-col border border-outline-variant/30">
      <div class="p-4 flex items-center justify-between gap-4">
        <div class="flex flex-col min-w-0">
          <label class="font-body-default text-body-default text-on-surface" for="delivery-mode">
            Delivery mode
          </label>
          <span class="font-body-muted text-body-muted text-on-surface-variant">
            Stream words to cursor while speaking, or transcribe in one batch on Stop.
          </span>
        </div>
        <select
          id="delivery-mode"
          class="bg-surface-container-high text-on-surface font-body-default text-body-default px-3 py-1.5 rounded-lg border border-outline-variant/30 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary disabled:opacity-50"
          bind:value={config.audio.delivery_mode}
          disabled={!loaded}
          onchange={commit}
        >
          <option value="streaming_live">Live streaming</option>
          <option value="batch_on_stop">Batch on Stop</option>
        </select>
      </div>
      <div class="h-px bg-surface-container-high w-full"></div>
      <div class="p-4 flex items-center justify-between gap-4">
        <div class="flex flex-col min-w-0">
          <span class="font-body-default text-body-default text-on-surface">Live preview with offline models</span>
          <span class="font-body-muted text-body-muted text-on-surface-variant">
            Pair offline engines (Parakeet, Whisper) with lightweight Zipformer for instant cursor text.
          </span>
        </div>
        <button
          id="streaming-live-preview"
          aria-checked={config.audio.streaming_live_preview}
          aria-label="Live preview with offline models"
          class="w-11 h-6 {config.audio.streaming_live_preview ? 'bg-primary-container' : 'bg-surface-container-highest'} rounded-full relative p-0.5 transition-colors cursor-pointer flex items-center shrink-0 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-offset-1 focus-visible:ring-offset-surface-container disabled:opacity-50 disabled:cursor-not-allowed"
          role="switch"
          type="button"
          disabled={!loaded || config.audio.delivery_mode !== "streaming_live"}
          onclick={() => {
            config.audio.streaming_live_preview = !config.audio.streaming_live_preview;
            commit();
          }}
        >
          <span
            class="w-5 h-5 {config.audio.streaming_live_preview ? 'bg-on-primary-container translate-x-5' : 'bg-outline translate-x-0'} rounded-full shadow transition-transform flex items-center justify-center"
          >
            {#if config.audio.streaming_live_preview}
              <span class="material-symbols-outlined text-[12px] text-primary" aria-hidden="true">check</span>
            {/if}
          </span>
        </button>
      </div>
      <div class="h-px bg-surface-container-high w-full"></div>
      <div class="p-4 flex items-center justify-between gap-4">
        <div class="flex flex-col min-w-0">
          <label class="font-body-default text-body-default text-on-surface" for="fallback-typing-strategy">
            Non-IME live typing strategy
          </label>
          <span class="font-body-muted text-body-muted text-on-surface-variant">
            Used when the target window does not support IBus pre-edit (terminals, XWayland).
          </span>
        </div>
        <select
          id="fallback-typing-strategy"
          class="bg-surface-container-high text-on-surface font-body-default text-body-default px-3 py-1.5 rounded-lg border border-outline-variant/30 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary disabled:opacity-50"
          bind:value={config.audio.fallback_typing_strategy}
          disabled={!loaded || config.audio.delivery_mode !== "streaming_live"}
          onchange={commit}
        >
          <option value="local_agreement">Word-by-word (LocalAgreement-2)</option>
          <option value="endpoint_phrase">End-of-phrase commits</option>
        </select>
      </div>
    </div>

    <div class="bg-surface-container-low rounded-xl overflow-hidden flex flex-col border border-outline-variant/30">
      <div class="p-4 flex items-center justify-between gap-4">
        <div class="flex flex-col min-w-0">
          <span class="font-body-default text-body-default text-on-surface">Wake word</span>
          <span class="font-body-muted text-body-muted text-on-surface-variant">
            Listen for 'Hey Narad' in background. Keeps microphone open.
          </span>
        </div>
        <button
          id="wake-word-enabled"
          aria-checked={config.activation.wake_word_enabled}
          aria-label="Wake word"
          class="w-11 h-6 {config.activation.wake_word_enabled ? 'bg-primary-container' : 'bg-surface-container-highest'} rounded-full relative p-0.5 transition-colors cursor-pointer flex items-center shrink-0 before:absolute before:-inset-2 before:content-[''] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-offset-1 focus-visible:ring-offset-surface-container disabled:opacity-50 disabled:cursor-not-allowed"
          role="switch"
          type="button"
          disabled={!loaded}
          onclick={() => {
            config.activation.wake_word_enabled = !config.activation.wake_word_enabled;
            commit();
          }}
        >
          <span
            class="w-5 h-5 {config.activation.wake_word_enabled ? 'bg-on-primary-container translate-x-5' : 'bg-outline translate-x-0'} rounded-full shadow transition-transform flex items-center justify-center"
          >
            {#if config.activation.wake_word_enabled}
              <span class="material-symbols-outlined text-[12px] text-primary" aria-hidden="true">check</span>
            {/if}
          </span>
        </button>
      </div>
    </div>
  </div>
</section>
