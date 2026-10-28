# 0025. Push-to-talk voice through a Core-supervised helper

**Status:** Proposed. Amends ADR 0006 (voice is no longer wholly deferred: push-to-talk is in scope; a wake word and an always-on microphone stay out) and ADR 0021 (a spoken message is a chat message). Leaves ADRs 0016 and 0021 otherwise in force.

## Context

Donna can be talked to only by typing. The product needs a person to be able to speak to her and hear her answer, in English and in European Portuguese, on the same machine and without anything leaving it. A microphone is the most sensitive input a desktop has: an assistant that listens all the time, or that keeps what it heard, would be a liability whatever else it did well. The voice must also give way to games, like the model does (ADR 0016).

Three things had to be decided: where audio is handled, which engines turn speech into text and text into speech, and how a spoken turn reaches the model without gaining any authority a typed one lacks.

## Decision

**Push-to-talk only.** The microphone opens when a person presses and holds a button (or holds Ctrl+Space in the app), and closes when they release it, cancel with Escape, or after at most 30 seconds. There is no wake word and no listening in the background. A press shorter than 250 ms is treated as a tap and sends nothing.

**A separate helper owns the audio.** `jarvis-voice` (`services/voice`) is started by the Core as a trusted helper, exactly like the model server (ADR 0021): from an absolute configured path, never through a shell, with a cleared environment (only `SYSTEMROOT`, `WINDIR`, `SYSTEMDRIVE`, `TEMP` and `TMP`; Windows audio needs `SYSTEMROOT`), no child processes, a 4 GiB commit limit and a kill-on-close job. It talks to the Core over its stdio only, one JSON frame per line, version key `voice`, frames of at most 16 KiB, decoded strictly on both sides (`jarvis_protocol::voice`). The Core refuses RPC connections from the helper's process, as it does the worker's and the model server's. Neither the worker nor any client handles audio; the app has no microphone access (its content security policy is unchanged).

**Audio stays in the helper's memory.** Microphone samples are held in RAM while the button is down, transcribed on release and dropped. Synthesised speech is played and dropped. No audio is written to disk, logged or sent over any channel; what crosses the helper's stdio is text and timings. The helper's log carries durations and errors, never transcripts.

**The engines are local, CPU-only and pinned.** Speech recognition is Whisper (`turbo`, int8, as exported by sherpa-onnx). The English voice, Donna, is Kokoro v1.0 (`af_heart`). The European Portuguese voice, Sofia, must be native European Portuguese: it is the OpenVoiceOS Piper voice `pt_PT-dii-high`. Supertonic 3, whose Portuguese is a generic `pt`, was measured as more intelligible but rejected by the owner's listening test because it does not sound like Portugal; the engine stays configurable (Kokoro, Piper, Supertonic) for future candidates. Sofia is optional: without her, replies in Portuguese are shown and not spoken, rather than read in an English voice. All run through sherpa-onnx 1.13.8 and ONNX Runtime on the CPU, so the GPU stays with the model and the game. The configuration names each model's directory and a SHA-256 over every file the helper loads from it (the digest of `sha256sum -t <files> | sha256sum`, in a fixed order per engine). The Core checks the pins before the helper starts and refuses a model that does not match. Version 1.13.8 is used because 2.0 removed the espeak-ng phonemiser that Piper voices need.

**A spoken message is a chat message.** On release, the Core asks the helper for the transcript and sends it to the model through the same path as `chat_send`, in the same conversation, with the same limits. The model still has no tools (ADR 0021): a transcript cannot do anything a typed message cannot. A transcript that is empty (the noise gate found no speech, or Whisper produced one of a few known silence artefacts) sends nothing.

**Language follows the person.** The reply language is, in order: an explicit request in what was said ("answer in English", "responde em português"), the language the Core recognises in the transcript (word lists for English and Portuguese), then the person's language setting, which decides only when an utterance is too short or mixed to tell. The voice follows the reply language and is chosen once per reply from its first sentence, so a borrowed word does not switch voices mid-reply. Donna and Sofia are one assistant with one conversation and one memory, not two.

**Replies are spoken while they are written.** The Core follows the reply as it streams, removes Markdown and code blocks, cuts it into sentences (the first may end at a clause, so the voice starts sooner) and sends each to the helper, which synthesises the next while playing the current one. A person can stop speech at any time (Stop, Escape, or pressing to talk again) and can mute spoken replies; a muted reply is shown, not said. Typed messages get text replies, as before.

**Games come first, and nothing is resident when idle.** The helper starts on the first press, not with the Core, and is stopped after 10 minutes unused, which frees its models. While the governor reports a game it is stopped outright and push-to-talk is refused with a clear reason; the next press after the game starts it again.

**The RPC interface grows by five typed operations** (version 5): `voice_status`, `voice_listen`, `voice_submit`, `voice_stop` and `voice_set_muted`. None takes a path, a device name, audio or text to speak: the Core decides what is said, from the model's reply.

## Consequences

- A person can hold a button, speak in English or European Portuguese, and hear an answer from a local model in a local voice, with nothing leaving the machine and nothing recorded.
- The trusted computing base grows by the helper, sherpa-onnx, ONNX Runtime and cpal. Like the model server, it runs with the user's token and parses model files; it is not isolated like the worker. Its inputs are the configuration, the pinned model files, the microphone and the text the Core sends.
- Some files are outside the pins: the espeak-ng data and lexicon directories that Kokoro and Piper read for pronunciation, and the helper's own executable and DLLs. A same-user process that can write them could change what is said or how it is heard; that process can already use the RPC interface.
- While loaded, the helper holds about 2 GB of memory (Whisper turbo, Kokoro and the Piper voice) and uses no measurable CPU when idle. The first press after a start or an idle unload waits about 3 seconds while the models load.
- The language check and the request phrases are word lists for two languages. A mixed or very short utterance can be misjudged, and the person's setting then decides.
- Voice quality, accent and pronunciation are the engines'. Sofia's voice is native European Portuguese but light (a Piper VITS model trained on a synthetic dataset) and licensed CC BY-NC-SA, non-commercial: fine for a personal assistant, not for redistribution in a commercial product. A more natural European Portuguese voice (the Chatterbox Multilingual pt-PT fine-tune, a PyTorch model with no ONNX export and a CUDA reference path) has not been benchmarked on this AMD hardware and would need its own runtime decision.
- CI cannot open a microphone or play audio. The helper's pure parts and the Core's protocol, configuration and text handling are unit-tested; capture, playback, governor stopping and the spoken turn are validated on Windows hardware (`docs/windows-validation.md`, section 13).
- A test-only build of the helper (`--features inject`) reads the capture from a WAV file beside the executable instead of the microphone, so the pipeline can be exercised without a person speaking. A default build has no such path.
