<script lang="ts">
  import { onMount } from "svelte";
  import { isTauri, invoke } from "@tauri-apps/api/core";
  import { page } from "$app/state";
  import ToastHost from "$lib/ToastHost.svelte";
  import SetupModal from "$lib/SetupModal.svelte";
  import "../app.css";

  let { children } = $props();

  let showSetupModal = $state(false);
  let isTauriApp = $state(typeof window !== "undefined" && isTauri());
  let daemonConnected = $state<boolean | null>(null);
  let activeModelName = $state("parakeet-ctc-110m-int8");

  async function refreshDaemonModelStatus() {
    if (typeof window === "undefined") return;
    if (!isTauri()) {
      daemonConnected = true; // web preview mock mode
      try {
        const stored = localStorage.getItem("narad.model");
        if (stored && stored !== activeModelName) activeModelName = stored;
      } catch {}
      return;
    }
    try {
      const status = await invoke<{ daemonOnline: boolean; activeModelId: string }>(
        "get_daemon_model_status",
      );
      if (daemonConnected !== status.daemonOnline) {
        daemonConnected = status.daemonOnline;
      }
      if (status.activeModelId && status.activeModelId !== activeModelName) {
        activeModelName = status.activeModelId;
      }
    } catch {
      await heartbeatDaemon();
    }
  }

  async function heartbeatDaemon() {
    if (typeof window === "undefined" || !isTauri()) return;
    try {
      await invoke("session_status");
      if (daemonConnected !== true) daemonConnected = true;
    } catch {
      if (daemonConnected !== false) daemonConnected = false;
    }
  }

  onMount(() => {
    isTauriApp = isTauri();
    void refreshDaemonModelStatus();
    const interval = setInterval(() => {
      if (typeof document !== "undefined" && document.hidden) return;
      void heartbeatDaemon();
    }, 15000);

    function onVisibilityChange() {
      if (!document.hidden) {
        void refreshDaemonModelStatus();
      }
    }
    function onOpenSetup() {
      showSetupModal = true;
    }
    function onActiveModelChanged(e: Event) {
      const detail = (e as CustomEvent<string>).detail;
      if (detail && detail !== activeModelName) activeModelName = detail;
    }
    document.addEventListener("visibilitychange", onVisibilityChange);
    window.addEventListener("open-setup-wizard", onOpenSetup);
    window.addEventListener("narad-active-model-changed", onActiveModelChanged);
    return () => {
      clearInterval(interval);
      document.removeEventListener("visibilitychange", onVisibilityChange);
      window.removeEventListener("open-setup-wizard", onOpenSetup);
      window.removeEventListener("narad-active-model-changed", onActiveModelChanged);
    };
  });

  const links = [
    { href: "/hud", label: "Floating HUD", icon: "hud", odId: "nav-hud", svg: `<path d="M12 2a3 3 0 0 0-3 3v7a3 3 0 0 0 6 0V5a3 3 0 0 0-3-3Z"/><path d="M19 10v2a7 7 0 0 1-14 0v-2"/><path d="M12 19v3"/>` },
    { href: "/", label: "History", icon: "history", odId: "nav-history", svg: `<circle cx="12" cy="12" r="9"/><path d="M12 7v6l4 2"/>` },
    { href: "/stats", label: "Stats", icon: "stats", odId: "nav-stats", svg: `<path d="M4 19V9M10 19V5M16 19v-6M22 19H2"/>` },
    { href: "/models", label: "Speech models", icon: "models", odId: "nav-models", svg: `<rect x="6" y="6" width="12" height="12" rx="2"/><path d="M9 2v4M15 2v4M9 18v4M15 18v4M2 9h4M18 9h4"/>` },
    { href: "/words", label: "Custom words", icon: "words", odId: "nav-words", svg: `<path d="M4 19.5A2.5 2.5 0 0 1 6.5 17H20"/><path d="M6.5 2H20v20H6.5A2.5 2.5 0 0 1 4 19.5v-15A2.5 2.5 0 0 1 6.5 2Z"/>` },
    { href: "/settings", label: "Settings", icon: "settings", odId: "nav-settings", svg: `<path d="M4 21v-7M4 10V3M12 21v-9M12 8V3M20 21v-5M20 12V3M2 14h4M10 8h4M18 16h4"/>` },
  ];

  function isActive(href: string): boolean {
    const path = page.url.pathname;
    if (href === "/") return path === "/";
    return path === href || path.startsWith(`${href}/`);
  }

  type RouteMeta = {
    title: string;
    sidebarFooter: string;
    statusbarSpacer: string;
    shortcuts: { kbd: string; label: string }[];
  };

  const ROUTE_CONFIG: Record<string, RouteMeta> = {
    "/hud": {
      title: "Floating HUD",
      sidebarFooter: "local",
      statusbarSpacer: "local",
      shortcuts: [],
    },
    "/stats": {
      title: "Stats",
      sidebarFooter: "Counts stay on this machine",
      statusbarSpacer: "All metrics computed locally",
      shortcuts: [
        { kbd: "1", label: "today" },
        { kbd: "2", label: "7 days" },
        { kbd: "3", label: "30 days" },
        { kbd: "4", label: "all" },
      ],
    },
    "/models": {
      title: "Speech models",
      sidebarFooter: "Weights never leave this machine",
      statusbarSpacer: "local",
      shortcuts: [
        { kbd: "J", label: "" },
        { kbd: "K", label: "move" },
        { kbd: "Enter", label: "download or set active" },
      ],
    },
    "/words": {
      title: "Custom words",
      sidebarFooter: "Applied on the next transcription",
      statusbarSpacer: "Saved on this machine",
      shortcuts: [
        { kbd: "N", label: "add word" },
        { kbd: "Esc", label: "close dialog" },
      ],
    },
    "/settings": {
      title: "Settings",
      sidebarFooter: "Changes apply immediately",
      statusbarSpacer: "Changes apply immediately",
      shortcuts: [],
    },
    "/": {
      title: "History",
      sidebarFooter: "local",
      statusbarSpacer: "local",
      shortcuts: [
        { kbd: "J", label: "" },
        { kbd: "K", label: "move" },
        { kbd: "Enter", label: "insert" },
        { kbd: "C", label: "copy" },
        { kbd: "Del", label: "delete" },
        { kbd: "/", label: "search" },
      ],
    },
  };

  function getRouteMeta(pathname: string): RouteMeta {
    if (pathname.startsWith("/dictionary")) return ROUTE_CONFIG["/words"];
    for (const [prefix, meta] of Object.entries(ROUTE_CONFIG)) {
      if (prefix !== "/" && pathname.startsWith(prefix)) return meta;
    }
    return ROUTE_CONFIG["/"];
  }

  function getActiveTitle(pathname: string): string {
    return getRouteMeta(pathname).title;
  }

  function getSidebarFooter(pathname: string): string {
    const raw = getRouteMeta(pathname).sidebarFooter;
    return raw === "local" ? `${activeModelName} · local` : raw;
  }

  function getStatusShortcuts(pathname: string): { kbd: string; label: string }[] {
    return getRouteMeta(pathname).shortcuts;
  }

  function getStatusSpacer(pathname: string): string {
    const raw = getRouteMeta(pathname).statusbarSpacer;
    return raw === "local" ? `${activeModelName} · local` : raw;
  }

  async function minimize() {
    if (typeof window === "undefined") return;
    try {
      const { getCurrentWindow } = await import("@tauri-apps/api/window");
      await getCurrentWindow().minimize();
    } catch (e) {
      console.warn("Could not minimize window:", e);
    }
  }

  async function toggleMaximize() {
    if (typeof window === "undefined") return;
    try {
      const { getCurrentWindow } = await import("@tauri-apps/api/window");
      await getCurrentWindow().toggleMaximize();
    } catch (e) {
      console.warn("Could not toggle maximize window:", e);
    }
  }

  async function closeWindow() {
    if (typeof window === "undefined") return;
    try {
      const { getCurrentWindow } = await import("@tauri-apps/api/window");
      await getCurrentWindow().close();
    } catch (e) {
      console.warn("Could not close window:", e);
    }
  }

  async function startDragging(e: MouseEvent) {
    if (e.button !== 0) return;
    const target = e.target as HTMLElement | null;
    if (target?.closest("button, a, input, select, textarea, .wc")) return;
    if (typeof window === "undefined") return;
    try {
      const { getCurrentWindow } = await import("@tauri-apps/api/window");
      await getCurrentWindow().startDragging();
    } catch {
      // Non-Tauri fallback
    }
  }
