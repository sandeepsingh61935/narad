import { invoke, isTauri } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

export type DownloadProgress = {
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

export function normalizeModelId(id: string): string {
  return id.split("/").pop()?.replace(/^sherpa-onnx-/, "") ?? id;
}

export function isActiveStatus(status: string): boolean {
  return status === "downloading" || status === "resolving";
}

type UpdateListener = () => void | Promise<void>;
type NotifyToast = (message: string) => void;

export class ModelDownloadsManager {
  downloads: Record<string, DownloadProgress> = {};
  private listening = false;
  private unlisten: UnlistenFn | null = null;
  private mockTimers = new Map<string, ReturnType<typeof setInterval>>();
  private updateListeners = new Set<UpdateListener>();
  private stateListeners = new Set<(downloads: Record<string, DownloadProgress>) => void>();
  private notifyToast: NotifyToast;

  constructor(notifyToast: NotifyToast = () => {}) {
    this.notifyToast = notifyToast;
  }

  subscribeState(listener: (downloads: Record<string, DownloadProgress>) => void): () => void {
    this.stateListeners.add(listener);
    listener(this.downloads);
    return () => {
      this.stateListeners.delete(listener);
    };
  }

  private setDownloads(next: Record<string, DownloadProgress>) {
    this.downloads = next;
    for (const listener of this.stateListeners) {
      listener(this.downloads);
    }
  }

  ensureListening() {
    if (this.listening || typeof window === "undefined" || !isTauri()) return;
    this.listening = true;
    listen<DownloadProgress>("model-download-progress", (event) => {
      const payload = event.payload;
      const key = normalizeModelId(payload.modelId || payload.repoId);
      if (payload.status === "completed") {
        this.removeEntry(key);
        return;
      }
      this.setDownloads({
        ...this.downloads,
        [key]: { ...payload, modelId: key },
      });
    })
      .then((fn) => {
        this.unlisten = fn;
      })
      .catch(() => {
        this.listening = false;
      });
  }

  onUpdate(listener: UpdateListener): () => void {
    this.updateListeners.add(listener);
    return () => {
      this.updateListeners.delete(listener);
    };
  }

  private async notifyUpdate() {
    for (const listener of this.updateListeners) {
      await listener();
    }
  }

  get list(): DownloadProgress[] {
    return Object.values(this.downloads);
  }

  hasActive(): boolean {
    return Object.values(this.downloads).some((d) => isActiveStatus(d.status));
  }

  reconcileInstalled(installedIds: string[]) {
    const installedSet = new Set<string>();
    for (const id of installedIds) {
      installedSet.add(id);
      installedSet.add(normalizeModelId(id));
    }
    let changed = false;
    const next: Record<string, DownloadProgress> = {};
    for (const [key, entry] of Object.entries(this.downloads)) {
      const isInstalled = installedSet.has(key) || installedSet.has(entry.modelId);
      if (isInstalled && !isActiveStatus(entry.status)) {
        changed = true;
        continue;
      }
      next[key] = entry;
    }
    if (changed) {
      this.setDownloads(next);
    }
  }

  getFor(id: string, repoId?: string): DownloadProgress | undefined {
    const cleanId = normalizeModelId(id);
    if (this.downloads[cleanId]) return this.downloads[cleanId];
    if (repoId) {
      const cleanRepo = normalizeModelId(repoId);
      if (this.downloads[cleanRepo]) return this.downloads[cleanRepo];
    }
    return undefined;
  }

  private removeEntry(key: string) {
    if (!(key in this.downloads)) return;
    const { [key]: _, ...rest } = this.downloads;
    this.setDownloads(rest);
  }

  async start(id: string, repoId?: string, onMockInstalled?: (cleanId: string) => void) {
    this.ensureListening();
    const cleanId = normalizeModelId(repoId || id);
    const existing = this.downloads[cleanId];
    if (existing && isActiveStatus(existing.status)) {
      this.notifyToast(`${cleanId} is already downloading`);
      return;
    }

    this.setDownloads({
      ...this.downloads,
      [cleanId]: {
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
      },
    });

    if (typeof window !== "undefined" && isTauri()) {
      try {
        await invoke("install_model", { id, repoId: repoId ?? null });
        this.removeEntry(cleanId);
        this.notifyToast(`${cleanId} downloaded and verified`);
        await this.notifyUpdate();
      } catch (e) {
        const msg = e instanceof Error ? e.message : String(e);
        const current = this.downloads[cleanId];
        if (current) {
          this.setDownloads({
            ...this.downloads,
            [cleanId]: {
              ...current,
              status: "paused",
              speedBytesPerSec: 0,
              message: msg,
            },
          });
        }
        await this.notifyUpdate();
        if (!msg.toLowerCase().includes("paused")) {
          this.notifyToast(`Download interrupted (${cleanId}) — progress saved`);
        } else {
          this.notifyToast(`Paused ${cleanId} — bytes preserved on disk`);
        }
      }
      return;
    }

    // Non-Tauri mock progress fallback (supports concurrent mock downloads)
    const prevTimer = this.mockTimers.get(cleanId);
    if (prevTimer) clearInterval(prevTimer);

    const timer = setInterval(() => {
      const current = this.downloads[cleanId];
      if (!current) {
        clearInterval(timer);
        this.mockTimers.delete(cleanId);
        return;
      }
      const nextPct = Math.min(100, current.pct + 10);
      this.setDownloads({
        ...this.downloads,
        [cleanId]: {
          ...current,
          status: "downloading",
          pct: nextPct,
          bytesDownloaded: Math.round((nextPct / 100) * 104_000_000),
          totalBytes: 104_000_000,
          speedBytesPerSec: 8_400_000,
          message: "Downloading weights...",
        },
      });
      if (nextPct >= 100) {
        clearInterval(timer);
        this.mockTimers.delete(cleanId);
        this.removeEntry(cleanId);
        onMockInstalled?.(cleanId);
        this.notifyToast(`${cleanId} downloaded`);
      }
    }, 180);
    this.mockTimers.set(cleanId, timer);
  }

  async pause(id: string) {
    const cleanId = normalizeModelId(id);
    const mockTimer = this.mockTimers.get(cleanId);
    if (mockTimer) {
      clearInterval(mockTimer);
      this.mockTimers.delete(cleanId);
      const current = this.downloads[cleanId];
      if (current) {
        this.setDownloads({
          ...this.downloads,
          [cleanId]: {
            ...current,
            status: "paused",
            speedBytesPerSec: 0,
            message: "Paused",
          },
        });
      }
      return;
    }
    if (typeof window === "undefined" || !isTauri()) return;
    try {
      await invoke("pause_model_download", { id: cleanId });
    } catch (e) {
      console.warn("Pause failed:", e);
    }
  }

  async discard(id: string) {
    const cleanId = normalizeModelId(id);
    const mockTimer = this.mockTimers.get(cleanId);
    if (mockTimer) {
      clearInterval(mockTimer);
      this.mockTimers.delete(cleanId);
      this.removeEntry(cleanId);
      return;
    }
    if (typeof window === "undefined" || !isTauri()) {
      this.removeEntry(cleanId);
      return;
    }
    try {
      await invoke("discard_partial_download", { id: cleanId });
      this.removeEntry(cleanId);
      await this.notifyUpdate();
      this.notifyToast(`Discarded partial files for ${cleanId}`);
    } catch (e) {
      console.warn("Discard failed:", e);
    }
  }

  resetForTests() {
    for (const timer of this.mockTimers.values()) {
      clearInterval(timer);
    }
    this.mockTimers.clear();
    this.setDownloads({});
    this.unlisten?.();
    this.unlisten = null;
    this.listening = false;
  }
}
