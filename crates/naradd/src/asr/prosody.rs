//! Acoustic prosodic punctuation trigger and sentence-case streaming formatters (FR-ASR-9, ADR-0004).

use std::time::Duration;

/// Acoustic prosodic event emitted by prosody tracking (FR-ASR-9, ADR-0001, ADR-0004).
pub use crate::audio::ProsodicEvent;

/// Prosodic punctuation action resulting from intonation and pause duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProsodicPunctuationAction {
    pub mark: char,
    pub capitalize_next: bool,
}

impl ProsodicPunctuationAction {
    pub fn new(mark: char) -> Self {
        Self {
            mark,
            capitalize_next: mark == '.' || mark == '?' || mark == '!',
        }
    }

    pub fn period() -> Self {
        Self {
            mark: '.',
            capitalize_next: true,
        }
    }

    pub fn question_mark() -> Self {
        Self {
            mark: '?',
            capitalize_next: true,
        }
    }

    pub fn comma() -> Self {
        Self {
            mark: ',',
            capitalize_next: false,
        }
    }
}

/// State machine combining acoustic prosodic events with pause durations (FR-ASR-9, ADR-0004).
///
/// Boundary rules:
/// - Falling pitch + silence >= 380ms -> auto-period ('.') + capitalize next token.
/// - Rising pitch + silence >= 250ms -> auto-question mark ('?') + capitalize next token.
/// - Level pitch + pause 160..380ms -> auto-comma (',').
/// - In `Code` mode, disables prosodic punctuation to preserve exact code syntax.
#[derive(Debug, Clone, PartialEq)]
pub struct ProsodicPunctuationTrigger {
    mode: String,
    last_intonation: Option<ProsodicEvent>,
    accumulated_silence: Duration,
    triggered_in_current_pause: bool,
    pub capitalize_next: bool,
}

impl Default for ProsodicPunctuationTrigger {
    fn default() -> Self {
        Self::new("plain")
    }
}

impl ProsodicPunctuationTrigger {
    pub fn new(mode: &str) -> Self {
        Self {
            mode: mode.to_string(),
            last_intonation: None,
            accumulated_silence: Duration::ZERO,
            triggered_in_current_pause: false,
            capitalize_next: false,
        }
    }

    pub fn set_mode(&mut self, mode: &str) {
        self.mode = mode.to_string();
    }

    #[allow(dead_code)]
    pub fn mode(&self) -> &str {
        &self.mode
    }

    pub fn is_code_mode(&self) -> bool {
        self.mode.eq_ignore_ascii_case("code")
    }

    pub fn reset(&mut self) {
        self.last_intonation = None;
        self.accumulated_silence = Duration::ZERO;
        self.triggered_in_current_pause = false;
    }

    #[allow(dead_code)]
    pub fn reset_all(&mut self) {
        self.reset();
        self.capitalize_next = false;
    }

    /// Ingest a prosodic event (pitch contour or silence).
    /// Returns any punctuation action triggered by this event.
    pub fn feed_event(&mut self, event: ProsodicEvent) -> Option<ProsodicPunctuationAction> {
        match event {
            ProsodicEvent::FallingIntonation
            | ProsodicEvent::RisingIntonation
            | ProsodicEvent::LevelContinuation => {
                self.last_intonation = Some(event);
                self.accumulated_silence = Duration::ZERO;
                self.triggered_in_current_pause = false;
                None
            }
            ProsodicEvent::Silence(dur) => {
                if dur > self.accumulated_silence {
                    self.accumulated_silence = dur;
                } else {
                    self.accumulated_silence += dur;
                }
                self.evaluate_trigger()
            }
        }
    }

    /// Feed pause duration directly.
    pub fn feed_pause(&mut self, pause_duration: Duration) -> Option<ProsodicPunctuationAction> {
        self.accumulated_silence = pause_duration;
        self.evaluate_trigger()
    }

    fn evaluate_trigger(&mut self) -> Option<ProsodicPunctuationAction> {
        if self.is_code_mode() {
            return None;
        }
        if self.triggered_in_current_pause {
            return None;
        }

        let silence_ms = self.accumulated_silence.as_millis();
        let action = match self.last_intonation {
            Some(ProsodicEvent::FallingIntonation) if silence_ms >= 380 => {
                Some(ProsodicPunctuationAction::period())
            }
            Some(ProsodicEvent::RisingIntonation) if silence_ms >= 250 => {
                Some(ProsodicPunctuationAction::question_mark())
            }
            Some(ProsodicEvent::LevelContinuation) if silence_ms >= 160 && silence_ms < 380 => {
                Some(ProsodicPunctuationAction::comma())
            }
            _ => None,
        };

        if let Some(act) = action {
            self.triggered_in_current_pause = true;
            if act.capitalize_next {
                self.capitalize_next = true;
            }
            Some(act)
        } else {
            None
        }
    }
}

