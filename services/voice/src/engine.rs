//! Speech recognition and synthesis on the CPU through sherpa-onnx.
//!
//! Every model is named by an absolute directory in the helper's
//! configuration; nothing is downloaded. Text only ever reaches the native
//! library as a `CString`, never through a command line.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use sherpa_onnx::{
    GenerationConfig, OfflineRecognizer, OfflineRecognizerConfig, OfflineTts, OfflineTtsConfig,
    OfflineTtsKokoroModelConfig, OfflineTtsModelConfig, OfflineTtsSupertonicModelConfig,
    OfflineTtsVitsModelConfig, OfflineWhisperModelConfig,
};

/// The sample rate Whisper expects.
pub const STT_SAMPLE_RATE: u32 = 16_000;

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("model file missing: {0}")]
    Missing(String),
    #[error("the speech library refused the model")]
    Load,
    #[error("the speech library produced no result")]
    Failed,
    #[error("text contains a NUL character")]
    Nul,
}

/// Which synthesis model a voice uses, and how.
#[derive(Clone, Debug, PartialEq)]
pub enum VoiceModel {
    /// Kokoro v1.0 (multi-language archive). `lang` is Kokoro's own code.
    Kokoro {
        dir: PathBuf,
        lang: String,
        speaker: i32,
    },
    /// A Piper (VITS) voice exported for sherpa-onnx. `model` is the file name
    /// of the `.onnx` inside `dir`.
    Piper { dir: PathBuf, model: String },
    /// Supertonic 3. `lang` is one of its language codes, `speaker` a style.
    Supertonic {
        dir: PathBuf,
        lang: String,
        speaker: i32,
    },
}

fn file(dir: &Path, name: &str) -> Result<String, EngineError> {
    let path = dir.join(name);
    if !path.is_file() {
        return Err(EngineError::Missing(name.to_owned()));
    }
    Ok(path.to_string_lossy().into_owned())
}

fn folder(dir: &Path, name: &str) -> Result<String, EngineError> {
    let path = dir.join(name);
    if !path.is_dir() {
        return Err(EngineError::Missing(name.to_owned()));
    }
    Ok(path.to_string_lossy().into_owned())
}

/// A loaded voice.
pub struct Voice {
    tts: OfflineTts,
    speaker: i32,
    lang: Option<String>,
}

impl std::fmt::Debug for Voice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Voice")
            .field("speaker", &self.speaker)
            .finish_non_exhaustive()
    }
}

impl Voice {
    pub fn load(model: &VoiceModel, threads: i32) -> Result<Self, EngineError> {
        let mut config = OfflineTtsModelConfig {
            num_threads: threads,
            ..Default::default()
        };
        let (speaker, lang) = match model {
            VoiceModel::Kokoro { dir, lang, speaker } => {
                // British English reads the British lexicon; words missing
                // from it fall back to espeak-ng, whose plain "en" voice is
                // British (sherpa-onnx refuses "en-gb" itself).
                let (lexicon, espeak) = if lang.starts_with("en-gb") {
                    ("lexicon-gb-en.txt", "en".to_owned())
                } else {
                    ("lexicon-us-en.txt", lang.clone())
                };
                config.kokoro = OfflineTtsKokoroModelConfig {
                    // The file the Core pins: model.onnx, never a sibling.
                    model: Some(file(dir, "model.onnx")?),
                    voices: Some(file(dir, "voices.bin")?),
                    tokens: Some(file(dir, "tokens.txt")?),
                    data_dir: Some(folder(dir, "espeak-ng-data")?),
                    lexicon: Some(file(dir, lexicon)?),
                    lang: Some(espeak),
                    length_scale: 1.0,
                    ..Default::default()
                };
                (*speaker, None)
            }
            VoiceModel::Piper { dir, model } => {
                config.vits = OfflineTtsVitsModelConfig {
                    model: Some(file(dir, model)?),
                    tokens: Some(file(dir, "tokens.txt")?),
                    data_dir: Some(folder(dir, "espeak-ng-data")?),
                    noise_scale: 0.667,
                    noise_scale_w: 0.8,
                    length_scale: 1.0,
                    ..Default::default()
                };
                (0, None)
            }
            VoiceModel::Supertonic { dir, lang, speaker } => {
                config.supertonic = OfflineTtsSupertonicModelConfig {
                    duration_predictor: Some(file(dir, "duration_predictor.int8.onnx")?),
                    text_encoder: Some(file(dir, "text_encoder.int8.onnx")?),
                    vector_estimator: Some(file(dir, "vector_estimator.int8.onnx")?),
                    vocoder: Some(file(dir, "vocoder.int8.onnx")?),
                    tts_json: Some(file(dir, "tts.json")?),
                    unicode_indexer: Some(file(dir, "unicode_indexer.bin")?),
                    voice_style: Some(file(dir, "voice.bin")?),
                };
                (*speaker, Some(lang.clone()))
            }
        };
        let tts = OfflineTts::create(&OfflineTtsConfig {
            model: config,
            max_num_sentences: 1,
            silence_scale: 0.2,
            ..Default::default()
        })
        .ok_or(EngineError::Load)?;
        Ok(Self { tts, speaker, lang })
    }

