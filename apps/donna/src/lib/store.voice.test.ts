import { beforeEach, describe, expect, it, vi } from "vitest";
import type { Listeners } from "./api";
import type { VoiceState, VoiceTurn, VoiceView } from "./types";

const view = (state: VoiceState, last_error: string | null = null): VoiceView => ({
  state,
  muted: false,
  input: null,
  output: null,
  load_ms: null,
  last_error,
  last_turn: null,
});

const turn = (id: string): VoiceTurn => ({
  transcript: "hello",
  heard: "en",
  turn: { conversation_id: "c1", user_message_id: "u1", turn_id: id },
});

const api = {
  voiceListen: vi.fn<() => Promise<VoiceView>>(),
  voiceStop: vi.fn<() => Promise<VoiceView>>(),
  voiceStatus: vi.fn<() => Promise<VoiceView>>(),
  voiceSubmit: vi.fn<() => Promise<VoiceTurn>>(),
  chatCancel: vi.fn<(turnId: string) => Promise<unknown>>(),
  chatFollow: vi.fn(async () => {}),
  listConversations: vi.fn(async () => []),
};
let listeners: Listeners;

vi.mock("./api", () => ({
  api,
  asDonnaError: (value: unknown) => value,
  hasBackend: () => true,
  subscribe: async (given: Listeners) => {
    listeners = given;
    return () => {};
  },
}));

let store: typeof import("./store");
let clock = 0;

/** Let resolved promises run their callbacks. */
const flush = () => new Promise((resolve) => setTimeout(resolve, 0));

const poll = (voice: VoiceView) =>
  listeners.status({ core: "ok", error: null, health: null, inference: null, inference_error: null, voice });

/** Press, and let the Core confirm the microphone is open. */
async function press() {
  store.beginTalk("pointer");
  await flush();
}

/** Release after a hold long enough to count as a question. */
async function release() {
  clock += 1000;
  await store.endTalk();
  await flush();
}

beforeEach(async () => {
  vi.resetModules();
  vi.clearAllMocks();
  clock = 1_000_000;
  vi.spyOn(Date, "now").mockImplementation(() => clock);
  api.voiceListen.mockResolvedValue(view("listening"));
  api.voiceStop.mockResolvedValue(view("ready"));
  api.voiceStatus.mockResolvedValue(view("ready"));
  api.voiceSubmit.mockResolvedValue(turn("t1"));
  api.chatCancel.mockResolvedValue(null);
  store = await import("./store");
  await store.start();
  store.setState({ core: "ok", view: "home", voice: view("ready") });
});

describe("releasing while the voice loads", () => {
  it("tells the Core at once, without waiting for the microphone to open", async () => {
    let opened: (voice: VoiceView) => void = () => {};
    api.voiceListen.mockImplementation(() => new Promise((resolve) => (opened = resolve)));
    await press();
    const released = store.endTalk();
    await flush();
    expect(api.voiceStop).toHaveBeenCalledTimes(1);

    opened(view("ready"));
    await released;
    expect(api.voiceSubmit).not.toHaveBeenCalled();
    expect(store.getState().voiceNotice).toBe("ready");
  });
});

describe("pressing to talk while the reply is spoken", () => {
  beforeEach(async () => {
    await press();
    await release();
    poll(view("speaking"));
    api.voiceListen.mockClear();
  });

  it("cancels the reply being written and submits only once that is done", async () => {
    let cancelled: (value: unknown) => void = () => {};
    api.chatCancel.mockImplementation(() => new Promise((resolve) => (cancelled = resolve)));
    api.voiceSubmit.mockClear();
    await press();
    expect(api.chatCancel).toHaveBeenCalledWith("t1");
    expect(api.voiceListen).toHaveBeenCalledTimes(1);

    clock += 1000;
    const released = store.endTalk();
    await flush();
    expect(api.voiceSubmit).not.toHaveBeenCalled();
    cancelled(null);
    await released;
    expect(api.voiceSubmit).toHaveBeenCalledTimes(1);
  });

  it("leaves a typed reply alone", async () => {
    store.setState({ streaming: { turnId: "typed", text: "" } });
    await press();
    expect(api.voiceListen).not.toHaveBeenCalled();
    expect(api.chatCancel).not.toHaveBeenCalled();
  });
});

describe("Escape", () => {
  const escape = async () => {
    const { onKey } = await import("../components/App");
    onKey(new KeyboardEvent("keydown", { key: "Escape", cancelable: true }));
    await flush();
  };

  it("stops speech on any screen", async () => {
    store.setState({ voice: view("speaking") });
    await escape();
    expect(api.voiceStop).toHaveBeenCalledTimes(1);
  });

  it("asks nothing of the voice when it is not speaking", async () => {
    await escape();
    expect(api.voiceStop).not.toHaveBeenCalled();
  });
});

describe("holding past the capture limit", () => {
  const reason = "push-to-talk was held for more than 30 s; nothing was sent";

  it("ends the hold with the Core's reason once the Core has closed the microphone", async () => {
    await press();
    // A poll from before the press says nothing about this hold.
    poll(view("ready"));
    expect(store.getState().voiceHeld).toBe(true);
    poll(view("listening"));
    poll(view("ready", reason));
    expect(store.getState().voiceHeld).toBe(false);
    expect(store.getState().listenSince).toBeNull();
    expect(store.getState().toasts.map((toast) => toast.text)).toEqual([reason]);
    await release();
    expect(api.voiceSubmit).not.toHaveBeenCalled();
  });

  const conflict = { kind: "rpc", code: "conflict", message: "conflict" };

  it("says why when the release beats the next poll", async () => {
    api.voiceSubmit.mockRejectedValue(conflict);
    api.voiceStatus.mockResolvedValue(view("ready", reason));
    await press();
    await release();
    expect(store.getState().toasts.map((toast) => toast.text)).toEqual([reason]);
  });

  it("still says the chat is busy for any other conflict", async () => {
    api.voiceSubmit.mockRejectedValue(conflict);
    await press();
    await release();
    expect(store.getState().toasts.map((toast) => toast.text)).toEqual([store.t("chatBusy")]);
  });
});
