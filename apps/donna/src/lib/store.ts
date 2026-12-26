// Application state and actions. The Core owns the truth (conversations,
// approvals, model state); this store only mirrors what the Tauri events and
// commands report.

import { useEffect, useState } from "preact/hooks";
import { api, asDonnaError, hasBackend, subscribe } from "./api";
import { type LangSetting, type StringKey, type UiLang, resolveLang, translate } from "./i18n";
import type {
  ApprovalView,
  ChatLanguage,
  ConversationSummary,
  DeltaEvent,
  DonnaError,
  HealthReport,
  InferenceView,
  JobView,
  MessageView,
  StatusEvent,
  StreamErrorEvent,
  VoiceView,
} from "./types";
import { createSerial, isShortPress, talkBlocked } from "./voice";

export type CoreView = "connecting" | StatusEvent["core"];

/** The five screens of the rail, in rail order (Ctrl+1..5). */
export const SCREENS = ["home", "chat", "work", "system", "approvals"] as const;
export type Screen = (typeof SCREENS)[number];

/** The outcome of the last approval decision, shown in place of the request. */
export interface Decision {
  approvalId: string;
  tool: string;
  outcome: "approved" | "denied" | "failed";
  error?: string;
}

export interface PendingApproval {
  view: ApprovalView;
  /** Local clock time (ms) when the approval expires. */
  deadline: number;
}

export type ProposalPhase = "submitting" | "waiting" | "done" | "failed" | "cancelled" | "error";
export interface ProposalState {
  phase: ProposalPhase;
  jobId?: string;
}

export interface Toast {
  id: number;
  text: string;
  tone: "info" | "error";
}

export interface State {
  setting: LangSetting;
  lang: UiLang;
  core: CoreView;
  coreError: DonnaError | null;
  health: HealthReport | null;
  inference: InferenceView | null;
  inferenceError: string | null;
  approvals: PendingApproval[];
  conversations: ConversationSummary[];
  search: string;
  activeId: string | null;
  messages: MessageView[];
  loadingConversation: boolean;
  streaming: { turnId: string; text: string } | null;
  sending: boolean;
  view: Screen;
  /** The conversation history drawer (narrow windows only). */
  historyOpen: boolean;
  /** Recent jobs from the Core, newest first; null until first read. */
  jobs: JobView[] | null;
  jobsError: boolean;
  selectedApproval: string | null;
  decision: Decision | null;
  /** True once the Core has answered in this session. */
  everConnected: boolean;
  /** Local time (ms) the last health report arrived; live counters start from it. */
  healthAt: number;
  /** The Core's reason for a reply that did not finish, by message id. */
  turnErrors: Record<string, string>;
  proposals: Record<string, ProposalState>;
  toasts: Toast[];
  contextError: string | null;
  /** The composer texts; kept here so they survive screen changes. */
  draft: string;
  homeDraft: string;
  /** Push-to-talk, as the Core reports it; null when it has none to report. */
  voice: VoiceView | null;
  /** Local time (ms) the microphone opened; null when it is closed. */
  listenSince: number | null;
  /** The person is holding the talk control right now. */
  voiceHeld: boolean;
  /** A short-lived hint under the composer. */
  voiceNotice: "short" | "nothing" | "ready" | null;
}

const SETTINGS_KEY = "donna.settings";
const PROPOSALS_KEY = "donna.proposals";

function readJson<T>(key: string): T | null {
  try {
    const raw = localStorage.getItem(key);
    return raw ? (JSON.parse(raw) as T) : null;
  } catch {
    return null;
  }
}

function writeJson(key: string, value: unknown): void {
  try {
    localStorage.setItem(key, JSON.stringify(value));
  } catch {
    // Storage may be unavailable; the app works without it.
  }
}

const systemLanguage = (): string =>
  typeof navigator === "undefined" ? "pt-PT" : navigator.language || "pt-PT";

function initialSetting(): LangSetting {
  const saved = readJson<{ language?: string }>(SETTINGS_KEY)?.language;
  return saved === "en" || saved === "auto" || saved === "pt_pt" ? saved : "pt_pt";
}

