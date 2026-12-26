//! Voice benchmark: loads each candidate voice and Whisper model from
//! `VOICE_MODELS` (a folder with `tts/` and `stt/` holding the sherpa-onnx
//! archives, extracted), synthesises a fixed
//! English and European Portuguese sentence set, writes the audio to
//! `VOICE_BENCH_OUT` for listening, and transcribes it back.
//!
//! The round trip only shows that the speech is intelligible to Whisper; it
//! says nothing about accent or naturalness, which a person must judge.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use jarvis_voice::engine::{Recognizer, STT_SAMPLE_RATE, Voice, VoiceModel};

const EN: &[&str] = &[
    "Hi, I'm Donna. You have three meetings tomorrow, and the first one is at nine thirty.",
    "I moved the dentist to Friday. You're welcome.",
    "That plan has a hole in it. The deadline is Monday, not next week.",
    "I'm sorry. Take a breath; we can sort this out together.",
];
const PT: &[&str] = &[
    "Olá, eu sou a Sofia. Tens três reuniões amanhã, e a primeira é às nove e meia.",
    "Mudei o dentista para sexta-feira. De nada.",
    "Esse plano tem um problema. O prazo é segunda-feira, não é para a semana.",
    "Lamento muito. Respira fundo; vamos resolver isto juntos.",
];

fn rss_mb() -> f64 {
    memory_stats::memory_stats().map_or(0.0, |m| m.physical_mem as f64 / 1_048_576.0)
}

fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Word error rate by Levenshtein distance over words.
fn wer(reference: &str, hypothesis: &str) -> f64 {
    let (r, h) = (words(reference), words(hypothesis));
    let mut row: Vec<usize> = (0..=h.len()).collect();
    for i in 1..=r.len() {
        let mut prev = row[0];
        row[0] = i;
        for j in 1..=h.len() {
            let cur = row[j];
            row[j] = if r[i - 1] == h[j - 1] {
                prev
            } else {
                1 + prev.min(row[j]).min(row[j - 1])
            };
            prev = cur;
        }
    }
    row[h.len()] as f64 / r.len().max(1) as f64
}

fn resample(samples: &[f32], from: u32) -> Vec<f32> {
    match sherpa_onnx::LinearResampler::create(from as i32, STT_SAMPLE_RATE as i32) {
        Some(r) => r.resample(samples, true),
        None => samples.to_vec(),
    }
}

