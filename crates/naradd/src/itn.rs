//! Deterministic English Inverse Text Normalization (ITN).
//!
//! Converts high-confidence spoken numeric expressions (compound/multi-digit
//! cardinals, decimals, currencies, percentages, times, ordinals, and digit
//! sequences) into written formatting with zero external dependencies or heap bloat.

use std::fmt::Write;

/// Token view separating leading/trailing punctuation from normalized core text.
struct Token<'a> {
    raw: &'a str,
    leading: &'a str,
    core: &'a str,
    trailing: &'a str,
    lower: String,
    is_dotted_meridiem: bool,
}

impl<'a> Token<'a> {
    fn parse(raw: &'a str) -> Self {
        let mut start = 0usize;
        for (idx, ch) in raw.char_indices() {
            if matches!(ch, '(' | '[' | '"' | '\'' | '“' | '‘') {
                start = idx + ch.len_utf8();
            } else {
                break;
            }
        }
        let after_lead = &raw[start..];
        let trimmed_outer = after_lead.trim_end_matches(|c: char| {
            matches!(c, ',' | '?' | '!' | ';' | ':' | '"' | '\'' | ')' | ']' | '”' | '’')
        });
        let mut end = start + trimmed_outer.len();

        let core_with_dots = &raw[start..end];
        let lower_dots = core_with_dots.to_ascii_lowercase();
        let is_dotted_meridiem = matches!(lower_dots.as_str(), "a.m." | "p.m." | "a.m" | "p.m");

        if !is_dotted_meridiem {
            while end > start && raw[..end].ends_with('.') {
                end -= 1;
            }
        }

        let core = &raw[start..end];
        Self {
            raw,
            leading: &raw[..start],
            core,
            trailing: &raw[end..],
            lower: core.to_ascii_lowercase(),
            is_dotted_meridiem,
        }
    }

    fn has_trailing_punct(&self) -> bool {
        !self.trailing.is_empty() || self.is_dotted_meridiem
    }
}

/// True when `raw_token` begins a spoken numeric phrase eligible for `"literal"` / `"word"` escape.
pub fn is_literal_number_start(raw_token: &str) -> bool {
    let tok = Token::parse(raw_token);
    is_numeric_word_or_hyphen(&tok.lower)
}

/// True when `raw_token` is a spoken month name (`"january"`..`"december"`).
pub fn is_month_word(raw_token: &str) -> bool {
    let tok = Token::parse(raw_token);
    month_title(&tok.lower).is_some()
}

/// True when `tokens[idx..]` begins an escapable spoken numeric or month-ordinal phrase.
pub fn is_literal_number_phrase_start(tokens: &[&str], idx: usize) -> bool {
    let Some(&first) = tokens.get(idx) else {
        return false;
    };
    if is_literal_number_start(first) {
        return true;
    }
    if is_month_word(first) {
        let next = tokens.get(idx + 1).map(|&s| Token::parse(s));
        if let Some(ref n) = next {
            if n.lower == "the" {
                return tokens
                    .get(idx + 2)
                    .is_some_and(|&s| {
                        let t = Token::parse(s);
                        parse_ordinal_word(&t.lower).is_some()
                            || parse_hyphenated_ordinal(&t.lower).is_some()
                    });
            }
            return parse_ordinal_word(&n.lower).is_some()
                || parse_hyphenated_ordinal(&n.lower).is_some();
        }
    }
    false
}

/// True when `raw_token` may legally continue an escaped spoken numeric phrase.
pub fn is_literal_number_continuation(raw_token: &str) -> bool {
    let tok = Token::parse(raw_token);
    is_numeric_word_or_hyphen(&tok.lower)
        || matches!(
            tok.lower.as_str(),
            "oh" | "point"
                | "and"
                | "dollar"
                | "dollars"
                | "euro"
                | "euros"
                | "pound"
                | "pounds"
                | "cent"
                | "cents"
                | "percent"
                | "am"
                | "pm"
                | "a.m."
                | "p.m."
                | "a.m"
                | "p.m"
                | "o'clock"
        )
}

/// Normalize spoken numbers, decimals, currencies, percentages, times, ordinals, and digit codes.
pub fn normalize_text(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() {
        return text.trim().to_string();
    }
    normalize_words(&words).join(" ")
}