    pub fn sample_rate(&self) -> u32 {
        u32::try_from(self.tts.sample_rate()).unwrap_or(0)
    }

    /// Synthesises `text`. Returns `None` if `stop` was raised meanwhile.
    pub fn speak(
        &self,
        text: &str,
        stop: &Arc<AtomicBool>,
    ) -> Result<Option<Vec<f32>>, EngineError> {
        if text.contains('\0') {
            return Err(EngineError::Nul);
        }
        let mut generation = GenerationConfig {
            sid: self.speaker,
            speed: 1.0,
            num_steps: 8,
            silence_scale: 0.2,
            ..Default::default()
        };
        if let Some(lang) = &self.lang {
            generation.extra = Some(HashMap::from([(
                "lang".to_owned(),
                serde_json::Value::from(lang.clone()),
            )]));
        }
        let flag = Arc::clone(stop);
        let audio = self
            .tts
            .generate_with_config(
                text,
                &generation,
                Some(move |_: &[f32], _: f32| !flag.load(Ordering::Relaxed)),
            )
            .ok_or(EngineError::Failed)?;
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        Ok(Some(audio.samples().to_vec()))
    }
}

/// A loaded Whisper model.
pub struct Recognizer {
    inner: OfflineRecognizer,
}

impl std::fmt::Debug for Recognizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recognizer").finish_non_exhaustive()
    }
}

impl Recognizer {
    /// `prefix` is the file name prefix in the sherpa-onnx archive, such as
    /// `small` or `turbo`.
    pub fn load(dir: &Path, prefix: &str, threads: i32) -> Result<Self, EngineError> {
        let int8 = |part: &str| file(dir, &format!("{prefix}-{part}.int8.onnx"));
        let mut config = OfflineRecognizerConfig::default();
        config.model_config.whisper = OfflineWhisperModelConfig {
            encoder: Some(int8("encoder")?),
            decoder: Some(int8("decoder")?),
            // Empty: Whisper detects the language itself.
            language: None,
            task: Some("transcribe".to_owned()),
            tail_paddings: -1,
            ..Default::default()
        };
        config.model_config.tokens = Some(file(dir, &format!("{prefix}-tokens.txt"))?);
        config.model_config.num_threads = threads;
        let inner = OfflineRecognizer::create(&config).ok_or(EngineError::Load)?;
        Ok(Self { inner })
    }

    /// Transcribes mono samples at [`STT_SAMPLE_RATE`].
    pub fn transcribe(&self, samples: &[f32]) -> Result<String, EngineError> {
        let stream = self.inner.create_stream();
        stream.accept_waveform(STT_SAMPLE_RATE as i32, samples);
        self.inner.decode(&stream);
        let result = stream.get_result().ok_or(EngineError::Failed)?;
        Ok(result.text.trim().to_owned())
    }
}

impl TryFrom<&jarvis_protocol::VoiceModelSpec> for VoiceModel {
    type Error = EngineError;

    /// Maps the Core's configuration to a loadable model. Directory
    /// checks happen in `Voice::load`.
    fn try_from(spec: &jarvis_protocol::VoiceModelSpec) -> Result<Self, EngineError> {
        use jarvis_protocol::VoiceModelSpec as Spec;
        let speaker = |s: &u32| i32::try_from(*s).map_err(|_| EngineError::Load);
        Ok(match spec {
            Spec::Kokoro {
                dir,
                lang,
                speaker: s,
            } => Self::Kokoro {
                dir: dir.into(),
                lang: lang.clone(),
                speaker: speaker(s)?,
            },
            Spec::Piper { dir, model } => Self::Piper {
                dir: dir.into(),
                model: model.clone(),
            },
            Spec::Supertonic {
                dir,
                lang,
                speaker: s,
            } => Self::Supertonic {
                dir: dir.into(),
                lang: lang.clone(),
                speaker: speaker(s)?,
            },
        })
    }
}
