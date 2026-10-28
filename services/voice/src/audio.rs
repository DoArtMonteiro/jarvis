//! Pure audio and text helpers: no devices, no models, so they are testable.

use crate::engine::STT_SAMPLE_RATE;

/// Captures shorter than this are never sent to Whisper.
pub const MIN_AUDIO_MS: u32 = 300;
/// Root-mean-square level (full scale = 1.0) of the loudest 100 ms window
/// below which a capture is room noise. Measured on the owner's webcam
/// microphone: a quiet room peaks at about 0.001 per window.
pub const MIN_RMS: f32 = 0.004;
/// The window the level is measured over. The capture as a whole is not used:
/// a short sentence in a long press would be averaged away by the silence
/// around it.
const LEVEL_WINDOW_MS: u32 = 100;
/// Windows above [`MIN_RMS`] needed for speech: a syllable lasts longer than
/// a click or a knock on the desk.
const MIN_LOUD_WINDOWS: usize = 2;
/// Quiet captures are amplified towards this peak before Whisper, at most
/// by [`MAX_GAIN`].
const TARGET_PEAK: f32 = 0.5;
const MAX_GAIN: f32 = 20.0;
/// Peak level below which a capture holds no syllable, whatever its RMS.
pub const MIN_PEAK: f32 = 0.02;
/// Longest transcript reported, in characters.
pub const MAX_TEXT_CHARS: usize = 6000;
/// Longest transcript reported, in bytes, so the frame stays under
/// `MAX_VOICE_FRAME_BYTES` even for text that needs three bytes a character.
pub const MAX_TEXT_BYTES: usize = 7000;

/// Whisper invents these on silence and background hum (they come from its
/// subtitle training data). A transcript is dropped only when it is exactly
/// one of them, compared case-insensitively. The cost: someone who really
/// says only "obrigado" gets no reply.
const HALLUCINATIONS: &[&str] = &[
    "obrigado.",
    "obrigado",
    "thank you.",
    "thank you",
    "you",
    "legendas pela comunidade amara.org",
];

/// Averages each frame of `channels` interleaved samples to one mono sample
/// and appends them to `out` until it holds `cap` samples.
pub fn downmix_into(
    out: &mut Vec<f32>,
    samples: impl Iterator<Item = f32>,
    channels: usize,
    cap: usize,
) {
    let channels = channels.max(1);
    let (mut sum, mut seen) = (0.0_f32, 0);
    for sample in samples {
        if out.len() >= cap {
            return;
        }
        sum += sample;
        seen += 1;
        if seen == channels {
            out.push(sum / channels as f32);
            sum = 0.0;
            seen = 0;
        }
    }
}

/// Converts mono samples between sample rates. `None` if the rates are
/// unusable.
pub fn resample(samples: &[f32], from: u32, to: u32) -> Option<Vec<f32>> {
    if from == to {
        return Some(samples.to_vec());
    }
    let resampler =
        sherpa_onnx::LinearResampler::create(i32::try_from(from).ok()?, i32::try_from(to).ok()?)?;
    Some(resampler.resample(samples, true))
}

/// Length of `samples` at `rate`, in milliseconds.
pub fn duration_ms(samples: usize, rate: u32) -> u32 {
    let ms = samples as u64 * 1000 / u64::from(rate.max(1));
    u32::try_from(ms).unwrap_or(u32::MAX)
}

/// Why a capture is not worth transcribing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Speech,
    TooShort,
    TooQuiet,
}

/// Decides whether a 16 kHz capture may reach Whisper, which hallucinates
/// text on silence.
pub fn gate(samples: &[f32]) -> Gate {
    if duration_ms(samples.len(), STT_SAMPLE_RATE) < MIN_AUDIO_MS {
        return Gate::TooShort;
    }
    let peak = samples.iter().fold(0.0_f32, |p, s| p.max(s.abs()));
    let window = (STT_SAMPLE_RATE * LEVEL_WINDOW_MS / 1000) as usize;
    let loud = samples
        .chunks(window)
        .filter(|chunk| {
            let energy: f64 = chunk.iter().map(|s| f64::from(*s) * f64::from(*s)).sum();
            (energy / chunk.len() as f64).sqrt() as f32 >= MIN_RMS
        })
        .count();
    if loud < MIN_LOUD_WINDOWS || peak < MIN_PEAK {
        Gate::TooQuiet
    } else {
        Gate::Speech
    }
}

/// Amplify a quiet capture so Whisper hears it at a normal level. Loud
/// captures are left alone; the gain is capped so hiss is not blown up.
pub fn normalize(samples: &mut [f32]) {
    let peak = samples.iter().fold(0.0_f32, |p, s| p.max(s.abs()));
    if peak <= 0.0 || peak >= TARGET_PEAK {
        return;
    }
    let gain = (TARGET_PEAK / peak).min(MAX_GAIN);
    for sample in samples {
        *sample *= gain;
    }
}

/// True when the whole transcript is a known Whisper silence artefact.
pub fn is_hallucination(text: &str) -> bool {
    let text = text.trim().to_lowercase();
    HALLUCINATIONS.contains(&text.as_str())
}

/// Cuts `text` to at most `max_chars` characters and `max_bytes` bytes.
pub fn truncate(text: &str, max_chars: usize, max_bytes: usize) -> &str {
    let end = text
        .char_indices()
        .enumerate()
        .find(|(n, (i, c))| *n >= max_chars || i + c.len_utf8() > max_bytes)
        .map_or(text.len(), |(_, (i, _))| i);
    &text[..end]
}

/// Turns control characters into spaces, trims, and bounds the length.
pub fn clean_transcript(raw: &str) -> String {
    let spaced: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    truncate(spaced.trim(), MAX_TEXT_CHARS, MAX_TEXT_BYTES).to_owned()
}