/// Strip trailing punctuation and trailing whitespace (ADR-0004).
pub fn pop_trailing_punctuation(s: &mut String) {
    while s.ends_with(char::is_whitespace) {
        s.pop();
    }
    while let Some(c) = s.chars().last() {
        if c == ',' || c == '.' || c == '?' || c == '!' || c == ';' || c == ':' {
            s.pop();
        } else {
            break;
        }
    }
}

/// Helper to determine if the active clause or sentence has an interrogative structure (ADR-0010).
pub fn is_interrogative_clause(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("question mark") {
        return true;
    }
    let clause = match lower.rfind(|c| c == '.' || c == '!' || c == '?') {
        Some(pos) => lower[pos + 1..].trim(),
        None => lower.trim(),
    };
    let first_word = match clause.split_whitespace().next() {
        Some(w) => w.trim_matches(|c: char| !c.is_alphabetic()),
        None => return false,
    };
    const INTERROGATIVE_STARTS: &[&str] = &[
        "who", "whom", "whose", "what", "which", "where", "when", "why", "how",
        "is", "are", "am", "was", "were",
        "can", "could", "would", "should", "will", "shall", "may", "might", "must",
        "do", "does", "did",
        "have", "has", "had",
        "isn't", "aren't", "wasn't", "weren't", "can't", "couldn't", "wouldn't", "shouldn't",
        "won't", "don't", "doesn't", "didn't", "haven't", "hasn't", "hadn't",
    ];
    INTERROGATIVE_STARTS.contains(&first_word)
}

/// Format streaming punctuation with an optional prosodic punctuation action (ADR-0004, ADR-0010).
///
/// If `text` contains spoken punctuation commands (e.g. "period", "comma"), they atomically
/// supersede any prosodic mark.
pub fn format_streaming_punctuation_with_prosody(
    text: &str,
    prosodic_action: Option<ProsodicPunctuationAction>,
) -> String {
    let mut formatted = format_streaming_punctuation(text);
    if let Some(act) = prosodic_action {
        if !formatted.ends_with(|c| c == '.' || c == '?' || c == '!' || c == ',') {
            if act.mark == '?' && !is_interrogative_clause(&formatted) {
                // Non-interrogative clause with rising pitch: do not emit false question mark.
                // Fall back to continuation comma (FR-TXT-13, ADR-0010).
                formatted.push(',');
            } else {
                formatted.push(act.mark);
            }
        }
    }
    formatted
}

/// Real-time punctuation mapping for streaming dictation.
/// Capitalize first letter of sentences and lowercase others for all-caps transcripts.
pub fn to_sentence_case(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut capitalize_next = true;
    for c in text.chars() {
        if c.is_alphabetic() {
            if capitalize_next {
                result.extend(c.to_uppercase());
                capitalize_next = false;
            } else {
                result.extend(c.to_lowercase());
            }
        } else {
            result.push(c);
            if c == '.' || c == '?' || c == '!' {
                capitalize_next = true;
            }
        }
    }
    result
}