fn main() {
    let models = PathBuf::from(std::env::var("VOICE_MODELS").unwrap_or_else(|_| "models".into()));
    let out =
        PathBuf::from(std::env::var("VOICE_BENCH_OUT").unwrap_or_else(|_| "bench-samples".into()));
    let threads: i32 = std::env::var("VOICE_THREADS")
        .ok()
        .and_then(|t| t.parse().ok())
        .unwrap_or(4);
    std::fs::create_dir_all(&out).ok();
    let tts = models.join("tts");
    let kokoro = tts.join("kokoro-int8-multi-lang-v1_0");
    let supertonic = tts.join("sherpa-onnx-supertonic-3-tts-int8-2026-05-11");
    let only = std::env::var("VOICE_ONLY").unwrap_or_default();

    // (label, model, sentences, language)
    let mut voices: Vec<(String, VoiceModel, &[&str], &str)> = Vec::new();
    for (name, sid) in [
        ("af_heart", 3),
        ("af_bella", 2),
        ("af_nicole", 6),
        ("af_sarah", 9),
    ] {
        voices.push((
            format!("kokoro-{name}"),
            VoiceModel::Kokoro {
                dir: kokoro.clone(),
                lang: "en-us".into(),
                speaker: sid,
            },
            EN,
            "en",
        ));
    }
    let kokoro32 = tts.join("kokoro-multi-lang-v1_0");
    for (name, sid) in [
        ("af_heart", 3),
        ("af_bella", 2),
        ("af_nicole", 6),
        ("af_sarah", 9),
    ] {
        voices.push((
            format!("kokoro32-{name}"),
            VoiceModel::Kokoro {
                dir: kokoro32.clone(),
                lang: "en-us".into(),
                speaker: sid,
            },
            EN,
            "en",
        ));
    }
    // voice.bin holds the styles sorted by name: F1..F5 are 0..4, M1..M5 are 5..9.
    for sid in 0..5 {
        voices.push((
            format!("supertonic-en-F{}", sid + 1),
            VoiceModel::Supertonic {
                dir: supertonic.clone(),
                lang: "en".into(),
                speaker: sid,
            },
            EN,
            "en",
        ));
    }
    for (dir, model) in [
        ("vits-piper-pt_PT-dii-high", "pt_PT-dii-high.onnx"),
        ("vits-piper-pt_PT-miro-high", "pt_PT-miro-high.onnx"),
        ("vits-piper-pt_PT-tugao-medium", "pt_PT-tugao-medium.onnx"),
    ] {
        voices.push((
            dir.replace("vits-piper-", ""),
            VoiceModel::Piper {
                dir: tts.join(dir),
                model: model.into(),
            },
            PT,
            "pt",
        ));
    }
    for sid in 0..5 {
        voices.push((
            format!("supertonic-pt-F{}", sid + 1),
            VoiceModel::Supertonic {
                dir: supertonic.clone(),
                lang: "pt".into(),
                speaker: sid,
            },
            PT,
            "pt",
        ));
    }

    let t = Instant::now();
    let stt_small = Recognizer::load(
        &models.join("stt/sherpa-onnx-whisper-small"),
        "small",
        threads,
    );
    println!(
        "threads={threads} whisper-small load={}ms ok={} rss={:.0}MB",
        t.elapsed().as_millis(),
        stt_small.is_ok(),
        rss_mb()
    );
    let stop = Arc::new(AtomicBool::new(false));
    let mut rows = Vec::new();
    for (label, model, sentences, lang) in &voices {
        if !only.is_empty() && !label.contains(&only) {
            continue;
        }
        let before = rss_mb();
        let t = Instant::now();
        let voice = match Voice::load(model, threads) {
            Ok(v) => v,
            Err(e) => {
                println!("{label}: load failed: {e}");
                continue;
            }
        };
        let load_ms = t.elapsed().as_millis();
        let rate = voice.sample_rate();
        let (mut synth_s, mut audio_s, mut first_ms, mut wer_sum, mut stt_s) =
            (0.0, 0.0, 0u128, 0.0, 0.0);
        for (i, text) in sentences.iter().enumerate() {
            let t = Instant::now();
            let Ok(Some(samples)) = voice.speak(text, &stop) else {
                println!("{label}: synth failed on {i}");
                continue;
            };
            let el = t.elapsed();
            if i == 0 {
                first_ms = el.as_millis();
            }
            synth_s += el.as_secs_f64();
            audio_s += samples.len() as f64 / f64::from(rate);
            let path = out.join(format!("{label}-{i}.wav"));
            sherpa_onnx::write(&path.to_string_lossy(), &samples, rate as i32);
            if let Ok(stt) = &stt_small {
                let t = Instant::now();
                let heard = stt
                    .transcribe(&resample(&samples, rate))
                    .unwrap_or_default();
                stt_s += t.elapsed().as_secs_f64();
                let w = wer(text, &heard);
                wer_sum += w;
                println!("  {label} #{i} wer={w:.2} heard={heard:?}");
            }
        }
        let after = rss_mb();
        let row = format!(
            "{label},{lang},{load_ms},{first_ms},{:.3},{:.1},{:.0},{:.2},{:.3}",
            synth_s / audio_s.max(0.001),
            audio_s,
            after - before,
            wer_sum / sentences.len() as f64,
            stt_s / audio_s.max(0.001)
        );
        println!("{row}");
        rows.push(row);
    }
    println!(
        "\nlabel,lang,load_ms,first_sentence_ms,tts_rtf,audio_s,rss_delta_mb,mean_wer_whisper_small,stt_rtf"
    );
    for r in &rows {
        println!("{r}");
    }
}
