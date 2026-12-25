//! Push-to-talk through the real Core (ADR 0025), with
//! `examples/fake_voice_helper.rs` in place of `jarvis-voice` and
//! `examples/fake_model_server.rs` in place of `llama-server`. CI has no
//! microphone; these tests cover the broker: the state it reports, what
//! reaches the model, which voice speaks, and how failures end.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use jarvis_core::config::{Config, SpeechEngine, SpeechModel};
use jarvis_core::rpc::Endpoint;
use jarvis_core::store::text_sha256;
use jarvis_core::voice::pin_digest;
use jarvis_protocol::{PressId, TaskId};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

const CORE: &str = env!("CARGO_BIN_EXE_jarvis-core");
const WAIT: Duration = Duration::from_secs(30);

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .to_path_buf()
}

fn python() -> String {
    std::env::var("JARVIS_TEST_PYTHON").unwrap_or_else(|_| "python3".to_owned())
}

// The talk control's requests. Each press has its own identifier, which its
// release repeats.

fn press() -> PressId {
    PressId::new()
}

fn listen(press: PressId) -> Value {
    json!({"type": "voice_listen", "press": press})
}

fn submit(press: PressId, language: &str) -> Value {
    json!({"type": "voice_submit", "press": press, "conversation_id": null, "language": language})
}

/// A stop that names no press: Escape, or the Stop button.
fn stop() -> Value {
    json!({"type": "voice_stop", "press": null})
}

/// `cargo test` builds the examples next to the test binaries' directory.
fn example(name: &str) -> PathBuf {
    let core = Path::new(CORE);
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let path = core.parent().unwrap().join("examples").join(file);
    assert!(
        path.exists(),
        "build the examples first (`cargo test` without `--test`, or `cargo build --examples`): {}",
        path.display()
    );
    path
}

/// A model folder holding the files `engine` loads, and its pin.
fn model(dir: &Path, engine: SpeechEngine, file: Option<&str>, lang: Option<&str>) -> String {
    std::fs::create_dir_all(dir).unwrap();
    let model = SpeechModel {
        engine,
        dir: dir.to_path_buf(),
        file: file.map(str::to_owned),
        lang: lang.map(str::to_owned),
        speaker: 0,
        sha256: String::new(),
    };
    for name in model.files() {
        std::fs::write(dir.join(&name), format!("stand-in {name}")).unwrap();
    }
    pin_digest(&model).unwrap()
}

/// The scenario of a Core whose configuration has no `[voice]` section.
const UNCONFIGURED: &str = "unconfigured";

struct Voice {
    dir: tempfile::TempDir,
    endpoint: Endpoint,
    core: Child,
    runtime: tokio::runtime::Runtime,
}

impl Voice {
    /// A Core whose fake helper plays `scenario`. With `corrupt`, the
    /// Whisper folder's pin does not match its files.
    fn start(scenario: &str, corrupt: bool) -> Self {
        Self::start_with(scenario, corrupt, true, None)
    }

