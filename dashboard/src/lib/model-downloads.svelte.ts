import { toast } from "$lib/toast.svelte";
import {
  ModelDownloadsManager,
  isActiveStatus,
  normalizeModelId,
  type DownloadProgress,
} from "$lib/model-downloads";

export { isActiveStatus, normalizeModelId, type DownloadProgress };

class ReactiveModelDownloadsStore {
  private manager = new ModelDownloadsManager((msg) => toast(msg));
  downloads = $state<Record<string, DownloadProgress>>({});

  constructor() {
    this.manager.subscribeState((next) => {
      this.downloads = next;
    });
  }

  ensureListening() {
    this.manager.ensureListening();
  }

  onUpdate(listener: () => void | Promise<void>): () => void {
    return this.manager.onUpdate(listener);
  }

  get list(): DownloadProgress[] {
    return Object.values(this.downloads);
  }

  hasActive(): boolean {
    return Object.values(this.downloads).some((d) => isActiveStatus(d.status));
  }

  reconcileInstalled(installedIds: string[]) {
    this.manager.reconcileInstalled(installedIds);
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

  start(id: string, repoId?: string, onMockInstalled?: (cleanId: string) => void) {
    return this.manager.start(id, repoId, onMockInstalled);
  }

  pause(id: string) {
    return this.manager.pause(id);
  }

  discard(id: string) {
    return this.manager.discard(id);
  }
}

export const modelDownloads = new ReactiveModelDownloadsStore();
