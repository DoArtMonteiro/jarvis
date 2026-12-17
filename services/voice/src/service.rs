//! The helper's command loop: protocol state machine, model loading and the
//! handling of each Core command.

use std::collections::{HashMap, HashSet};
use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{self, SyncSender};
use std::time::Instant;

use jarvis_protocol::{
    CoreToVoice, SttSpec, VoiceId, VoiceProfileSpec, VoiceToCore, decode_core_to_voice,
};

use crate::audio::{self, Gate};
use crate::device::{Capture, default_device_names};
use crate::engine::{Recognizer, STT_SAMPLE_RATE, Voice, VoiceModel};
use crate::io::{Frame, Out, failed, read_frame};
use crate::speaker::Speaker;

/// Commands waiting for the main loop. A full channel blocks the stdin
/// reader, which holds the Core back instead of growing memory.
const COMMAND_QUEUE: usize = 64;

/// Exit status after a protocol violation by the Core.
pub const EXIT_PROTOCOL: i32 = 2;
/// Exit status when the models could not be loaded.
pub const EXIT_LOAD: i32 = 3;

/// Where the conversation with the Core stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    AwaitConfigure,
    Loading,
    Running,
}

/// What an accepted frame asks the service to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Configure {
        stt: SttSpec,
        voices: Vec<VoiceProfileSpec>,
        threads: u32,
    },
    Command(CoreToVoice),
}

impl Phase {
    /// Checks a decoded frame against the protocol order: `Configure` first
    /// and exactly once, nothing else until the models are loaded. The error
    /// is a fatal message for the Core.
    pub fn accept(&mut self, message: CoreToVoice) -> Result<Step, String> {
        match (*self, message) {
            (
                Self::AwaitConfigure,
                CoreToVoice::Configure {
                    stt,
                    voices,
                    threads,
                },
            ) => {
                *self = Self::Loading;
                Ok(Step::Configure {
                    stt,
                    voices,
                    threads,
                })
            }
            (Self::AwaitConfigure, _) => Err("the first frame must be configure".to_owned()),
            (Self::Loading, _) => Err("frame received before ready".to_owned()),
            (Self::Running, CoreToVoice::Configure { .. }) => {
                Err("configure sent twice".to_owned())
            }
            (Self::Running, command) => Ok(Step::Command(command)),
        }
    }
}

/// Models need an absolute directory, and a file-name part must not climb
/// out of it.
fn validate(stt: &SttSpec, voices: &[VoiceProfileSpec]) -> Result<(), String> {
    fn absolute(dir: &str) -> Result<(), String> {
        if Path::new(dir).is_absolute() {
            Ok(())
        } else {
            Err("model paths must be absolute".to_owned())
        }
    }
    fn plain(name: &str) -> Result<(), String> {
        if name.is_empty() || name.contains(['/', '\\', ':']) || name.contains("..") {
            Err("model file names must be plain names".to_owned())
        } else {
            Ok(())
        }
    }
    absolute(&stt.dir)?;
    plain(&stt.prefix)?;
    let mut seen = HashSet::new();
    for voice in voices {
        if !seen.insert(voice.profile) {
            return Err(format!(
                "voice profile {} configured twice",
                voice.profile.as_str()
            ));
        }
        match &voice.model {
            jarvis_protocol::VoiceModelSpec::Kokoro { dir, .. }
            | jarvis_protocol::VoiceModelSpec::Supertonic { dir, .. } => absolute(dir)?,
            jarvis_protocol::VoiceModelSpec::Piper { dir, model } => {
                absolute(dir)?;
                plain(model)?;
            }
        }
    }
    Ok(())
}

struct Loaded {
    recognizer: Recognizer,
    voices: HashMap<VoiceId, Voice>,
    load_ms: u64,
}

fn load(stt: &SttSpec, specs: &[VoiceProfileSpec], threads: u32) -> Result<Loaded, String> {
    let started = Instant::now();
    let threads = i32::try_from(threads.clamp(1, 16)).unwrap_or(1);
    let recognizer = Recognizer::load(Path::new(&stt.dir), &stt.prefix, threads)
        .map_err(|e| format!("speech recognition: {e}"))?;
    let mut voices = HashMap::new();
    for spec in specs {
        let model = VoiceModel::try_from(&spec.model)
            .map_err(|e| format!("voice {}: {e}", spec.profile.as_str()))?;
        let voice = Voice::load(&model, threads)
            .map_err(|e| format!("voice {}: {e}", spec.profile.as_str()))?;
        voices.insert(spec.profile, voice);
    }
    let load_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(Loaded {
        recognizer,
        voices,
        load_ms,
    })
}

enum Event {
    Frame(CoreToVoice),
    Loaded(Result<Loaded, String>),
}