function initialState(): State {
  const setting = initialSetting();
  return {
    setting,
    lang: resolveLang(setting, systemLanguage()),
    core: "connecting",
    coreError: null,
    health: null,
    inference: null,
    inferenceError: null,
    approvals: [],
    conversations: [],
    search: "",
    activeId: null,
    messages: [],
    loadingConversation: false,
    streaming: null,
    sending: false,
    view: "home",
    historyOpen: false,
    jobs: null,
    jobsError: false,
    selectedApproval: null,
    decision: null,
    everConnected: false,
    healthAt: Date.now(),
    turnErrors: {},
    proposals: {},
    toasts: [],
    contextError: null,
    draft: "",
    homeDraft: "",
    voice: null,
    listenSince: null,
    voiceHeld: false,
    voiceNotice: null,
  };
}

let state: State = initialState();
const listeners = new Set<() => void>();

export function getState(): State {
  return state;
}

export function setState(patch: Partial<State> | ((s: State) => Partial<State>)): void {
  const next = typeof patch === "function" ? patch(state) : patch;
  state = { ...state, ...next };
  listeners.forEach((listener) => listener());
}

export function useStore(): State {
  const [, force] = useState(0);
  useEffect(() => {
    const listener = () => force((n) => n + 1);
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
    };
  }, []);
  return state;
}

export const t = (key: StringKey, vars?: Record<string, string | number>): string =>
  translate(state.lang, key, vars);

/** Language the assistant is asked to answer in. */
const chatLanguage = (): ChatLanguage => state.setting;

// ---- toasts ---------------------------------------------------------------

let toastId = 0;
export function toast(text: string, tone: Toast["tone"] = "info"): void {
  const id = (toastId += 1);
  setState((s) => ({ toasts: [...s.toasts, { id, text, tone }] }));
  setTimeout(() => dismissToast(id), tone === "error" ? 8000 : 4000);
}

export function dismissToast(id: number): void {
  setState((s) => ({ toasts: s.toasts.filter((item) => item.id !== id) }));
}

export function errorText(error: unknown): string {
  const e = asDonnaError(error);
  switch (e.kind) {
    case "invalid_input":
      switch (e.code) {
        case "text_too_long":
        case "request_too_large":
          return t("tooLong");
        case "text_empty":
          return t("emptyMessage");
        case "text_invalid":
          return t("invalidText");
        default:
          return t("genericError");
      }
    case "rpc":
    case "unreachable":
    case "timeout":
    case "launch":
    case "unexpected":
    case "config":
      return e.message;
    case "version_mismatch":
      return t("coreVersionBody", { found: e.found, expected: e.expected });
  }
}

// ---- navigation -------------------------------------------------------------

export function goTo(view: Screen): void {
  if (view === state.view) return;
  // Home lists recent conversations: leave no search filter behind.
  if (view !== "chat" && state.search.trim() !== "") setSearch("");
  // A decision result belongs to the visit that made it.
  setState({ view, historyOpen: false, ...(state.view === "approvals" ? { decision: null } : {}) });
}

// ---- settings -------------------------------------------------------------

export function setLanguage(setting: LangSetting): void {
  writeJson(SETTINGS_KEY, { language: setting });
  const lang = resolveLang(setting, systemLanguage());
  document.documentElement.lang = lang === "pt" ? "pt-PT" : "en";
  setState({ setting, lang });
}

export async function setContextSize(size: number): Promise<void> {
  setState({ contextError: null });
  try {
    const inference = await api.setContextSize(size);
    setState({ inference });
    toast(t("contextChanged"));
  } catch (error) {
    // Shown inline: the Core refuses (conflict) while loading or generating.
    setState({ contextError: `${t("contextFailed")} ${errorText(error)}` });
  }
}

export async function loadModel(): Promise<void> {
  // Optimistic: show "loading" at once; the Core's answer or the next status
  // event replaces it, and a failure puts the previous state back.
  const previous = state.inference;
  if (previous) setState({ inference: { ...previous, state: "loading", last_error: null } });
  try {
    setState({ inference: await api.loadModel() });
  } catch (error) {
    setState({ inference: previous });
    toast(errorText(error), "error");
  }
}

/** Unload, then load again (frees video memory that other programs held). */
export async function reloadModel(): Promise<void> {
  try {
    setState({ inference: await api.unloadModel() });
  } catch (error) {
    toast(errorText(error), "error");
    return;
  }
  await loadModel();
}

