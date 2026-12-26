//! Microphone capture and speaker playback on the default Windows devices
//! (WASAPI through cpal).
//!
//! A cpal stream may not be `Send`, so each stream lives on a thread of its
//! own and is controlled through channels. Captured audio stays in memory.

// The `inject` test build replaces the microphone with a file, which leaves
// the cpal capture code unused.
#![cfg_attr(feature = "inject", allow(dead_code, clippy::drop_non_drop))]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig};
use jarvis_protocol::VoiceToCore;

use crate::audio::{downmix_into, short_name};
use crate::io::{Out, failed};

/// How long a device may take to open before the helper gives up on it.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// Display names of the default input and output devices. cpal panics when
/// Windows cannot create its device enumerator (for instance when the
/// process has no `SystemRoot`), which must not take the helper down.
pub fn default_device_names() -> (Option<String>, Option<String>) {
    std::panic::catch_unwind(|| {
        let host = cpal::default_host();
        let name = |device: Option<cpal::Device>| {
            device.and_then(|d| d.name().ok()).map(|n| short_name(&n))
        };
        (
            name(host.default_input_device()),
            name(host.default_output_device()),
        )
    })
    .unwrap_or((None, None))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------
// Capture

struct CaptureBuf {
    samples: Vec<f32>,
    cap: usize,
}

struct Active {
    stop: Sender<()>,
    thread: JoinHandle<()>,
    buf: Arc<Mutex<CaptureBuf>>,
    rate: u32,
}

/// The open microphone, if any.
#[derive(Default)]
pub struct Capture {
    active: Option<Active>,
}

impl std::fmt::Debug for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Capture")
            .field("listening", &self.is_listening())
            .finish()
    }
}

impl Capture {
    pub fn is_listening(&self) -> bool {
        self.active.is_some()
    }

    /// Opens the default microphone for at most `max_ms`. Whatever was being
    /// captured is dropped first.
    pub fn start(&mut self, max_ms: u32) -> Result<(), String> {
        drop(self.finish());
        let (stop, stop_rx) = mpsc::channel::<()>();
        let (ready_tx, ready_rx) =
            mpsc::sync_channel::<Result<(u32, Arc<Mutex<CaptureBuf>>), String>>(1);
        let thread = std::thread::Builder::new()
            .name("voice-capture".into())
            .spawn(move || {
                let stream = match open_input(max_ms, &stop_rx) {
                    Ok((stream, rate, buf)) => {
                        let _ = ready_tx.send(Ok((rate, buf)));
                        stream
                    }
                    Err(message) => {
                        let _ = ready_tx.send(Err(message));
                        return;
                    }
                };
                // The stream stays open after max_ms (only the appending
                // stops); the Core closes the microphone with a watchdog.
                // Hold the stream until told to stop (or the sender is gone).
                let _ = stop_rx.recv();
                drop(stream);
            })
            .map_err(|_| "could not start the capture thread".to_owned())?;
        match ready_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(Ok((rate, buf))) => {
                self.active = Some(Active {
                    stop,
                    thread,
                    buf,
                    rate,
                });
                Ok(())
            }
            Ok(Err(message)) => {
                let _ = thread.join();
                Err(message)
            }
            Err(_) => Err("the microphone did not open (Windows audio unavailable?)".to_owned()),
        }
    }

    /// Closes the microphone and returns the mono samples with their sample
    /// rate, or `None` if it was not open.
    pub fn finish(&mut self) -> Option<(Vec<f32>, u32)> {
        let active = self.active.take()?;
        let _ = active.stop.send(());
        let _ = active.thread.join();
        let samples = std::mem::take(&mut lock(&active.buf).samples);
        Some((samples, active.rate))
    }
}

/// Test builds only (`--features inject`): instead of the microphone, the
/// capture holds the WAV file `inject.wav` beside the executable, so the
/// rest of the pipeline can be exercised without a person speaking. A
/// default build has no such path.
#[cfg(feature = "inject")]
fn open_input(
    max_ms: u32,
    _stop: &Receiver<()>,
) -> Result<(InputStream, u32, Arc<Mutex<CaptureBuf>>), String> {
    let path = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .with_file_name("inject.wav");
    let wave = sherpa_onnx::Wave::read(&path.to_string_lossy()).ok_or("inject.wav is missing")?;
    let rate = u32::try_from(wave.sample_rate()).map_err(|_| "bad sample rate")?;
    let cap = (u64::from(rate) * u64::from(max_ms) / 1000) as usize;
    let samples: Vec<f32> = wave.samples().iter().take(cap).copied().collect();
    let buf = Arc::new(Mutex::new(CaptureBuf { samples, cap }));
    Ok((InputStream, rate, buf))
}

