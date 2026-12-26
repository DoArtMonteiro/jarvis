// Push-to-talk presentation rules. The Core owns the voice state and the
// microphone; this file only decides what the app shows and allows.

import type { StringKey } from "./i18n";
import type { VoiceView } from "./types";

/** A press shorter than this is a tap, not a question. */
export const SHORT_PRESS_MS = 250;

export const isShortPress = (heldMs: number): boolean => heldMs < SHORT_PRESS_MS;

/** Runs async jobs one after another; a failed job does not stop the ones behind it. */
export function createSerial() {
  let tail: Promise<unknown> = Promise.resolve();
  let pending = 0;
  const done = () => {
    pending -= 1;
  };
  return {
    run<T>(job: () => Promise<T>): Promise<T> {
      pending += 1;
      const result = tail.then(job);
      tail = result.then(done, done);
      return result;
    },
    /** Jobs queued or running. */
    get pending(): number {
      return pending;
    },
  };
}

/**
 * Whether work in flight keeps a press from being accepted. A reply being
 * spoken does not, even while it is still being written: pressing interrupts it.
 */
export function talkBlocked(work: {
  sending: boolean;
  /** The reply being written, if any. */
  streamingTurn: string | null;
  /** The reply the last spoken question started. */
  spokenTurn: string | null;
  voice: VoiceView["state"] | undefined;
}): boolean {
  if (work.sending) return true;
  if (work.streamingTurn === null) return false;
  return !(work.voice === "speaking" && work.streamingTurn === work.spokenTurn);
}

export type VoiceKind =
  | "hidden"
  | "idle"
  | "loading"
  | "listening"
  | "transcribing"
  | "speaking"
  | "paused"
  | "failed";

export interface VoiceUi {
  kind: VoiceKind;
  /** The talk button accepts a press. */
  canTalk: boolean;
  /** Why the button is disabled, when that is worth saying. */
  reason: StringKey | null;
}

export interface VoiceUiInput {
  core: string;
  view: VoiceView | null;
  /** A reply is being written or a message is being sent. */
  busy: boolean;
  /** The person is holding the button or shortcut right now. */
  held: boolean;
}

/** What the talk button and the line beside it show, from the Core's voice state. */
export function voiceUi({ core, view, busy, held }: VoiceUiInput): VoiceUi {
  if (core !== "ok" || !view || view.state === "disabled") {
    return { kind: "hidden", canTalk: false, reason: null };
  }
  // While held the button must stay enabled, or the release would be lost.
  if (held) {
    const starting = view.state === "off" || view.state === "loading";
    return { kind: starting ? "loading" : "listening", canTalk: true, reason: null };
  }
  switch (view.state) {
    case "listening":
      return { kind: "listening", canTalk: false, reason: null };
    case "transcribing":
      return { kind: "transcribing", canTalk: false, reason: null };
    case "speaking":
      return { kind: "speaking", canTalk: !busy, reason: busy ? "blockBusy" : null };
    case "paused_for_game":
      return { kind: "paused", canTalk: false, reason: "voicePausedReason" };
    case "loading":
      return { kind: "loading", canTalk: false, reason: null };
    case "failed":
      return { kind: "failed", canTalk: !busy, reason: busy ? "blockBusy" : null };
    default:
      return { kind: "idle", canTalk: !busy, reason: busy ? "blockBusy" : null };
  }
}

const LABELS: Partial<Record<VoiceKind, StringKey>> = {
  loading: "voiceLoading",
  listening: "voiceListening",
  transcribing: "voiceTranscribing",
  speaking: "voiceSpeaking",
  paused: "voicePaused",
  failed: "voiceFailed",
};

export const voiceLabelKey = (kind: VoiceKind): StringKey | null => LABELS[kind] ?? null;

/** The change worth reading out, or null when the kind did not change meaningfully. */
export function voiceAnnouncement(before: VoiceKind, here: VoiceKind): StringKey | null {
  if (before === here) return null;
  if (here === "idle" || here === "hidden") return before === "speaking" ? "voiceDoneAnnouncement" : null;
  return LABELS[here] ?? null;
}

/** Whole seconds since `since`, never negative. */
export const elapsedSeconds = (since: number, now: number): number =>
  Math.max(0, Math.floor((now - since) / 1000));

/** The state row of the System screen: which words and which tone. */
export function voiceMeta(state: VoiceView["state"]): {
  key: StringKey;
  tone: "ok" | "warn" | "danger" | "pending" | "mute";
} {
  switch (state) {
    case "ready":
      return { key: "stateReady", tone: "ok" };
    case "off":
      return { key: "stateUnloaded", tone: "mute" };
    case "loading":
      return { key: "stateLoading", tone: "pending" };
    case "listening":
      return { key: "voiceListening", tone: "ok" };
    case "transcribing":
      return { key: "voiceTranscribing", tone: "pending" };
    case "speaking":
      return { key: "voiceSpeaking", tone: "ok" };
    case "paused_for_game":
      return { key: "statePaused", tone: "warn" };
    case "failed":
      return { key: "stateFailed", tone: "danger" };
    case "disabled":
      return { key: "stateUnknown", tone: "mute" };
  }
}
