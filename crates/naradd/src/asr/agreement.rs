//! LocalAgreement-k (k=2) word stabilizer for flicker-free live cursor typing.

/// Incremental word-level output from [`LocalAgreementTracker`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalAgreementDelta {
    /// Newly stabilized words ready to emit directly into the focused cursor (leading space included when needed).
    pub confirmed_append: String,
    /// Trailing unconfirmed word(s) still settling in the current hypothesis.
    pub draft_tail: String,
}

/// LocalAgreement-k (k=2) word stabilizer for live cursor typing without flicker.
///
/// Holds only the newest trailing partial word(s) until two consecutive decodes
/// agree and a subsequent word begins (or an endpoint/stop flushes the remainder).
#[derive(Debug, Default, Clone)]
pub struct LocalAgreementTracker {
    committed_words: Vec<String>,
    prev_words: Vec<String>,
    session_has_emitted: bool,
}

impl LocalAgreementTracker {
    pub fn new() -> Self {
        Self::default()
    }

    fn normalize_word(w: &str) -> String {
        w.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'')
            .to_ascii_lowercase()
    }

    fn aligned_committed_len(&self, curr: &[String]) -> usize {
        if self.committed_words.is_empty() {
            return 0;
        }
        let mut matched = 0;
        while matched < self.committed_words.len() && matched < curr.len() {
            if Self::normalize_word(&self.committed_words[matched]) == Self::normalize_word(&curr[matched]) {
                matched += 1;
            } else {
                break;
            }
        }
        // Guard against duplicate re-emission if recognizer slightly alters an early word.
        if matched == self.committed_words.len() {
            matched
        } else {
            self.committed_words.len().min(curr.len())
        }
    }

    /// Feed latest hypothesis for the active stream and return any newly confirmed words.
    pub fn push(&mut self, hypothesis: &str) -> LocalAgreementDelta {
        let curr: Vec<String> = hypothesis.split_whitespace().map(str::to_string).collect();
        if curr.is_empty() {
            self.prev_words.clear();
            return LocalAgreementDelta {
                confirmed_append: String::new(),
                draft_tail: String::new(),
            };
        }

        let start = self.aligned_committed_len(&curr);
        let curr_tail = &curr[start..];
        let prev_tail = if self.prev_words.len() > start {
            &self.prev_words[start..]
        } else {
            &[]
        };

        let mut lcp = 0;
        while lcp < prev_tail.len() && lcp < curr_tail.len() {
            if prev_tail[lcp] == curr_tail[lcp] {
                lcp += 1;
            } else {
                break;
            }
        }

        // Never commit the final word in `curr_tail` mid-utterance unless followed by another word.
        let confirm_count = lcp.min(curr_tail.len().saturating_sub(1));
        let mut confirmed_append = String::new();
        if confirm_count > 0 {
            let slice = &curr_tail[..confirm_count];
            self.committed_words.extend(slice.iter().cloned());
            let joined = slice.join(" ");
            if self.session_has_emitted {
                confirmed_append.push(' ');
            }
            confirmed_append.push_str(&joined);
            self.session_has_emitted = true;
        }

        let draft_tail = if confirm_count < curr_tail.len() {
            curr_tail[confirm_count..].join(" ")
        } else {
            String::new()
        };
        self.prev_words = curr;

        LocalAgreementDelta {
            confirmed_append,
            draft_tail,
        }
    }

    /// Flush remaining uncommitted tail words when a stream endpoints or stops.
    ///
    /// Resets per-stream state while preserving session spacing across sequential phrases.
    pub fn flush_remaining(&mut self, final_hypothesis: Option<&str>) -> Option<String> {
        let curr: Vec<String> = match final_hypothesis {
            Some(h) if !h.trim().is_empty() => {
                h.split_whitespace().map(str::to_string).collect()
            }
            _ => std::mem::take(&mut self.prev_words),
        };
        if curr.is_empty() {
            self.committed_words.clear();
            self.prev_words.clear();
            return None;
        }

        let start = self.aligned_committed_len(&curr);
        let mut out = String::new();
        if start < curr.len() {
            let joined = curr[start..].join(" ");
            if !joined.is_empty() {
                if self.session_has_emitted {
                    out.push(' ');
                }
                out.push_str(&joined);
                self.session_has_emitted = true;
            }
        }
        self.committed_words.clear();
        self.prev_words.clear();
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    /// Reset current stream buffers without clearing session spacing state.
    pub fn reset_stream(&mut self) {
        self.committed_words.clear();
        self.prev_words.clear();
    }

    /// True if words in the current trailing clause were already committed incrementally.
    pub fn has_clause_emits(&self) -> bool {
        !self.committed_words.is_empty()
    }

    /// Reset entire session state (new dictation utterance).
    pub fn reset_session(&mut self) {
        self.committed_words.clear();
        self.prev_words.clear();
        self.session_has_emitted = false;
    }

    /// Notify tracker that text was committed externally (e.g. via Tier-2 clause).
    pub fn mark_external_commit(&mut self) {
        self.session_has_emitted = true;
        self.committed_words.clear();
        self.prev_words.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_agreement_tracker_stabilizes_words_and_flushes_without_duplicates() {
        let mut tracker = LocalAgreementTracker::new();

        // Single unstable word "Hell" must stay in draft
        let d1 = tracker.push("Hell");
        assert_eq!(d1.confirmed_append, "");
        assert_eq!(d1.draft_tail, "Hell");

        // Revised to "Hello": still trailing word, must not emit prematurely
        let d2 = tracker.push("Hello");
        assert_eq!(d2.confirmed_append, "");
        assert_eq!(d2.draft_tail, "Hello");

        // Second word starts -> "Hello" is now confirmed across 2 frames and non-final!
        let d3 = tracker.push("Hello wor");
        assert_eq!(d3.confirmed_append, "Hello");
        assert_eq!(d3.draft_tail, "wor");

        // Revised second word -> "world", third word starts
        let d4 = tracker.push("Hello world");
        assert_eq!(d4.confirmed_append, "");
        assert_eq!(d4.draft_tail, "world");

        let d5 = tracker.push("Hello world how");
        assert_eq!(d5.confirmed_append, " world");
        assert_eq!(d5.draft_tail, "how");

        // Endpoint flush emits trailing remainder with proper leading space, then resets stream
        let flushed = tracker.flush_remaining(Some("Hello world how are you."));
        assert_eq!(flushed.as_deref(), Some(" how are you."));

        // Next utterance in same session still keeps leading space separator
        let next = tracker.push("Testing");
        assert_eq!(next.confirmed_append, "");
        assert_eq!(next.draft_tail, "Testing");
        let flushed2 = tracker.flush_remaining(Some("Testing again."));
        assert_eq!(flushed2.as_deref(), Some(" Testing again."));
    }

}
