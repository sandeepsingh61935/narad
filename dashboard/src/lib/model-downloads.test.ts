import { afterEach, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { ModelDownloadsManager, isActiveStatus, normalizeModelId } from "./model-downloads";

const modelDownloads = new ModelDownloadsManager();

afterEach(() => {
  modelDownloads.resetForTests();
});

describe("model-downloads store", () => {
  test("normalizeModelId strips org and sherpa-onnx- prefix", () => {
    expect(normalizeModelId("csukuangfj/sherpa-onnx-whisper-tiny")).toBe("whisper-tiny");
    expect(normalizeModelId("parakeet-ctc-110m-int8")).toBe("parakeet-ctc-110m-int8");
  });

  test("supports concurrent downloads of multiple speech models", async () => {
    await modelDownloads.start("whisper-tiny", "csukuangfj/sherpa-onnx-whisper-tiny");
    await modelDownloads.start("whisper-base", "csukuangfj/sherpa-onnx-whisper-base");

    expect(modelDownloads.list.length).toBe(2);
    expect(modelDownloads.hasActive()).toBe(true);

    const tiny = modelDownloads.getFor("whisper-tiny", "csukuangfj/sherpa-onnx-whisper-tiny");
    const base = modelDownloads.getFor("whisper-base", "csukuangfj/sherpa-onnx-whisper-base");
    expect(tiny).toBeDefined();
    expect(base).toBeDefined();
    expect(isActiveStatus(tiny!.status)).toBe(true);
    expect(isActiveStatus(base!.status)).toBe(true);
  });

  test("pausing one download leaves other concurrent downloads active", async () => {
    await modelDownloads.start("whisper-tiny", "csukuangfj/sherpa-onnx-whisper-tiny");
    await modelDownloads.start("whisper-base", "csukuangfj/sherpa-onnx-whisper-base");

    await modelDownloads.pause("whisper-tiny");

    const tiny = modelDownloads.getFor("whisper-tiny");
    const base = modelDownloads.getFor("whisper-base");
    expect(tiny?.status).toBe("paused");
    expect(isActiveStatus(base!.status)).toBe(true);
    expect(modelDownloads.hasActive()).toBe(true);
  });

  test("discarding one download removes only that model", async () => {
    await modelDownloads.start("whisper-tiny", "csukuangfj/sherpa-onnx-whisper-tiny");
    await modelDownloads.start("whisper-base", "csukuangfj/sherpa-onnx-whisper-base");

    await modelDownloads.discard("whisper-tiny");

    expect(modelDownloads.getFor("whisper-tiny")).toBeUndefined();
    expect(modelDownloads.getFor("whisper-base")).toBeDefined();
    expect(modelDownloads.list.length).toBe(1);
  });

  test("reconcileInstalled clears paused entries for installed models without clearing active ones", async () => {
    await modelDownloads.start("whisper-tiny", "csukuangfj/sherpa-onnx-whisper-tiny");
    await modelDownloads.start("whisper-base", "csukuangfj/sherpa-onnx-whisper-base");
    await modelDownloads.pause("whisper-tiny");

    modelDownloads.reconcileInstalled(["whisper-tiny", "whisper-base"]);

    expect(modelDownloads.getFor("whisper-tiny")).toBeUndefined();
    expect(modelDownloads.getFor("whisper-base")).toBeDefined();
  });

  test("models page never disables Download buttons globally during active downloads", () => {
    const pageSrc = readFileSync(
      join(import.meta.dir, "../routes/models/+page.svelte"),
      "utf-8",
    );
    expect(pageSrc).toContain("modelDownloads.getFor");
    expect(pageSrc).not.toContain('activeDownload.status === "downloading"');
    expect(pageSrc).not.toContain("Pause or finish the active download first");
  });
});
