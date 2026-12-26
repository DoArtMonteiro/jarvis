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
//! - `long` hears a question whose reply the fake model writes slowly.
//! - `drawl` hears English and never finishes saying what it is given.
//! - `tardy` hears the same as `long` and takes a while to fall silent.
//! - `slow` takes a while to load its models.
//! - `sluggish` takes a while to open the microphone.
//! - `stray` reports a speaker failure while it opens the microphone.
//! - `noisy` reports a speaker failure while it closes the microphone.
//! - `deaf` answers `discard` with something that is not a frame.
//! - `babble` writes something that is not a frame once it is listening, and
//!   keeps running.
//!
//! Every command it receives is appended to `helper.log` beside the Whisper
//! folder, so a test can see what was asked of the microphone and speakers.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use jarvis_protocol::{CoreToVoice, VoiceToCore, decode_core_to_voice, encode_voice_to_core};

fn send(message: &VoiceToCore) {
    let mut out = std::io::stdout().lock();
    let mut bytes = encode_voice_to_core(message).expect("encode");
    bytes.push(b'\n');
    out.write_all(&bytes).expect("write");
    out.flush().expect("flush");
}

fn garbage() {
    let mut out = std::io::stdout().lock();
    out.write_all(b"not a frame\n").expect("write");
    out.flush().expect("flush");
}

fn speaker_failure() {
    send(&VoiceToCore::Failed {
        message: "the speakers stopped working".into(),
        fatal: false,
    });
}

fn record(log: &Path, message: &CoreToVoice) {
    let name = match message {
        CoreToVoice::Configure { .. } => "configure",
        CoreToVoice::Listen { .. } => "listen",
        CoreToVoice::Transcribe {} => "transcribe",
        CoreToVoice::Discard {} => "discard",
        CoreToVoice::Speak { .. } => "speak",
        CoreToVoice::Silence {} => "silence",
    };
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .expect("log");
    writeln!(file, "{name}").expect("log");
}

fn main() {
    let mut scenario = String::new();
    let mut log = PathBuf::new();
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
        if let CoreToVoice::Configure { stt, .. } = &message {
            log = Path::new(&stt.dir).with_file_name("helper.log");
        }
        record(&log, &message);
        match message {
            CoreToVoice::Configure { stt, .. } => {
                scenario = stt.prefix;
                if scenario == "slow" {
                    std::thread::sleep(Duration::from_secs(2));
                }
                send(&VoiceToCore::Ready {
                    load_ms: 1,
                    input: Some("Test microphone".into()),
                    output: Some("Test speakers".into()),
                });
            }
            CoreToVoice::Listen { .. } => {
                match scenario.as_str() {
                    "sluggish" => std::thread::sleep(Duration::from_secs(2)),
                    "stray" => speaker_failure(),
                    _ => {}
                }
                send(&VoiceToCore::Listening {});
                if scenario == "babble" {
                    garbage();
                }
            }
            CoreToVoice::Transcribe {} => {
                let text = match scenario.as_str() {
                    "pt" => "Que reuniões tenho amanhã?",
                    "silent" => "",
                    "long" | "tardy" => "SCENARIO:slow",
                    "die" => std::process::exit(0),
                    _ => "What meetings do I have tomorrow?",
                };
                send(&VoiceToCore::Transcript {
                    text: text.into(),
                    audio_ms: 1500,
                    stt_ms: 20,
                });
            }
            CoreToVoice::Discard {} if scenario == "deaf" => garbage(),
            CoreToVoice::Discard {} => {
                if scenario == "noisy" {
                    speaker_failure();
                }
                send(&VoiceToCore::Discarded {});
            }
            CoreToVoice::Speak { seq, .. } if scenario == "mute" => send(&VoiceToCore::Failed {
                message: format!("no output device for text {seq}"),
                fatal: false,
            }),
            CoreToVoice::Speak { seq, .. } => {
                send(&VoiceToCore::Speaking { seq, synth_ms: 5 });
                if scenario == "drawl" {
                    continue;
                }
                std::thread::sleep(Duration::from_millis(20));
                send(&VoiceToCore::Spoken { seq });
            }
            CoreToVoice::Silence {} => {
                if scenario == "tardy" {
                    std::thread::sleep(Duration::from_secs(6));
                }
                send(&VoiceToCore::Silenced {});
            }
        }
    }
}
