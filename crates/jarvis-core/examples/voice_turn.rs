//! One push-to-talk turn against a running Core, for the Windows
//! validation of ADR 0025 (`docs/windows-validation.md`).
//!
//! It does what the app does when a person holds and releases the button:
//! `voice_listen`, wait, `voice_submit`, then follows the reply until it has
//! been spoken. While the microphone is open it can run a program that says
//! the question aloud through the speakers (the voice helper's `say`
//! example), so the turn can be repeated without a person; the microphone
//! then hears synthetic speech through the air, which is not a person's
//! voice and is reported as such.
//!
//! ```text
//! voice_turn <config> [--conversation <id>] [--hold-ms <ms>] [--interrupt stop|mute]
//!            [-- <say.exe> <args...>]
//!
//! `--interrupt` sends `voice_stop` (or mutes) 1.5 s after the reply starts
//! being spoken, and reports how long the Core took to leave `speaking`.
//! ```

use std::path::PathBuf;
use std::time::{Duration, Instant};

use jarvis_core::config::Config;
use jarvis_core::rpc::Endpoint;
use jarvis_core::rpc::client::Client;
use jarvis_protocol::{ChatLanguage, ConversationId, PressId, RpcRequest, RpcResponse, VoiceState};

async fn call(client: &mut Client, request: RpcRequest) -> Result<RpcResponse, String> {
    match client.call(&request).await.map_err(|e| e.to_string())? {
        RpcResponse::Error(error) => Err(error.to_string()),
        other => Ok(other),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let config = PathBuf::from(args.next().ok_or("usage: voice_turn <config> ...")?);
    let mut conversation: Option<ConversationId> = None;
    let mut hold = Duration::from_millis(6000);
    let mut speaker: Vec<String> = Vec::new();
    let mut interrupt: Option<String> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--conversation" => {
                let id = args.next().ok_or("--conversation needs an id")?;
                conversation = Some(ConversationId::try_from(id).map_err(|e| e.to_string())?);
            }
            "--hold-ms" => {
                let ms: u64 = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or("--hold-ms needs a number")?;
                hold = Duration::from_millis(ms);
            }
            "--interrupt" => interrupt = Some(args.next().ok_or("--interrupt needs stop|mute")?),
            "--" => speaker.extend(args.by_ref()),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let config = Config::load(&config).map_err(|e| e.to_string())?;
    let endpoint = Endpoint::from_config(&config.rpc);
    let mut client = Client::connect(&endpoint)
        .await
        .map_err(|e| e.to_string())?;

    let start = Instant::now();
    let stamp = |what: &str| println!("{:>6} ms  {what}", start.elapsed().as_millis());
    let press = PressId::new();
    call(&mut client, RpcRequest::VoiceListen { press }).await?;
    stamp("listening (push-to-talk pressed)");
    let pressed = Instant::now();
    if let Some((program, rest)) = speaker.split_first() {
        let status = std::process::Command::new(program)
            .args(rest)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_err(|e| format!("cannot run the speaker program: {e}"))?;
        stamp(&format!("question played ({status})"));
        tokio::time::sleep(Duration::from_millis(500)).await;
    } else {
        tokio::time::sleep(hold.saturating_sub(pressed.elapsed())).await;
    }
    let released = Instant::now();
    let RpcResponse::VoiceTurn(turn) = call(
        &mut client,
        RpcRequest::VoiceSubmit {
            press,
            conversation_id: conversation,
            language: ChatLanguage::Auto,
        },
    )
    .await?
    else {
        return Err("unexpected reply to voice_submit".into());
    };
    stamp(&format!(
        "released; heard {:?}: {:?}",
        turn.heard, turn.transcript
    ));
    let Some(chat) = turn.turn else {
        println!("nothing was heard; no message sent");
        return Ok(());
    };
    println!("conversation {}", chat.conversation_id);
    let mut cursor = 0;
    let mut reply = String::new();
    loop {
        let RpcResponse::ChatDelta(delta) = call(
            &mut client,
            RpcRequest::ChatPoll {
                turn_id: chat.turn_id,
                cursor,
                wait_ms: 2000,
            },
        )
        .await?
        else {
            return Err("unexpected reply to chat_poll".into());
        };
        if reply.is_empty() && !delta.text.is_empty() {
            stamp("first reply token");
        }
        reply.push_str(&delta.text);
        cursor = delta.next_cursor;
        if delta.status.is_final() {
            stamp(&format!("reply {}", delta.status.as_str()));
            break;
        }
    }
    println!("reply: {reply:?}");
    let mut spoke = false;
    let mut speaking_since: Option<Instant> = None;
    let mut interrupted: Option<Instant> = None;
    loop {
        let RpcResponse::Voice(view) = call(&mut client, RpcRequest::VoiceStatus {}).await? else {
            return Err("unexpected reply to voice_status".into());
        };
        if view.state == VoiceState::Speaking {
            spoke = true;
            let since = *speaking_since.get_or_insert_with(Instant::now);
            if let Some(how) = interrupt.as_deref()
                && interrupted.is_none()
                && since.elapsed() >= Duration::from_millis(1500)
            {
                let request = match how {
                    "mute" => RpcRequest::VoiceSetMuted { muted: true },
                    _ => RpcRequest::VoiceStop { press: None },
                };
                interrupted = Some(Instant::now());
                let RpcResponse::Voice(after) = call(&mut client, request).await? else {
                    return Err("unexpected reply to the interruption".into());
                };
                stamp(&format!("{how} sent; state now {:?}", after.state));
            }
        } else {
            if let Some(at) = interrupted {
                println!(
                    "speech ended {} ms after the interruption",
                    at.elapsed().as_millis()
                );
            }
            stamp(&format!("voice {:?}", view.state));
            if let Some(stats) = view.last_turn {
                println!(
                    "stats: audio {} ms, stt {} ms, heard {:?}, voice {:?}, \
                     release to first audio {:?} ms, spoken {spoke}",
                    stats.audio_ms, stats.stt_ms, stats.heard, stats.profile, stats.first_audio_ms
                );
            }
            println!(
                "devices: in {:?} / out {:?}; helper load {:?} ms",
                view.input, view.output, view.load_ms
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    println!("release to end: {} ms", released.elapsed().as_millis());
    Ok(())
}
