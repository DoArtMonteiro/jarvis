//! The voice helper process and its stdio channel (ADR 0025).
//!
//! The helper is started like the model server: as a trusted helper
//! ([`jarvis_sandbox::spawn_helper`]) from an absolute path, never through a
//! shell, with a cleared environment, no child processes, a memory limit and
//! a kill-on-close job, so it dies with the Core. It reads one JSON frame per
//! line on standard input and answers on standard output; both directions
//! are decoded strictly and bounded. Standard error is its log: only the last
//! few lines are kept, for a failure report.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jarvis_protocol::{
    CoreToVoice, MAX_VOICE_FRAME_BYTES, SttSpec, VoiceProfileSpec, VoiceToCore,
    decode_voice_to_core, encode_core_to_voice,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};

use crate::framing::{Frame, FrameReader};

/// Commit limit of the helper: two voices and Whisper on the CPU use about
/// 1.5 GB; the rest is headroom for ONNX Runtime's arenas.
const HELPER_MEMORY_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const LOG_LINES: usize = 20;
/// Replies the reader keeps for an operation that has not asked for them.
const REPLY_QUEUE: usize = 16;

/// How far playback has got, for the reply being spoken.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    /// The latest text whose first sample reached the speakers, and when.
    pub speaking: Option<(u32, Instant)>,
    /// The last text played to its end.
    pub spoken: u32,
    /// The helper has exited or broke the protocol.
    pub gone: bool,
    /// Non-fatal failures the helper reported, such as a voice that could
    /// not be synthesised or a device that would not open.
    pub failures: u32,
}

#[derive(Debug, thiserror::Error)]
pub enum HelperError {
    #[error("the voice helper could not be started: {0}")]
    Spawn(std::io::Error),
    #[error("the voice helper stopped: {0}")]
    Gone(String),
    #[error("the voice helper did not answer in time")]
    Timeout,
    #[error("{0}")]
    Failed(String),
}

/// What the helper said when its models were loaded.
#[derive(Debug, Clone)]
pub struct Ready {
    pub load_ms: u64,
    pub input: Option<String>,
    pub output: Option<String>,
}

type Writer = Box<dyn AsyncWrite + Send + Unpin>;

/// A running helper. Dropping it kills the process.
pub struct Helper {
    pid: u32,
    writer: tokio::sync::Mutex<Writer>,
    replies: tokio::sync::Mutex<mpsc::Receiver<VoiceToCore>>,
    progress: watch::Receiver<Progress>,
    alive: Arc<AtomicBool>,
    log: Arc<Mutex<VecDeque<String>>>,
    process: Mutex<jarvis_sandbox::Process>,
    contained: jarvis_sandbox::Contained,
}

impl std::fmt::Debug for Helper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Helper")
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

impl Helper {
    /// Start the helper and send it what to load, without waiting for it.
    pub async fn spawn(
        program: &Path,
        stt: SttSpec,
        voices: Vec<VoiceProfileSpec>,
        threads: u32,
    ) -> Result<Self, HelperError> {
        let command = jarvis_sandbox::WorkerCommand {
            program: program.to_path_buf(),
            args: Vec::new(),
            env: environment(),
            cwd: program.parent().map(Path::to_path_buf),
        };
        let spawned = jarvis_sandbox::spawn_helper(&command, HELPER_MEMORY_BYTES)
            .map_err(HelperError::Spawn)?;
        let pid = spawned.process.id();
        let log = Arc::new(Mutex::new(VecDeque::with_capacity(LOG_LINES)));
        tokio::spawn(drain(spawned.stderr, Arc::clone(&log)));
        let alive = Arc::new(AtomicBool::new(true));
        let (replies_tx, replies) = mpsc::channel(REPLY_QUEUE);
        let (progress_tx, progress) = watch::channel(Progress::default());
        tokio::spawn(read_frames(
            spawned.stdout,
            replies_tx,
            progress_tx,
            Arc::clone(&alive),
            Arc::clone(&log),
        ));
        let helper = Self {
            pid,
            writer: tokio::sync::Mutex::new(Box::new(spawned.stdin)),
            replies: tokio::sync::Mutex::new(replies),
            progress,
            alive,
            log,
            process: Mutex::new(spawned.process),
            contained: spawned.contained,
        };
        helper
            .send(&CoreToVoice::Configure {
                stt,
                voices,
                threads,
            })
            .await?;
        Ok(helper)
    }

