//! Push-to-talk voice (ADR 0025).
//!
//! Two protocols live here. The helper protocol (version key `"voice"`) runs
//! over the voice helper's stdio, one JSON object per line: the Core tells
//! the helper to capture, transcribe, speak or fall silent, and the helper
//! answers with text and timings. Audio never crosses it: microphone samples
//! and synthesised speech stay in the helper's memory. The RPC types at the
//! end are what a client sees through the ordinary RPC interface.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::DecodeError;
use crate::chat::ChatTurn;
use crate::message::decode_versioned;
use crate::text::check_visible;

/// Version of the helper protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct VoiceVersion(pub u32);

impl VoiceVersion {
    pub const CURRENT: Self = Self(1);
}

/// Longest frame either side accepts, the trailing newline excluded.
pub const MAX_VOICE_FRAME_BYTES: usize = 16 * 1024;
/// Longest capture the Core asks for. A push-to-talk turn is a sentence or
/// two; anything longer is cut at this point.
pub const MAX_LISTEN_MS: u32 = 30_000;

/// The two voice profiles of one assistant: Donna speaks English, Sofia
/// speaks European Portuguese. They share the conversation and its memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceId {
    Donna,
    Sofia,
}

impl VoiceId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Donna => "donna",
            Self::Sofia => "sofia",
        }
    }
}

/// A synthesis model and the settings the helper loads it with. Paths are
/// absolute directories from the Core's configuration; the helper loads only
/// from them and downloads nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "engine", rename_all = "snake_case", deny_unknown_fields)]
pub enum VoiceModelSpec {
    Kokoro {
        dir: String,
        lang: String,
        speaker: u32,
    },
    Piper {
        dir: String,
        model: String,
    },
    Supertonic {
        dir: String,
        lang: String,
        speaker: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceProfileSpec {
    pub profile: VoiceId,
    pub model: VoiceModelSpec,
}

/// Whisper as exported by sherpa-onnx: `dir` holds
/// `<prefix>-encoder.int8.onnx`, `<prefix>-decoder.int8.onnx` and
/// `<prefix>-tokens.txt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SttSpec {
    pub dir: String,
    pub prefix: String,
}

/// A text the helper should say: one sentence or a short run of them, as
/// the Core splits a reply. Plain visible text, newlines allowed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SpokenText(String);

impl SpokenText {
    pub const MAX_CHARS: usize = 1200;

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SpokenText {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        check_visible("spoken text", &value, 1, Self::MAX_CHARS, true)?;
        Ok(Self(value))
    }
}

impl From<SpokenText> for String {
    fn from(value: SpokenText) -> Self {
        value.0
    }
}

impl fmt::Display for SpokenText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What the Core sends the helper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum CoreToVoice {
    /// The first frame, exactly once: what to load. The helper opens no
    /// device and loads nothing before it.
    Configure {
        stt: SttSpec,
        voices: Vec<VoiceProfileSpec>,
        threads: u32,
    },
    /// Open the default microphone and keep its samples in memory, for at
    /// most `max_ms` (at most [`MAX_LISTEN_MS`]).
    Listen { max_ms: u32 },
    /// Close the microphone and transcribe what it heard. The audio is
    /// dropped once transcribed.
    Transcribe {},
    /// Close the microphone and drop what it heard.
    Discard {},
    /// Queue `text` for `profile`. `seq` increases with every text the Core
    /// sends and is echoed in the replies.
    Speak {
        seq: u32,
        profile: VoiceId,
        text: SpokenText,
    },
    /// Stop speaking now and forget every queued text.
    Silence {},
}

/// Language as the helper heard it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeardLanguage {
    En,
    PtPt,
    Other,
    /// Nothing was said (or too little to tell).
    Unknown,
}

/// What the helper sends the Core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum VoiceToCore {
    /// Models loaded. `input` and `output` are the default devices' names,
    /// shortened, for display.
    Ready {
        load_ms: u64,
        #[serde(deserialize_with = "Option::deserialize")]
        input: Option<String>,
        #[serde(deserialize_with = "Option::deserialize")]
        output: Option<String>,
    },
    /// The microphone is open.
    Listening {},
    /// What was said. `text` is empty when nothing above the noise floor was
    /// heard; then nothing is sent to the model.
    Transcript {
        text: String,
        audio_ms: u32,
        stt_ms: u32,
    },
    /// The microphone was closed and its audio dropped.
    Discarded {},
    /// The first sample of `seq` reached the output device, `synth_ms` after
    /// the helper started synthesising it.
    Speaking { seq: u32, synth_ms: u32 },
    /// `seq` has been played to its end.
    Spoken { seq: u32 },
    /// Playback stopped and the queue is empty.
    Silenced {},
    /// Something failed; the helper keeps running unless `fatal`.
    Failed { message: String, fatal: bool },
}

const VERSION_KEY: &str = "voice";

#[derive(Serialize)]
struct Envelope<'a, T> {
    voice: VoiceVersion,
    #[serde(flatten)]
    message: &'a T,
}

fn encode<T: Serialize>(message: &T) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(&Envelope {
        voice: VoiceVersion::CURRENT,
        message,
    })
}

fn bounded(frame: &[u8]) -> Result<(), DecodeError> {
    if frame.len() > MAX_VOICE_FRAME_BYTES {
        return Err(DecodeError::Malformed {
            request_id: None,
            reason: format!("frame is larger than {MAX_VOICE_FRAME_BYTES} bytes"),
        });
    }
    Ok(())
}