/// What keeps a capture open: the cpal stream, or nothing for an injected
/// file.
#[cfg(feature = "inject")]
struct InputStream;
#[cfg(not(feature = "inject"))]
type InputStream = Stream;

#[cfg(not(feature = "inject"))]
fn open_input(
    max_ms: u32,
    stop: &Receiver<()>,
) -> Result<(InputStream, u32, Arc<Mutex<CaptureBuf>>), String> {
    let device = cpal::default_host()
        .default_input_device()
        .ok_or("no microphone found")?;
    let supported = device
        .default_input_config()
        .map_err(|e| input_error(&e.to_string()))?;
    let rate = supported.sample_rate().0;
    let channels = usize::from(supported.channels());
    let format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let cap = (u64::from(rate) * u64::from(max_ms) / 1000) as usize;
    let buf = Arc::new(Mutex::new(CaptureBuf {
        samples: Vec::with_capacity(cap),
        cap,
    }));
    let stream = match format {
        SampleFormat::F32 => input_stream::<f32>(&device, &config, channels, &buf),
        SampleFormat::I16 => input_stream::<i16>(&device, &config, channels, &buf),
        SampleFormat::U16 => input_stream::<u16>(&device, &config, channels, &buf),
        other => return Err(format!("unsupported microphone sample format {other:?}")),
    }
    .map_err(|e| input_error(&e.to_string()))?;
    play_if_wanted(stop, || {
        stream.play().map_err(|e| input_error(&e.to_string()))
    })?;
    Ok((stream, rate, buf))
}

/// Switches on a microphone that has just opened, unless `Capture::start` has
/// stopped waiting for it (it took longer than `OPEN_TIMEOUT`) and dropped
/// the other end of `stop`. The check and `play` are not one step: if the wait
/// ends between them the stream does start, and the capture thread, finding
/// `stop` dropped, closes it straight away. Its audio is never read.
fn play_if_wanted(
    stop: &Receiver<()>,
    play: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    match stop.try_recv() {
        Err(TryRecvError::Empty) => play(),
        _ => Err("the microphone opened too late".to_owned()),
    }
}

fn input_error(detail: &str) -> String {
    format!("could not open the microphone (check Windows microphone privacy settings): {detail}")
}

fn input_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    channels: usize,
    buf: &Arc<Mutex<CaptureBuf>>,
) -> Result<Stream, cpal::BuildStreamError>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let buf = Arc::clone(buf);
    device.build_input_stream(
        config,
        move |data: &[T], _| {
            // try_lock: never stall the audio thread behind the reader.
            if let Ok(mut buf) = buf.try_lock() {
                let cap = buf.cap;
                downmix_into(
                    &mut buf.samples,
                    data.iter().map(|s| f32::from_sample(*s)),
                    channels,
                    cap,
                );
            }
        },
        |e| eprintln!("microphone stream error: {e}"),
        None,
    )
}

// ---------------------------------------------------------------------------
// Playback

/// One synthesised text waiting to be played, already at the device rate.
struct PlayItem {
    seq: u32,
    synth_ms: u32,
    data: Vec<f32>,
    pos: usize,
    announced: bool,
}

/// What the output callback plays. Shared so `Silence` can empty it from
/// another thread.
#[derive(Default)]
pub struct PlayQueue {
    items: VecDeque<PlayItem>,
}

impl std::fmt::Debug for PlayQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlayQueue")
            .field("items", &self.items.len())
            .finish()
    }
}

/// The most audio the play queue holds, in seconds at the device rate. The
/// synthesis thread waits for room beyond it.
pub const MAX_QUEUED_SECONDS: usize = 60;

pub type SharedPlay = Arc<Mutex<PlayQueue>>;

impl PlayQueue {
    /// Queues mono samples at the device rate.
    pub fn push(&mut self, seq: u32, synth_ms: u32, data: Vec<f32>) {
        self.items.push_back(PlayItem {
            seq,
            synth_ms,
            data,
            pos: 0,
            announced: false,
        });
    }

    /// Samples still waiting to be played.
    pub fn queued_samples(&self) -> usize {
        self.items.iter().map(|i| i.data.len() - i.pos).sum()
    }

    /// Whether `len` more samples fit under `limit`. An empty queue always
    /// takes one item, so a long text still plays.
    pub fn has_room(&self, len: usize, limit: usize) -> bool {
        self.items.is_empty() || self.queued_samples() + len <= limit
    }

