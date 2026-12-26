//! Turning a reply into speech, and deciding which language was spoken.
//!
//! The model writes Markdown for a screen. Before a reply is said, code is
//! left out, formatting marks are removed and the text is cut into
//! sentences, so that the first sentence can be spoken while the model is
//! still writing the rest. The language checks are word lists for the two
//! languages Donna speaks; they decide between English and European
//! Portuguese, nothing more.

use jarvis_protocol::{ChatLanguage, HeardLanguage, VoiceId};

/// Text shorter than this is held back until more arrives, unless the reply
/// has ended, so that "Ok." is not synthesised on its own.
const MIN_SENTENCE_CHARS: usize = 24;
/// Until the first piece is out, a clause this long is spoken on its own
/// rather than waiting for the end of its sentence.
const FIRST_CLAUSE_CHARS: usize = 40;
/// A sentence without punctuation is cut at a space once it is this long.
const MAX_SENTENCE_CHARS: usize = 280;

/// Cuts streamed reply text into sentences ready to be spoken.
#[derive(Debug, Default)]
pub struct SentenceSplitter {
    /// Raw text not yet looked at.
    pending: String,
    /// Inside a fenced code block, which is not spoken.
    in_code: bool,
    carry: String,
    /// Something has been handed out already. Until then the first piece
    /// may end at a clause, so the voice starts sooner.
    started: bool,
}

impl SentenceSplitter {
    /// Add text as the model writes it; returns the sentences now complete.
    pub fn push(&mut self, text: &str) -> Vec<String> {
        self.pending.push_str(text);
        self.take(false)
    }

    /// The reply has ended: everything left.
    pub fn finish(&mut self) -> Vec<String> {
        self.take(true)
    }

    fn take(&mut self, end: bool) -> Vec<String> {
        // Cleaned text held back from an earlier call because it was short.
        let mut spoken = std::mem::take(&mut self.carry);
        let add = |spoken: &mut String, text: &str, close: bool| {
            let clean = clean_line(text);
            if clean.is_empty() {
                return;
            }
            if !spoken.is_empty() {
                spoken.push(' ');
            }
            spoken.push_str(&clean);
            // A line break ends a sentence (lists, headings).
            if close && !ends_sentence(&clean) {
                spoken.push('.');
            }
        };
        // Whole lines first: code fences are recognised line by line.
        while let Some(newline) = self.pending.find('\n') {
            let line: String = self.pending.drain(..=newline).collect();
            if line.trim_start().starts_with("```") {
                self.in_code = !self.in_code;
            } else if !self.in_code {
                add(&mut spoken, &line, true);
            }
        }
        // Then the complete sentences of the unfinished line, unless it may
        // be the start of a code fence.
        let fence = self.pending.trim_start().starts_with('`');
        if end {
            if !self.in_code && !fence {
                add(&mut spoken, &self.pending, false);
            }
            self.pending.clear();
        } else if !self.in_code
            && !fence
            && let Some(cut) = last_boundary(&self.pending).or_else(|| {
                (!self.started && spoken.is_empty() && self.carry_is_empty())
                    .then(|| first_clause(&self.pending))
                    .flatten()
            })
        {
            let done: String = self.pending.drain(..cut).collect();
            add(&mut spoken, &done, false);
        }
        // Merge short sentences forward so tiny fragments are not spoken alone.
        let mut out = Vec::new();
        let mut merged = String::new();
        for sentence in split_sentences(&spoken) {
            if !merged.is_empty() {
                merged.push(' ');
            }
            merged.push_str(&sentence);
            if merged.chars().count() >= MIN_SENTENCE_CHARS {
                out.push(std::mem::take(&mut merged));
            }
        }
        if end {
            if !merged.is_empty() {
                out.push(merged);
            }
        } else {
            self.carry = merged;
        }
        if !out.is_empty() {
            self.started = true;
        }
        out.into_iter().flat_map(|s| bound(&s)).collect()
    }

    fn carry_is_empty(&self) -> bool {
        self.carry.is_empty()
    }
}

