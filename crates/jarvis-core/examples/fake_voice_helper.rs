//! A stand-in for `jarvis-voice`, used by `tests/voice.rs` to drive the
//! Core's voice broker without a microphone, speakers or models. It speaks
//! the helper protocol strictly and plays its part instantly. The scenario
//! is the Whisper file prefix in the configuration (`voice.stt.file`):
//!
//! - `en` hears "What meetings do I have tomorrow?".
//! - `pt` hears "Que reuniões tenho amanhã?".
//! - `silent` hears nothing.
//! - `mute` hears English and fails every text it is asked to say, as a
//!   helper without an output device does.
//! - `die` exits when asked to transcribe.

use std::io::{BufRead, Write};
use std::time::Duration;

use jarvis_protocol::{CoreToVoice, VoiceToCore, decode_core_to_voice, encode_voice_to_core};

fn send(message: &VoiceToCore) {
    let mut out = std::io::stdout().lock();
    let mut bytes = encode_voice_to_core(message).expect("encode");
    bytes.push(b'\n');
    out.write_all(&bytes).expect("write");
    out.flush().expect("flush");
}

fn main() {
    let mut scenario = String::new();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { return };
        let message = match decode_core_to_voice(line.as_bytes()) {
            Ok(message) => message,
            Err(error) => {
                send(&VoiceToCore::Failed {
                    message: error.to_string(),
                    fatal: true,
                });
                std::process::exit(2);
            }
        };
        match message {
            CoreToVoice::Configure { stt, .. } => {
                scenario = stt.prefix;
                send(&VoiceToCore::Ready {
                    load_ms: 1,
                    input: Some("Test microphone".into()),
                    output: Some("Test speakers".into()),
                });
            }
            CoreToVoice::Listen { .. } => send(&VoiceToCore::Listening {}),
            CoreToVoice::Transcribe {} => {
                let text = match scenario.as_str() {
                    "pt" => "Que reuniões tenho amanhã?",
                    "silent" => "",
                    "die" => std::process::exit(0),
                    _ => "What meetings do I have tomorrow?",
                };
                send(&VoiceToCore::Transcript {
                    text: text.into(),
                    audio_ms: 1500,
                    stt_ms: 20,
                });
            }
            CoreToVoice::Discard {} => send(&VoiceToCore::Discarded {}),
            CoreToVoice::Speak { seq, .. } if scenario == "mute" => send(&VoiceToCore::Failed {
                message: format!("no output device for text {seq}"),
                fatal: false,
            }),
            CoreToVoice::Speak { seq, .. } => {
                send(&VoiceToCore::Speaking { seq, synth_ms: 5 });
                std::thread::sleep(Duration::from_millis(20));
                send(&VoiceToCore::Spoken { seq });
            }
            CoreToVoice::Silence {} => send(&VoiceToCore::Silenced {}),
        }
    }
}
