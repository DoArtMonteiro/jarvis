//! Prints the default microphone's level for a few seconds: peak, whole
//! capture RMS and the loudest 100 ms window. Nothing is stored.
//!
//! ```text
//! level [seconds]
//! ```

use jarvis_voice::device::Capture;

fn main() -> Result<(), String> {
    let seconds: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);
    let mut capture = Capture::default();
    capture.start(30_000)?;
    std::thread::sleep(std::time::Duration::from_secs(seconds));
    let (samples, rate) = capture.finish().ok_or("not listening")?;
    let peak = samples.iter().fold(0.0_f32, |p, s| p.max(s.abs()));
    let rms = |s: &[f32]| (s.iter().map(|x| x * x).sum::<f32>() / s.len().max(1) as f32).sqrt();
    let window = (rate / 10) as usize;
    let loudest = samples
        .chunks(window.max(1))
        .map(rms)
        .fold(0.0_f32, f32::max);
    println!(
        "rate {rate} Hz, {} samples, peak {peak:.4}, rms {:.5}, loudest 100 ms rms {loudest:.4}",
        samples.len(),
        rms(&samples)
    );
    Ok(())
}
