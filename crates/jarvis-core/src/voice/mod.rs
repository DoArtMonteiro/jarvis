//! Push-to-talk voice (ADR 0025).
//!
//! A person holds a button; the Core asks the voice helper to open the
//! microphone, and on release to transcribe what it heard. The transcript is
//! sent to the local model exactly as a typed message would be, and the reply
//! is spoken sentence by sentence while it is still being written. The
//! helper keeps the audio in its memory only; what reaches the Core is text.
//!
//! The helper starts on first use and stops after it has been idle for a
//! while, so its models are not resident when nobody talks. While a
//! configured game runs it is stopped outright and push-to-talk is refused
//! (ADR 0016). Nothing here can run a tool: a transcript becomes a chat
//! message, which reaches only the model (ADR 0021).

mod helper;
pub mod speech;

use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use jarvis_protocol::{
    ChatLanguage, ChatText, ConversationId, CoreToVoice, MessageId, SpokenText, SttSpec, VoiceId,
    VoiceModelSpec, VoiceProfileSpec, VoiceState, VoiceToCore, VoiceTurn, VoiceTurnStats,
    VoiceView,
};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::config::{SpeechEngine, SpeechModel, VoiceConfig};
use crate::governor::Status as GovernorStatus;
use crate::inference::{Inference, InferenceError};
use helper::{Helper, HelperError};
use speech::SentenceSplitter;

/// How long the helper has for an operation other than loading.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// Transcribing 30 s of speech on the CPU takes a few seconds.
const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(60);
/// A spoken reply is given up on after this long.
const SPEAK_LIMIT: Duration = Duration::from_secs(600);

#[derive(Debug, thiserror::Error)]
pub enum VoiceError {
    #[error("voice is paused while a game runs")]
    Paused,
    #[error("the microphone is not open")]
    NotListening,
    #[error("{0}")]
    Unavailable(String),
    #[error(transparent)]
    Chat(#[from] InferenceError),
}

#[derive(Debug)]
struct Inner {
    state: VoiceState,
    muted: bool,
    game: bool,
    input: Option<String>,
    output: Option<String>,
    load_ms: Option<u64>,
    last_error: Option<String>,
    last_turn: Option<VoiceTurnStats>,
    last_used: Instant,
    /// Cancels the reply being spoken.
    speech: Option<CancellationToken>,
    /// Counts spoken replies, so a finished one does not clear a newer one.
    speech_generation: u64,
    seq: u32,
    helper_pid: Option<u32>,
}

/// A file's size and modification time, to notice a change after its pin
/// was checked.
type Stamp = (u64, Option<SystemTime>);

/// The voice broker. One per Core.
pub struct Voice {
    config: VoiceConfig,
    inference: Option<Arc<Inference>>,
    inner: Mutex<Inner>,
    /// The running helper; the async lock serialises starting and stopping.
    helper: tokio::sync::Mutex<Option<Arc<Helper>>>,
    /// Model pins already checked, keyed by directory, with the files'
    /// sizes and modification times at the time of the check.
    verified: Mutex<HashMap<PathBuf, Vec<Stamp>>>,
}

impl std::fmt::Debug for Voice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Voice").finish_non_exhaustive()
    }
}

