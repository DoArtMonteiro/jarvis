// Push-to-talk controls. The microphone belongs to the Core's helper; nothing
// here touches audio. The button only reports press and release.

import { useEffect, useRef, useState } from "preact/hooks";
import type { StringKey } from "../lib/i18n";
import {
  beginTalk,
  endTalk,
  setVoiceMuted,
  stopVoice,
  t,
  talkSource,
  useStore,
} from "../lib/store";
import { elapsedSeconds, voiceAnnouncement, voiceLabelKey, voiceUi, type VoiceKind } from "../lib/voice";
import { MicIcon, StopIcon } from "./Icons";
import { ToneIcon, useNow } from "./ui";

const NOTICE_KEYS = { short: "voiceHintShort", nothing: "voiceNothing", ready: "voiceHintReady" } as const;

function useVoiceUi() {
  const s = useStore();
  return voiceUi({
    core: s.core,
    view: s.voice,
    busy: s.streaming !== null || s.sending,
    held: s.voiceHeld,
  });
}

/** Hold to talk. Release sends; Escape (handled app-wide) cancels. */
export function VoiceButton({ lineId }: { lineId: string }) {
  const ui = useVoiceUi();
  if (ui.kind === "hidden") return null;
  const on = ui.kind === "listening" || ui.kind === "loading";
  const release = (source: "pointer" | "key") => {
    if (talkSource() === source) void endTalk();
  };
  return (
    <button
      type="button"
      class="btn voice-btn"
      data-on={on}
      aria-label={t("voiceHold")}
      aria-pressed={on}
      aria-describedby={lineId}
      title={`${t("voiceHold")} (Ctrl+Space)`}
      disabled={!ui.canTalk}
      onClick={(event) => event.preventDefault()}
      onContextMenu={(event) => event.preventDefault()}
      onPointerDown={(event) => {
        if (event.button !== 0 || !ui.canTalk) return;
        event.currentTarget.setPointerCapture(event.pointerId);
        beginTalk("pointer");
      }}
      onPointerUp={() => release("pointer")}
      onPointerCancel={() => release("pointer")}
      onLostPointerCapture={() => release("pointer")}
      onKeyDown={(event) => {
        if (event.key !== " ") return;
        event.preventDefault();
        if (!event.repeat && ui.canTalk) beginTalk("key");
      }}
      onKeyUp={(event) => {
        if (event.key === " ") release("key");
      }}
      onBlur={() => {
        if (talkSource() === "key") void endTalk(true);
      }}
    >
      <MicIcon />
    </button>
  );
}

function Seconds({ since }: { since: number | null }) {
  const now = useNow();
  return <>{elapsedSeconds(since ?? now, now)}</>;
}

/** The state of voice in words, inline under the composer. */
export function VoiceLine({ id }: { id: string }) {
  const s = useStore();
  const ui = useVoiceUi();
  if (ui.kind === "hidden") return null;
  const key = voiceLabelKey(ui.kind);
  const muted = s.voice?.muted ?? false;
  const notice = s.voiceNotice ? NOTICE_KEYS[s.voiceNotice] : null;
  const tone = ui.kind === "failed" ? "danger" : ui.kind === "paused" ? "warn" : null;
  const text = ui.kind === "failed" ? t("voiceFailed", { error: s.voice?.last_error ?? t("voiceFailedUnknown") }) : key ? t(key) : null;
  const active = ui.kind === "listening" || ui.kind === "transcribing" || ui.kind === "loading" || ui.kind === "speaking";
  if (!text && !notice && !ui.reason) return <p class="voice-line" id={id} hidden />;
  return (
    <p class="voice-line" id={id} data-kind={ui.kind}>
      {tone && <ToneIcon tone={tone} />}
      {active && <span class="voice-dot" aria-hidden="true" />}
      <span>
        {text}
        {ui.kind === "listening" && (
          <>
            {" "}
            <span class="voice-time">
              <Seconds since={s.listenSince} /> s
            </span>
          </>
        )}
        {!text && notice && t(notice)}
        {!text && !notice && ui.reason && t(ui.reason)}
      </span>
      {ui.kind === "speaking" && (
        <span class="voice-acts">
          <button type="button" class="btn ghost voice-small" onClick={() => void stopVoice()}>
            <StopIcon />
            {t("voiceStopSpeaking")}
          </button>
          <button
            type="button"
            class="btn ghost voice-small"
            role="switch"
            aria-checked={!muted}
            onClick={() => void setVoiceMuted(!muted)}
          >
            {t("voiceSpeakReplies")}: {muted ? t("no") : t("yes")}
          </button>
        </span>
      )}
    </p>
  );
}

/** Reads voice changes and hints out once, on every screen. */
export function VoiceAnnouncer() {
  const s = useStore();
  const ui = useVoiceUi();
  const previous = useRef<VoiceKind | null>(null);
  const [said, setSaid] = useState({ n: 0, text: "" });
  const say = (key: StringKey | null) => {
    if (key) setSaid((last) => ({ n: last.n + 1, text: t(key === "voiceFailed" ? "voiceFailedAnnouncement" : key) }));
  };
  useEffect(() => {
    const before = previous.current;
    previous.current = ui.kind;
    if (before === null) return;
    say(voiceAnnouncement(before, ui.kind));
  }, [ui.kind]);
  useEffect(() => {
    if (s.voiceNotice) say(NOTICE_KEYS[s.voiceNotice]);
  }, [s.voiceNotice]);
  return (
    <div class="sr-only" role="status" aria-live="polite">
      <span key={said.n}>{said.text}</span>
    </div>
  );
}