    /// Wait for `ready` after the configuration.
    pub async fn wait_ready(&self, timeout: Duration) -> Result<Ready, HelperError> {
        match self
            .expect(timeout, |m| matches!(m, VoiceToCore::Ready { .. }))
            .await?
        {
            VoiceToCore::Ready {
                load_ms,
                input,
                output,
            } => Ok(Ready {
                load_ms,
                input,
                output,
            }),
            _ => Err(HelperError::Failed("unexpected reply".into())),
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    pub fn progress(&self) -> watch::Receiver<Progress> {
        self.progress.clone()
    }

    /// Send one frame and do not wait for an answer.
    pub async fn send(&self, message: &CoreToVoice) -> Result<(), HelperError> {
        self.send_unless(message, || false).await.map(drop)
    }

    /// Like `send`, but nothing is written if `withdrawn` says so once the
    /// channel is free; returns whether the frame was written. The check is
    /// made with the channel held. Speech is cancelled before `silence` is
    /// sent, so a text is either written before `silence`, which drops it, or
    /// not at all.
    pub async fn send_unless(
        &self,
        message: &CoreToVoice,
        withdrawn: impl Fn() -> bool,
    ) -> Result<bool, HelperError> {
        let mut bytes = encode_core_to_voice(message)
            .map_err(|error| HelperError::Failed(format!("cannot encode a frame: {error}")))?;
        if bytes.len() > MAX_VOICE_FRAME_BYTES {
            return Err(HelperError::Failed("a voice frame is too large".into()));
        }
        bytes.push(b'\n');
        let written = write_frame(&self.writer, &bytes, withdrawn).await;
        if matches!(written, Err(HelperError::Timeout)) {
            // The frame may be half written: the next one would run into it,
            // so this helper can no longer be talked to.
            self.stop();
        }
        written
    }

    /// Send `message` and wait for the reply that `wanted` accepts. A
    /// `failed` reply ends the wait with its message, except for `discard`
    /// and `silence`, which the helper always carries out: a non-fatal
    /// failure then is about something else, such as playback.
    pub async fn request(
        &self,
        message: &CoreToVoice,
        timeout: Duration,
        wanted: fn(&VoiceToCore) -> bool,
    ) -> Result<VoiceToCore, HelperError> {
        self.request_unless(message, timeout, wanted, || false)
            .await?
            .ok_or_else(|| HelperError::Failed("nothing was sent".into()))
    }

    /// Like `request`, but `message` is not written if `withdrawn` says so
    /// once the channel is free, however long that took. No reply is then
    /// waited for, and there is none to return.
    pub async fn request_unless(
        &self,
        message: &CoreToVoice,
        timeout: Duration,
        wanted: fn(&VoiceToCore) -> bool,
        withdrawn: impl Fn() -> bool,
    ) -> Result<Option<VoiceToCore>, HelperError> {
        // Hold the reply queue across the send, so that two operations
        // cannot take each other's answers.
        let mut replies = self.replies.lock().await;
        while replies.try_recv().is_ok() {}
        if !self.send_unless(message, withdrawn).await? {
            return Ok(None);
        }
        let can_fail = !matches!(message, CoreToVoice::Discard {} | CoreToVoice::Silence {});
        Self::wait(&mut replies, timeout, wanted, can_fail, &self.log)
            .await
            .map(Some)
    }

    async fn expect(
        &self,
        timeout: Duration,
        wanted: fn(&VoiceToCore) -> bool,
    ) -> Result<VoiceToCore, HelperError> {
        let mut replies = self.replies.lock().await;
        Self::wait(&mut replies, timeout, wanted, true, &self.log).await
    }

    async fn wait(
        replies: &mut mpsc::Receiver<VoiceToCore>,
        timeout: Duration,
        wanted: fn(&VoiceToCore) -> bool,
        can_fail: bool,
        log: &Arc<Mutex<VecDeque<String>>>,
    ) -> Result<VoiceToCore, HelperError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match tokio::time::timeout_at(deadline, replies.recv()).await {
                Err(_) => return Err(HelperError::Timeout),
                Ok(None) => return Err(HelperError::Gone(recent(log))),
                Ok(Some(VoiceToCore::Failed { message, fatal })) if can_fail || fatal => {
                    return Err(HelperError::Failed(crate::inference::one_line(
                        &message, 300,
                    )));
                }
                Ok(Some(reply)) if wanted(&reply) => return Ok(reply),
                // A late answer to an operation that gave up waiting, or a
                // failure that is not this one's.
                Ok(Some(_)) => {}
            }
        }
    }

    /// The last lines the helper logged, on one line.
    pub fn recent_log(&self) -> String {
        recent(&self.log)
    }

