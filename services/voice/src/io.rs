//! The helper's stdio framing: bounded input lines and one serialised
//! writer for every frame sent to the Core.

use std::io::{self, BufRead, Write};
use std::sync::Mutex;

use jarvis_protocol::{MAX_VOICE_FRAME_BYTES, VoiceToCore, encode_voice_to_core};

/// Longest `Failed` message, in characters.
const MAX_MESSAGE_CHARS: usize = 300;

/// One input line.
#[derive(Debug, PartialEq, Eq)]
pub enum Frame {
    Line(Vec<u8>),
    /// The line passed `MAX_VOICE_FRAME_BYTES` without a newline. Reading
    /// stops there, so a peer cannot make the helper buffer without bound.
    TooLong,
    Eof,
}

/// Reads one newline-terminated line of at most `MAX_VOICE_FRAME_BYTES`.
pub fn read_frame<R: BufRead>(reader: &mut R) -> io::Result<Frame> {
    let mut line = Vec::new();
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return Ok(if line.is_empty() {
                Frame::Eof
            } else {
                Frame::Line(line)
            });
        }
        let newline = chunk.iter().position(|b| *b == b'\n');
        let take = newline.unwrap_or(chunk.len());
        if line.len() + take > MAX_VOICE_FRAME_BYTES {
            return Ok(Frame::TooLong);
        }
        line.extend_from_slice(&chunk[..take]);
        reader.consume(take + usize::from(newline.is_some()));
        if newline.is_some() {
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(Frame::Line(line));
        }
    }
}

/// A `Failed` frame with a short, control-free message.
pub fn failed(message: &str, fatal: bool) -> VoiceToCore {
    let message: String = message
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_MESSAGE_CHARS)
        .collect();
    VoiceToCore::Failed { message, fatal }
}

/// The only writer of protocol frames. Threads share it; the mutex keeps
/// frames whole and ordered.
pub struct Out {
    sink: Mutex<Box<dyn Write + Send>>,
}

impl std::fmt::Debug for Out {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Out").finish_non_exhaustive()
    }
}

impl Out {
    pub fn new(sink: impl Write + Send + 'static) -> Self {
        Self {
            sink: Mutex::new(Box::new(sink)),
        }
    }

    pub fn stdout() -> Self {
        Self::new(io::stdout())
    }

    /// Encodes, appends a newline and flushes. A frame that would exceed
    /// the limit is replaced by a non-fatal `Failed`. If stdout is gone the
    /// Core is gone too, so the helper exits.
    pub fn send(&self, message: &VoiceToCore) {
        let mut bytes = match encode_voice_to_core(message) {
            Ok(bytes) if bytes.len() <= MAX_VOICE_FRAME_BYTES => bytes,
            _ => match encode_voice_to_core(&failed("reply too large to send", false)) {
                Ok(bytes) => bytes,
                Err(_) => return,
            },
        };
        bytes.push(b'\n');
        let mut sink = self
            .sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sink.write_all(&bytes).and_then(|()| sink.flush()).is_err() {
            std::process::exit(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Arc;

    use super::*;

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn lines_are_split_and_eof_is_reported() {
        let mut input = Cursor::new(b"one\r\ntwo\nlast".to_vec());
        assert_eq!(
            read_frame(&mut input).unwrap(),
            Frame::Line(b"one".to_vec())
        );
        assert_eq!(
            read_frame(&mut input).unwrap(),
            Frame::Line(b"two".to_vec())
        );
        assert_eq!(
            read_frame(&mut input).unwrap(),
            Frame::Line(b"last".to_vec())
        );
        assert_eq!(read_frame(&mut input).unwrap(), Frame::Eof);
    }

    #[test]
    fn a_line_at_the_limit_is_read_and_one_byte_more_is_not() {
        let mut ok = vec![b'a'; MAX_VOICE_FRAME_BYTES];
        ok.push(b'\n');
        let frame = read_frame(&mut Cursor::new(ok)).unwrap();
        assert!(matches!(frame, Frame::Line(line) if line.len() == MAX_VOICE_FRAME_BYTES));
        let mut long = vec![b'a'; MAX_VOICE_FRAME_BYTES + 1];
        long.push(b'\n');
        assert_eq!(read_frame(&mut Cursor::new(long)).unwrap(), Frame::TooLong);
    }

    #[test]
    fn an_endless_line_stops_at_the_limit() {
        // Small buffer so the check runs across many fill_buf calls.
        let data = vec![b'a'; MAX_VOICE_FRAME_BYTES * 4];
        let mut reader = io::BufReader::with_capacity(512, Cursor::new(data));
        assert_eq!(read_frame(&mut reader).unwrap(), Frame::TooLong);
    }

    #[test]
    fn frames_are_single_lines_and_failed_messages_are_bounded() {
        let capture = Capture::default();
        let out = Out::new(capture.clone());
        out.send(&VoiceToCore::Silenced {});
        out.send(&failed(&format!("bad\n{}", "x".repeat(1000)), false));
        let written = capture.0.lock().unwrap().clone();
        let text = String::from_utf8(written).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], r#"{"voice":1,"type":"silenced"}"#);
        let VoiceToCore::Failed { message, fatal } =
            jarvis_protocol::decode_voice_to_core(lines[1].as_bytes()).unwrap()
        else {
            panic!("expected failed");
        };
        assert!(!fatal);
        assert_eq!(message.chars().count(), MAX_MESSAGE_CHARS);
        assert!(!message.contains('\n'));
    }

    #[test]
    fn an_oversized_reply_becomes_a_failure() {
        let capture = Capture::default();
        let out = Out::new(capture.clone());
        out.send(&VoiceToCore::Transcript {
            text: "a".repeat(MAX_VOICE_FRAME_BYTES),
            audio_ms: 1,
            stt_ms: 1,
        });
        let text = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(text.len() <= MAX_VOICE_FRAME_BYTES + 1);
        assert!(text.contains(r#""type":"failed""#));
    }
}