impl Voice {
    pub fn new(config: VoiceConfig, inference: Option<Arc<Inference>>) -> Arc<Self> {
        let muted = config.muted;
        Arc::new(Self {
            config,
            inference,
            inner: Mutex::new(Inner {
                state: VoiceState::Off,
                muted,
                game: false,
                input: None,
                output: None,
                load_ms: None,
                last_error: None,
                last_turn: None,
                last_used: Instant::now(),
                speech: None,
                speech_generation: 0,
                seq: 0,
                helper_pid: None,
            }),
            helper: tokio::sync::Mutex::new(None),
            verified: Mutex::new(HashMap::new()),
        })
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether `pid` is the helper: its connections to the RPC interface
    /// are refused, like the worker's and the model server's.
    pub fn is_helper_process(&self, pid: u32) -> bool {
        self.inner().helper_pid == Some(pid)
    }

    pub fn status(&self) -> VoiceView {
        let inner = self.inner();
        VoiceView {
            state: inner.state,
            muted: inner.muted,
            input: inner.input.clone(),
            output: inner.output.clone(),
            load_ms: inner.load_ms,
            last_error: inner.last_error.clone(),
            last_turn: inner.last_turn.clone(),
        }
    }

    fn set_state(&self, state: VoiceState) {
        self.inner().state = state;
    }

    fn fail(&self, error: &str) -> VoiceError {
        let mut inner = self.inner();
        inner.state = VoiceState::Failed;
        inner.last_error = Some(error.to_owned());
        VoiceError::Unavailable(error.to_owned())
    }

    /// Push-to-talk pressed.
    pub async fn listen(self: &Arc<Self>) -> Result<VoiceView, VoiceError> {
        if self.inner().game {
            return Err(VoiceError::Paused);
        }
        self.silence().await;
        let helper = self.ensure_helper().await?;
        let max_ms = u32::try_from(self.config.max_listen.as_millis()).unwrap_or(u32::MAX);
        match helper
            .request(&CoreToVoice::Listen { max_ms }, REPLY_TIMEOUT, |m| {
                matches!(m, VoiceToCore::Listening {})
            })
            .await
        {
            Ok(_) => {
                let mut inner = self.inner();
                inner.state = VoiceState::Listening;
                inner.last_error = None;
                inner.last_used = Instant::now();
            }
            Err(error) => return Err(self.helper_failed(&helper, error).await),
        }
        Ok(self.status())
    }

    /// Push-to-talk released: transcribe and send.
    pub async fn submit(
        self: &Arc<Self>,
        conversation: Option<ConversationId>,
        setting: ChatLanguage,
    ) -> Result<VoiceTurn, VoiceError> {
        if self.inner().state != VoiceState::Listening {
            return Err(VoiceError::NotListening);
        }
        let released = Instant::now();
        let helper = self
            .current_helper()
            .await
            .ok_or(VoiceError::NotListening)?;
        self.set_state(VoiceState::Transcribing);
        let reply = helper
            .request(&CoreToVoice::Transcribe {}, TRANSCRIBE_TIMEOUT, |m| {
                matches!(m, VoiceToCore::Transcript { .. })
            })
            .await;
        let (text, audio_ms, stt_ms) = match reply {
            Ok(VoiceToCore::Transcript {
                text,
                audio_ms,
                stt_ms,
            }) => (text, audio_ms, stt_ms),
            Ok(_) => return Err(VoiceError::Unavailable("unexpected reply".into())),
            Err(error) => return Err(self.helper_failed(&helper, error).await),
        };
        let text = text.trim().to_owned();
        let heard = speech::classify(&text);
        {
            let mut inner = self.inner();
            inner.last_used = Instant::now();
            inner.state = VoiceState::Ready;
            inner.last_turn = Some(VoiceTurnStats {
                audio_ms,
                stt_ms,
                heard,
                first_audio_ms: None,
                profile: None,
            });
        }
        let Ok(message) = ChatText::try_from(clip(&text, ChatText::MAX_CHARS)) else {
            // Nothing was heard, or nothing that can be sent.
            return Ok(VoiceTurn {
                transcript: text,
                heard,
                turn: None,
            });
        };
        let inference = self
            .inference
            .as_ref()
            .ok_or_else(|| VoiceError::Unavailable("the local model is not configured".into()))?;
        let language = speech::reply_language(setting, &text, heard);
        let turn = inference.send(conversation, message, language).await?;
        if !self.inner().muted {
            self.speak_reply(helper, turn.turn_id, language, released);
        }
        Ok(VoiceTurn {
            transcript: text,
            heard,
            turn: Some(turn),
        })
    }

    /// Close the microphone without sending, and stop speaking.
    pub async fn stop(&self) -> VoiceView {
        self.silence().await;
        if let Some(helper) = self.current_helper().await
            && self.inner().state == VoiceState::Listening
        {
            let _ = helper
                .request(&CoreToVoice::Discard {}, REPLY_TIMEOUT, |m| {
                    matches!(m, VoiceToCore::Discarded {})
                })
                .await;
            self.set_state(VoiceState::Ready);
        }
        self.status()
    }

    pub async fn set_muted(&self, muted: bool) -> VoiceView {
        self.inner().muted = muted;
        if muted {
            self.silence().await;
        }
        self.status()
    }

    /// Stop the reply being spoken, if any.
    async fn silence(&self) {
        let token = self.inner().speech.take();
        if let Some(token) = token {
            token.cancel();
            if let Some(helper) = self.current_helper().await {
                let _ = helper
                    .request(&CoreToVoice::Silence {}, REPLY_TIMEOUT, |m| {
                        matches!(m, VoiceToCore::Silenced {})
                    })
                    .await;
            }
            let mut inner = self.inner();
            if inner.state == VoiceState::Speaking {
                inner.state = VoiceState::Ready;
            }
        }
    }

    /// Speak the reply of `turn` as the model writes it.
    fn speak_reply(
        self: &Arc<Self>,
        helper: Arc<Helper>,
        turn: MessageId,
        language: ChatLanguage,
        released: Instant,
    ) {
        let token = CancellationToken::new();
        let generation = {
            let mut inner = self.inner();
            if let Some(old) = inner.speech.replace(token.clone()) {
                old.cancel();
            }
            inner.speech_generation += 1;
            inner.state = VoiceState::Speaking;
            inner.speech_generation
        };
        let voice = Arc::clone(self);
        tokio::spawn(async move {
            let outcome = tokio::select! {
                () = token.cancelled() => Ok(()),
                result = tokio::time::timeout(
                    SPEAK_LIMIT,
                    voice.follow_and_speak(&helper, turn, language, released),
                ) => result.unwrap_or(Ok(())),
            };
            if let Err(error) = outcome {
                tracing::warn!(%error, "a spoken reply stopped early");
            }
            let mut inner = voice.inner();
            if inner.speech_generation == generation && inner.speech.is_some() {
                inner.speech = None;
                if inner.state == VoiceState::Speaking {
                    inner.state = VoiceState::Ready;
                }
                inner.last_used = Instant::now();
            }
        });
    }

    async fn follow_and_speak(
        &self,
        helper: &Helper,
        turn: MessageId,
        language: ChatLanguage,
        released: Instant,
    ) -> Result<(), VoiceError> {
        let Some(inference) = self.inference.as_ref() else {
            return Ok(());
        };
        let mut progress = helper.progress();
        let mut splitter = SentenceSplitter::default();
        let mut profile: Option<VoiceId> = None;
        let mut cursor = 0;
        let mut last_seq = None;
        let mut first_seq = None;
        loop {
            let delta = inference.poll(turn, cursor, Duration::from_secs(2)).await?;
            cursor = delta.next_cursor;
            let done = delta.status.is_final();
            let mut sentences = splitter.push(&delta.text);
            if done {
                sentences.extend(splitter.finish());
            }
            for sentence in sentences {
                let Ok(text) = SpokenText::try_from(clip(&sentence, SpokenText::MAX_CHARS)) else {
                    continue;
                };
                let chosen =
                    *profile.get_or_insert_with(|| speech::profile_for(language, &sentence));
                let seq = {
                    let mut inner = self.inner();
                    inner.seq += 1;
                    if let Some(stats) = inner.last_turn.as_mut() {
                        stats.profile = Some(chosen);
                    }
                    inner.seq
                };
                first_seq.get_or_insert(seq);
                helper
                    .send(&CoreToVoice::Speak {
                        seq,
                        profile: chosen,
                        text,
                    })
                    .await
                    .map_err(|e| VoiceError::Unavailable(e.to_string()))?;
                last_seq = Some(seq);
            }
            if done {
                break;
            }
        }
        let Some(last) = last_seq else {
            return Ok(());
        };
        // Wait for playback to finish, noting when it began.
        loop {
            let current = *progress.borrow_and_update();
            // The first sample of this reply: its first text, or a later one
            // if the earlier change was not seen.
            if let (Some((seq, at)), Some(first)) = (current.speaking, first_seq)
                && seq >= first
            {
                let ms = u32::try_from(at.saturating_duration_since(released).as_millis())
                    .unwrap_or(u32::MAX);
                let mut inner = self.inner();
                if let Some(stats) = inner.last_turn.as_mut()
                    && stats.first_audio_ms.is_none()
                {
                    stats.first_audio_ms = Some(ms);
                }
            }
            if current.spoken >= last || current.gone {
                return Ok(());
            }
            if progress.changed().await.is_err() {
                return Ok(());
            }
        }
    }

    async fn current_helper(&self) -> Option<Arc<Helper>> {
        let guard = self.helper.lock().await;
        guard.as_ref().filter(|h| h.is_alive()).cloned()
    }

    /// The running helper, started (and its models checked) if needed.
    async fn ensure_helper(&self) -> Result<Arc<Helper>, VoiceError> {
        let mut guard = self.helper.lock().await;
        if let Some(helper) = guard.as_ref().filter(|h| h.is_alive()) {
            return Ok(Arc::clone(helper));
        }
        *guard = None;
        self.set_state(VoiceState::Loading);
        if let Err(error) = self.verify_models().await {
            return Err(self.fail(&error));
        }
        let config = &self.config;
        let stt = SttSpec {
            dir: config.stt.dir.to_string_lossy().into_owned(),
            prefix: config.stt.file.clone().unwrap_or_default(),
        };
        let voices = vec![
            VoiceProfileSpec {
                profile: VoiceId::Donna,
                model: model_spec(&config.donna),
            },
            VoiceProfileSpec {
                profile: VoiceId::Sofia,
                model: model_spec(&config.sofia),
            },
        ];
        let helper = match Helper::spawn(&config.helper, stt, voices, config.threads).await {
            Ok(helper) => Arc::new(helper),
            Err(error) => return Err(self.fail(&error.to_string())),
        };
        self.inner().helper_pid = Some(helper.pid());
        match helper.wait_ready(config.load_timeout).await {
            Ok(ready) => {
                let mut inner = self.inner();
                inner.state = VoiceState::Ready;
                inner.input = ready.input;
                inner.output = ready.output;
                inner.load_ms = Some(ready.load_ms);
                inner.last_error = None;
                inner.last_used = Instant::now();
                tracing::info!(load_ms = ready.load_ms, "voice helper ready");
            }
            Err(error) => {
                let detail = format!("{error} ({})", helper.recent_log());
                helper.stop();
                self.inner().helper_pid = None;
                return Err(self.fail(&detail));
            }
        }
        *guard = Some(Arc::clone(&helper));
        Ok(helper)
    }

    async fn helper_failed(&self, helper: &Helper, error: HelperError) -> VoiceError {
        match error {
            // The helper is fine; the operation is not (no microphone, say).
            HelperError::Failed(message) if helper.is_alive() => {
                let mut inner = self.inner();
                inner.state = VoiceState::Ready;
                inner.last_error = Some(message.clone());
                VoiceError::Unavailable(message)
            }
            other => {
                let message = other.to_string();
                self.stop_helper(VoiceState::Failed).await;
                self.fail(&message)
            }
        }
    }

    async fn stop_helper(&self, state: VoiceState) {
        let helper = self.helper.lock().await.take();
        if let Some(token) = self.inner().speech.take() {
            token.cancel();
        }
        if let Some(helper) = helper {
            helper.stop();
        }
        let mut inner = self.inner();
        inner.helper_pid = None;
        inner.state = state;
    }

    /// Check every model's files against its pin before the helper loads
    /// them. A directory already checked is not read again unless one of
    /// its files changed size or modification time.
    async fn verify_models(&self) -> Result<(), String> {
        for model in [&self.config.stt, &self.config.donna, &self.config.sofia] {
            let stamp = stamps(model);
            if self
                .verified
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&model.dir)
                == Some(&stamp)
            {
                continue;
            }
            let pinned = model.clone();
            let digest = tokio::task::spawn_blocking(move || pin_digest(&pinned))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| {
                    format!(
                        "cannot read the voice model in {}: {e}",
                        model.dir.display()
                    )
                })?;
            if digest != model.sha256 {
                return Err(format!(
                    "the voice model in {} does not match its sha256 in the configuration",
                    model.dir.display()
                ));
            }
            self.verified
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(model.dir.clone(), stamp);
        }
        Ok(())
    }

    /// Follow the gaming governor: stop the helper while a game runs and
    /// refuse push-to-talk until it has gone.
    pub async fn follow_governor(
        self: Arc<Self>,
        mut governor: watch::Receiver<GovernorStatus>,
        stop: CancellationToken,
    ) {
        loop {
            let status = governor.borrow_and_update().clone();
            if let Some(game) = crate::inference::game_running(&status) {
                let was = std::mem::replace(&mut self.inner().game, game);
                if game && !was {
                    tracing::info!("a game is running: voice stopped");
                    self.stop_helper(VoiceState::PausedForGame).await;
                } else if !game && was {
                    self.set_state(VoiceState::Off);
                }
            }
            tokio::select! {
                () = stop.cancelled() => return,
                changed = governor.changed() => if changed.is_err() { return },
            }
        }
    }

    /// Stop the helper once it has not been used for `idle_unload`.
    pub async fn unload_when_idle(self: Arc<Self>, stop: CancellationToken) {
        let tick =
            (self.config.idle_unload / 10).clamp(Duration::from_secs(1), Duration::from_secs(30));
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(tick) => {}
            }
            let idle = {
                let inner = self.inner();
                inner.state == VoiceState::Ready
                    && inner.last_used.elapsed() >= self.config.idle_unload
            };
            if idle {
                tracing::info!("voice idle: helper stopped and its models freed");
                self.stop_helper(VoiceState::Off).await;
            } else if self.current_helper().await.is_none()
                && matches!(self.inner().state, VoiceState::Ready | VoiceState::Speaking)
            {
                // The helper exited on its own.
                self.stop_helper(VoiceState::Off).await;
            }
        }
    }

    pub async fn shutdown(&self) {
        self.stop_helper(VoiceState::Off).await;
    }
}

