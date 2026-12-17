//! Manual check of one voice: loads it, says a sentence on the default
//! output device and exits.
//!
//! ```text
//! say kokoro <dir> <lang> <speaker> <text...>
//! say supertonic <dir> <lang> <speaker> <text...>
//! say piper <dir> <model.onnx> <ignored> <text...>
//! ```

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jarvis_voice::audio::resample;
use jarvis_voice::device::{PlayQueue, Player};
use jarvis_voice::engine::{Voice, VoiceModel};
use jarvis_voice::io::Out;

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [engine, dir, third, speaker, text @ ..] = args.as_slice() else {
        return Err(
            "usage: say <kokoro|supertonic|piper> <dir> <lang|model> <speaker> <text...>".into(),
        );
    };
    let speaker: i32 = speaker.parse().map_err(|_| "speaker must be a number")?;
    let dir = dir.into();
    let model = match engine.as_str() {
        "kokoro" => VoiceModel::Kokoro {
            dir,
            lang: third.clone(),
            speaker,
        },
        "supertonic" => VoiceModel::Supertonic {
            dir,
            lang: third.clone(),
            speaker,
        },
        "piper" => VoiceModel::Piper {
            dir,
            model: third.clone(),
        },
        other => return Err(format!("unknown engine {other}")),
    };
    let text = text.join(" ");

    let voice = Voice::load(&model, 8).map_err(|e| e.to_string())?;
    let started = Instant::now();
    let samples = voice
        .speak(&text, &Arc::new(AtomicBool::new(false)))
        .map_err(|e| e.to_string())?
        .ok_or("synthesis was stopped")?;
    eprintln!(
        "synthesised {} samples in {} ms",
        samples.len(),
        started.elapsed().as_millis()
    );

    // SAY_OUT=<file.wav> writes the speech to a file instead of playing it.
    if let Ok(path) = std::env::var("SAY_OUT") {
        let rate = i32::try_from(voice.sample_rate()).map_err(|_| "bad rate")?;
        if !sherpa_onnx::write(&path, &samples, rate) {
            return Err(format!("cannot write {path}"));
        }
        return Ok(());
    }
    let queue = Arc::new(Mutex::new(PlayQueue::default()));
    // Playback events have no listener here.
    let player = Player::open(Arc::new(Out::new(std::io::sink())), Arc::clone(&queue))?;
    let data = resample(&samples, voice.sample_rate(), player.rate()).ok_or("cannot resample")?;
    queue.lock().map_err(|_| "poisoned")?.push(1, 0, data);
    while !queue.lock().map_err(|_| "poisoned")?.is_empty() {
        std::thread::sleep(Duration::from_millis(50));
    }
    // Let the device buffer drain before the stream is closed.
    std::thread::sleep(Duration::from_millis(400));
    Ok(())
}