/// Real-time punctuation mapping for streaming dictation.
///
/// Replaces standalone spoken tokens:
/// - "comma" -> ","
/// - "period" -> "."
/// - "question mark" -> "?"
/// - "exclamation mark" -> "!"
/// And normalizes all-caps LibriSpeech model output into natural sentence casing.
pub fn format_streaming_punctuation(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return String::new();
    }
    let is_all_caps = text.chars().any(|c| c.is_alphabetic())
        && text.chars().filter(|c| c.is_alphabetic()).all(|c| c.is_uppercase());

    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.is_empty() {
        return String::new();
    }

    let mut result = String::new();
    let mut i = 0;

    while i < tokens.len() {
        let token = tokens[i];
        let lower = token
            .trim_matches(|c: char| matches!(c, '.' | ',' | '?' | '!' | ';' | ':'))
            .to_ascii_lowercase();

        // Check 2-word tokens first: "question mark", "exclamation mark"
        if let Some(next_tok) = tokens.get(i + 1) {
            let next_lower = next_tok
                .trim_matches(|c: char| matches!(c, '.' | ',' | '?' | '!' | ';' | ':'))
                .to_ascii_lowercase();
            if lower == "question" && next_lower == "mark" {
                pop_trailing_punctuation(&mut result);
                result.push('?');
                i += 2;
                continue;
            } else if lower == "exclamation" && next_lower == "mark" {
                pop_trailing_punctuation(&mut result);
                result.push('!');
                i += 2;
                continue;
            }
        }

        // Check 1-word tokens: "comma", "period"
        if lower == "comma" {
            pop_trailing_punctuation(&mut result);
            result.push(',');
            i += 1;
            continue;
        } else if lower == "period" {
            pop_trailing_punctuation(&mut result);
            result.push('.');
            i += 1;
            continue;
        }

        // Regular word token
        if !result.is_empty() {
            result.push(' ');
        }
        result.push_str(token);
        i += 1;
    }

    if is_all_caps {
        to_sentence_case(&result)
    } else {
        result
    }
}

