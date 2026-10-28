//! Donna's voice helper (ADR 0025): push-to-talk capture, speech recognition
//! and synthesis in one process the Core starts, stops and supervises.

// Tests may unwrap; production code may not.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod audio;
pub mod device;
pub mod engine;
pub mod io;
pub mod service;
pub mod speaker;