/// The byte offset just past the last clause end (a comma, semicolon or
/// colon followed by a space) once the text is long enough to say alone.
fn first_clause(text: &str) -> Option<usize> {
    if text.chars().count() < FIRST_CLAUSE_CHARS {
        return None;
    }
    let mut last = None;
    let mut chars = text.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        if matches!(c, ',' | ';' | ':')
            && index >= MIN_SENTENCE_CHARS
            && chars.peek().is_some_and(|(_, next)| next.is_whitespace())
        {
            last = Some(index + c.len_utf8());
        }
    }
    last
}

/// The byte offset just past the last sentence end (punctuation followed by
/// a space) in `text`.
fn last_boundary(text: &str) -> Option<usize> {
    let mut last = None;
    let mut chars = text.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        if matches!(c, '.' | '!' | '?' | '…')
            && chars.peek().is_some_and(|(_, next)| next.is_whitespace())
        {
            last = Some(index + c.len_utf8());
        }
    }
    last
}

fn ends_sentence(text: &str) -> bool {
    text.trim_end().ends_with(['.', '!', '?', '…', ':', ';'])
}

/// Split on sentence punctuation followed by a space.
fn split_sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        current.push(c);
        let boundary = matches!(c, '.' | '!' | '?' | '…')
            && chars.peek().is_none_or(|next| next.is_whitespace());
        if boundary {
            let sentence = current.trim().to_owned();
            if !sentence.is_empty() {
                out.push(sentence);
            }
            current.clear();
        }
    }
    let rest = current.trim();
    if !rest.is_empty() {
        out.push(rest.to_owned());
    }
    out
}

