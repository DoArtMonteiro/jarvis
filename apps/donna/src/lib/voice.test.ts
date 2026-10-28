import { describe, expect, it } from "vitest";
import { dictionaries } from "./i18n";
import type { VoiceState, VoiceView } from "./types";
import {
  SHORT_PRESS_MS,
  createSerial,
  elapsedSeconds,
  isShortPress,
  voiceAnnouncement,
  voiceLabelKey,
  voiceMeta,
  voiceUi,
} from "./voice";

const view = (state: VoiceState): VoiceView => ({
  state,
  muted: false,
  input: null,
  output: null,
  load_ms: null,
  last_error: null,
  last_turn: null,
});
const ui = (state: VoiceState | null, extra: { busy?: boolean; held?: boolean; core?: string } = {}) =>
  voiceUi({
    core: extra.core ?? "ok",
    view: state === null ? null : view(state),
    busy: extra.busy ?? false,
    held: extra.held ?? false,
  });

describe("short presses", () => {
  it("treats anything under 250 ms as a tap", () => {
    expect(SHORT_PRESS_MS).toBe(250);
    expect(isShortPress(0)).toBe(true);
    expect(isShortPress(249)).toBe(true);
    expect(isShortPress(250)).toBe(false);
    expect(isShortPress(1800)).toBe(false);
  });
});

describe("voiceUi", () => {
  it("hides voice when the Core has none, is disabled, or is unreachable", () => {
    expect(ui(null).kind).toBe("hidden");
    expect(ui("disabled").kind).toBe("hidden");
    expect(ui("ready", { core: "unreachable" }).kind).toBe("hidden");
    expect(ui("ready", { core: "unreachable" }).canTalk).toBe(false);
  });

  it("lets a person talk when voice is idle, off or failed", () => {
    for (const state of ["off", "ready", "failed"] as const) expect(ui(state).canTalk, state).toBe(true);
    expect(ui("failed").kind).toBe("failed");
    expect(ui("ready").kind).toBe("idle");
  });

  it("blocks talking while a reply is being written, with the reason", () => {
    expect(ui("ready", { busy: true })).toMatchObject({ canTalk: false, reason: "blockBusy" });
    expect(ui("speaking", { busy: true }).canTalk).toBe(false);
    expect(ui("speaking", { busy: false }).canTalk).toBe(true);
  });

  it("disables the button during a game, loading, listening and transcribing", () => {
    expect(ui("paused_for_game")).toMatchObject({ kind: "paused", canTalk: false, reason: "voicePausedReason" });
    expect(ui("loading")).toMatchObject({ kind: "loading", canTalk: false });
    expect(ui("listening").canTalk).toBe(false);
    expect(ui("transcribing")).toMatchObject({ kind: "transcribing", canTalk: false });
  });

  it("keeps the button enabled while it is held, and shows loading before the first listen", () => {
    expect(ui("off", { held: true })).toMatchObject({ kind: "loading", canTalk: true });
    expect(ui("loading", { held: true })).toMatchObject({ kind: "loading", canTalk: true });
    expect(ui("listening", { held: true })).toMatchObject({ kind: "listening", canTalk: true });
    expect(ui("ready", { held: true })).toMatchObject({ kind: "listening", canTalk: true });
  });
});

describe("voice words", () => {
  it("has a label for every visible state and none for idle", () => {
    for (const kind of ["loading", "listening", "transcribing", "speaking", "paused", "failed"] as const) {
      expect(voiceLabelKey(kind), kind).not.toBeNull();
    }
    expect(voiceLabelKey("idle")).toBeNull();
    expect(voiceLabelKey("hidden")).toBeNull();
  });

  it("announces changes once and a finished reply", () => {
    expect(voiceAnnouncement("idle", "listening")).toBe("voiceListening");
    expect(voiceAnnouncement("listening", "transcribing")).toBe("voiceTranscribing");
    expect(voiceAnnouncement("transcribing", "speaking")).toBe("voiceSpeaking");
    expect(voiceAnnouncement("speaking", "idle")).toBe("voiceDoneAnnouncement");
    expect(voiceAnnouncement("listening", "idle")).toBeNull();
    expect(voiceAnnouncement("idle", "idle")).toBeNull();
    expect(voiceAnnouncement("idle", "hidden")).toBeNull();
  });

  it("names every Core state on the System screen", () => {
    const states: VoiceState[] = [
      "disabled", "off", "loading", "ready", "listening", "transcribing", "speaking", "paused_for_game", "failed",
    ];
    for (const state of states) {
      const meta = voiceMeta(state);
      expect(dictionaries.pt[meta.key], state).toBeTruthy();
      expect(dictionaries.en[meta.key], state).toBeTruthy();
    }
  });

  it("counts whole elapsed seconds", () => {
    expect(elapsedSeconds(1000, 1000)).toBe(0);
    expect(elapsedSeconds(1000, 3999)).toBe(2);
    expect(elapsedSeconds(5000, 1000)).toBe(0);
  });
});

describe("createSerial", () => {
  it("starts each job only after the previous one resolved", async () => {
    const serial = createSerial();
    const log: string[] = [];
    const slow = serial.run(async () => {
      await new Promise((r) => setTimeout(r, 20));
      log.push("listen");
    });
    const fast = serial.run(async () => void log.push("stop"));
    expect(serial.pending).toBe(2);
    await Promise.all([slow, fast]);
    expect(log).toEqual(["listen", "stop"]);
    expect(serial.pending).toBe(0);
  });

  it("keeps running after a job fails", async () => {
    const serial = createSerial();
    const failed = serial.run(() => Promise.reject(new Error("boom")));
    const next = serial.run(() => Promise.resolve(7));
    await expect(failed).rejects.toThrow("boom");
    await expect(next).resolves.toBe(7);
    expect(serial.pending).toBe(0);
  });
});