/// Reads stdin on its own thread so end-of-input and oversized or invalid
/// frames end the process at once, even while models load or Whisper runs.
fn spawn_reader(out: Arc<Out>, events: SyncSender<Event>) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("voice-stdin".into())
        .spawn(move || {
            let mut stdin = BufReader::new(std::io::stdin().lock());
            loop {
                let line = match read_frame(&mut stdin) {
                    Ok(Frame::Line(line)) => line,
                    // The Core is gone.
                    Ok(Frame::Eof) | Err(_) => std::process::exit(0),
                    Ok(Frame::TooLong) => die(&out, "frame is too long"),
                };
                match decode_core_to_voice(&line) {
                    Ok(message) => {
                        if events.send(Event::Frame(message)).is_err() {
                            return;
                        }
                    }
                    Err(error) => die(&out, &format!("invalid frame: {error}")),
                }
            }
        })?;
    Ok(())
}

fn die(out: &Out, message: &str) -> ! {
    out.send(&failed(message, true));
    std::process::exit(EXIT_PROTOCOL);
}

/// Runs the helper until the Core closes stdin or a fatal error; returns the
/// exit status.
pub fn run() -> i32 {
    let out = Arc::new(Out::stdout());
    let (tx, rx) = mpsc::sync_channel(COMMAND_QUEUE);
    if spawn_reader(Arc::clone(&out), tx.clone()).is_err() {
        out.send(&failed("could not start the input thread", true));
        return EXIT_LOAD;
    }
    let mut service = Service::new(out);
    while let Ok(event) = rx.recv() {
        let result = match event {
            Event::Frame(message) => service.frame(message, &tx),
            Event::Loaded(loaded) => service.loaded(loaded),
        };
        if let Err(code) = result {
            return code;
        }
    }
    0
}

struct Service {
    out: Arc<Out>,
    phase: Phase,
    capture: Capture,
    recognizer: Option<Recognizer>,
    speaker: Option<Speaker>,
    profiles: HashSet<VoiceId>,
}

impl Service {
    fn new(out: Arc<Out>) -> Self {
        Self {
            out,
            phase: Phase::AwaitConfigure,
            capture: Capture::default(),
            recognizer: None,
            speaker: None,
            profiles: HashSet::new(),
        }
    }

    fn fatal(&self, message: &str, code: i32) -> Result<(), i32> {
        self.out.send(&failed(message, true));
        Err(code)
    }

    fn frame(&mut self, message: CoreToVoice, events: &SyncSender<Event>) -> Result<(), i32> {
        match self.phase.accept(message) {
            Err(message) => self.fatal(&message, EXIT_PROTOCOL),
            Ok(Step::Configure {
                stt,
                voices,
                threads,
            }) => {
                if let Err(message) = validate(&stt, &voices) {
                    return self.fatal(&message, EXIT_PROTOCOL);
                }
                let events = events.clone();
                let spawned =
                    std::thread::Builder::new()
                        .name("voice-load".into())
                        .spawn(move || {
                            let _ = events.send(Event::Loaded(load(&stt, &voices, threads)));
                        });
                if spawned.is_err() {
                    return self.fatal("could not start the loading thread", EXIT_LOAD);
                }
                Ok(())
            }
            Ok(Step::Command(command)) => {
                self.command(command);
                Ok(())
            }
        }
    }

    fn loaded(&mut self, loaded: Result<Loaded, String>) -> Result<(), i32> {
        let loaded = match loaded {
            Ok(loaded) => loaded,
            Err(message) => return self.fatal(&format!("loading failed: {message}"), EXIT_LOAD),
        };
        self.profiles = loaded.voices.keys().copied().collect();
        match Speaker::start(loaded.voices, Arc::clone(&self.out)) {
            Ok(speaker) => self.speaker = Some(speaker),
            Err(_) => return self.fatal("could not start the synthesis thread", EXIT_LOAD),
        }
        self.recognizer = Some(loaded.recognizer);
        self.phase = Phase::Running;
        let (input, output) = default_device_names();
        self.out.send(&VoiceToCore::Ready {
            load_ms: loaded.load_ms,
            input,
            output,
        });
        Ok(())
    }

    fn silence(&self) {
        if let Some(speaker) = &self.speaker {
            speaker.silence();
        }
    }

    fn command(&mut self, command: CoreToVoice) {
        match command {
            // `Phase::accept` never lets a configure through here.
            CoreToVoice::Configure { .. } => {}
            CoreToVoice::Listen { max_ms } => {
                // The microphone must not hear the speakers.
                self.silence();
                match self.capture.start(max_ms) {
                    Ok(()) => self.out.send(&VoiceToCore::Listening {}),
                    Err(message) => self.out.send(&failed(&message, false)),
                }
            }
            CoreToVoice::Transcribe {} => {
                let reply = self.transcribe();
                self.out.send(&reply);
            }
            CoreToVoice::Discard {} => {
                drop(self.capture.finish());
                self.out.send(&VoiceToCore::Discarded {});
            }
            CoreToVoice::Speak { seq, profile, text } => {
                if let (true, Some(speaker)) = (self.profiles.contains(&profile), &self.speaker) {
                    speaker.enqueue(seq, profile, text.to_string());
                } else {
                    self.out.send(&failed(
                        &format!("voice profile {} is not loaded", profile.as_str()),
                        false,
                    ));
                }
            }
            CoreToVoice::Silence {} => {
                self.silence();
                self.out.send(&VoiceToCore::Silenced {});
            }
        }
    }