pub fn encode_core_to_voice(message: &CoreToVoice) -> Result<Vec<u8>, serde_json::Error> {
    encode(message)
}

pub fn encode_voice_to_core(message: &VoiceToCore) -> Result<Vec<u8>, serde_json::Error> {
    encode(message)
}

pub fn decode_core_to_voice(frame: &[u8]) -> Result<CoreToVoice, DecodeError> {
    bounded(frame)?;
    let message: CoreToVoice = decode_versioned(frame, VERSION_KEY, VoiceVersion::CURRENT.0)?;
    if let CoreToVoice::Listen { max_ms } = message
        && (max_ms == 0 || max_ms > MAX_LISTEN_MS)
    {
        return Err(DecodeError::Malformed {
            request_id: None,
            reason: format!("max_ms must be 1 to {MAX_LISTEN_MS}"),
        });
    }
    Ok(message)
}

pub fn decode_voice_to_core(frame: &[u8]) -> Result<VoiceToCore, DecodeError> {
    bounded(frame)?;
    decode_versioned(frame, VERSION_KEY, VoiceVersion::CURRENT.0)
}

// ---------------------------------------------------------------------------
// RPC

/// Where push-to-talk stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceState {
    /// No `[voice]` section in the configuration.
    Disabled,
    /// The helper is not running; the next push-to-talk starts it.
    Off,
    /// The helper is loading its models.
    Loading,
    Ready,
    /// The microphone is open.
    Listening,
    Transcribing,
    /// A spoken reply is being written or said.
    Speaking,
    /// Stopped because a configured game is running (ADR 0016).
    PausedForGame,
    Failed,
}

/// Measurements of the last spoken turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceTurnStats {
    pub audio_ms: u32,
    pub stt_ms: u32,
    pub heard: HeardLanguage,
    /// From the end of push-to-talk to the first sample on the speakers.
    #[serde(deserialize_with = "Option::deserialize")]
    pub first_audio_ms: Option<u32>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub profile: Option<VoiceId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceView {
    pub state: VoiceState,
    /// Replies to spoken messages are shown, not said.
    pub muted: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    pub input: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub output: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub load_ms: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub last_error: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub last_turn: Option<VoiceTurnStats>,
}

/// The result of ending push-to-talk: what was heard and, unless nothing
/// was, the chat turn it started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceTurn {
    pub transcript: String,
    pub heard: HeardLanguage,
    #[serde(deserialize_with = "Option::deserialize")]
    pub turn: Option<ChatTurn>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn frame(value: serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&value).unwrap()
    }

    #[test]
    fn frames_round_trip_with_the_version() {
        let message = CoreToVoice::Speak {
            seq: 3,
            profile: VoiceId::Sofia,
            text: SpokenText::try_from("Olá.".to_owned()).unwrap(),
        };
        let bytes = encode_core_to_voice(&message).unwrap();
        assert!(bytes.starts_with(br#"{"voice":1,"#));
        assert_eq!(decode_core_to_voice(&bytes).unwrap(), message);
        let reply = VoiceToCore::Transcript {
            text: "hello".to_owned(),
            audio_ms: 900,
            stt_ms: 210,
        };
        let bytes = encode_voice_to_core(&reply).unwrap();
        assert_eq!(decode_voice_to_core(&bytes).unwrap(), reply);
    }

    #[test]
    fn unknown_fields_types_and_versions_are_refused() {
        assert!(decode_core_to_voice(&frame(json!({"voice":1,"type":"silence","x":1}))).is_err());
        assert!(decode_core_to_voice(&frame(json!({"voice":1,"type":"record_to_file"}))).is_err());
        assert!(matches!(
            decode_core_to_voice(&frame(json!({"voice":2,"type":"silence"}))),
            Err(DecodeError::UnsupportedVersion { .. })
        ));
        assert!(decode_voice_to_core(&frame(json!({"type":"silenced"}))).is_err());
    }

    #[test]
    fn a_capture_is_bounded() {
        let listen = |ms: u32| frame(json!({"voice":1,"type":"listen","max_ms":ms}));
        assert!(decode_core_to_voice(&listen(0)).is_err());
        assert!(decode_core_to_voice(&listen(MAX_LISTEN_MS + 1)).is_err());
        assert!(decode_core_to_voice(&listen(1000)).is_ok());
    }

    #[test]
    fn spoken_text_is_visible_and_bounded() {
        assert!(SpokenText::try_from("a\u{202e}b".to_owned()).is_err());
        assert!(SpokenText::try_from("\u{1b}[2J".to_owned()).is_err());
        assert!(SpokenText::try_from(String::new()).is_err());
        assert!(SpokenText::try_from("x".repeat(SpokenText::MAX_CHARS + 1)).is_err());
        assert!(SpokenText::try_from("Two lines.\nFine.".to_owned()).is_ok());
    }

    #[test]
    fn oversized_frames_are_refused() {
        let text = "a".repeat(MAX_VOICE_FRAME_BYTES);
        let bytes = frame(json!({"voice":1,"type":"failed","message":text,"fatal":false}));
        assert!(decode_voice_to_core(&bytes).is_err());
    }
}
