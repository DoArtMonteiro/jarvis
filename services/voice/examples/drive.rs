//! Drives the built helper the way the Core does: Configure, wait for
//! Ready, speak an English and a Portuguese sentence, then Silence. Every
//! frame received is printed with its time since start. Plays audio.
//!
//! `drive <path to jarvis-voice.exe> [models dir]`

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use jarvis_protocol::{
    CoreToVoice, SpokenText, SttSpec, VoiceId, VoiceModelSpec, VoiceProfileSpec, VoiceToCore,
    decode_voice_to_core, encode_core_to_voice,
};

fn send(stdin: &mut impl Write, message: &CoreToVoice) -> Result<(), String> {
    let mut bytes = encode_core_to_voice(message).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    stdin
        .write_all(&bytes)
        .and_then(|()| stdin.flush())
        .map_err(|e| e.to_string())
}

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let exe = args
        .next()
        .ok_or("usage: drive <jarvis-voice.exe> [models dir]")?;
    let listen = std::env::var_os("DRIVE_LISTEN").is_some();
    let models = args.next().unwrap_or_else(|| "models".to_owned());

    // Like the Core: a cleared environment, plus whatever DRIVE_ENV names
    // (comma separated) to find out which variables Windows audio needs.
    let mut command = Command::new(exe);
    command.env_clear();
    for name in std::env::var("DRIVE_ENV").unwrap_or_default().split(',') {
        if let Ok(value) = std::env::var(name) {
            command.env(name, value);
        }
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });

    let start = Instant::now();
    // Prints the next frame, waiting at most `timeout`.
    let next = |timeout: Duration| -> Result<VoiceToCore, String> {
        let line = rx
            .recv_timeout(timeout)
            .map_err(|e| format!("no frame: {e}"))?;
        println!("{:>7} ms  {line}", start.elapsed().as_millis());
        decode_voice_to_core(line.as_bytes()).map_err(|e| e.to_string())
    };

    send(
        &mut stdin,
        &CoreToVoice::Configure {
            stt: SttSpec {
                dir: format!("{models}/stt/sherpa-onnx-whisper-small"),
                prefix: "small".into(),
            },
            voices: vec![
                VoiceProfileSpec {
                    profile: VoiceId::Donna,
                    model: VoiceModelSpec::Kokoro {
                        dir: format!("{models}/tts/kokoro-multi-lang-v1_0"),
                        lang: "en-us".into(),
                        speaker: 3,
                    },
                },
                VoiceProfileSpec {
                    profile: VoiceId::Sofia,
                    model: VoiceModelSpec::Supertonic {
                        dir: format!("{models}/tts/sherpa-onnx-supertonic-3-tts-int8-2026-05-11"),
                        lang: "pt".into(),
                        speaker: 0,
                    },
                },
            ],
            threads: 8,
        },
    )?;
    match next(Duration::from_secs(180))? {
        VoiceToCore::Ready { .. } => {}
        other => return Err(format!("expected ready, got {other:?}")),
    }

    if listen {
        // Quiet-room check of the noise gate: one second of microphone,
        // then Transcribe. Expect an empty transcript.
        send(&mut stdin, &CoreToVoice::Listen { max_ms: 1000 })?;
        next(Duration::from_secs(10))?;
        std::thread::sleep(Duration::from_millis(1200));
        send(&mut stdin, &CoreToVoice::Transcribe {})?;
        next(Duration::from_secs(30))?;
    }

    let say = |seq, profile, text: &str| -> Result<CoreToVoice, String> {
        Ok(CoreToVoice::Speak {
            seq,
            profile,
            text: SpokenText::try_from(text.to_owned())?,
        })
    };
    send(
        &mut stdin,
        &say(
            1,
            VoiceId::Donna,
            "Good morning. You have three meetings today, and the first one is at nine thirty.",
        )?,
    )?;
    send(
        &mut stdin,
        &say(
            2,
            VoiceId::Sofia,
            "Bom dia. Tens três reuniões hoje, e a primeira é às nove e meia.",
        )?,
    )?;
    if std::env::var_os("DRIVE_INTERRUPT").is_some() {
        // Cut the first sentence short: Silenced must follow quickly and
        // neither text may report Spoken.
        while !matches!(next(Duration::from_secs(60))?, VoiceToCore::Speaking { .. }) {}
        std::thread::sleep(Duration::from_millis(1000));
    } else {
        let mut spoken = 0;
        while spoken < 2 {
            if matches!(next(Duration::from_secs(60))?, VoiceToCore::Spoken { .. }) {
                spoken += 1;
            }
        }
    }

    send(&mut stdin, &CoreToVoice::Silence {})?;
    while !matches!(next(Duration::from_secs(10))?, VoiceToCore::Silenced {}) {}
    drop(stdin);
    let status = child.wait().map_err(|e| e.to_string())?;
    println!(
        "{:>7} ms  helper exited: {status}",
        start.elapsed().as_millis()
    );
    Ok(())
}