    /// Drops everything queued, including the item being played.
    pub fn clear(&mut self) {
        self.items.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Fills `mono` with exactly `frames` samples (silence when the queue
    /// runs dry) and records `Speaking` when an item's first sample is taken
    /// and `Spoken` when its last is.
    pub fn pull(&mut self, frames: usize, mono: &mut Vec<f32>, events: &mut Vec<VoiceToCore>) {
        mono.clear();
        while mono.len() < frames {
            let Some(item) = self.items.front_mut() else {
                break;
            };
            if !item.announced {
                item.announced = true;
                events.push(VoiceToCore::Speaking {
                    seq: item.seq,
                    synth_ms: item.synth_ms,
                });
            }
            let take = (frames - mono.len()).min(item.data.len() - item.pos);
            mono.extend_from_slice(&item.data[item.pos..item.pos + take]);
            item.pos += take;
            if item.pos >= item.data.len() {
                events.push(VoiceToCore::Spoken { seq: item.seq });
                self.items.pop_front();
            }
        }
        mono.resize(frames, 0.0);
    }
}

enum Msg {
    Event(VoiceToCore),
    Stop,
}

/// The open speaker. Dropping it closes the device.
pub struct Player {
    tx: Sender<Msg>,
    thread: Option<JoinHandle<()>>,
    rate: u32,
    /// Set by the stream's error callback (device unplugged, say).
    broken: Arc<AtomicBool>,
}

impl std::fmt::Debug for Player {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Player")
            .field("rate", &self.rate)
            .finish_non_exhaustive()
    }
}

impl Player {
    /// Opens the default output device and starts playing `queue`. The
    /// callback only hands events to a thread that writes them to `out`, so
    /// the audio thread never waits on stdout.
    pub fn open(out: Arc<Out>, queue: SharedPlay) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel::<Msg>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);
        let callback_tx = tx.clone();
        let broken = Arc::new(AtomicBool::new(false));
        let callback_broken = Arc::clone(&broken);
        let thread = std::thread::Builder::new()
            .name("voice-playback".into())
            .spawn(move || {
                let stream = match open_output(queue, callback_tx, callback_broken) {
                    Ok((stream, rate)) => {
                        let _ = ready_tx.send(Ok(rate));
                        stream
                    }
                    Err(message) => {
                        let _ = ready_tx.send(Err(message));
                        return;
                    }
                };
                while let Ok(Msg::Event(event)) = rx.recv() {
                    out.send(&event);
                }
                drop(stream);
            })
            .map_err(|_| "could not start the playback thread".to_owned())?;
        match ready_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(Ok(rate)) => Ok(Self {
                tx,
                thread: Some(thread),
                rate,
                broken,
            }),
            Ok(Err(message)) => {
                let _ = thread.join();
                Err(message)
            }
            Err(_) => Err("the speakers did not open (Windows audio unavailable?)".to_owned()),
        }
    }

    /// Whether the output stream failed; the player must be reopened.
    pub fn is_broken(&self) -> bool {
        self.broken.load(Ordering::SeqCst)
    }

    /// The device's sample rate; queued audio must be at this rate.
    pub fn rate(&self) -> u32 {
        self.rate
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn open_output(
    queue: SharedPlay,
    tx: Sender<Msg>,
    broken: Arc<AtomicBool>,
) -> Result<(Stream, u32), String> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or("no speakers found")?;
    let supported = device
        .default_output_config()
        .map_err(|e| output_error(&e.to_string()))?;
    let rate = supported.sample_rate().0;
    let channels = usize::from(supported.channels());
    let format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let stream = match format {
        SampleFormat::F32 => output_stream::<f32>(&device, &config, channels, queue, tx, &broken),
        SampleFormat::I16 => output_stream::<i16>(&device, &config, channels, queue, tx, &broken),
        SampleFormat::U16 => output_stream::<u16>(&device, &config, channels, queue, tx, &broken),
        other => return Err(format!("unsupported speaker sample format {other:?}")),
    }
    .map_err(|e| output_error(&e.to_string()))?;
    stream.play().map_err(|e| output_error(&e.to_string()))?;
    Ok((stream, rate))
}

fn output_error(detail: &str) -> String {
    format!("could not open the speakers: {detail}")
}