</script>

<div
  class="stage min-h-screen w-full flex items-center justify-center {isTauriApp ? 'p-0 bg-bg h-screen overflow-hidden' : 'p-4 bg-desktop'}"
  class:is-tauri-stage={isTauriApp}
>
  <div
    class="window flex-shrink-0 flex flex-col bg-bg select-none relative {isTauriApp ? 'w-full h-full max-w-full max-h-full rounded-none border-0 shadow-none overflow-hidden' : 'w-[1100px] max-w-[calc(100vw-32px)] h-[760px] max-h-[calc(100vh-32px)] border border-border rounded-[var(--window-radius)] overflow-hidden shadow-2xl'}"
    class:is-tauri-win={isTauriApp}
  >
      <header
        class="headerbar"
        data-od-id="headerbar"
        onmousedown={startDragging}
        ondblclick={toggleMaximize}
      >
        <div class="header-title" data-tauri-drag-region>
          <svg class="icon" viewBox="0 0 24 24" aria-hidden="true">
            <path d="M12 2a3 3 0 0 0-3 3v7a3 3 0 0 0 6 0V5a3 3 0 0 0-3-3Z" />
            <path d="M19 10v2a7 7 0 0 1-14 0v-2" />
            <path d="M12 19v3" />
          </svg>
          <span>Narad</span>
          <span class="header-sep" aria-hidden="true">/</span>
          <span class="header-view">{getActiveTitle(page.url.pathname)}</span>
          <span class="stamp {daemonConnected === false ? 'is-disconnected' : ''}" data-od-id="offline-stamp">
            <i class={daemonConnected === false ? 'dot-warn' : 'dot-ok'}></i>
            {daemonConnected === false ? 'Daemon offline' : 'Ready · local'}
          </span>
        </div>
        <div class="window-controls">
          <button
            type="button"
            class="wc"
            data-win-min
            aria-label="Minimize"
            data-od-id="win-minimize"
            onclick={minimize}
          >
            <svg class="icon" viewBox="0 0 24 24" aria-hidden="true"><path d="M5 12h14" /></svg>
          </button>
          <button
            type="button"
            class="wc"
            data-win-max
            aria-label="Maximize"
            data-od-id="win-maximize"
            onclick={toggleMaximize}
          >
            <svg class="icon" viewBox="0 0 24 24" aria-hidden="true"><rect x="7" y="7" width="10" height="10" rx="1" /></svg>
          </button>
          <button
            type="button"
            class="wc wc-close"
            aria-label="Close"
            data-od-id="win-close"
            onclick={closeWindow}
          >
            <svg class="icon" viewBox="0 0 24 24" aria-hidden="true"><path d="M7 7l10 10M17 7 7 17" /></svg>
          </button>
        </div>
      </header>
      <div class="app-body flex-1 min-h-0 flex">
        <nav class="sidebar" aria-label="Narad" data-od-id="sidebar">
          {#each links as link}
            <a
              href={link.href}
              class="nav-item {isActive(link.href) ? 'is-active' : ''}"
              aria-current={isActive(link.href) ? "page" : undefined}
              data-od-id={link.odId}
            >
              <svg class="icon" viewBox="0 0 24 24" aria-hidden="true">
                {@html link.svg}
              </svg>
              <span>{link.label}</span>
            </a>
          {/each}
          <div class="sidebar-foot" data-model-stamp>{getSidebarFooter(page.url.pathname)}</div>
        </nav>
        <main class="content flex-1 min-w-0 min-h-0 flex flex-col overflow-hidden">
          {@render children()}
        </main>
      </div>
      <footer class="statusbar" data-od-id="statusbar">
        {#each getStatusShortcuts(page.url.pathname) as item}
          <span><span class="kbd">{item.kbd}</span> {item.label}</span>
        {/each}
        <span class="spacer mono">
          {getStatusSpacer(page.url.pathname)}
        </span>
      </footer>
      <ToastHost />
      <SetupModal bind:open={showSetupModal} />
    </div>
  </div>