    pub fn stop(&self) {
        let _ = self.contained.kill_all();
        let mut process = self.process.lock().unwrap_or_else(|p| p.into_inner());
        let _ = process.start_kill();
        self.alive.store(false, Ordering::Release);
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn write_frame(
    writer: &tokio::sync::Mutex<Writer>,
    bytes: &[u8],
    withdrawn: impl Fn() -> bool,
) -> Result<bool, HelperError> {
    let mut writer = writer.lock().await;
    if withdrawn() {
        return Ok(false);
    }
    let write = async {
        writer.write_all(bytes).await?;
        writer.flush().await
    };
    match tokio::time::timeout(Duration::from_secs(5), write).await {
        Ok(Ok(())) => Ok(true),
        Ok(Err(error)) => Err(HelperError::Gone(error.to_string())),
        Err(_) => Err(HelperError::Timeout),
    }
}

fn recent(log: &Arc<Mutex<VecDeque<String>>>) -> String {
    let log = log.lock().unwrap_or_else(|p| p.into_inner());
    let skip = log.len().saturating_sub(3);
    let tail: Vec<&str> = log.iter().skip(skip).map(String::as_str).collect();
    if tail.is_empty() {
        "it exited without a message".to_owned()
    } else {
        crate::inference::one_line(&tail.join(" | "), 300)
    }
}

/// Only what Windows needs to load the helper and its audio stack. Nothing
/// named `ORT_*` or `SHERPA_*` reaches it.
fn environment() -> Vec<(OsString, OsString)> {
    ["SYSTEMROOT", "WINDIR", "SYSTEMDRIVE", "TEMP", "TMP"]
        .into_iter()
        .filter_map(|name| std::env::var_os(name).map(|value| (name.into(), value)))
        .collect()
}

/// Decode the helper's frames. Playback progress goes to `progress`; every
/// other reply to `replies`. An oversized or undecodable frame is a broken
/// helper: it is reported and the channel closes.
async fn read_frames(
    stdout: impl AsyncRead + Unpin,
    replies: mpsc::Sender<VoiceToCore>,
    progress: watch::Sender<Progress>,
    alive: Arc<AtomicBool>,
    log: Arc<Mutex<VecDeque<String>>>,
) {
    let mut frames = FrameReader::new(stdout, MAX_VOICE_FRAME_BYTES);
    loop {
        let message = match frames.next_frame().await {
            Ok(Some(Frame::Line(line))) => match decode_voice_to_core(&line) {
                Ok(message) => message,
                Err(error) => {
                    push_log(
                        &log,
                        format!("protocol error from the voice helper: {error}"),
                    );
                    break;
                }
            },
            Ok(Some(Frame::TooLarge)) => {
                push_log(&log, "the voice helper sent an oversized frame".to_owned());
                break;
            }
            Ok(None) | Err(_) => break,
        };
        match message {
            VoiceToCore::Speaking { seq, .. } => {
                progress.send_modify(|p| p.speaking = Some((seq, Instant::now())));
            }
            VoiceToCore::Spoken { seq } => progress.send_modify(|p| p.spoken = p.spoken.max(seq)),
            VoiceToCore::Failed {
                fatal: true,
                message,
            } => {
                push_log(&log, crate::inference::one_line(&message, 300));
                let _ = replies.try_send(VoiceToCore::Failed {
                    message,
                    fatal: true,
                });
                break;
            }
            VoiceToCore::Failed {
                message,
                fatal: false,
            } => {
                push_log(&log, crate::inference::one_line(&message, 300));
                progress.send_modify(|p| p.failures = p.failures.wrapping_add(1));
                let _ = replies.try_send(VoiceToCore::Failed {
                    message,
                    fatal: false,
                });
            }
            other => {
                // A full queue means nobody is waiting; the reply is stale.
                let _ = replies.try_send(other);
            }
        }
    }
    alive.store(false, Ordering::Release);
    progress.send_modify(|p| p.gone = true);
}

fn push_log(log: &Arc<Mutex<VecDeque<String>>>, line: String) {
    tracing::debug!(target: "jarvis_core::voice::helper", "{line}");
    let mut log = log.lock().unwrap_or_else(|p| p.into_inner());
    if log.len() == LOG_LINES {
        log.pop_front();
    }
    log.push_back(line);
}

/// Keep the helper's log lines, bounded in length and number.
async fn drain(stream: impl AsyncRead + Unpin, log: Arc<Mutex<VecDeque<String>>>) {
    const MAX_LOG_LINE: u64 = 2048;
    let mut reader = BufReader::new(stream);
    let mut piece = Vec::new();
    loop {
        piece.clear();
        match (&mut reader)
            .take(MAX_LOG_LINE)
            .read_until(b'\n', &mut piece)
            .await
        {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let line = crate::inference::one_line(&String::from_utf8_lossy(&piece), 300);
        if !line.is_empty() {
            push_log(&log, line);
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio_util::sync::CancellationToken;

    use super::*;

    #[tokio::test]
    async fn a_text_cancelled_while_it_waits_for_the_channel_is_not_written() {
        let (ours, mut theirs) = tokio::io::duplex(1024);
        let writer: tokio::sync::Mutex<Writer> = tokio::sync::Mutex::new(Box::new(ours));
        let cancelled = CancellationToken::new();
        let held = writer.lock().await;
        {
            let speak = write_frame(&writer, b"speak\n", || cancelled.is_cancelled());
            tokio::pin!(speak);
            // Let it queue for the channel, then cancel while it waits.
            tokio::select! {
                biased;
                _ = &mut speak => panic!("written past the holder of the channel"),
                () = std::future::ready(()) => {}
            }
            cancelled.cancel();
            drop(held);
            assert!(!speak.await.unwrap());
        }
        assert!(write_frame(&writer, b"silence\n", || false).await.unwrap());
        drop(writer);
        let mut written = String::new();
        theirs.read_to_string(&mut written).await.unwrap();
        assert_eq!(written, "silence\n");
    }
}