export async function setRetention(days: number): Promise<void> {
  try {
    setState({ inference: await api.setRetention(days) });
    toast(t("retentionChanged"));
    void refreshConversations();
  } catch (error) {
    toast(`${t("retentionFailed")} ${errorText(error)}`, "error");
  }
}

export async function exportConversation(id: string): Promise<void> {
  try {
    const path = await api.exportConversation(id, state.lang);
    toast(t("exportDone", { path }));
  } catch (error) {
    toast(`${t("exportFailed")} ${errorText(error)}`, "error");
  }
}

export async function unloadModel(): Promise<void> {
  try {
    setState({ inference: await api.unloadModel() });
  } catch (error) {
    toast(errorText(error), "error");
  }
}

// ---- conversations --------------------------------------------------------

let searchTimer: ReturnType<typeof setTimeout> | undefined;

export async function refreshConversations(): Promise<void> {
  const query = state.search.trim();
  try {
    const conversations = await api.listConversations(query === "" ? null : query);
    setState({ conversations });
  } catch (error) {
    // An unreachable Core is already explained by its own screen.
    if (state.core === "ok") toast(errorText(error), "error");
  }
}

export function setSearch(search: string): void {
  setState({ search });
  clearTimeout(searchTimer);
  searchTimer = setTimeout(() => void refreshConversations(), 180);
}

export function newConversation(): void {
  if (state.streaming || state.sending) return;
  setState({ activeId: null, messages: [], view: "chat", historyOpen: false });
  requestAnimationFrame(() => document.getElementById("composer")?.focus());
}

/** Send the first message of a new conversation (the Home composer). */
export async function startConversation(text: string): Promise<boolean> {
  if (state.streaming || state.sending) {
    toast(t("chatBusy"), "error");
    return false;
  }
  setState({ activeId: null, messages: [], view: "chat", historyOpen: false });
  return sendMessage(text);
}

export async function openConversation(id: string): Promise<void> {
  if (state.sending || (state.streaming && state.activeId !== id)) return;
  const previous = { activeId: state.activeId, messages: state.messages };
  setState({
    view: "chat",
    historyOpen: false,
    activeId: id,
    messages: id === previous.activeId ? state.messages : [],
    loadingConversation: true,
  });
  try {
    const conversation = await api.getConversation(id);
    if (state.activeId !== id) return; // a newer open owns the loading flag
    setState({ messages: conversation.messages, loadingConversation: false });
    resumeProposals(conversation.messages);
    const last = conversation.messages[conversation.messages.length - 1];
    if (last && last.role === "assistant" && last.status === "streaming" && !state.streaming) {
      setState({ streaming: { turnId: last.message_id, text: "" } });
      await api.chatFollow(last.message_id, id);
    }
  } catch (error) {
    if (state.activeId === id) {
      setState({ loadingConversation: false, ...previous });
    }
    toast(`${t("conversationLoadFailed")} ${errorText(error)}`, "error");
  }
}

export async function deleteConversation(id: string): Promise<void> {
  try {
    await api.deleteConversation(id);
    if (state.activeId === id) setState({ activeId: null, messages: [], streaming: null });
    await refreshConversations();
  } catch (error) {
    toast(errorText(error), "error");
  }
}

export async function deleteAllConversations(): Promise<void> {
  try {
    const n = await api.deleteAllConversations();
    setState({ activeId: null, messages: [], streaming: null, conversations: [] });
    toast(t("deleteAllDone", { n }));
  } catch (error) {
    toast(`${t("deleteAllFailed")} ${errorText(error)}`, "error");
  }
}

// ---- chat -----------------------------------------------------------------

