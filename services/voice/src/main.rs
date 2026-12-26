//! The voice helper process. stdout carries protocol frames only; stderr is
//! a free-form log the Core keeps the tail of.

fn main() {
    // `exit` rather than returning: capture and playback threads own
    // devices and must not keep the process alive once the Core is gone.
    std::process::exit(jarvis_voice::service::run());
}
