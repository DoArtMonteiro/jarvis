import { beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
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
  voiceListen: vi.fn<(press: string) => Promise<VoiceView>>(),
  voiceStop: vi.fn<(press: string | null) => Promise<VoiceView>>(),
  voiceStatus: vi.fn<() => Promise<VoiceView>>(),
  voiceSubmit: vi.fn<(press: string) => Promise<VoiceTurn>>(),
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
let onKey: typeof import("../components/App").onKey;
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

// The first import of the app compiles every component, which can outlast a
// test's time limit on a busy machine: pay for it once, out here.
beforeAll(async () => {
  await import("../components/App");
}, 60_000);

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
  ({ onKey } = await import("../components/App"));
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

  it("cancels the reply being written, and never waits for that to close the microphone", async () => {
    api.chatCancel.mockImplementation(() => new Promise(() => {}));
    api.voiceSubmit.mockClear();
    await press();
    expect(api.chatCancel).toHaveBeenCalledWith("t1");
    expect(api.voiceListen).toHaveBeenCalledTimes(1);

    // Submitting is what closes the microphone.
    clock += 1000;
    void store.endTalk();
    await flush();
    expect(api.voiceSubmit).toHaveBeenCalledTimes(1);
  });

  it("leaves a typed reply alone", async () => {
    store.setState({ streaming: { turnId: "typed", text: "" } });
    await press();
    expect(api.voiceListen).not.toHaveBeenCalled();
    expect(api.chatCancel).not.toHaveBeenCalled();
  });
});

describe("the press identifier", () => {
  const pressed = () => api.voiceListen.mock.calls.map(([id]) => id);

  it("is new for each press and repeated by its release", async () => {
    await press();
    await release();
    poll(view("ready"));
    store.setState({ streaming: null });
    await press();
    await release();
    const [first, second] = pressed();
    expect(first).toMatch(/^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/);
    expect(second).not.toBe(first);
    expect(api.voiceSubmit.mock.calls.map(([id]) => id)).toEqual([first, second]);
  });

  it("goes with the release sent ahead of the microphone opening", async () => {
    let opened: (voice: VoiceView) => void = () => {};
    api.voiceListen.mockImplementation(() => new Promise((resolve) => (opened = resolve)));
    await press();
    const released = store.endTalk();
    await flush();
    expect(api.voiceStop.mock.calls).toEqual([[pressed()[0]]]);
    opened(view("ready"));
    await released;
  });
});

describe("a listen request that fails while the control is held", () => {
  it("ends the press at the Core, which may have opened the microphone", async () => {
    api.voiceListen.mockRejectedValue({ kind: "unreachable", message: "pipe closed" });
    await press();
    await flush();
    expect(api.voiceStop.mock.calls).toEqual([[api.voiceListen.mock.calls[0]?.[0]]]);
    expect(store.getState().voiceHeld).toBe(false);
  });
});

describe("Escape", () => {
  const escape = async (event = new KeyboardEvent("keydown", { key: "Escape", cancelable: true })) => {
    onKey(event);
    await flush();
  };

  it("stops speech with a dialog open, and leaves the dialog to close itself", async () => {
    const dialog = document.body.appendChild(document.createElement("dialog"));
    dialog.setAttribute("open", "");
    store.setState({ voice: view("speaking") });
    const event = new KeyboardEvent("keydown", { key: "Escape", cancelable: true });
    await escape(event);
    dialog.remove();
    expect(api.voiceStop).toHaveBeenCalledTimes(1);
    expect(event.defaultPrevented).toBe(false);
  });

  it("stops speech while it closes the history drawer", async () => {
    store.setState({ voice: view("speaking"), view: "chat", historyOpen: true });
    await escape();
    expect(api.voiceStop).toHaveBeenCalledTimes(1);
    expect(store.getState().historyOpen).toBe(false);
  });

  it("stops speech when something else has already taken the key", async () => {
    store.setState({ voice: view("speaking") });
    const event = new KeyboardEvent("keydown", { key: "Escape", cancelable: true });
    event.preventDefault();
    await escape(event);
    expect(api.voiceStop).toHaveBeenCalledTimes(1);
  });

  it("stops speech on any screen", async () => {
    store.setState({ voice: view("speaking") });
    await escape();
    expect(api.voiceStop).toHaveBeenCalledTimes(1);
  });

  it("asks nothing of the voice when it is not speaking", async () => {
    await escape();
    expect(api.voiceStop).not.toHaveBeenCalled();
  });

  it("stops while the spoken question is transcribed, so its reply is not spoken", async () => {
    let answered: (turn: VoiceTurn) => void = () => {};
    api.voiceSubmit.mockImplementation(() => new Promise((resolve) => (answered = resolve)));
    await press();
    clock += 1000;
    const released = store.endTalk();
    await flush();
    poll(view("transcribing"));
    await escape();
    // The stop follows the submit, which is what starts the speech.
    answered(turn("t1"));
    await released;
    await flush();
    expect(api.voiceStop.mock.calls).toEqual([[null]]);
  });

  it("stops while the message of a spoken question is being sent", async () => {
    let answered: (turn: VoiceTurn) => void = () => {};
    api.voiceSubmit.mockImplementation(() => new Promise((resolve) => (answered = resolve)));
    await press();
    clock += 1000;
    const released = store.endTalk();
    await flush();
    poll(view("ready"));
    await escape();
    // The stop follows the submit, which is what starts the speech.
    answered(turn("t1"));
    await released;
    await flush();
    expect(api.voiceStop.mock.calls).toEqual([[null]]);
  });

  it("stops while the reply to a spoken question is still being written", async () => {
    await press();
    await release();
    poll(view("ready"));
    await escape();
    expect(api.voiceStop.mock.calls).toEqual([[null]]);
  });

  it("asks nothing of the voice while a typed reply is written", async () => {
    store.setState({ streaming: { turnId: "typed", text: "" } });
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