    /// Without `portuguese`, the configuration has no European Portuguese voice.
    /// With `game`, the governor watches for a process of that name.
    fn start_with(scenario: &str, corrupt: bool, portuguese: bool, game: Option<&str>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let gguf = dir.path().join("model.gguf");
        std::fs::write(&gguf, b"not a model").unwrap();
        let stt = dir.path().join("stt");
        let mut stt_pin = model(&stt, SpeechEngine::Whisper, Some(scenario), None);
        if corrupt {
            stt_pin = "0".repeat(64);
        }
        let donna = dir.path().join("donna");
        let donna_pin = model(&donna, SpeechEngine::Kokoro, None, Some("en-us"));
        let sofia = dir.path().join("sofia");
        let sofia_pin = model(&sofia, SpeechEngine::Kokoro, None, Some("en-us"));
        let mut text = format!(
            r#"
database = {database:?}

[worker]
program = {python:?}
args = ["-m", "jarvis_worker"]
cwd = {cwd:?}

[fixtures]
root = {fixtures:?}

[workspace]
root = {workspace:?}

[rpc]
socket = {socket:?}
pipe = {pipe:?}
allow_shutdown = true

[policy]
"system.info" = "allow"

[inference]
server = {server:?}
persona = {persona:?}
chat_database = {chats:?}
context_size = 4096
max_reply_tokens = 256
load_on_start = false
load_timeout_ms = 20000
reply_timeout_ms = 60000

[inference.primary]
name = "fake"
path = {gguf:?}
sha256 = {gguf_sha:?}
gpu_layers = 0

[voice]
helper = {helper:?}
load_timeout_ms = 10000
max_listen_ms = 5000

[voice.stt]
engine = "whisper"
dir = {stt:?}
file = {scenario:?}
sha256 = {stt_pin:?}

[voice.donna]
engine = "kokoro"
dir = {donna:?}
lang = "en-us"
sha256 = {donna_pin:?}

[voice.sofia]
engine = "kokoro"
dir = {sofia:?}
lang = "en-us"
sha256 = {sofia_pin:?}
"#,
            database = dir.path().join("jarvis.db"),
            python = python(),
            cwd = repo().join("services/intelligence-python/src"),
            fixtures = repo().join("tests/fixtures/files"),
            workspace = dir.path().join("workspace"),
            socket = dir.path().join("rpc").join("jarvis.sock"),
            pipe = format!("jarvis-voice-test-{}", TaskId::new()),
            server = example("fake_model_server"),
            persona = repo().join("config/donna/persona.md"),
            chats = dir.path().join("chat.db"),
            gguf_sha = text_sha256("not a model").as_str(),
            helper = example("fake_voice_helper"),
        );
        if scenario == UNCONFIGURED {
            let at = text.find("[voice]").unwrap();
            text.truncate(at);
        } else if !portuguese {
            let at = text.find("[voice.sofia]").unwrap();
            text.truncate(at);
        }
        if let Some(game) = game {
            // A reading slower than `poll_ms` counts as failed and holds voice
            // as a game does, so allow one far longer than a busy machine needs.
            text.push_str(&format!(
                "
[governor]
enabled = true
processes = [{game:?}]
poll_ms = 2000
resume_delay_ms = 0
"
            ));
        }
        let config = dir.path().join("jarvis.toml");
        std::fs::write(&config, text).unwrap();
        let endpoint = Endpoint::from_config(&Config::load(&config).unwrap().rpc);
        let log = std::fs::File::create(dir.path().join("core.log")).unwrap();
        let mut core = Command::new(CORE)
            .args(["serve", "--config"])
            .arg(&config)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(log)
            .spawn()
            .unwrap();
        let stdout = core.stdout.take().unwrap();
        let (lines, ready) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if lines.send(line).is_err() {
                    return;
                }
            }
        });
        let first = ready.recv_timeout(WAIT);
        let voice = Self {
            dir,
            endpoint,
            core,
            runtime: tokio::runtime::Runtime::new().unwrap(),
        };
        assert!(
            first.as_deref().is_ok_and(|l| l.starts_with("ready ")),
            "the Core did not become ready: {}",
            voice.log()
        );
        voice
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("core.log")).unwrap_or_default()
    }

    fn call(&self, mut request: Value) -> Value {
        request["rpc"] = json!(jarvis_protocol::RpcVersion::CURRENT.0);
        let frame = request.to_string();
        self.runtime.block_on(async {
            let stream = jarvis_core::rpc::transport::connect(&self.endpoint)
                .await
                .unwrap();
            let (reader, mut writer) = tokio::io::split(stream);
            writer.write_all(frame.as_bytes()).await.unwrap();
            writer.write_all(b"\n").await.unwrap();
            let mut lines = tokio::io::BufReader::new(reader).lines();
            let line = tokio::time::timeout(WAIT, lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            serde_json::from_str(&line).unwrap()
        })
    }

    /// The commands the fake helper has received, in order.
    fn commands(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("helper.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Wait until the voice reports `state`.
    fn reach(&self, state: &str) {
        let deadline = Instant::now() + WAIT;
        while self.status()["state"] != state {
            assert!(Instant::now() < deadline, "never {state}: {}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn status(&self) -> Value {
        let view = self.call(json!({"type": "voice_status"}));
        assert_eq!(view["type"], "voice", "{view}");
        view
    }

    /// Wait until the voice leaves `state`.
    fn settle(&self, state: &str) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let view = self.status();
            if view["state"] != state {
                return view;
            }
            assert!(Instant::now() < deadline, "stuck {state}: {}", self.log());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Hold and release push-to-talk.
    fn talk(&self, language: &str) -> Value {
        let press = press();
        let listening = self.call(listen(press));
        assert_eq!(listening["state"], "listening", "{listening}");
        self.call(submit(press, language))
    }

    fn reply(&self, turn: &str) -> Value {
        let deadline = Instant::now() + WAIT;
        let mut cursor = 0;
        loop {
            let delta = self.call(json!({
                "type": "chat_poll", "turn_id": turn, "cursor": cursor, "wait_ms": 2000
            }));
            cursor = delta["next_cursor"].as_u64().unwrap();
            if delta["status"] != "streaming" {
                return delta;
            }
            assert!(Instant::now() < deadline, "the reply never ended");
        }
    }
}

impl Drop for Voice {
    fn drop(&mut self) {
        let _ = self.call(json!({"type": "shutdown"}));
        let deadline = Instant::now() + WAIT;
        while self.core.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.core.kill();
        let _ = self.core.wait();
    }
}

#[test]
fn a_spoken_question_becomes_a_message_and_its_reply_is_spoken() {
    let voice = Voice::start("en", false);
    assert_eq!(
        voice.status()["state"],
        "off",
        "the helper starts on first use"
    );
    let turn = voice.talk("pt_pt");
    assert_eq!(turn["type"], "voice_turn", "{turn}");
    assert_eq!(turn["transcript"], "What meetings do I have tomorrow?");
    assert_eq!(turn["heard"], "en");
    let delta = voice.reply(turn["turn"]["turn_id"].as_str().unwrap());
    assert_eq!(delta["status"], "complete", "{delta}");
    let view = voice.settle("speaking");
    assert_eq!(view["state"], "ready", "{view}");
    // English was heard, so Donna answered although the setting is pt_pt.
    assert_eq!(view["last_turn"]["profile"], "donna", "{view}");
    assert!(view["last_turn"]["first_audio_ms"].is_u64(), "{view}");
    assert_eq!(view["input"], "Test microphone");

    // The transcript is the person's message in the conversation.
    let id = turn["turn"]["conversation_id"].as_str().unwrap();
    let conversation = voice.call(json!({"type": "get_conversation", "conversation_id": id}));
    assert_eq!(
        conversation["messages"][0]["content"],
        "What meetings do I have tomorrow?"
    );
}

#[test]
fn portuguese_is_answered_by_sofia_and_muted_replies_are_not_spoken() {
    let voice = Voice::start("pt", false);
    let turn = voice.talk("auto");
    assert_eq!(turn["heard"], "pt_pt", "{turn}");
    voice.reply(turn["turn"]["turn_id"].as_str().unwrap());
    let view = voice.settle("speaking");
    assert_eq!(view["last_turn"]["profile"], "sofia", "{view}");

    let muted = voice.call(json!({"type": "voice_set_muted", "muted": true}));
    assert_eq!(muted["muted"], true);
    let turn = voice.talk("auto");
    voice.reply(turn["turn"]["turn_id"].as_str().unwrap());
    let view = voice.status();
    assert_eq!(view["state"], "ready", "{view}");
    assert!(
        view["last_turn"]["profile"].is_null(),
        "nothing was said: {view}"
    );
}

#[test]
fn nothing_heard_sends_nothing_and_a_release_without_a_press_is_refused() {
    let voice = Voice::start("silent", false);
    let early = voice.call(submit(press(), "en"));
    assert_eq!(early["code"], "conflict", "{early}");
    let turn = voice.talk("en");
    assert_eq!(turn["transcript"], "");
    assert!(turn["turn"].is_null(), "{turn}");
    let none = voice.call(json!({"type": "list_conversations", "query": null, "limit": 10}));
    assert_eq!(none["conversations"].as_array().unwrap().len(), 0);
}

/// Voice is opt-in (ADR 0025): without `[voice]` every operation is refused
/// and the helper never runs.
#[test]
fn without_configuration_every_voice_request_is_refused() {
    let voice = Voice::start(UNCONFIGURED, false);
    let press = press();
    for request in [
        json!({"type": "voice_status"}),
        listen(press),
        submit(press, "en"),
        stop(),
        json!({"type": "voice_set_muted", "muted": true}),
    ] {
        let refused = voice.call(request);
        assert_eq!(refused["type"], "error", "{refused}");
        assert_eq!(refused["code"], "unavailable", "{refused}");
        assert_eq!(refused["message"], "voice is not configured", "{refused}");
    }
    assert!(voice.commands().is_empty());
}

#[test]
fn stop_closes_the_microphone_without_sending() {
    let voice = Voice::start("en", false);
    assert_eq!(voice.call(listen(press()))["state"], "listening");
    assert_eq!(voice.call(stop())["state"], "ready");
    let late = voice.call(submit(press(), "en"));
    assert_eq!(late["code"], "conflict", "{late}");
}

#[test]
fn a_microphone_left_open_is_closed_at_the_capture_limit() {
    let voice = Voice::start("en", false);
    assert_eq!(voice.call(listen(press()))["state"], "listening");
    // max_listen_ms is 5 s; the Core closes it 2 s after that.
    std::thread::sleep(Duration::from_secs(8));
    let view = voice.status();
    assert_eq!(view["state"], "ready", "{view}");
    assert!(
        view["last_error"]
            .as_str()
            .unwrap()
            .contains("nothing was sent")
    );
}

#[test]
fn a_reply_that_cannot_be_spoken_ends_with_a_reason() {
    let voice = Voice::start("mute", false);
    let turn = voice.talk("en");
    voice.reply(turn["turn"]["turn_id"].as_str().unwrap());
    let view = voice.settle("speaking");
    assert_eq!(view["state"], "ready", "{view}");
    assert!(view["last_error"].is_string(), "{view}");
}

#[test]
fn a_helper_that_dies_is_reported_and_replaced() {
    let voice = Voice::start("die", false);
    let turn = voice.talk("en");
    assert_eq!(turn["type"], "error", "{turn}");
    assert_eq!(voice.status()["state"], "failed");
    // The next press starts a new helper.
    assert_eq!(voice.call(listen(press()))["state"], "listening");
}

#[test]
fn a_model_that_does_not_match_its_pin_is_never_loaded() {
    let voice = Voice::start("en", true);
    let refused = voice.call(listen(press()));
    assert_eq!(refused["code"], "unavailable", "{refused}");
    assert!(
        refused["message"].as_str().unwrap().contains("sha256"),
        "{refused}"
    );
    assert_eq!(voice.status()["state"], "failed");
}

#[test]
fn without_a_portuguese_voice_portuguese_replies_are_shown_not_spoken() {
    let voice = Voice::start_with("pt", false, false, None);
    let turn = voice.talk("auto");
    assert_eq!(turn["heard"], "pt_pt", "{turn}");
    let delta = voice.reply(turn["turn"]["turn_id"].as_str().unwrap());
    assert_eq!(delta["status"], "complete", "{delta}");
    let view = voice.settle("speaking");
    assert_eq!(view["state"], "ready", "{view}");
    assert!(
        view["last_turn"]["profile"].is_null(),
        "nothing was said: {view}"
    );
    assert!(view["last_error"].is_null(), "{view}");
}

#[test]
fn a_game_stops_the_helper_and_voice_returns_after_it() {
    // A copy of the fake helper, renamed, plays the game: it waits on its
    // standard input until it is killed. The process list is the whole
    // system's, so the name is this run's own (Linux compares 15 bytes).
    let name = format!(
        "vgame{}{}",
        std::process::id(),
        std::env::consts::EXE_SUFFIX
    );
    let voice = Voice::start_with("en", false, true, Some(&name));
    let first = voice.call(listen(press()));
    assert_eq!(first["state"], "listening", "{first}");
    voice.call(stop());

    let game_exe = voice.dir.path().join(&name);
    std::fs::copy(example("fake_voice_helper"), &game_exe).unwrap();
    let mut game = Command::new(&game_exe)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let paused = voice.settle("ready");
    assert_eq!(paused["state"], "paused_for_game", "{paused}");
    let refused = voice.call(listen(press()));
    assert_eq!(refused["code"], "unavailable", "{refused}");

    game.kill().unwrap();
    game.wait().unwrap();
    let after = voice.settle("paused_for_game");
    assert_eq!(
        after["state"], "off",
        "the helper starts again on the next press: {after}"
    );
    assert_eq!(voice.call(listen(press()))["state"], "listening");
}

#[test]
fn a_release_while_the_models_load_keeps_the_microphone_closed() {
    let held = press();
    for release in [
        stop(),
        json!({"type": "voice_stop", "press": held}),
        submit(held, "en"),
    ] {
        let voice = Voice::start("slow", false);
        std::thread::scope(|scope| {
            let pressed = scope.spawn(|| voice.call(listen(held)));
            voice.reach("loading");
            voice.call(release.clone());
            let view = pressed.join().unwrap();
            assert_eq!(view["state"], "ready", "{view}");
        });
        assert_eq!(voice.commands(), ["configure"], "{release}");
        // The next press opens it as usual.
        let next = voice.call(listen(press()));
        assert_eq!(next["state"], "listening", "{next}");
    }
}

#[test]
fn a_release_that_overtakes_its_press_keeps_the_microphone_closed() {
    let voice = Voice::start("en", false);
    for end in ["stop", "submit"] {
        let held = press();
        // The release is served first, as it can be on another connection.
        if end == "stop" {
            voice.call(json!({"type": "voice_stop", "press": held}));
        } else {
            let early = voice.call(submit(held, "en"));
            assert_eq!(early["code"], "conflict", "{early}");
        }
        let late = voice.call(listen(held));
        assert_eq!(late["state"], "off", "{end}: {late}");
    }
    assert!(
        voice.commands().is_empty(),
        "the helper was never needed: {:?}",
        voice.commands()
    );
    assert_eq!(voice.call(listen(press()))["state"], "listening");
}

#[test]
fn the_microphone_is_not_reported_closed_while_it_is_being_opened() {
    let voice = Voice::start("sluggish", false);
    std::thread::scope(|scope| {
        let pressed = scope.spawn(|| voice.call(listen(press())));
        let deadline = Instant::now() + WAIT;
        while !voice.commands().iter().any(|c| c == "listen") {
            assert!(Instant::now() < deadline, "never asked: {}", voice.log());
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(voice.status()["state"], "listening");
        assert_eq!(pressed.join().unwrap()["state"], "listening");
    });
}

#[test]
fn an_unrelated_failure_while_opening_does_not_leave_the_microphone_open() {
    let voice = Voice::start("stray", false);
    let refused = voice.call(listen(press()));
    assert_eq!(refused["code"], "unavailable", "{refused}");
    assert_eq!(voice.commands(), ["configure", "listen", "discard"]);
    assert_eq!(voice.status()["state"], "ready");
}

#[test]
fn an_unrelated_failure_while_closing_is_not_taken_as_the_answer() {
    let voice = Voice::start("noisy", false);
    voice.call(listen(press()));
    let view = voice.call(stop());
    assert_eq!(view["state"], "ready", "{view}");
    assert!(view["last_error"].is_null(), "{view}");
}

#[test]
fn a_helper_that_does_not_confirm_the_microphone_closed_is_stopped() {
    let voice = Voice::start("deaf", false);
    voice.call(listen(press()));
    let view = voice.call(stop());
    assert_eq!(view["state"], "failed", "{view}");

    // The same at the capture limit (max_listen_ms is 5 s, plus 2 s).
    voice.call(listen(press()));
    std::thread::sleep(Duration::from_secs(8));
    let view = voice.status();
    assert_eq!(view["state"], "failed", "{view}");
    let commands = voice.commands();
    assert_eq!(
        commands.iter().filter(|c| *c == "configure").count(),
        2,
        "each helper was replaced: {commands:?}"
    );
}

#[test]
fn a_helper_the_core_can_no_longer_hear_is_stopped_on_release() {
    let voice = Voice::start("babble", false);
    voice.call(listen(press()));
    // Let the Core read the broken frame.
    std::thread::sleep(Duration::from_millis(500));
    let view = voice.call(stop());
    assert_eq!(view["state"], "failed", "{view}");
}

#[test]
fn cancelling_a_reply_stops_it_being_spoken() {
    let voice = Voice::start("long", false);
    let turn = voice.talk("en");
    let id = turn["turn"]["turn_id"].as_str().unwrap().to_owned();
    // Let some text arrive, short of a sentence.
    std::thread::sleep(Duration::from_millis(500));
    voice.call(json!({"type": "chat_cancel", "turn_id": id}));
    let view = voice.settle("speaking");
    assert_eq!(view["state"], "ready", "{view}");
    assert!(view["last_error"].is_null(), "{view}");
    assert_eq!(
        voice.commands(),
        ["configure", "listen", "transcribe", "silence"]
    );
}

#[test]
fn cancelling_a_written_reply_stops_it_being_spoken() {
    let voice = Voice::start("drawl", false);
    let turn = voice.talk("en");
    let id = turn["turn"]["turn_id"].as_str().unwrap().to_owned();
    assert_eq!(voice.reply(&id)["status"], "complete");
    let deadline = Instant::now() + WAIT;
    while !voice.commands().iter().any(|c| c == "speak") {
        assert!(Instant::now() < deadline, "never spoke: {}", voice.log());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(voice.status()["state"], "speaking");

    voice.call(json!({"type": "chat_cancel", "turn_id": id}));
    let view = voice.settle("speaking");
    assert_eq!(view["state"], "ready", "{view}");
    assert_eq!(voice.commands().last().unwrap(), "silence");
}

#[test]
fn cancelling_a_reply_does_not_wait_for_the_speakers() {
    let voice = Voice::start("tardy", false);
    let turn = voice.talk("en");
    let id = turn["turn"]["turn_id"].as_str().unwrap().to_owned();
    std::thread::sleep(Duration::from_millis(500));
    let asked = Instant::now();
    let delta = voice.call(json!({"type": "chat_cancel", "turn_id": id}));
    // The helper takes 6 s to fall silent; the model must not wait for it.
    assert!(
        asked.elapsed() < Duration::from_secs(4),
        "{:?}",
        asked.elapsed()
    );
    assert_eq!(delta["status"], "cancelled", "{delta}");
    let view = voice.settle("speaking");
    assert_eq!(view["state"], "ready", "{view}");
    assert_eq!(
        voice.commands(),
        ["configure", "listen", "transcribe", "silence"]
    );
}

#[test]
fn a_release_while_the_helper_is_busy_keeps_the_microphone_closed() {
    let voice = Voice::start("tardy", false);
    let turn = voice.talk("en");
    let id = turn["turn"]["turn_id"].as_str().unwrap().to_owned();
    std::thread::sleep(Duration::from_millis(500));
    voice.call(json!({"type": "chat_cancel", "turn_id": id}));
    // The helper takes 6 s to fall silent, and the next request waits for it.
    let deadline = Instant::now() + WAIT;
    while !voice.commands().iter().any(|c| c == "silence") {
        assert!(Instant::now() < deadline, "never silenced: {}", voice.log());
        std::thread::sleep(Duration::from_millis(20));
    }
    let held = press();
    std::thread::scope(|scope| {
        let pressed = scope.spawn(|| voice.call(listen(held)));
        voice.reach("listening");
        voice.call(json!({"type": "voice_stop", "press": held}));
        let view = pressed.join().unwrap();
        assert_eq!(view["state"], "ready", "{view}");
    });
    assert_eq!(
        voice.commands(),
        ["configure", "listen", "transcribe", "silence"]
    );
}

#[test]
fn a_release_of_another_press_closes_the_microphone_and_sends_nothing() {
    let voice = Voice::start("en", false);
    assert_eq!(voice.call(listen(press()))["state"], "listening");
    let other = voice.call(submit(press(), "en"));
    assert_eq!(other["code"], "conflict", "{other}");
    assert_eq!(voice.commands(), ["configure", "listen", "discard"]);
    assert_eq!(voice.status()["state"], "ready");
    let none = voice.call(json!({"type": "list_conversations", "query": null, "limit": 10}));
    assert_eq!(none["conversations"].as_array().unwrap().len(), 0);
    // The next press and its release work as usual.
    assert!(voice.talk("en")["turn"].is_object());
}

#[test]
fn a_press_while_another_holds_the_microphone_closes_it_first() {
    let voice = Voice::start("en", false);
    let (first, second) = (press(), press());
    assert_eq!(voice.call(listen(first))["state"], "listening");
    assert_eq!(voice.call(listen(second))["state"], "listening");
    assert_eq!(
        voice.commands(),
        ["configure", "listen", "discard", "listen"]
    );
    assert!(voice.call(submit(second, "en"))["turn"].is_object());
}

#[test]
fn a_press_released_twice_takes_one_place_in_the_memory_of_releases() {
    let voice = Voice::start("en", false);
    let first = press();
    voice.call(json!({"type": "voice_stop", "press": first}));
    let second = press();
    // As many releases as the Core remembers, all of one other press.
    for _ in 0..32 {
        voice.call(json!({"type": "voice_stop", "press": second}));
    }
    let late = voice.call(listen(first));
    assert_eq!(late["state"], "off", "{late}");
}
