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

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use jarvis_protocol::{
    ChatLanguage, ChatText, ConversationId, CoreToVoice, MessageId, MessageStatus, PressId,
    SpokenText, SttSpec, VoiceId, VoiceModelSpec, VoiceProfileSpec, VoiceState, VoiceToCore,
    VoiceTurn, VoiceTurnStats, VoiceView,
};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::config::{SpeechEngine, SpeechModel, VoiceConfig};
use crate::governor::Status as GovernorStatus;
use crate::inference::{Inference, InferenceError};
use helper::{Helper, HelperError};
use speech::SentenceSplitter;

/// How long the helper has for an operation other than loading. Above the
/// helper's own waits (silencing a synthesis, opening a device: 10 s each).
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// Transcribing 30 s of speech on the CPU takes a few seconds.
const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(60);
/// A spoken reply is given up on after this long.
const SPEAK_LIMIT: Duration = Duration::from_secs(600);
/// Playback that makes no progress for this long has stopped (a device that
/// went away, a helper that hangs).
const PLAYBACK_STALL: Duration = Duration::from_secs(45);
/// How many ended presses are remembered, for a release that overtook its
/// press. It only has to outlast requests sent a moment apart.
const RELEASED_PRESSES: usize = 32;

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
    /// The reply being spoken, and what cancels it.
    speech: Option<(MessageId, CancellationToken)>,
    /// Counts spoken replies, so a finished one does not clear a newer one.
    speech_generation: u64,
    seq: u32,
    helper_pid: Option<u32>,
    /// A helper still loading its models, so the governor can stop it
    /// without waiting for the start to finish.
    starting: Option<Arc<Helper>>,
    /// Counts microphone openings, so a late close does not end a newer one.
    listen_epoch: u64,
    /// The press that opened the microphone last: only its release sends.
    capture: Option<PressId>,
    /// Counts stops that name no press, so one that arrives before the
    /// microphone is opened keeps it closed.
    stops: u64,
    /// The presses most recently ended. Their release may overtake them.
    released: VecDeque<PressId>,
}

impl Inner {
    /// Every state change goes through here: while a game runs nothing else
    /// is reported, whatever an operation already under way found out.
    fn set(&mut self, state: VoiceState) {
        self.state = if self.game {
            VoiceState::PausedForGame
        } else {
            state
        };
    }

    /// The talk control was let go: `press`, or whichever was held.
    fn release(&mut self, press: Option<PressId>) {
        let Some(press) = press else {
            self.stops += 1;
            return;
        };
        // A release and a submit may both name the same press.
        if self.released.contains(&press) {
            return;
        }
        if self.released.len() == RELEASED_PRESSES {
            self.released.pop_front();
        }
        self.released.push_back(press);
    }

    /// Whether `press` was ended, by name or by a stop made after `stops`.
    fn ended(&self, press: PressId, stops: u64) -> bool {
        self.stops != stops || self.released.contains(&press)
    }
}

/// A file's size and modification time, to notice a change after its pin
/// was checked.
type Stamp = (u64, Option<SystemTime>);