const localId = (): string => `local-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;

/** Bumped whenever the user starts a turn; late reloads of an older state are dropped. */
let turnEpoch = 0;

export async function sendMessage(text: string): Promise<boolean> {
  const trimmed = text.trim();
  if (!trimmed) return false;
  if (state.streaming || state.sending) {
    // Never swallow input: the caller keeps the draft and the person is told why.
    toast(t("chatBusy"), "error");
    return false;
  }
  turnEpoch += 1;
  setState({ sending: true });
  const userMessage: MessageView = {
    message_id: localId(),
    role: "user",
    content: trimmed,
    status: "complete",
    created_at: new Date().toISOString(),
    stats: null,
    proposal: null,
  };
  const before = state.messages;
  setState({ messages: [...before, userMessage] });
  try {
    const turn = await api.chatSend(state.activeId, trimmed, chatLanguage());
    setState({
      activeId: turn.conversation_id,
      sending: false,
      streaming: { turnId: turn.turn_id, text: "" },
    });
    follow(turn.turn_id, turn.conversation_id);
    void refreshConversations();
    return true;
  } catch (error) {
    setState({ sending: false, messages: before });
    const e = asDonnaError(error);
    toast(
      e.kind === "rpc" && e.code === "conflict" ? t("chatBusy") : `${t("sendFailed")} ${errorText(e)}`,
      "error",
    );
    return false;
  }
}

/** Start the Rust polling task only after the stream state exists to receive it. */
function follow(turnId: string, conversationId: string): void {
  api.chatFollow(turnId, conversationId).catch((error: unknown) => {
    if (state.streaming?.turnId !== turnId) return;
    toast(errorText(error), "error");
    void finishTurn(conversationId, {
      text: state.streaming.text,
      delta: null,
      error: errorText(error),
    });
  });
}

export async function regenerate(): Promise<void> {
  const id = state.activeId;
  if (!id || state.streaming || state.sending) return;
  turnEpoch += 1;
  setState({ sending: true });
  try {
    const turn = await api.chatRegenerate(id, chatLanguage());
    if (state.activeId !== id) {
      setState({ sending: false });
      return;
    }
    // The last reply is replaced; show it empty until the new text arrives.
    const messages = [...state.messages];
    const last = messages[messages.length - 1];
    if (last && last.role === "assistant") messages.pop();
    setState({ messages, sending: false, streaming: { turnId: turn.turn_id, text: "" } });
    follow(turn.turn_id, turn.conversation_id);
  } catch (error) {
    setState({ sending: false });
    toast(errorText(error), "error");
  }
}

export async function stopGenerating(): Promise<void> {
  const streaming = state.streaming;
  if (!streaming) return;
  try {
    await api.chatCancel(streaming.turnId);
  } catch (error) {
    toast(errorText(error), "error");
  }
}

/**
 * The reply is final: keep its text on screen at once (no flicker) and free
 * the composer, then reconcile with the stored conversation in the
 * background. The reconcile is dropped if the person has already moved on.
 */
async function finishTurn(
  conversationId: string | null,
  final: { text: string; delta: DeltaEvent["delta"] | null; error?: string },
): Promise<void> {
  const id = conversationId ?? state.activeId;
  const streaming = state.streaming;
  if (streaming && final.error) {
    // Shown with the reply itself, never as if the reply were complete.
    const error = final.error;
    setState((s) => ({ turnErrors: { ...s.turnErrors, [streaming.turnId]: error } }));
  }
  if (streaming) {
    const reply: MessageView = {
      message_id: streaming.turnId,
      role: "assistant",
      content: final.text,
      status: final.delta?.status ?? "failed",
      created_at: new Date().toISOString(),
      stats: final.delta?.stats ?? null,
      proposal: final.delta?.proposal ?? null,
    };
    const rest = state.messages.filter((m) => m.message_id !== streaming.turnId);
    setState({ streaming: null, messages: [...rest, reply] });
    resumeProposals([reply]);
  } else {
    setState({ streaming: null });
  }
  const epoch = turnEpoch;
  if (id && state.activeId === id) {
    try {
      const conversation = await api.getConversation(id);
      if (epoch === turnEpoch && state.activeId === id && !state.streaming && !state.sending) {
        setState({ messages: conversation.messages });
        resumeProposals(conversation.messages);
      }
    } catch {
      // Keep what is on screen.
    }
  }
  void refreshConversations();
}

function onDelta(event: DeltaEvent): void {
  const streaming = state.streaming;
  if (!streaming || streaming.turnId !== event.turn_id) return;
  const text = event.from_cursor === 0 ? event.delta.text : streaming.text + event.delta.text;
  if (event.delta.status !== "streaming") {
    void finishTurn(event.conversation_id, {
      text,
      delta: event.delta,
      error: event.delta.error ?? undefined,
    });
    return;
  }
  setState({ streaming: { turnId: streaming.turnId, text } });
}

function onStreamError(event: StreamErrorEvent): void {
  if (state.streaming?.turnId !== event.turn_id) return;
  toast(errorText(event.error), "error");
  void finishTurn(event.conversation_id, {
    text: state.streaming.text,
    delta: null,
    error: errorText(event.error),
  });
}

// ---- voice ------------------------------------------------------------------
// The Core's helper records, transcribes and speaks; the app only relays the
// press and release and follows the reply like a typed one.

/** Adopt the Core's voice view and keep the listening clock in step. */
export function setVoice(voice: VoiceView | null): void {
  const listening = voice?.state === "listening";
  setState((s) => ({
    voice,
    listenSince: listening ? (s.listenSince ?? Date.now()) : s.voiceHeld ? s.listenSince : null,
  }));
}

let noticeTimer: ReturnType<typeof setTimeout> | undefined;
function voiceNotice(voiceNotice: "short" | "nothing" | "ready"): void {
  setState({ voiceNotice });
  clearTimeout(noticeTimer);
  noticeTimer = setTimeout(() => setState({ voiceNotice: null }), 4000);
}

export type TalkSource = "pointer" | "key" | "shortcut";
interface Hold {
  source: TalkSource;
  /** Names this press to the Core, so its release matches it even if it gets there first. */
  press: string;
  startedAt: number;
  /** The Core has confirmed the microphone is open. */
  open: boolean;
  /** The person let go (or cancelled) already. */
  released: boolean;
  listening: Promise<boolean>;
  /** A status poll has shown the microphone open. */
  seenListening: boolean;
}
let hold: Hold | null = null;
/** The reply the last spoken question started. */
let spokenTurn: string | null = null;
/** A spoken question is with the Core, which has not said yet what it started. */
let submitting = false;

/** Every talk call goes through here: each RPC starts after the previous one resolved. */
const talkOps = createSerial();

export const talkSource = (): TalkSource | null => hold?.source ?? null;

export const talkBusy = (s: State): boolean =>
  talkBlocked({
    sending: s.sending,
    streamingTurn: s.streaming?.turnId ?? null,
    spokenTurn,
    voice: s.voice?.state,
  });

/** Voice may start from Home or Chat unless other work is in the way. */
export function canStartTalking(): boolean {
  return (
    state.core === "ok" &&
    (state.view === "home" || state.view === "chat") &&
    !talkBusy(state) &&
    state.voice !== null &&
    ["off", "ready", "speaking", "failed"].includes(state.voice.state)
  );
}

/** Push-to-talk pressed: ask the Core to open the microphone. */
export function beginTalk(source: TalkSource): void {
  // The polled voice state lags; the store's own in-flight work does not.
  if (hold || talkOps.pending > 0 || !canStartTalking()) return;
  const current: Hold = {
    source,
    press: crypto.randomUUID(),
    startedAt: Date.now(),
    open: false,
    released: false,
    listening: Promise.resolve(false),
    seenListening: false,
  };
  setState({ voiceHeld: true, listenSince: current.startedAt, voiceNotice: null });
  // Interrupt a reply still being written: the Core writes one at a time.
  // Never awaited, so neither opening nor closing the microphone waits for it.
  void stopGenerating();
  current.listening = talkOps
    .run(() => api.voiceListen(current.press))
    .then((view) => {
      current.open = true;
      setVoice(view);
      return true;
    })
    .catch((error: unknown) => {
      toast(errorText(error), "error");
      if (hold === current) {
        hold = null;
        setState({ voiceHeld: false, listenSince: null });
      }
      // The Core may have opened the microphone although no answer came back.
      void stopVoice(current.press); // harmless when nothing is open
      return false;
    });
  hold = current;
}

/** Released (send) or abandoned (cancel). Late releases do nothing. */
export async function endTalk(cancel = false): Promise<void> {
  const current = hold;
  if (!current) return;
  hold = null;
  current.released = true;
  // Cold start: the voice was still loading when the person let go.
  const early = !current.open;
  setState({ voiceHeld: false });
  // The Core leaves a capture it has not opened yet closed; queued behind
  // `listen` this would arrive too late.
  if (early) void api.voiceStop(current.press).catch(() => {});
  if (!(await current.listening)) {
    setState({ listenSince: null });
    return;
  }
  if (cancel) return void stopVoice(current.press);
  if (early) {
    await stopVoice(current.press);
    voiceNotice("ready");
    return;
  }
  if (isShortPress(Date.now() - current.startedAt)) {
    await stopVoice(current.press);
    voiceNotice("short");
    return;
  }
  await talkOps.run(() => submitVoice(current.press));
}

/** The Core closes a capture held past its limit: end the hold and say why. */
function watchHold(voice: VoiceView | null): void {
  if (!hold?.open || !voice) return;
  if (voice.state === "listening") {
    hold.seenListening = true;
    return;
  }
  // Until a poll has shown it open, this one may be older than the press.
  if (!hold.seenListening) return;
  hold = null;
  setState({ voiceHeld: false, listenSince: null });
  if (voice.last_error) toast(voice.last_error, "error");
}

/** The page is going away: close the microphone if the app thinks it is open. Best effort. */
export function stopVoiceOnUnload(): void {
  if (hold || state.voice?.state === "listening") void api.voiceStop(hold?.press ?? null).catch(() => {});
}

/** Escape while the microphone is open: cancel, send nothing. True when it was used. */
export function cancelListening(): boolean {
  if (hold) {
    void endTalk(true);
    return true;
  }
  if (state.voice?.state === "listening") {
    void stopVoice();
    return true;
  }
  return false;
}

/**
 * Silence the answer to a spoken question, whether it is being said or is
 * still on its way: transcribed, or written ahead of the speech.
 */
export function stopSpeaking(): void {
  const voice = state.voice?.state;
  const spokenReply = state.streaming !== null && state.streaming.turnId === spokenTurn;
  if (voice === "speaking" || voice === "transcribing" || submitting || spokenReply) void stopVoice();
}

/** Discard the capture and silence any reply. `press` is the one being ended, if any. */
export function stopVoice(press: string | null = null): Promise<void> {
  return talkOps.run(async () => {
    try {
      setVoice(await api.voiceStop(press));
    } catch (error) {
      toast(errorText(error), "error");
      setState({ listenSince: null });
    }
  });
}

async function submitVoice(press: string): Promise<void> {
  // Home starts a new conversation; elsewhere the open one continues.
  const fresh = state.view === "home";
  const conversationId = fresh ? null : state.activeId;
  turnEpoch += 1;
  setState({ sending: true });
  try {
    submitting = true;
    const result = await api.voiceSubmit(press, conversationId, chatLanguage()).finally(() => {
      submitting = false;
    });
    const turn = result.turn;
    if (!turn) {
      setState({ sending: false });
      voiceNotice("nothing");
      return;
    }
    spokenTurn = turn.turn_id;
    const userMessage: MessageView = {
      message_id: turn.user_message_id ?? localId(),
      role: "user",
      content: result.transcript,
      status: "complete",
      created_at: new Date().toISOString(),
      stats: null,
      proposal: null,
    };
    setState((s) => ({
      view: "chat",
      historyOpen: false,
      messages: [...(fresh ? [] : s.messages), userMessage],
      activeId: turn.conversation_id,
      sending: false,
      streaming: { turnId: turn.turn_id, text: "" },
    }));
    follow(turn.turn_id, turn.conversation_id);
    void refreshConversations();
  } catch (error) {
    setState({ sending: false, listenSince: null });
    void stopVoice(press); // never leave the app believing the microphone is open
    const e = asDonnaError(error);
    if (e.kind === "rpc" && e.code === "conflict") {
      // Also how the Core refuses a release after it closed the microphone.
      const why = await api.voiceStatus().then((v) => v.last_error, () => null);
      toast(why ?? t("chatBusy"), "error");
    } else {
      toast(`${t("sendFailed")} ${errorText(e)}`, "error");
    }
  }
}

export function setVoiceMuted(muted: boolean): Promise<void> {
  return talkOps.run(async () => {
    try {
      setVoice(await api.voiceSetMuted(muted));
    } catch (error) {
      toast(errorText(error), "error");
    }
  });
}

// ---- approvals & proposals --------------------------------------------------

/** A proposal submitted from the chat whose approval should open when it lands. */
let awaitedJob: string | null = null;

function onApprovals(views: ApprovalView[]): void {
  const now = Date.now();
  const approvals = views.map((view) => ({ view, deadline: now + view.expires_in_ms }));
  const awaited = awaitedJob ? views.find((view) => view.job_id === awaitedJob) : undefined;
  if (awaited) awaitedJob = null;
  const changed = approvals.length !== state.approvals.length;
  setState({
    approvals,
    ...(awaited ? { selectedApproval: awaited.approval_id, decision: null } : {}),
  });
  if (changed) void refreshJobs();
}

/** Open the full request on the Approvals screen. */
export function openApproval(approvalId: string | null): void {
  selectApproval(approvalId);
  goTo("approvals");
}

/** Show one request in full; a choice by the person overrides a pending auto-open. */
export function selectApproval(approvalId: string | null): void {
  awaitedJob = null;
  setState({ selectedApproval: approvalId, decision: null });
}

/** Open the approval that belongs to a job (a clipboard proposal), once it is pending. */
export function openApprovalForJob(jobId: string | undefined): void {
  const match = state.approvals.find((item) => item.view.job_id === jobId);
  if (match) return openApproval(match.view.approval_id);
  awaitedJob = jobId ?? null;
  goTo("approvals");
}

async function decide(
  view: ApprovalView,
  outcome: "approved" | "denied",
  action: () => Promise<void>,
): Promise<void> {
  try {
    await action();
    setState({ decision: { approvalId: view.approval_id, tool: view.tool, outcome } });
  } catch (error) {
    setState({
      decision: {
        approvalId: view.approval_id,
        tool: view.tool,
        outcome: "failed",
        error: errorText(error),
      },
    });
  }
  await refreshApprovals();
  void refreshJobs();
}

export async function approve(view: ApprovalView): Promise<void> {
  // The fingerprint is the one in the view the person reviewed.
  await decide(view, "approved", () => api.approve(view.approval_id, view.fingerprint));
}

export async function deny(view: ApprovalView, reason: string): Promise<void> {
  await decide(view, "denied", () => api.deny(view.approval_id, reason));
}

// ---- jobs ---------------------------------------------------------------------

let jobsInFlight = false;
/** A refresh was asked for while one was running: run once more after it. */
let jobsDirty = false;

export async function refreshJobs(): Promise<void> {
  if (state.core !== "ok") return;
  if (jobsInFlight) {
    jobsDirty = true;
    return;
  }
  jobsInFlight = true;
  try {
    do {
      jobsDirty = false;
      try {
        setState({ jobs: await api.listJobs(20), jobsError: false });
      } catch {
        setState({ jobsError: true });
      }
    } while (jobsDirty && state.core === "ok");
  } finally {
    jobsInFlight = false;
  }
}

const JOBS_POLL_MS = 5000;

/** Keep the jobs list fresh while a screen that shows it is mounted. */
export function useJobsPolling(): void {
  useEffect(() => {
    void refreshJobs();
    const id = setInterval(() => void refreshJobs(), JOBS_POLL_MS);
    return () => clearInterval(id);
  }, []);
}

async function refreshApprovals(): Promise<void> {
  try {
    onApprovals(await api.listApprovals());
  } catch {
    // Leave the list as it is.
  }
}

const tracked = new Set<string>();

function saveProposals(): void {
  // Merge into what is stored: other conversations' entries must survive.
  const jobs: Record<string, string> = { ...(readJson<Record<string, string>>(PROPOSALS_KEY) ?? {}) };
  for (const [id, proposal] of Object.entries(state.proposals)) {
    if (proposal.jobId) jobs[id] = proposal.jobId;
  }
  writeJson(PROPOSALS_KEY, jobs);
}

function setProposal(messageId: string, proposal: ProposalState): void {
  const before = state.proposals[messageId]?.phase;
  setState((s) => ({ proposals: { ...s.proposals, [messageId]: proposal } }));
  saveProposals();
  if (before !== proposal.phase) void refreshJobs();
  // A proposal that has finished no longer waits for its approval to open.
  if (proposal.jobId === awaitedJob && ["done", "failed", "cancelled"].includes(proposal.phase)) {
    awaitedJob = null;
  }
}

async function trackJob(messageId: string, jobId: string): Promise<void> {
  if (tracked.has(jobId)) return;
  tracked.add(jobId);
  let failures = 0;
  try {
    for (;;) {
      let job;
      try {
        job = await api.getJob(jobId, 25_000);
        failures = 0;
      } catch {
        failures += 1;
        if (failures > 8) return; // the card keeps its last state
        await new Promise((resolve) => setTimeout(resolve, Math.min(30_000, 1000 * 2 ** failures)));
        continue;
      }
      if (job.status === "completed") return setProposal(messageId, { phase: "done", jobId });
      if (job.status === "failed") return setProposal(messageId, { phase: "failed", jobId });
      if (job.status === "cancelled" || job.status === "interrupted") {
        return setProposal(messageId, { phase: "cancelled", jobId });
      }
      setProposal(messageId, { phase: "waiting", jobId });
    }
  } finally {
    tracked.delete(jobId);
  }
}

/** Pick up proposals submitted earlier (the job ids are kept locally). */
function resumeProposals(messages: MessageView[]): void {
  const saved = readJson<Record<string, string>>(PROPOSALS_KEY) ?? {};
  for (const message of messages) {
    const jobId = saved[message.message_id];
    if (message.proposal && jobId && !state.proposals[message.message_id]) {
      setProposal(message.message_id, { phase: "waiting", jobId });
      void trackJob(message.message_id, jobId);
    }
  }
}

export async function submitProposal(messageId: string, text: string): Promise<void> {
  if (state.proposals[messageId]) return;
  setProposal(messageId, { phase: "submitting" });
  try {
    const job = await api.submitCopyProposal(text);
    setProposal(messageId, { phase: "waiting", jobId: job.job_id });
    // The request is decided on the Approvals screen, in full.
    openApprovalForJob(job.job_id);
    void trackJob(messageId, job.job_id);
  } catch (error) {
    setState((s) => {
      const proposals = { ...s.proposals };
      delete proposals[messageId];
      return { proposals };
    });
    toast(`${t("proposalError")} ${errorText(error)}`, "error");
  }
}

// ---- core connection --------------------------------------------------------

let failStreak = 0;

function onStatus(event: StatusEvent): void {
  const wasOk = state.core === "ok";
  // One failed poll is not an outage: wait for a second before leaving "ok".
  failStreak = event.core === "ok" ? 0 : failStreak + 1;
  if (wasOk && event.core !== "ok" && failStreak < 2) return;
  const previous = state.health;
  setState({
    core: event.core,
    coreError: event.error,
    health: event.health ?? (event.core === "ok" ? state.health : null),
    healthAt: event.health ? Date.now() : state.healthAt,
    inference: event.inference ?? (event.core === "ok" ? state.inference : null),
    inferenceError: event.inference_error,
    everConnected: state.everConnected || event.core === "ok",
  });
  setVoice(event.core === "ok" ? (event.voice ?? null) : null);
  watchHold(event.core === "ok" ? (event.voice ?? null) : null);
  if (event.core === "ok" && !wasOk) {
    void refreshConversations();
    void refreshApprovals();
    void refreshJobs();
  } else if (
    event.health &&
    previous &&
    (event.health.queued_jobs !== previous.queued_jobs ||
      event.health.pending_approvals !== previous.pending_approvals)
  ) {
    void refreshJobs();
  }
}

export async function retryCore(): Promise<void> {
  setState({ core: "connecting", coreError: null });
  try {
    await api.coreConnect();
  } catch (error) {
    const e = asDonnaError(error);
    setState({ core: e.kind === "unreachable" ? "unreachable" : "launch_failed", coreError: e });
  }
}

let started = false;

/** Subscribe to the Rust loops once. */
export async function start(): Promise<void> {
  if (started) return;
  started = true;
  document.documentElement.lang = state.lang === "pt" ? "pt-PT" : "en";
  if (!hasBackend()) {
    setState({
      core: "unreachable",
      coreError: {
        kind: "unreachable",
        message: "Tauri API not available (running outside the Donna desktop app).",
      },
    });
    return;
  }
  await subscribe({
    status: onStatus,
    approvals: onApprovals,
    delta: onDelta,
    streamError: onStreamError,
  });
}