/// Normalize a contiguous token slice while keeping non-numeric prose untouched.
pub fn normalize_words(words: &[&str]) -> Vec<String> {
    let tokens: Vec<Token<'_>> = words.iter().map(|w| Token::parse(w)).collect();
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0usize;
    while i < tokens.len() {
        if let Some((consumed, rendered)) = try_match_at(&tokens, i) {
            out.push(rendered);
            i += consumed;
        } else {
            out.push(tokens[i].raw.to_string());
            i += 1;
        }
    }
    out
}

fn try_match_at(tokens: &[Token<'_>], i: usize) -> Option<(usize, String)> {
    if i > 0
        && tokens[i].leading.is_empty()
        && !tokens[i - 1].has_trailing_punct()
        && matches!(tokens[i - 1].lower.as_str(), "zero" | "oh")
    {
        return None;
    }
    try_match_currency(tokens, i)
        .or_else(|| try_match_percent(tokens, i))
        .or_else(|| try_match_time(tokens, i))
        .or_else(|| try_match_decimal(tokens, i))
        .or_else(|| try_match_month_ordinal(tokens, i))
        .or_else(|| try_match_ordinal(tokens, i))
        .or_else(|| try_match_digit_sequence(tokens, i))
        .or_else(|| try_match_cardinal(tokens, i))
}

fn wrap_span(tokens: &[Token<'_>], i: usize, consumed: usize, formatted: String) -> String {
    let first = &tokens[i];
    let last = &tokens[i + consumed - 1];
    format!("{}{}{}", first.leading, formatted, last.trailing)
}

fn wrap_meridiem_span(
    tokens: &[Token<'_>],
    i: usize,
    consumed: usize,
    formatted: String,
) -> String {
    let first = &tokens[i];
    let last = &tokens[i + consumed - 1];
    let mut suffix = last.trailing.to_string();
    if last.is_dotted_meridiem && !suffix.starts_with('.') {
        let next_starts_sentence = tokens
            .get(i + consumed)
            .and_then(|next| next.core.chars().next())
            .is_some_and(char::is_uppercase);
        if next_starts_sentence {
            suffix.insert(0, '.');
        }
    }
    format!("{}{}{}", first.leading, formatted, suffix)
}

fn try_match_currency(tokens: &[Token<'_>], i: usize) -> Option<(usize, String)> {
    let (num_len, integer_val, formatted_amount) =
        if let Some((len, txt)) = parse_decimal_components(tokens, i) {
            (len, None, txt)
        } else {
            let (len, val, _) = parse_cardinal(tokens, i)?;
            (len, Some(val), val.to_string())
        };

    let unit_idx = i + num_len;
    let unit = tokens.get(unit_idx)?;
    if unit_idx > i && tokens[unit_idx - 1].has_trailing_punct() {
        return None;
    }

    if matches!(unit.lower.as_str(), "cent" | "cents") {
        let cents = integer_val?;
        let total_len = num_len + 1;
        return Some((total_len, wrap_span(tokens, i, total_len, format!("{cents}¢"))));
    }

    let symbol = match unit.lower.as_str() {
        "dollar" | "dollars" => "$",
        "euro" | "euros" => "€",
        "pound" | "pounds" => "£",
        _ => return None,
    };

    let mut total_len = num_len + 1;
    let mut out = format!("{symbol}{formatted_amount}");

    // Optional `"and <cents> cent(s)"` tail when major amount was an integer.
    if let Some(major) = integer_val {
        if !unit.has_trailing_punct() {
            let mut cents_start = unit_idx + 1;
            if tokens
                .get(cents_start)
                .is_some_and(|t| t.lower == "and" && !t.has_trailing_punct())
            {
                cents_start += 1;
            }
            if let Some((c_len, cents, _)) = parse_cardinal(tokens, cents_start) {
                let c_unit_idx = cents_start + c_len;
                if cents < 100
                    && !tokens[c_unit_idx - 1].has_trailing_punct()
                    && tokens
                        .get(c_unit_idx)
                        .is_some_and(|t| matches!(t.lower.as_str(), "cent" | "cents"))
                {
                    out = format!("{symbol}{major}.{cents:02}");
                    total_len = (c_unit_idx + 1) - i;
                }
            }
        }
    }

    Some((total_len, wrap_span(tokens, i, total_len, out)))
}

fn try_match_percent(tokens: &[Token<'_>], i: usize) -> Option<(usize, String)> {
    let (num_len, formatted) = if let Some((len, txt)) = parse_decimal_components(tokens, i) {
        (len, txt)
    } else {
        let (len, val, _) = parse_cardinal(tokens, i)?;
        (len, val.to_string())
    };
    let pct_idx = i + num_len;
    if tokens[pct_idx - 1].has_trailing_punct() {
        return None;
    }
    let pct = tokens.get(pct_idx)?;
    if pct.lower != "percent" {
        return None;
    }
    let len = num_len + 1;
    Some((len, wrap_span(tokens, i, len, format!("{formatted}%"))))
}

fn try_match_decimal(tokens: &[Token<'_>], i: usize) -> Option<(usize, String)> {
    let (len, txt) = parse_decimal_components(tokens, i)?;
    Some((len, wrap_span(tokens, i, len, txt)))
}

fn parse_decimal_components(tokens: &[Token<'_>], i: usize) -> Option<(usize, String)> {
    let (int_len, int_val, _) = parse_cardinal(tokens, i)?;
    let pt_idx = i + int_len;
    if tokens[pt_idx - 1].has_trailing_punct() {
        return None;
    }
    let pt = tokens.get(pt_idx)?;
    if pt.lower != "point" || pt.has_trailing_punct() {
        return None;
    }
    let frac_start = pt_idx + 1;
    if frac_start >= tokens.len() {
        return None;
    }

    // Read single-digit sequence (`"point one four"` -> `.14`) OR one compound < 100 (`"point fourteen"`).
    let mut frac = String::new();
    let mut j = frac_start;
    while j < tokens.len() {
        if let Some(d) = parse_digit_or_oh(&tokens[j].lower) {
            frac.push(char::from(b'0' + d as u8));
            let stop = tokens[j].has_trailing_punct();
            j += 1;
            if stop {
                break;
            }
        } else {
            break;
        }
    }
    if !frac.is_empty() {
        return Some((j - i, format!("{int_val}.{frac}")));
    }

    let (frac_len, frac_val, _) = parse_cardinal(tokens, frac_start)?;
    if frac_val < 100 {
        let mut s = format!("{int_val}.{frac_val}");
        if frac_len == 1 && frac_val == 0 {
            s = format!("{int_val}.0");
        }
        return Some((frac_start + frac_len - i, s));
    }
    None
}

fn try_match_time(tokens: &[Token<'_>], i: usize) -> Option<(usize, String)> {
    let (h_len, hour, _) = parse_cardinal(tokens, i)?;
    if !(1..=12).contains(&hour) || h_len > 1 || tokens[i].has_trailing_punct() {
        return None;
    }

    let mut cur = i + h_len;
    let formatted_time;

    if let Some(m) = tokens.get(cur) {
        if let Some(meridiem) = parse_meridiem(&m.lower) {
            let len = (cur + 1) - i;
            return Some((len, wrap_meridiem_span(tokens, i, len, format!("{hour} {meridiem}"))));
        }

        if m.lower == "o'clock" && !m.has_trailing_punct() {
            cur += 1;
            let mer = parse_meridiem(&tokens.get(cur)?.lower)?;
            let len = (cur + 1) - i;
            return Some((len, wrap_meridiem_span(tokens, i, len, format!("{hour}:00 {mer}"))));
        }

        // Handle `<hour> oh <1..9> am/pm` OR `<hour> zero <1..9> am/pm`
        if matches!(m.lower.as_str(), "oh" | "zero") && !m.has_trailing_punct() {
            if let Some(d_tok) = tokens.get(cur + 1) {
                if let Some(d) = parse_unit(&d_tok.lower) {
                    if !d_tok.has_trailing_punct() {
                        if let Some(mer) = tokens.get(cur + 2).and_then(|t| parse_meridiem(&t.lower))
                        {
                            let len = (cur + 3) - i;
                            formatted_time = format!("{hour}:0{d} {mer}");
                            return Some((len, wrap_meridiem_span(tokens, i, len, formatted_time)));
                        }
                    }
                }
            }
        }

        // Handle `<hour> <10..59> am/pm` (e.g. `"three thirty pm"`)
        if let Some((min_len, minute, _)) = parse_cardinal(tokens, cur) {
            if (10..=59).contains(&minute) && !tokens[cur + min_len - 1].has_trailing_punct() {
                if let Some(mer) = tokens
                    .get(cur + min_len)
                    .and_then(|t| parse_meridiem(&t.lower))
                {
                    let len = (cur + min_len + 1) - i;
                    formatted_time = format!("{hour}:{minute:02} {mer}");
                    return Some((len, wrap_meridiem_span(tokens, i, len, formatted_time)));
                }
            }
        }
    }

    None
}

fn try_match_month_ordinal(tokens: &[Token<'_>], i: usize) -> Option<(usize, String)> {
    let month = month_title(&tokens[i].lower)?;
    if tokens[i].has_trailing_punct() {
        return None;
    }
    let mut ord_idx = i + 1;
    if tokens
        .get(ord_idx)
        .is_some_and(|t| t.lower == "the" && !t.has_trailing_punct())
    {
        ord_idx += 1;
    }
    let (ord_len, val) = parse_ordinal(tokens, ord_idx)?;
    if !(1..=31).contains(&val) {
        return None;
    }
    let total_len = (ord_idx + ord_len) - i;
    let rendered = format!("{month} {val}{}", ordinal_suffix(val));
    Some((total_len, wrap_span(tokens, i, total_len, rendered)))
}

fn try_match_ordinal(tokens: &[Token<'_>], i: usize) -> Option<(usize, String)> {
    let (len, val) = parse_ordinal(tokens, i)?;
    if val < 10 {
        return None;
    }
    let rendered = format!("{val}{}", ordinal_suffix(val));
    Some((len, wrap_span(tokens, i, len, rendered)))
}

fn try_match_digit_sequence(tokens: &[Token<'_>], i: usize) -> Option<(usize, String)> {
    // First token must be explicit `"zero".."nine"` (not `"oh"`) to avoid false triggers.
    let first_d = parse_unit(&tokens[i].lower)?;
    if tokens[i].has_trailing_punct() {
        return None;
    }
    let mut buf = String::new();
    let _ = write!(buf, "{first_d}");
    let mut j = i + 1;
    let mut count = 1usize;
    while j < tokens.len() {
        let tok = &tokens[j];
        if !tok.leading.is_empty() {
            break;
        }
        let Some(d) = parse_digit_or_oh(&tok.lower) else {
            break;
        };
        let _ = write!(buf, "{d}");
        count += 1;
        j += 1;
        if tok.has_trailing_punct() {
            break;
        }
    }
    if count >= 3 {
        Some((count, wrap_span(tokens, i, count, buf)))
    } else {
        None
    }
}

fn try_match_cardinal(tokens: &[Token<'_>], i: usize) -> Option<(usize, String)> {
    let (len, val, token_parts) = parse_cardinal(tokens, i)?;
    if val < 10 && token_parts < 2 {
        return None;
    }
    Some((len, wrap_span(tokens, i, len, val.to_string())))
}

#[derive(Default, Clone, Copy)]
struct CardinalAcc {
    total: u64,
    current: u64,
    parts: usize,
    last_had_scale: bool,
    saw_solo_zero: bool,
}

impl CardinalAcc {
    fn step(&mut self, word: &str) -> bool {
        if self.saw_solo_zero {
            return false;
        }
        if let Some(v) = parse_cardinal_atom(word) {
            if self.parts == 0 && v == 0 {
                self.parts = 1;
                self.saw_solo_zero = true;
                self.last_had_scale = false;
                return true;
            }
            if v == 0 {
                return false;
            }
            // Prevent merging unrelated adjacent numbers like `"four zero four"` or `"ten twenty"`.
            if (v < 10 && self.current > 0 && !self.current.is_multiple_of(10))
                || (v >= 10 && !self.current.is_multiple_of(100))
            {
                return false;
            }
            self.current += v;
            self.parts += 1;
            self.last_had_scale = false;
            true
        } else if word == "hundred" {
            if self.current == 0 || self.current >= 100 {
                return false;
            }
            self.current *= 100;
            self.parts += 1;
            self.last_had_scale = true;
            true
        } else if let Some(scale) = parse_large_scale(word) {
            if self.current == 0 {
                return false;
            }
            self.total += self.current * scale;
            self.current = 0;
            self.parts += 1;
            self.last_had_scale = true;
            true
        } else {
            false
        }
    }

    fn value(self) -> u64 {
        self.total + self.current
    }
}

/// Parses an English cardinal starting at `i` (`token_count`, `value`, `semantic_parts`).
/// Supports hyphenated words (`"twenty-five"`) cleanly.
fn parse_cardinal(tokens: &[Token<'_>], i: usize) -> Option<(usize, u64, usize)> {
    let mut acc = CardinalAcc::default();
    let mut consumed = 0usize;
    let mut idx = i;

    while idx < tokens.len() {
        let tok = &tokens[idx];
        if idx > i && !tok.leading.is_empty() {
            break;
        }

        // Optional internal `"and"` only immediately after `"hundred"`/`"thousand"`/`"million"`.
        if idx > i && tok.lower == "and" {
            if acc.last_had_scale
                && !tok.has_trailing_punct()
                && tokens.get(idx + 1).is_some_and(|n| is_cardinal_atom(&n.lower))
            {
                idx += 1;
                consumed += 1;
                acc.last_had_scale = false;
                continue;
            }
            break;
        }

        let subwords: Vec<&str> = if tok.lower.contains('-') {
            let split: Vec<&str> = tok.lower.split('-').collect();
            if split.iter().all(|s| is_cardinal_atom(s)) {
                split
            } else {
                break;
            }
        } else {
            vec![tok.lower.as_str()]
        };

        let mut local = acc;
        let mut token_accepted = true;
        for word in subwords {
            if !local.step(word) {
                token_accepted = false;
                break;
            }
        }

        if !token_accepted {
            break;
        }

        acc = local;
        consumed += 1;
        idx += 1;

        if tok.has_trailing_punct() {
            break;
        }
    }

    if consumed == 0 {
        None
    } else {
        Some((consumed, acc.value(), acc.parts))
    }
}

fn parse_hyphenated_ordinal(lower: &str) -> Option<u64> {
    let parts: Vec<&str> = lower.split('-').collect();
    if parts.len() == 2 {
        if let (Some(tens), Some(ord)) = (parse_tens(parts[0]), parse_small_ordinal(parts[1])) {
            if ord < 10 {
                return Some(tens + ord);
            }
        }
    }
    None
}

fn parse_ordinal(tokens: &[Token<'_>], i: usize) -> Option<(usize, u64)> {
    // Try single ordinal or compound `"<cardinal prefix> <ordinal tail>"` (`"twenty first"`, `"twenty-first"`).
    if i >= tokens.len() {
        return None;
    }

    // Case 1: Single token hyphenated ordinal (`"twenty-first"`) or standalone (`"twentieth"`).
    let first = &tokens[i];
    if let Some(val) = parse_hyphenated_ordinal(&first.lower).or_else(|| parse_ordinal_word(&first.lower)) {
        return Some((1, val));
    }

    // Case 2: Compound `<cardinal prefix>` followed by `<ordinal tail>` (e.g. `"twenty"` `"first"`,
    // `"two"` `"hundredth"`, or `"one hundred and twenty-first"`).
    let mut j = i;
    let mut acc = CardinalAcc::default();

    while j < tokens.len() {
        let tok = &tokens[j];
        if j > i && !tok.leading.is_empty() {
            break;
        }

        if j > i {
            if let Some(ord) = parse_ordinal_word(&tok.lower) {
                if tok.lower == "hundredth" && acc.current > 0 && acc.current < 100 {
                    return Some(((j - i) + 1, acc.total + acc.current * 100));
                }
                if let Some(scale) = parse_large_scale_ordinal(&tok.lower) {
                    if acc.current > 0 {
                        return Some(((j - i) + 1, acc.total + acc.current * scale));
                    }
                }
                if (ord < 10 && acc.current >= 20 && acc.current % 10 == 0)
                    || (ord < 100 && acc.current > 0 && acc.current % 100 == 0)
                    || (ord < 100 && acc.total > 0 && acc.current == 0)
                {
                    return Some(((j - i) + 1, acc.value() + ord));
                }
                break;
            }
            if let Some(ord) = parse_hyphenated_ordinal(&tok.lower) {
                if acc.current == 0 && acc.total > 0 || (acc.current > 0 && acc.current % 100 == 0) {
                    return Some(((j - i) + 1, acc.value() + ord));
                }
                break;
            }
        }

        if j > i && tok.lower == "and" && acc.last_had_scale && !tok.has_trailing_punct() {
            j += 1;
            acc.last_had_scale = false;
            continue;
        }

        if !acc.step(&tok.lower) {
            break;
        }

        if tok.has_trailing_punct() {
            break;
        }
        j += 1;
    }

    None
}

fn is_numeric_word_or_hyphen(lower: &str) -> bool {
    if is_cardinal_atom(lower)
        || parse_ordinal_word(lower).is_some()
        || matches!(lower, "hundred" | "thousand" | "million" | "billion")
    {
        return true;
    }
    if lower.contains('-') {
        let parts: Vec<&str> = lower.split('-').collect();
        return parts.len() == 2
            && parse_tens(parts[0]).is_some()
            && (parse_unit(parts[1]).is_some() || parse_small_ordinal(parts[1]).is_some());
    }
    false
}

fn is_cardinal_atom(w: &str) -> bool {
    parse_unit(w).is_some() || parse_teens(w).is_some() || parse_tens(w).is_some()
}

fn parse_cardinal_atom(w: &str) -> Option<u64> {
    parse_unit(w).or_else(|| parse_teens(w)).or_else(|| parse_tens(w))
}

fn parse_digit_or_oh(w: &str) -> Option<u64> {
    if w == "oh" {
        Some(0)
    } else {
        parse_unit(w)
    }
}

fn parse_unit(w: &str) -> Option<u64> {
    match w {
        "zero" => Some(0),
        "one" => Some(1),
        "two" => Some(2),
        "three" => Some(3),
        "four" => Some(4),
        "five" => Some(5),
        "six" => Some(6),
        "seven" => Some(7),
        "eight" => Some(8),
        "nine" => Some(9),
        _ => None,
    }
}

fn parse_teens(w: &str) -> Option<u64> {
    match w {
        "ten" => Some(10),
        "eleven" => Some(11),
        "twelve" => Some(12),
        "thirteen" => Some(13),
        "fourteen" => Some(14),
        "fifteen" => Some(15),
        "sixteen" => Some(16),
        "seventeen" => Some(17),
        "eighteen" => Some(18),
        "nineteen" => Some(19),
        _ => None,
    }
}

fn parse_tens(w: &str) -> Option<u64> {
    match w {
        "twenty" => Some(20),
        "thirty" => Some(30),
        "forty" => Some(40),
        "fifty" => Some(50),
        "sixty" => Some(60),
        "seventy" => Some(70),
        "eighty" => Some(80),
        "ninety" => Some(90),
        _ => None,
    }
}

fn parse_large_scale(w: &str) -> Option<u64> {
    match w {
        "thousand" => Some(1_000),
        "million" => Some(1_000_000),
        "billion" => Some(1_000_000_000),
        _ => None,
    }
}

fn parse_small_ordinal(w: &str) -> Option<u64> {
    match w {
        "first" => Some(1),
        "second" => Some(2),
        "third" => Some(3),
        "fourth" => Some(4),
        "fifth" => Some(5),
        "sixth" => Some(6),
        "seventh" => Some(7),
        "eighth" => Some(8),
        "ninth" => Some(9),
        _ => None,
    }
}

fn parse_ordinal_word(w: &str) -> Option<u64> {
    parse_small_ordinal(w).or(match w {
        "tenth" => Some(10),
        "eleventh" => Some(11),
        "twelfth" => Some(12),
        "thirteenth" => Some(13),
        "fourteenth" => Some(14),
        "fifteenth" => Some(15),
        "sixteenth" => Some(16),
        "seventeenth" => Some(17),
        "eighteenth" => Some(18),
        "nineteenth" => Some(19),
        "twentieth" => Some(20),
        "thirtieth" => Some(30),
        "fortieth" => Some(40),
        "fiftieth" => Some(50),
        "sixtieth" => Some(60),
        "seventieth" => Some(70),
        "eightieth" => Some(80),
        "ninetieth" => Some(90),
        "hundredth" => Some(100),
        "thousandth" => Some(1_000),
        "millionth" => Some(1_000_000),
        _ => None,
    })
}

fn parse_large_scale_ordinal(w: &str) -> Option<u64> {
    match w {
        "thousandth" => Some(1_000),
        "millionth" => Some(1_000_000),
        _ => None,
    }
}

fn ordinal_suffix(n: u64) -> &'static str {
    let mod100 = n % 100;
    if (11..=13).contains(&mod100) {
        "th"
    } else {
        match n % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        }
    }
}

fn parse_meridiem(w: &str) -> Option<&'static str> {
    match w {
        "am" | "a.m" | "a.m." => Some("AM"),
        "pm" | "p.m" | "p.m." => Some("PM"),
        _ => None,
    }
}

fn month_title(w: &str) -> Option<&'static str> {
    match w {
        "january" => Some("January"),
        "february" => Some("February"),
        "march" => Some("March"),
        "april" => Some("April"),
        "may" => Some("May"),
        "june" => Some("June"),
        "july" => Some("July"),
        "august" => Some("August"),
        "september" => Some("September"),
        "october" => Some("October"),
        "november" => Some("November"),
        "december" => Some("December"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_cardinals_and_preserves_small_prose_numbers() {
        assert_eq!(normalize_text("twenty five"), "25");
        assert_eq!(normalize_text("two hundred and forty"), "240");
        assert_eq!(
            normalize_text("one thousand two hundred thirty four"),
            "1234"
        );
        assert_eq!(normalize_text("twenty-five items"), "25 items");
        assert_eq!(normalize_text("ten out of ten"), "10 out of 10");
        // Small standalone numbers in prose stay untouched
        assert_eq!(normalize_text("that one is mine"), "that one is mine");
        assert_eq!(normalize_text("two days ago"), "two days ago");
        assert_eq!(normalize_text("wait a second please"), "wait a second please");
        assert_eq!(normalize_text("zero five"), "zero five");
    }

    #[test]
    fn normalizes_currencies_percentages_and_decimals() {
        assert_eq!(normalize_text("five dollars."), "$5.");
        assert_eq!(
            normalize_text("five dollars and fifty cents"),
            "$5.50"
        );
        assert_eq!(
            normalize_text("twenty dollars and five cents"),
            "$20.05"
        );
        assert_eq!(normalize_text("five cents"), "5¢");
        assert_eq!(normalize_text("twenty five cents."), "25¢.");
        assert_eq!(normalize_text("zero five dollars"), "zero five dollars");
        assert_eq!(normalize_text("twelve euros,"), "€12,");
        assert_eq!(normalize_text("five percent"), "5%");
        assert_eq!(normalize_text("twelve point five percent"), "12.5%");
        assert_eq!(normalize_text("three point one four"), "3.14");
        assert_eq!(normalize_text("zero point five"), "0.5");
        assert_eq!(normalize_text("good point of view"), "good point of view");
    }

    #[test]
    fn normalizes_times_ordinals_and_digit_sequences() {
        assert_eq!(normalize_text("five p.m."), "5 PM");
        assert_eq!(normalize_text("three thirty p.m."), "3:30 PM");
        assert_eq!(
            normalize_text("meet at three thirty p.m. today"),
            "meet at 3:30 PM today"
        );
        assert_eq!(
            normalize_text("meet at three thirty p.m. Tomorrow"),
            "meet at 3:30 PM. Tomorrow"
        );
        assert_eq!(normalize_text("nine oh five am"), "9:05 AM");
        assert_eq!(normalize_text("five o'clock pm"), "5:00 PM");
        assert_eq!(normalize_text("twenty first century"), "21st century");
        assert_eq!(normalize_text("twenty-first"), "21st");
        assert_eq!(normalize_text("one hundred and twenty-first"), "121st");
        assert_eq!(normalize_text("march third"), "March 3rd");
        assert_eq!(normalize_text("may the first,"), "May 1st,");
        assert_eq!(normalize_text("error four zero four"), "error 404");
        assert_eq!(normalize_text("eight oh eight oh"), "8080");
        assert_eq!(normalize_text("one, two, three"), "one, two, three");
    }
}
