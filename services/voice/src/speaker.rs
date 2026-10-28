//! Speech output: a synthesis thread takes queued texts in order and hands
//! the samples to the playback device, so synthesising text N+1 overlaps
//! playing text N.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use jarvis_protocol::VoiceId;

use crate::audio::resample;
use crate::device::{PlayQueue, Player, SharedPlay};
use crate::engine::Voice;
use crate::io::{Out, failed};

/// How long `silence` waits for a synthesis already running to notice the
/// stop flag. Synthesis polls it between chunks, so this is a safety net.
const SILENCE_WAIT: Duration = Duration::from_secs(10);

struct Job {
    seq: u32,
    profile: VoiceId,
    text: String,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    /// A job was taken and has not finished. Set under the lock together
    /// with the pop, so `silence` never sees a job that is neither queued
    /// nor busy.
    busy: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
    stop: Arc<AtomicBool>,
    play: SharedPlay,
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn clear_play(&self) {
        self.play
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

/// Handle to the synthesis thread.
#[derive(Debug)]
pub struct Speaker {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared").finish_non_exhaustive()
    }
}

impl Speaker {
    /// Starts the synthesis thread, which owns `voices` for good.
    pub fn start(voices: HashMap<VoiceId, Voice>, out: Arc<Out>) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue::default()),
            wake: Condvar::new(),
            stop: Arc::new(AtomicBool::new(false)),
            play: Arc::new(Mutex::new(PlayQueue::default())),
        });
        let worker = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("voice-synth".into())
            .spawn(move || synth_loop(&worker, &voices, &out))?;
        Ok(Self { shared })
    }

    /// Queues `text` after the ones already waiting.
    pub fn enqueue(&self, seq: u32, profile: VoiceId, text: String) {
        self.shared
            .queue()
            .jobs
            .push_back(Job { seq, profile, text });
        self.shared.wake.notify_one();
    }

    /// Stops playback now, aborts any synthesis and forgets the queue. The
    /// audio stops within one device buffer; the call returns once the
    /// synthesis thread is idle, so nothing queued before it plays after.
    pub fn silence(&self) {
        let shared = &self.shared;
        shared.stop.store(true, Ordering::SeqCst);
        shared.clear_play();
        let mut queue = shared.queue();
        queue.jobs.clear();
        let (queue, _) = shared
            .wake
            .wait_timeout_while(queue, SILENCE_WAIT, |q| q.busy)
            .unwrap_or_else(PoisonError::into_inner);
        drop(queue);
        shared.clear_play();
        shared.stop.store(false, Ordering::SeqCst);
    }
}

fn synth_loop(shared: &Shared, voices: &HashMap<VoiceId, Voice>, out: &Arc<Out>) {
    // Opened on first use so a machine without speakers still listens.
    let mut player: Option<Player> = None;
    loop {
        let job = {
            let mut queue = shared.queue();
            loop {
                if let Some(job) = queue.jobs.pop_front() {
                    queue.busy = true;
                    break job;
                }
                queue = shared
                    .wake
                    .wait(queue)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        run_job(shared, voices, out, &mut player, &job);
        shared.queue().busy = false;
        shared.wake.notify_all();
    }
}

fn run_job(
    shared: &Shared,
    voices: &HashMap<VoiceId, Voice>,
    out: &Arc<Out>,
    player: &mut Option<Player>,
    job: &Job,
) {
    let Some(voice) = voices.get(&job.profile) else {
        out.send(&failed("no such voice profile", false));
        return;
    };
    let started = Instant::now();
    let samples = match voice.speak(&job.text, &shared.stop) {
        Ok(Some(samples)) => samples,
        Ok(None) => return,
        Err(error) => {
            out.send(&failed(&format!("speech synthesis failed: {error}"), false));
            return;
        }
    };
    let synth_ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
    if player.is_none() {
        match Player::open(Arc::clone(out), Arc::clone(&shared.play)) {
            Ok(opened) => *player = Some(opened),
            Err(message) => {
                out.send(&failed(&message, false));
                return;
            }
        }
    }
    let Some(rate) = player.as_ref().map(Player::rate) else {
        return;
    };
    let Some(data) = resample(&samples, voice.sample_rate(), rate) else {
        out.send(&failed(
            "could not convert speech to the speaker's sample rate",
            false,
        ));
        return;
    };
    let mut play = shared.play.lock().unwrap_or_else(PoisonError::into_inner);
    // Checked under the playback lock: a silence that raced with the end of
    // synthesis must not let this item through.
    if !shared.stop.load(Ordering::SeqCst) {
        play.push(job.seq, synth_ms, data);
    }
}