fn output_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    channels: usize,
    queue: SharedPlay,
    tx: Sender<Msg>,
    broken: &Arc<AtomicBool>,
) -> Result<Stream, cpal::BuildStreamError>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = channels.max(1);
    let error_queue = Arc::clone(&queue);
    let error_tx = tx.clone();
    let broken = Arc::clone(broken);
    let mut mono: Vec<f32> = Vec::new();
    let mut events: Vec<VoiceToCore> = Vec::new();
    device.build_output_stream(
        config,
        move |data: &mut [T], _| {
            let frames = data.len() / channels;
            events.clear();
            match queue.try_lock() {
                Ok(mut queue) => queue.pull(frames, &mut mono, &mut events),
                // Contended: play silence for this buffer rather than wait.
                Err(_) => {
                    mono.clear();
                    mono.resize(frames, 0.0);
                }
            }
            for (frame, sample) in data.chunks_mut(channels).zip(&mono) {
                frame.fill(T::from_sample(*sample));
            }
            for event in events.drain(..) {
                let _ = tx.send(Msg::Event(event));
            }
        },
        move |e| {
            eprintln!("speaker stream error: {e}");
            // Report once; the queue is dropped because nothing drains it.
            if !broken.swap(true, Ordering::SeqCst) {
                lock(&error_queue).clear();
                let _ = error_tx.send(Msg::Event(failed("the speakers stopped working", false)));
            }
        },
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pull(queue: &mut PlayQueue, frames: usize) -> (Vec<f32>, Vec<VoiceToCore>) {
        let (mut mono, mut events) = (Vec::new(), Vec::new());
        queue.pull(frames, &mut mono, &mut events);
        (mono, events)
    }

    #[test]
    fn a_microphone_that_opens_after_it_was_given_up_on_is_not_switched_on() {
        let (stop, stop_rx) = mpsc::channel();
        let mut played = 0;
        let mut play = || {
            played += 1;
            Ok(())
        };
        assert!(play_if_wanted(&stop_rx, &mut play).is_ok());
        drop(stop);
        assert!(play_if_wanted(&stop_rx, &mut play).is_err());
        assert_eq!(played, 1);
    }

    #[test]
    fn an_item_is_announced_at_its_first_sample_and_finished_at_its_last() {
        let mut queue = PlayQueue::default();
        queue.push(7, 120, vec![0.5; 6]);
        let (mono, events) = pull(&mut queue, 4);
        assert_eq!(mono, vec![0.5; 4]);
        assert_eq!(
            events,
            vec![VoiceToCore::Speaking {
                seq: 7,
                synth_ms: 120
            }]
        );
        let (mono, events) = pull(&mut queue, 4);
        assert_eq!(mono, vec![0.5, 0.5, 0.0, 0.0]);
        assert_eq!(events, vec![VoiceToCore::Spoken { seq: 7 }]);
        assert!(queue.is_empty());
    }

    #[test]
    fn items_play_back_to_back_in_order() {
        let mut queue = PlayQueue::default();
        queue.push(1, 10, vec![1.0; 2]);
        queue.push(2, 20, vec![2.0; 2]);
        let (mono, events) = pull(&mut queue, 4);
        assert_eq!(mono, vec![1.0, 1.0, 2.0, 2.0]);
        assert_eq!(
            events,
            vec![
                VoiceToCore::Speaking {
                    seq: 1,
                    synth_ms: 10
                },
                VoiceToCore::Spoken { seq: 1 },
                VoiceToCore::Speaking {
                    seq: 2,
                    synth_ms: 20
                },
                VoiceToCore::Spoken { seq: 2 },
            ]
        );
    }

    #[test]
    fn clearing_stops_playback_without_a_spoken_event() {
        let mut queue = PlayQueue::default();
        queue.push(1, 10, vec![1.0; 100]);
        let _ = pull(&mut queue, 10);
        queue.clear();
        let (mono, events) = pull(&mut queue, 10);
        assert_eq!(mono, vec![0.0; 10]);
        assert!(events.is_empty());
    }

    #[test]
    fn room_is_counted_in_unplayed_samples() {
        let mut queue = PlayQueue::default();
        assert!(queue.has_room(1000, 10));
        queue.push(1, 0, vec![0.0; 8]);
        let _ = pull(&mut queue, 3);
        assert_eq!(queue.queued_samples(), 5);
        assert!(queue.has_room(5, 10));
        assert!(!queue.has_room(6, 10));
    }

    #[test]
    fn an_empty_item_is_announced_and_finished_at_once() {
        let mut queue = PlayQueue::default();
        queue.push(3, 5, Vec::new());
        let (mono, events) = pull(&mut queue, 2);
        assert_eq!(mono, vec![0.0; 2]);
        assert_eq!(events.len(), 2);
    }
}