/// Cut a very long sentence at spaces so each piece stays short to say.
fn bound(sentence: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for word in sentence.split_whitespace() {
        if current.chars().count() + word.chars().count() >= MAX_SENTENCE_CHARS {
            out.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// One line of Markdown as it should be said: headings, list marks,
/// emphasis, inline code marks and link targets removed.
fn clean_line(line: &str) -> String {
    let mut text = line.trim();
    text = text.trim_start_matches('#').trim_start();
    for mark in ["- ", "* ", "+ ", "> "] {
        if let Some(rest) = text.strip_prefix(mark) {
            text = rest;
        }
    }
    // "1. " and "1) " list numbers.
    let digits = text.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 && digits < 4 {
        let rest = &text[digits..];
        if let Some(rest) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            text = rest;
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' | '_' | '`' | '~' | '|' => {}
            // [text](target): keep the text, drop the target.
            ']' if chars.peek() == Some(&'(') => {
                for skipped in chars.by_ref() {
                    if skipped == ')' {
                        break;
                    }
                }
            }
            '[' => {}
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

const PT_WORDS: &[&str] = &[
    "não",
    "é",
    "são",
    "está",
    "estás",
    "estou",
    "que",
    "de",
    "do",
    "da",
    "dos",
    "das",
    "em",
    "no",
    "na",
    "um",
    "uma",
    "para",
    "com",
    "eu",
    "tu",
    "tens",
    "tenho",
    "isso",
    "isto",
    "olá",
    "obrigado",
    "obrigada",
    "qual",
    "quais",
    "como",
    "quando",
    "onde",
    "porque",
    "amanhã",
    "hoje",
    "sim",
    "também",
    "mas",
    "muito",
    "sobre",
    "pode",
    "podes",
    "fazer",
    "faz",
    "preciso",
    "quero",
    "queres",
    "ontem",
    "agora",
    "reunião",
    "reuniões",
    "lembra",
    "lembra-me",
    "diz",
    "diz-me",
    "bom",
    "boa",
    "dia",
    "noite",
    "ajuda",
    "ajudar",
    "mais",
    "já",
    "ainda",
    "aqui",
    "meu",
    "minha",
    "teu",
    "tua",
    "vou",
    "vais",
    "vai",
    "temos",
    "fala",
    "falar",
    "responde",
];
const EN_WORDS: &[&str] = &[
    "the", "is", "are", "you", "i", "to", "and", "of", "it", "what", "my", "me", "do", "does",
    "can", "how", "when", "where", "why", "please", "hello", "hi", "tomorrow", "today", "yes",
    "this", "that", "have", "with", "for", "about", "your", "was", "will", "would", "could",
    "should", "meeting", "meetings", "remind", "tell", "help", "need", "want", "now", "here",
    "there", "just", "not", "don't", "i'm", "it's", "what's", "speak", "answer", "reply", "an",
    "be", "on", "in", "at", "so", "we", "they", "good", "morning", "evening",
];

/// Whether `text` is English or Portuguese, by counting common words and
/// Portuguese letters. Too little evidence either way is `Unknown`.
pub fn classify(text: &str) -> HeardLanguage {
    let lower = text.to_lowercase();
    let mut pt = 0i32;
    let mut en = 0i32;
    for word in lower.split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '-')) {
        if word.is_empty() {
            continue;
        }
        if PT_WORDS.contains(&word) {
            pt += 2;
        }
        if EN_WORDS.contains(&word) {
            en += 2;
        }
    }
    pt += i32::try_from(
        lower
            .chars()
            .filter(|c| "ãõçâêôáéíóúà".contains(*c))
            .count(),
    )
    .unwrap_or(i32::MAX);
    if pt == 0 && en == 0 {
        return HeardLanguage::Unknown;
    }
    if pt >= en + 2 {
        HeardLanguage::PtPt
    } else if en >= pt + 2 {
        HeardLanguage::En
    } else {
        HeardLanguage::Unknown
    }
}

/// An explicit request in the utterance to answer in a given language, such
/// as "answer in English" or "responde em português". It wins over the
/// language that was heard.
pub fn requested_language(text: &str) -> Option<ChatLanguage> {
    let lower = text.to_lowercase();
    let english = [
        "in english",
        "em inglês",
        "em ingles",
        "fala inglês",
        "fala ingles",
        "speak english",
    ];
    let portuguese = [
        "in portuguese",
        "em português",
        "em portugues",
        "speak portuguese",
        "fala português",
        "fala portugues",
    ];
    if english.iter().any(|p| lower.contains(p)) {
        Some(ChatLanguage::En)
    } else if portuguese.iter().any(|p| lower.contains(p)) {
        Some(ChatLanguage::PtPt)
    } else {
        None
    }
}

/// The language the reply is asked for: an explicit request in what was
/// said, then the language that was heard, then the person's setting (for an
/// utterance too short or mixed to tell).
pub fn reply_language(
    setting: ChatLanguage,
    transcript: &str,
    heard: HeardLanguage,
) -> ChatLanguage {
    if let Some(requested) = requested_language(transcript) {
        return requested;
    }
    match heard {
        HeardLanguage::En => ChatLanguage::En,
        HeardLanguage::PtPt => ChatLanguage::PtPt,
        HeardLanguage::Other | HeardLanguage::Unknown => setting,
    }
}

/// Which voice says a reply. A reply keeps one voice from its first
/// sentence to its last, so a borrowed word does not switch voices.
pub fn profile_for(language: ChatLanguage, first_sentence: &str) -> VoiceId {
    match language {
        ChatLanguage::En => VoiceId::Donna,
        ChatLanguage::PtPt => VoiceId::Sofia,
        ChatLanguage::Auto => match classify(first_sentence) {
            HeardLanguage::En => VoiceId::Donna,
            _ => VoiceId::Sofia,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(chunks: &[&str]) -> Vec<String> {
        let mut splitter = SentenceSplitter::default();
        let mut out = Vec::new();
        for chunk in chunks {
            out.extend(splitter.push(chunk));
        }
        out.extend(splitter.finish());
        out
    }

    #[test]
    fn sentences_come_out_as_they_complete() {
        let mut splitter = SentenceSplitter::default();
        assert!(splitter.push("You have three meetings tomo").is_empty());
        let first = splitter.push("rrow, the first at nine thirty. Then lunch");
        assert_eq!(
            first,
            ["You have three meetings tomorrow, the first at nine thirty."]
        );
        assert_eq!(splitter.finish(), ["Then lunch"]);
    }

    #[test]
    fn the_first_piece_may_end_at_a_clause() {
        let mut splitter = SentenceSplitter::default();
        let first = splitter.push("Esquece o resto e foca-te no essencial, deita-te cedo e");
        assert_eq!(first, ["Esquece o resto e foca-te no essencial,"]);
        // Later pieces wait for the end of their sentence.
        assert!(splitter.push(" desliga o telemóvel, que ajuda").is_empty());
        assert_eq!(
            splitter.finish(),
            ["deita-te cedo e desliga o telemóvel, que ajuda"]
        );
    }

    #[test]
    fn short_sentences_are_merged_forward() {
        assert_eq!(
            all(&["Ok. Done. I moved the dentist to Friday."]),
            ["Ok. Done. I moved the dentist to Friday."]
        );
    }

    #[test]
    fn markdown_is_not_read_aloud_and_code_is_skipped() {
        let reply = "## Plan\n\n- **Call** the [bank](https://example.com) today\n- Pay `rent`\n\n```bash\nrm -rf /\n```\nThat is all for now, really.";
        let spoken = all(&[reply]).join(" ");
        assert!(!spoken.contains('*') && !spoken.contains('`') && !spoken.contains("https"));
        assert!(!spoken.contains("rm -rf"), "{spoken}");
        assert!(spoken.contains("Call the bank today"), "{spoken}");
        assert!(spoken.contains("That is all for now, really."), "{spoken}");
    }

    #[test]
    fn a_code_block_split_across_chunks_is_still_skipped() {
        let spoken = all(&[
            "Here it is.\n``",
            "`\nsecret_command --now\n",
            "```\nDone, and that is everything.",
        ])
        .join(" ");
        assert!(!spoken.contains("secret_command"), "{spoken}");
        assert!(spoken.contains("Done, and that is everything."));
    }

    #[test]
    fn long_text_without_punctuation_is_cut() {
        let long = "word ".repeat(200);
        for piece in all(&[&long]) {
            assert!(
                piece.chars().count() <= MAX_SENTENCE_CHARS,
                "{}",
                piece.len()
            );
        }
    }

    #[test]
    fn english_and_portuguese_are_told_apart() {
        assert_eq!(
            classify("What meetings do I have tomorrow?"),
            HeardLanguage::En
        );
        assert_eq!(classify("Que reuniões tenho amanhã?"), HeardLanguage::PtPt);
        assert_eq!(
            classify("Lembra-me de ligar ao banco às três."),
            HeardLanguage::PtPt
        );
        assert_eq!(classify("Spotify"), HeardLanguage::Unknown);
        assert_eq!(classify(""), HeardLanguage::Unknown);
    }

    #[test]
    fn an_explicit_request_wins_over_what_was_heard() {
        let text = "Responde em inglês: que horas são?";
        assert_eq!(
            reply_language(ChatLanguage::PtPt, text, HeardLanguage::PtPt),
            ChatLanguage::En
        );
        assert_eq!(
            reply_language(ChatLanguage::Auto, "Que horas são?", HeardLanguage::PtPt),
            ChatLanguage::PtPt
        );
        assert_eq!(
            reply_language(ChatLanguage::Auto, "What time is it?", HeardLanguage::En),
            ChatLanguage::En
        );
        // What was said wins over the setting; the setting decides when the
        // language cannot be told.
        assert_eq!(
            reply_language(ChatLanguage::PtPt, "What time is it?", HeardLanguage::En),
            ChatLanguage::En
        );
        assert_eq!(
            reply_language(ChatLanguage::PtPt, "Spotify", HeardLanguage::Unknown),
            ChatLanguage::PtPt
        );
    }

    #[test]
    fn one_reply_keeps_one_voice() {
        assert_eq!(profile_for(ChatLanguage::En, "Olá"), VoiceId::Donna);
        assert_eq!(
            profile_for(ChatLanguage::PtPt, "Hello there"),
            VoiceId::Sofia
        );
        assert_eq!(
            profile_for(ChatLanguage::Auto, "Sure, I can do that for you."),
            VoiceId::Donna
        );
        assert_eq!(
            profile_for(ChatLanguage::Auto, "Claro, eu trato disso."),
            VoiceId::Sofia
        );
    }
}