/// A device name safe to show: no control characters, at most 80 characters.
pub fn short_name(name: &str) -> String {
    let clean: String = name.chars().filter(|c| !c.is_control()).collect();
    clean.trim().chars().take(80).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(ms: u32, amplitude: f32) -> Vec<f32> {
        (0..STT_SAMPLE_RATE * ms / 1000)
            .map(|i| amplitude * (i as f32 * 0.3).sin())
            .collect()
    }

    #[test]
    fn short_captures_never_reach_whisper() {
        assert_eq!(gate(&tone(299, 0.5)), Gate::TooShort);
        assert_eq!(gate(&[]), Gate::TooShort);
    }

    #[test]
    fn quiet_captures_are_room_noise() {
        assert_eq!(gate(&tone(1000, 0.001)), Gate::TooQuiet);
        assert_eq!(gate(&vec![0.0; 16_000]), Gate::TooQuiet);
        // Never above the peak floor is also noise.
        assert_eq!(gate(&tone(1000, MIN_PEAK / 2.0)), Gate::TooQuiet);
    }

    #[test]
    fn speech_level_captures_pass() {
        assert_eq!(gate(&tone(1000, 0.2)), Gate::Speech);
        assert_eq!(gate(&tone(300, 0.2)), Gate::Speech);
    }

    #[test]
    fn a_click_in_silence_is_not_speech() {
        let mut samples = vec![0.0; 16_000];
        samples[100] = 0.3;
        assert_eq!(gate(&samples), Gate::TooQuiet);
    }

    #[test]
    fn a_short_quiet_phrase_in_a_long_press_is_still_speech() {
        // 0.5 s at a webcam-microphone level inside 10 s of silence: the
        // average over the whole press would be below the floor.
        let mut samples = vec![0.0; 160_000];
        let phrase = tone(500, 0.03);
        samples[80_000..80_000 + phrase.len()].copy_from_slice(&phrase);
        assert_eq!(gate(&samples), Gate::Speech);
    }

    #[test]
    fn quiet_audio_is_amplified_within_a_limit() {
        let mut quiet = vec![0.05, -0.05];
        normalize(&mut quiet);
        assert!((quiet[0] - 0.5).abs() < 1e-6);
        let mut hiss = vec![0.001, -0.001];
        normalize(&mut hiss);
        assert!((hiss[0] - 0.02).abs() < 1e-6, "gain is capped at 20");
        let mut loud = vec![0.9, -0.9];
        normalize(&mut loud);
        assert_eq!(loud, [0.9, -0.9]);
    }

    #[test]
    fn downmix_averages_channels_and_respects_the_cap() {
        let mut out = Vec::new();
        downmix_into(&mut out, [1.0, 0.0, 0.5, 0.5, 1.0, 1.0].into_iter(), 2, 10);
        assert_eq!(out, vec![0.5, 0.5, 1.0]);
        let mut capped = Vec::new();
        downmix_into(&mut capped, [1.0; 10].into_iter(), 1, 4);
        assert_eq!(capped.len(), 4);
        // A zero channel count must not divide by zero.
        downmix_into(&mut capped, [1.0].into_iter(), 0, 8);
        assert_eq!(capped.len(), 5);
    }

    #[test]
    fn resampling_scales_the_length() {
        let input = tone(1000, 0.3);
        let up = resample(&input, 16_000, 48_000).unwrap_or_default();
        assert!((up.len() as i64 - 48_000).abs() < 64, "got {}", up.len());
        let down = resample(&up, 48_000, 16_000).unwrap_or_default();
        assert!(
            (down.len() as i64 - 16_000).abs() < 64,
            "got {}",
            down.len()
        );
        assert_eq!(
            resample(&input, 16_000, 16_000).as_deref(),
            Some(input.as_slice())
        );
        assert!(resample(&input, 0, 16_000).is_none());
    }

    #[test]
    fn durations_round_down_to_milliseconds() {
        assert_eq!(duration_ms(16_000, 16_000), 1000);
        assert_eq!(duration_ms(24, 16_000), 1);
        assert_eq!(duration_ms(5, 0), 5000);
    }

    #[test]
    fn only_whole_known_artefacts_are_hallucinations() {
        for text in [
            "Obrigado.",
            " thank you. ",
            "YOU",
            "Legendas pela comunidade Amara.org",
        ] {
            assert!(is_hallucination(text), "{text}");
        }
        for text in [
            "",
            "Thank you for the report.",
            "obrigado pela ajuda",
            "you are late",
        ] {
            assert!(!is_hallucination(text), "{text}");
        }
    }

    #[test]
    fn transcripts_are_cleaned_and_bounded() {
        assert_eq!(
            clean_transcript("  hello\u{1b}[2J\nthere \t"),
            "hello [2J there"
        );
        let long = "a".repeat(MAX_TEXT_CHARS + 50);
        assert_eq!(clean_transcript(&long).chars().count(), MAX_TEXT_CHARS);
        let wide = "é".repeat(MAX_TEXT_CHARS);
        let cut = clean_transcript(&wide);
        assert!(cut.len() <= MAX_TEXT_BYTES);
        assert!(cut.chars().all(|c| c == 'é'));
        let cjk = "語".repeat(MAX_TEXT_CHARS);
        assert!(clean_transcript(&cjk).len() <= MAX_TEXT_BYTES);
    }

    #[test]
    fn device_names_are_shortened() {
        assert_eq!(short_name("Mic\u{7}rophone (USB)\n"), "Microphone (USB)");
        assert_eq!(short_name(&"x".repeat(200)).chars().count(), 80);
    }
}