/// The voice broker. One per Core.
pub struct Voice {
    config: VoiceConfig,
    inference: Option<Arc<Inference>>,
    inner: Mutex<Inner>,
    /// Serialises the push-to-talk operations (listen, submit, stop, mute)
    /// and the idle unload, so none of them acts on a state another changed
    /// while it waited for the helper.
    talk: tokio::sync::Mutex<()>,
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
                starting: None,
                listen_epoch: 0,
                capture: None,
                stops: 0,
                released: VecDeque::new(),
            }),
            talk: tokio::sync::Mutex::new(()),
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
        self.inner().set(state);
    }

    fn fail(&self, error: &str) -> VoiceError {
        let mut inner = self.inner();
        inner.set(VoiceState::Failed);
        inner.last_error = Some(error.to_owned());
        VoiceError::Unavailable(error.to_owned())
    }

    /// Push-to-talk pressed.
    pub async fn listen(self: &Arc<Self>, press: PressId) -> Result<VoiceView, VoiceError> {
        // Read before waiting: a stop from here on, while the models load say,
        // cancels this press, and so does its release at any time.
        let (stops, released) = {
            let inner = self.inner();
            (inner.stops, inner.released.contains(&press))
        };
        if released {
            return Ok(self.status());
        }
        let _talk = self.talk.lock().await;
        if self.inner().game {
            return Err(VoiceError::Paused);
        }
        self.silence().await;
        // A press that was never let go still holds the microphone. Close it
        // first, so that skipping this one cannot report it closed while open.
        if self.inner().state == VoiceState::Listening {
            self.close_microphone().await?;
            self.set_state(VoiceState::Ready);
        }
        let helper = self.ensure_helper().await?;
        let max_ms = u32::try_from(self.config.max_listen.as_millis()).unwrap_or(u32::MAX);
        let epoch = {
            let mut inner = self.inner();
            if inner.game {
                return Err(VoiceError::Paused);
            }
            (!inner.ended(press, stops)).then(|| {
                // From here the microphone may be open.
                inner.set(VoiceState::Listening);
                inner.last_error = None;
                inner.last_used = Instant::now();
                inner.capture = Some(press);
                inner.listen_epoch += 1;
                inner.listen_epoch
            })
        };
        let Some(epoch) = epoch else {
            return Ok(self.status());
        };
        self.close_after_limit(epoch);
        // The channel may be busy for as long as the helper takes to fall
        // silent, so whether the press has ended is asked again once it is free.
        let asked = helper
            .request_unless(
                &CoreToVoice::Listen { max_ms },
                REPLY_TIMEOUT,
                |m| matches!(m, VoiceToCore::Listening {}),
                || self.inner().ended(press, stops),
            )
            .await;
        match asked {
            Ok(Some(_)) => {}
            Ok(None) => {
                let mut inner = self.inner();
                // A game that started meanwhile has its own state.
                if inner.state == VoiceState::Listening {
                    inner.set(VoiceState::Ready);
                }
            }
            Err(error) => return Err(self.helper_failed(&helper, error).await),
        }
        Ok(self.status())
    }

    /// Nothing else closes a microphone whose client went away while it was
    /// held: close it once the longest capture has passed.
    fn close_after_limit(self: &Arc<Self>, epoch: u64) {
        let voice = Arc::clone(self);
        let limit = self.config.max_listen + Duration::from_secs(2);
        tokio::spawn(async move {
            tokio::time::sleep(limit).await;
            let _talk = voice.talk.lock().await;
            let open = {
                let inner = voice.inner();
                inner.state == VoiceState::Listening && inner.listen_epoch == epoch
            };
            if !open {
                return;
            }
            if voice.close_microphone().await.is_err() {
                return;
            }
            let mut inner = voice.inner();
            inner.set(VoiceState::Ready);
            inner.last_error = Some(format!(
                "push-to-talk was held for more than {} s; nothing was sent",
                voice.config.max_listen.as_secs()
            ));
            tracing::info!("microphone closed at the capture limit");
        });
    }

    /// Push-to-talk released: transcribe and send.
    pub async fn submit(
        self: &Arc<Self>,
        conversation: Option<ConversationId>,
        setting: ChatLanguage,
        press: PressId,
    ) -> Result<VoiceTurn, VoiceError> {
        self.inner().release(Some(press));
        let _talk = self.talk.lock().await;
        let (open, its_own) = {
            let inner = self.inner();
            (
                inner.state == VoiceState::Listening,
                inner.capture == Some(press),
            )
        };
        if !open {
            return Err(VoiceError::NotListening);
        }
        if !its_own {
            // Another press opened it: its audio is not this release's to send.
            self.close_microphone().await?;
            self.set_state(VoiceState::Ready);
            return Err(VoiceError::NotListening);
        }
        let released = Instant::now();
        let Some(helper) = self.current_helper().await else {
            // Not heard from any more, though perhaps still running.
            self.stop_helper(VoiceState::Off).await;
            let mut inner = self.inner();
            inner.last_error = Some("the voice helper stopped while listening".into());
            return Err(VoiceError::NotListening);
        };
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
            inner.set(VoiceState::Ready);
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

    /// Close the microphone without sending, and stop speaking. `press` is
    /// the one that was let go, if the client is ending one.
    pub async fn stop(&self, press: Option<PressId>) -> VoiceView {
        self.inner().release(press);
        let _talk = self.talk.lock().await;
        self.silence().await;
        if self.inner().state == VoiceState::Listening && self.close_microphone().await.is_ok() {
            self.set_state(VoiceState::Ready);
        }
        self.status()
    }

    /// Close the microphone. A helper that does not confirm it did is
    /// stopped: only then is it certain that nothing is listening.
    async fn close_microphone(&self) -> Result<(), VoiceError> {
        // Not `current_helper`: one the Core can no longer hear may still run.
        let Some(helper) = self.helper.lock().await.clone() else {
            return Ok(());
        };
        let discarded = helper
            .request(&CoreToVoice::Discard {}, REPLY_TIMEOUT, |m| {
                matches!(m, VoiceToCore::Discarded {})
            })
            .await;
        let Err(error) = discarded else {
            return Ok(());
        };
        tracing::warn!(%error, "the microphone was not confirmed closed: voice helper stopped");
        self.stop_helper(VoiceState::Failed).await;
        Err(self.fail(&format!("the voice helper was stopped: {error}")))
    }

    pub async fn set_muted(&self, muted: bool) -> VoiceView {
        let _talk = self.talk.lock().await;
        self.inner().muted = muted;
        if muted {
            self.silence().await;
        }
        self.status()
    }

    /// Stop the reply being spoken, if any.
    async fn silence(&self) {
        let speech = self.inner().speech.take();
        if let Some((_, token)) = speech {
            token.cancel();
            self.hush().await;
        }
    }

    /// Stop speaking the reply of `turn`, if that is the one being spoken. A
    /// reply already written may still be playing. Returns at once: stopping
    /// the model must not wait for the helper.
    pub fn cancel_speech(self: &Arc<Self>, turn: MessageId) {
        {
            let mut inner = self.inner();
            let Some((_, token)) = inner.speech.take_if(|(spoken, _)| *spoken == turn) else {
                return;
            };
            token.cancel();
        }
        let voice = Arc::clone(self);
        tokio::spawn(async move { voice.hush().await });
    }

    /// Tell the helper to fall silent, after speech has been cancelled.
    async fn hush(&self) {
        if let Some(helper) = self.current_helper().await {
            let _ = helper
                .request(&CoreToVoice::Silence {}, REPLY_TIMEOUT, |m| {
                    matches!(m, VoiceToCore::Silenced {})
                })
                .await;
        }
        let mut inner = self.inner();
        // Unless a newer reply started while the helper was answering.
        if inner.speech.is_none() && inner.state == VoiceState::Speaking {
            inner.set(VoiceState::Ready);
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
            // A game that started while the message was being sent.
            if inner.game {
                return;
            }
            if let Some((_, old)) = inner.speech.replace((turn, token.clone())) {
                old.cancel();
            }
            inner.speech_generation += 1;
            inner.set(VoiceState::Speaking);
            inner.speech_generation
        };
        let voice = Arc::clone(self);
        tokio::spawn(async move {
            // It watches the token and the time limit itself: dropped from
            // outside, it could leave a frame half written.
            let outcome = voice
                .follow_and_speak(&helper, turn, language, released, &token)
                .await;
            // Whatever is still queued must not play on after the reply was
            // given up on, unless a newer reply already replaced it: a late
            // Silence would cut that one off.
            let current = {
                let inner = voice.inner();
                inner.speech_generation == generation && inner.speech.is_some()
            };
            if let Err(error) = &outcome {
                tracing::warn!(%error, "a spoken reply stopped early");
            }
            if current && matches!(outcome, Ok(true) | Err(_)) {
                let _ = helper
                    .request(&CoreToVoice::Silence {}, REPLY_TIMEOUT, |m| {
                        matches!(m, VoiceToCore::Silenced {})
                    })
                    .await;
            }
            let mut inner = voice.inner();
            if inner.speech_generation == generation && inner.speech.is_some() {
                inner.speech = None;
                if inner.state == VoiceState::Speaking {
                    inner.set(VoiceState::Ready);
                }
                if let Err(error) = outcome {
                    inner.last_error = Some(error.to_string());
                }
                inner.last_used = Instant::now();
            }
        });
    }

    /// Returns whether the reply was cancelled, so that whatever is still
    /// queued must not be played.
    async fn follow_and_speak(
        &self,
        helper: &Helper,
        turn: MessageId,
        language: ChatLanguage,
        released: Instant,
        cancelled: &CancellationToken,
    ) -> Result<bool, VoiceError> {
        let Some(inference) = self.inference.as_ref() else {
            return Ok(false);
        };
        let deadline = tokio::time::Instant::now() + SPEAK_LIMIT;
        let too_long = || VoiceError::Unavailable("the spoken reply took too long".into());
        let mut progress = helper.progress();
        let failures_before = progress.borrow_and_update().failures;
        let mut splitter = SentenceSplitter::default();
        let mut profile: Option<VoiceId> = None;
        let mut cursor = 0;
        let mut last_seq = None;
        let mut first_seq = None;
        loop {
            let delta = tokio::select! {
                () = cancelled.cancelled() => return Ok(false),
                () = tokio::time::sleep_until(deadline) => return Err(too_long()),
                delta = inference.poll(turn, cursor, Duration::from_secs(2)) => delta?,
            };
            if delta.status == MessageStatus::Cancelled {
                return Ok(true);
            }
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
                // No European Portuguese voice is configured: the reply is
                // shown, never said in another language's voice.
                if chosen == VoiceId::Sofia && self.config.sofia.is_none() {
                    return Ok(false);
                }
                let seq = {
                    let mut inner = self.inner();
                    inner.seq += 1;
                    if let Some(stats) = inner.last_turn.as_mut() {
                        stats.profile = Some(chosen);
                    }
                    inner.seq
                };
                first_seq.get_or_insert(seq);
                let speak = CoreToVoice::Speak {
                    seq,
                    profile: chosen,
                    text,
                };
                helper
                    .send_unless(&speak, || cancelled.is_cancelled())
                    .await
                    .map_err(|e| VoiceError::Unavailable(e.to_string()))?;
                last_seq = Some(seq);
            }
            if done {
                break;
            }
        }
        let Some(last) = last_seq else {
            return Ok(false);
        };
        // Wait for playback to finish, noting when it began. A failure the
        // helper reports, or a long silence from it, ends the wait.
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
            if current.spoken >= last {
                return Ok(false);
            }
            if current.gone {
                return Err(VoiceError::Unavailable("the voice helper stopped".into()));
            }
            if current.failures != failures_before {
                return Err(VoiceError::Unavailable(
                    "the reply could not be spoken (see the Core's log)".into(),
                ));
            }
            let changed = tokio::select! {
                () = cancelled.cancelled() => return Ok(false),
                () = tokio::time::sleep_until(deadline) => return Err(too_long()),
                changed = tokio::time::timeout(PLAYBACK_STALL, progress.changed()) => changed,
            };
            match changed {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return Ok(false),
                Err(_) => {
                    return Err(VoiceError::Unavailable(
                        "the speakers stopped playing the reply".into(),
                    ));
                }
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
        if self.inner().game {
            self.set_state(VoiceState::PausedForGame);
            return Err(VoiceError::Paused);
        }
        let config = &self.config;
        let stt = SttSpec {
            dir: config.stt.dir.to_string_lossy().into_owned(),
            prefix: config.stt.file.clone().unwrap_or_default(),
        };
        let mut voices = vec![VoiceProfileSpec {
            profile: VoiceId::Donna,
            model: model_spec(&config.donna),
        }];
        if let Some(sofia) = &config.sofia {
            voices.push(VoiceProfileSpec {
                profile: VoiceId::Sofia,
                model: model_spec(sofia),
            });
        }
        let helper = match Helper::spawn(&config.helper, stt, voices, config.threads).await {
            Ok(helper) => Arc::new(helper),
            Err(error) => return Err(self.fail(&error.to_string())),
        };
        let game = {
            let mut inner = self.inner();
            inner.helper_pid = Some(helper.pid());
            inner.starting = Some(Arc::clone(&helper));
            inner.game
        };
        // A game that started while the helper was being spawned found no
        // starting helper to stop: stop it here instead.
        if game {
            helper.stop();
            let mut inner = self.inner();
            inner.starting = None;
            inner.helper_pid = None;
            inner.set(VoiceState::PausedForGame);
            return Err(VoiceError::Paused);
        }
        // The governor stops a starting helper directly, without this lock.
        let ready = helper.wait_ready(config.load_timeout).await;
        let game = {
            let mut inner = self.inner();
            inner.starting = None;
            inner.game
        };
        if game {
            helper.stop();
            let mut inner = self.inner();
            inner.helper_pid = None;
            inner.set(VoiceState::PausedForGame);
            return Err(VoiceError::Paused);
        }
        match ready {
            Ok(ready) => {
                let mut inner = self.inner();
                inner.set(VoiceState::Ready);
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

    async fn helper_failed(&self, helper: &Arc<Helper>, error: HelperError) -> VoiceError {
        match error {
            // The helper is fine; the operation is not (no microphone, say).
            HelperError::Failed(message) if helper.is_alive() => {
                if let Err(error) = self.close_microphone().await {
                    return error;
                }
                let mut inner = self.inner();
                // A game that started meanwhile has its own state.
                if matches!(
                    inner.state,
                    VoiceState::Listening | VoiceState::Transcribing
                ) {
                    inner.set(VoiceState::Ready);
                }
                inner.last_error = Some(message.clone());
                VoiceError::Unavailable(message)
            }
            other => {
                let message = other.to_string();
                self.stop_helper_if(helper, VoiceState::Failed).await;
                self.fail(&message)
            }
        }
    }

    /// Stop `helper` if it is still the one in use; a newer one is left.
    async fn stop_helper_if(&self, helper: &Arc<Helper>, state: VoiceState) {
        let current = {
            let guard = self.helper.lock().await;
            guard.as_ref().is_some_and(|h| Arc::ptr_eq(h, helper))
        };
        if current {
            self.stop_helper(state).await;
        } else {
            helper.stop();
        }
    }

    async fn stop_helper(&self, state: VoiceState) {
        let helper = self.helper.lock().await.take();
        if let Some((_, token)) = self.inner().speech.take() {
            token.cancel();
        }
        if let Some(helper) = helper {
            helper.stop();
        }
        let mut inner = self.inner();
        inner.helper_pid = None;
        inner.set(state);
    }

    /// Check every model's files against its pin before the helper loads
    /// them. A directory already checked is not read again unless one of
    /// its files changed size or modification time.
    async fn verify_models(&self) -> Result<(), String> {
        let models = [
            Some(&self.config.stt),
            Some(&self.config.donna),
            self.config.sofia.as_ref(),
        ];
        for model in models.into_iter().flatten() {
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
                    let starting = self.inner().starting.take();
                    if let Some(helper) = starting {
                        helper.stop();
                    }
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
            // A push-to-talk operation in progress is not idle.
            let Ok(_talk) = self.talk.try_lock() else {
                continue;
            };
            let idle = {
                let inner = self.inner();
                inner.state == VoiceState::Ready
                    && inner.last_used.elapsed() >= self.config.idle_unload
            };
            if idle {
                tracing::info!("voice idle: helper stopped and its models freed");
                self.stop_helper(VoiceState::Off).await;
            } else if self.current_helper().await.is_none()
                && matches!(
                    self.inner().state,
                    VoiceState::Ready
                        | VoiceState::Speaking
                        | VoiceState::Listening
                        | VoiceState::Transcribing
                )
            {
                // The helper exited on its own.
                self.stop_helper(VoiceState::Off).await;
                self.inner().last_error = Some("the voice helper stopped".into());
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

#[cfg(test)]
mod tests {
    use super::*;

    fn voice() -> Arc<Voice> {
        let model = SpeechModel {
            engine: SpeechEngine::Kokoro,
            dir: PathBuf::new(),
            file: None,
            lang: None,
            speaker: 0,
            sha256: String::new(),
        };
        let config = VoiceConfig {
            helper: PathBuf::new(),
            threads: 1,
            idle_unload: Duration::from_secs(60),
            max_listen: Duration::from_secs(1),
            load_timeout: Duration::from_secs(1),
            muted: false,
            stt: model.clone(),
            donna: model,
            sofia: None,
        };
        Voice::new(config, None)
    }

    #[tokio::test]
    async fn closing_the_microphone_does_not_end_a_games_pause() {
        let voice = voice();
        // The governor has seen the game and not yet set the state.
        {
            let mut inner = voice.inner();
            inner.game = true;
            inner.state = VoiceState::Listening;
        }
        assert_eq!(voice.stop(None).await.state, VoiceState::PausedForGame);
    }
}