/// Map a standalone punctuation token or phrase to its corresponding symbol.
pub fn map_punctuation_token(token: &str) -> Option<&'static str> {
    let normalized = token.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "comma" => Some(","),
        "period" => Some("."),
        "question mark" => Some("?"),
        "exclamation mark" => Some("!"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn realtime_punctuation_token_mapping() {
        // Individual token mapping
        assert_eq!(map_punctuation_token("comma"), Some(","));
        assert_eq!(map_punctuation_token("Comma"), Some(","));
        assert_eq!(map_punctuation_token("period"), Some("."));
        assert_eq!(map_punctuation_token("Period"), Some("."));
        assert_eq!(map_punctuation_token("question mark"), Some("?"));
        assert_eq!(map_punctuation_token("Question Mark"), Some("?"));
        assert_eq!(map_punctuation_token("exclamation mark"), Some("!"));
        assert_eq!(map_punctuation_token("Exclamation Mark"), Some("!"));
        assert_eq!(map_punctuation_token("hello"), None);
        assert_eq!(map_punctuation_token("command"), None);
        assert_eq!(map_punctuation_token("periodic"), None);

        // Streaming text formatting
        assert_eq!(
            format_streaming_punctuation("hello comma world"),
            "hello, world"
        );
        assert_eq!(
            format_streaming_punctuation("this is a test period next sentence"),
            "this is a test. next sentence"
        );
        assert_eq!(
            format_streaming_punctuation("how are you question mark"),
            "how are you?"
        );
        assert_eq!(
            format_streaming_punctuation("look at that exclamation mark"),
            "look at that!"
        );
        assert_eq!(
            format_streaming_punctuation(
                "hello comma world period are you there question mark yes exclamation mark"
            ),
            "hello, world. are you there? yes!"
        );
        assert_eq!(
            format_streaming_punctuation("command periodic questionable mark"),
            "command periodic questionable mark"
        );
        assert_eq!(
            format_streaming_punctuation("comma at the start"),
            ", at the start"
        );
        assert_eq!(format_streaming_punctuation("comma"), ",");
        assert_eq!(format_streaming_punctuation("period"), ".");
        assert_eq!(format_streaming_punctuation("question mark"), "?");
        assert_eq!(format_streaming_punctuation("exclamation mark"), "!");
        assert_eq!(format_streaming_punctuation(""), "");
        assert_eq!(format_streaming_punctuation("   "), "");
    }

    #[test]
    fn prosodic_punctuation_trigger_state_transitions() {
        let mut trigger = ProsodicPunctuationTrigger::new("plain");

        // 1. Falling intonation + silence >= 380ms -> '.' + capitalize next
        trigger.feed_event(ProsodicEvent::FallingIntonation);
        assert!(trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(200))).is_none());
        assert!(trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(300))).is_none());
        let act = trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(380))).expect("period trigger");
        assert_eq!(act.mark, '.');
        assert!(act.capitalize_next);
        assert!(trigger.capitalize_next);

        // In same pause, no duplicate trigger
        assert!(trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(450))).is_none());

        // 2. Rising intonation + silence >= 250ms -> '?' + capitalize next
        trigger.feed_event(ProsodicEvent::RisingIntonation);
        assert!(trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(150))).is_none());
        let act = trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(250))).expect("question trigger");
        assert_eq!(act.mark, '?');
        assert!(act.capitalize_next);

        // 3. Level continuation + pause 160..380ms -> ','
        trigger.feed_event(ProsodicEvent::LevelContinuation);
        assert!(trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(100))).is_none());
        let act = trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(200))).expect("comma trigger");
        assert_eq!(act.mark, ',');
        assert!(!act.capitalize_next);

        // 4. Level continuation pause outside 160..380ms -> no comma
        let mut trigger2 = ProsodicPunctuationTrigger::new("plain");
        trigger2.feed_event(ProsodicEvent::LevelContinuation);
        assert!(trigger2.feed_event(ProsodicEvent::Silence(Duration::from_millis(100))).is_none());

        // 5. Code mode disables prosodic auto-punctuation
        trigger.set_mode("code");
        trigger.feed_event(ProsodicEvent::FallingIntonation);
        assert!(trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(500))).is_none());
        trigger.feed_event(ProsodicEvent::RisingIntonation);
        assert!(trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(500))).is_none());
        trigger.feed_event(ProsodicEvent::LevelContinuation);
        assert!(trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(200))).is_none());
    }

    #[test]
    fn interrogative_lexical_guard_and_prosody() {
        assert!(is_interrogative_clause("why did you leave"));
        assert!(is_interrogative_clause("How is the weather"));
        assert!(is_interrogative_clause("Can you hear me"));
        assert!(is_interrogative_clause("Is it ready"));
        assert!(is_interrogative_clause("Hello there. Who is this"));
        assert!(is_interrogative_clause("some text question mark"));

        // Declarative clauses must NOT be classified as interrogative
        assert!(!is_interrogative_clause("views that it"));
        assert!(!is_interrogative_clause("it has dest"));
        assert!(!is_interrogative_clause("unhappily law is by no means confined to its own sphere"));
        assert!(!is_interrogative_clause("nor is it merely in some ambiguous views"));

        // format_streaming_punctuation_with_prosody guards question marks
        let q_action = ProsodicPunctuationAction::question_mark();

        // Declarative text with rising pitch gets a continuation comma instead of '?'
        assert_eq!(
            format_streaming_punctuation_with_prosody("views that it", Some(q_action)),
            "views that it,"
        );
        assert_eq!(
            format_streaming_punctuation_with_prosody("it has destroyed", Some(q_action)),
            "it has destroyed,"
        );

        // Truly interrogative text correctly receives '?'
        assert_eq!(
            format_streaming_punctuation_with_prosody("why did that happen", Some(q_action)),
            "why did that happen?"
        );
        assert_eq!(
            format_streaming_punctuation_with_prosody("can you see this", Some(q_action)),
            "can you see this?"
        );
    }

    #[test]
    fn spoken_command_precedence_over_prosodic_marks() {
        // Spoken period supersedes prior prosodic comma
        assert_eq!(format_streaming_punctuation("hello, period"), "hello.");
        assert_eq!(format_streaming_punctuation("hello comma period"), "hello.");

        // Spoken period supersedes prior prosodic question mark
        assert_eq!(format_streaming_punctuation("hello? period"), "hello.");

        // Spoken comma supersedes prior prosodic period
        assert_eq!(format_streaming_punctuation("hello. comma"), "hello,");

        // Spoken question mark supersedes prior prosodic comma
        assert_eq!(format_streaming_punctuation("hello, question mark"), "hello?");

        // Spoken exclamation mark supersedes prior prosodic comma
        assert_eq!(format_streaming_punctuation("hello, exclamation mark"), "hello!");

        // Spoken period in a continuous sentence replaces prosodic mark cleanly
        assert_eq!(
            format_streaming_punctuation("we arrived at the station, period the train was delayed"),
            "we arrived at the station. the train was delayed"
        );
        assert_eq!(
            format_streaming_punctuation("WE ARRIVED AT THE STATION, PERIOD THE TRAIN WAS DELAYED"),
            "We arrived at the station. The train was delayed"
        );

        // format_streaming_punctuation_with_prosody helper
        let act_comma = ProsodicPunctuationAction::comma();
        assert_eq!(
            format_streaming_punctuation_with_prosody("hello world", Some(act_comma)),
            "hello world,"
        );
        // Spoken command inside text takes precedence over attached action
        assert_eq!(
            format_streaming_punctuation_with_prosody("hello world period", Some(act_comma)),
            "hello world."
        );
    }

}