fn clip(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn model_spec(model: &SpeechModel) -> VoiceModelSpec {
    let dir = model.dir.to_string_lossy().into_owned();
    let lang = model.lang.clone().unwrap_or_default();
    match model.engine {
        SpeechEngine::Kokoro => VoiceModelSpec::Kokoro {
            dir,
            lang,
            speaker: model.speaker,
        },
        SpeechEngine::Supertonic => VoiceModelSpec::Supertonic {
            dir,
            lang,
            speaker: model.speaker,
        },
        // Whisper is never a voice; the configuration refuses it.
        SpeechEngine::Piper | SpeechEngine::Whisper => VoiceModelSpec::Piper {
            dir,
            model: model.file.clone().unwrap_or_default(),
        },
    }
}

fn stamps(model: &SpeechModel) -> Vec<Stamp> {
    model
        .files()
        .iter()
        .map(|name| {
            std::fs::metadata(model.dir.join(name))
                .map(|m| (m.len(), m.modified().ok()))
                .unwrap_or((0, None))
        })
        .collect()
}

/// The SHA-256 of `"<sha256 of file>  <name>\n"` for every file of the
/// model, in order: what `sha256sum <files> | sha256sum` prints when run in
/// the model's directory.
pub fn pin_digest(model: &SpeechModel) -> std::io::Result<String> {
    let mut outer = Sha256::new();
    for name in model.files() {
        let mut file = std::fs::File::open(model.dir.join(&name))?;
        let mut inner = Sha256::new();
        let mut buffer = vec![0; 1 << 20];
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            inner.update(&buffer[..read]);
        }
        outer.update(format!("{}  {name}\n", hex(&inner.finalize())).as_bytes());
    }
    Ok(hex(&outer.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