    /// Stops the microphone and turns what it heard into a reply. The audio
    /// is dropped before returning, whatever happens.
    fn transcribe(&mut self) -> VoiceToCore {
        let empty = VoiceToCore::Transcript {
            text: String::new(),
            audio_ms: 0,
            stt_ms: 0,
        };
        let Some((raw, rate)) = self.capture.finish() else {
            return empty;
        };
        let Some(mut samples) = audio::resample(&raw, rate, STT_SAMPLE_RATE) else {
            return failed("could not convert the microphone audio", false);
        };
        drop(raw);
        let audio_ms = audio::duration_ms(samples.len(), STT_SAMPLE_RATE);
        let silent = VoiceToCore::Transcript {
            text: String::new(),
            audio_ms,
            stt_ms: 0,
        };
        if audio::gate(&samples) != Gate::Speech {
            return silent;
        }
        let Some(recognizer) = &self.recognizer else {
            return silent;
        };
        audio::normalize(&mut samples);
        let started = Instant::now();
        let heard = recognizer.transcribe(&samples);
        let stt_ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
        match heard {
            Ok(text) => {
                let text = audio::clean_transcript(&text);
                let text = if audio::is_hallucination(&text) {
                    String::new()
                } else {
                    text
                };
                VoiceToCore::Transcript {
                    text,
                    audio_ms,
                    stt_ms,
                }
            }
            Err(error) => failed(&format!("speech recognition failed: {error}"), false),
        }
    }
}

#[cfg(test)]
mod tests {
    use jarvis_protocol::{SpokenText, VoiceModelSpec};

    use super::*;

    fn configure() -> CoreToVoice {
        CoreToVoice::Configure {
            stt: SttSpec {
                dir: "x".into(),
                prefix: "small".into(),
            },
            voices: Vec::new(),
            threads: 4,
        }
    }

    fn speak() -> CoreToVoice {
        CoreToVoice::Speak {
            seq: 1,
            profile: VoiceId::Donna,
            text: SpokenText::try_from("Hi.".to_owned()).unwrap(),
        }
    }

    #[test]
    fn configure_must_come_first() {
        for message in [
            CoreToVoice::Listen { max_ms: 1000 },
            CoreToVoice::Silence {},
            speak(),
        ] {
            let mut phase = Phase::AwaitConfigure;
            assert!(phase.accept(message).is_err());
            assert_eq!(phase, Phase::AwaitConfigure);
        }
    }

    #[test]
    fn configure_is_accepted_once_and_commands_wait_for_ready() {
        let mut phase = Phase::AwaitConfigure;
        assert!(matches!(
            phase.accept(configure()),
            Ok(Step::Configure { threads: 4, .. })
        ));
        assert_eq!(phase, Phase::Loading);
        assert!(phase.accept(CoreToVoice::Silence {}).is_err());
        assert!(phase.accept(configure()).is_err());
        phase = Phase::Running;
        assert_eq!(
            phase.accept(CoreToVoice::Silence {}),
            Ok(Step::Command(CoreToVoice::Silence {}))
        );
        assert!(phase.accept(configure()).is_err());
    }

    fn abs(name: &str) -> String {
        std::env::temp_dir()
            .join(name)
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn relative_and_odd_paths_are_refused() {
        let stt = |dir: String, prefix: &str| SttSpec {
            dir,
            prefix: prefix.to_owned(),
        };
        assert!(validate(&stt(abs("w"), "small"), &[]).is_ok());
        assert!(validate(&stt("models/w".into(), "small"), &[]).is_err());
        assert!(validate(&stt(abs("w"), "../small"), &[]).is_err());
        assert!(validate(&stt(abs("w"), ""), &[]).is_err());
        let voice = |model| VoiceProfileSpec {
            profile: VoiceId::Donna,
            model,
        };
        let kokoro = |dir: String| VoiceModelSpec::Kokoro {
            dir,
            lang: "en-us".into(),
            speaker: 3,
        };
        assert!(validate(&stt(abs("w"), "s"), &[voice(kokoro(abs("k")))]).is_ok());
        assert!(validate(&stt(abs("w"), "s"), &[voice(kokoro("k".into()))]).is_err());
        let piper = VoiceModelSpec::Piper {
            dir: abs("p"),
            model: "..\\m.onnx".into(),
        };
        assert!(validate(&stt(abs("w"), "s"), &[voice(piper)]).is_err());
        let twice = [voice(kokoro(abs("k"))), voice(kokoro(abs("k")))];
        assert!(validate(&stt(abs("w"), "s"), &twice).is_err());
    }
}
