//! TTS round-trip scoring -- feeds synthesised audio back through an STT
//! provider and computes WER/CER vs the original input text.
//!
//! As specified for TTS benchmarking stratification,
//! the scorer is intentionally decoupled from the variant-under-test so
//! that an STT bias toward its own audio cannot inflate quality scores.
//! In practice any [`SttProvider`] can be plugged in (Whisper Tiny is
//! the documented default once integrated).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;

use voice_pipes::audio::wav_reader::read_wav;
use voice_pipes::stt::SttProvider;

use crate::types::{DiffKind, DiffToken, JudgeScore};

/// Outcome of scoring a single synthesised utterance.
#[derive(Debug, Clone, PartialEq)]
pub struct TtsScore {
    /// Word error rate vs the expected text (Levenshtein on word tokens,
    /// normalised by reference length). Range `[0.0, ∞)` but typically
    /// clamped at 1.0 by callers.
    pub wer: f64,
    /// Character error rate (Levenshtein on chars, normalised by ref len).
    pub cer: f64,
    /// Raw transcript returned by the reference STT.
    pub transcript: String,
    /// Normalized word-level diff computed with the exact same normalizer as `wer`.
    pub diff: Vec<DiffToken>,
}

/// Pluggable scorer that maps `(expected_text, audio_file) -> TtsScore`.
#[async_trait]
pub trait TtsScorer: Send + Sync {
    /// Human-readable identifier for this judge (e.g. `"parakeet-tdt"`).
    #[expect(
        clippy::unnecessary_literal_bound,
        reason = "implementors like SttRoundTripScorer return a borrowed provider name"
    )]
    fn name(&self) -> &str {
        "default"
    }

    async fn score(&self, expected: &str, audio_path: &Path) -> anyhow::Result<TtsScore>;
}

/// Registry of named [`TtsScorer`] judges for multi-judge consensus scoring
/// and offline re-scoring of persisted TTS WAVs.
#[derive(Default)]
pub struct ScorerRegistry {
    scorers: BTreeMap<String, Arc<dyn TtsScorer>>,
}

impl Clone for ScorerRegistry {
    fn clone(&self) -> Self {
        Self {
            scorers: self
                .scorers
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect(),
        }
    }
}

impl std::fmt::Debug for ScorerRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScorerRegistry")
            .field("scorers", &self.names())
            .finish()
    }
}

impl ScorerRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a scorer under a unique name. If `name` already exists, a
    /// numeric suffix (`#2`, `#3`, ...) is appended so multiple configs of the
    /// same provider type can coexist cleanly.
    pub fn insert(&mut self, name: impl Into<String>, scorer: Arc<dyn TtsScorer>) -> String {
        let base = name.into();
        if !self.scorers.contains_key(&base) {
            self.scorers.insert(base.clone(), scorer);
            return base;
        }
        let mut idx = 2usize;
        loop {
            let candidate = format!("{base}#{idx}");
            if !self.scorers.contains_key(&candidate) {
                self.scorers.insert(candidate.clone(), scorer);
                return candidate;
            }
            idx += 1;
        }
    }

    pub fn is_empty(&self) -> bool {
        self.scorers.is_empty()
    }

    pub fn names(&self) -> Vec<String> {
        self.scorers.keys().cloned().collect()
    }

    /// Return the subset of `(name, scorer)` pairs matching `filter` (or all
    /// registered scorers when `filter` is `None` or empty).
    pub fn select(&self, filter: Option<&[String]>) -> Vec<(String, Arc<dyn TtsScorer>)> {
        match filter {
            Some(wanted) if !wanted.is_empty() => wanted
                .iter()
                .filter_map(|name| {
                    self.scorers
                        .get(name)
                        .map(|s| (name.clone(), Arc::clone(s)))
                })
                .collect(),
            _ => self
                .scorers
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect(),
        }
    }
}

/// Compute the median of a non-empty slice of finite `f64` values.
/// Returns `None` when the slice has no finite values.
pub fn median_f64(values: &[f64]) -> Option<f64> {
    let mut clean: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
    if clean.is_empty() {
        return None;
    }
    clean.sort_by(f64::total_cmp);
    let mid = clean.len() / 2;
    if clean.len() % 2 == 1 {
        clean.get(mid).copied()
    } else {
        match (clean.get(mid.saturating_sub(1)), clean.get(mid)) {
            (Some(&a), Some(&b)) => Some(f64::midpoint(a, b)),
            _ => None,
        }
    }
}

/// Compute consensus `(wer, cer)` as the median across all judges in `scores`.
pub fn consensus_from_judges(scores: &BTreeMap<String, JudgeScore>) -> Option<(f64, f64)> {
    if scores.is_empty() {
        return None;
    }
    let wers: Vec<f64> = scores.values().map(|s| s.wer).collect();
    let cers: Vec<f64> = scores.values().map(|s| s.cer).collect();
    Some((median_f64(&wers)?, median_f64(&cers)?))
}

/// Feeds the synthesised WAV through an [`SttProvider`] and computes
/// WER/CER against the input text.
pub struct SttRoundTripScorer {
    stt: Arc<dyn SttProvider>,
}

impl std::fmt::Debug for SttRoundTripScorer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SttRoundTripScorer")
            .field("stt", &self.stt.name())
            .finish()
    }
}

impl SttRoundTripScorer {
    pub fn new(stt: Arc<dyn SttProvider>) -> Self {
        Self { stt }
    }

    /// Provider name -- surfaced by callers for logging.
    pub fn provider_name(&self) -> &str {
        self.stt.name()
    }
}

#[async_trait]
impl TtsScorer for SttRoundTripScorer {
    fn name(&self) -> &str {
        self.stt.name()
    }

    async fn score(&self, expected: &str, audio_path: &Path) -> anyhow::Result<TtsScore> {
        let frame = read_wav(audio_path)?;
        let result = self
            .stt
            .transcribe(&frame)
            .await
            .map_err(|e| anyhow::anyhow!("stt round-trip failed: {e}"))?;
        Ok(TtsScore {
            wer: compute_wer(expected, &result.text),
            cer: compute_cer(expected, &result.text),
            diff: compute_word_diff(expected, &result.text),
            transcript: result.text,
        })
    }
}

/// British -> American English spelling map from `OpenAI` Whisper's
/// `EnglishSpellingNormalizer` (MIT License; see repo `NOTICE`).
fn english_spelling_map() -> &'static std::collections::HashMap<String, String> {
    static MAP: std::sync::LazyLock<std::collections::HashMap<String, String>> =
        std::sync::LazyLock::new(|| {
            serde_json::from_str(include_str!("english_spelling.json")).unwrap_or_default()
        });
    &MAP
}

/// Whether the hyphen at `chars[idx]` joins an alphanumeric code containing at
/// least one digit (e.g. `UA-882`, `A4K-7H2`, `415-890`), as opposed to an
/// ordinary hyphenated English word (`real-time`, `twenty-one`).
fn is_alnum_code_hyphen(chars: &[char], idx: usize) -> bool {
    let prev_ok = idx
        .checked_sub(1)
        .and_then(|i| chars.get(i))
        .is_some_and(|c| c.is_alphanumeric());
    let next_ok = chars.get(idx + 1).is_some_and(|c| c.is_alphanumeric());
    if !(prev_ok && next_ok) {
        return false;
    }
    let mut left = idx;
    while left > 0
        && chars
            .get(left - 1)
            .is_some_and(|c| c.is_alphanumeric() || *c == '-')
    {
        left -= 1;
    }
    let mut right = idx + 1;
    while chars
        .get(right)
        .is_some_and(|c| c.is_alphanumeric() || *c == '-')
    {
        right += 1;
    }
    chars
        .get(left..right)
        .is_some_and(|span| span.iter().any(char::is_ascii_digit))
}

/// Whether the dot at `chars[idx]` is the internal dot of `a.m.` or `p.m.`
/// (case-insensitive) at a word boundary, so `a.m.` normalizes to `am` and
/// `p.m.` normalizes to `pm`.
fn is_am_pm_dot(chars: &[char], idx: usize) -> bool {
    let prev = idx.checked_sub(1).and_then(|i| chars.get(i)).copied();
    let before_prev = idx.checked_sub(2).and_then(|i| chars.get(i)).copied();
    let next = chars.get(idx + 1).copied();
    let after_next = chars.get(idx + 2).copied();
    let prev_is_ap = matches!(prev, Some('a' | 'A' | 'p' | 'P'));
    let starts_word = before_prev.is_none_or(|c| !c.is_alphanumeric());
    let next_is_m = matches!(next, Some('m' | 'M'));
    let ends_word = after_next.is_none_or(|c| !c.is_alphanumeric());
    prev_is_ap && starts_word && next_is_m && ends_word
}

/// Deterministic text normalizer for WER/CER scoring (aligned with Whisper's
/// `EnglishTextNormalizer` conventions without external runtime dependencies):
///
/// - Lowercases Unicode alphanumerics and normalizes curly apostrophes
/// - Folds common cross-dialect ligatures/variants (`ß` -> `ss`, `œ` -> `oe`, `æ` -> `ae`)
/// - Normalizes `a.m.`/`p.m.` -> `am`/`pm`, `+1` -> `plus 1`, and hyphenated
///   alphanumeric codes (`UA-882` -> `ua882`, `A4K-7H2` -> `a4k7h2`)
/// - Strips punctuation and collapses whitespace
/// - Expands common English contractions (`don't` -> `do not`)
/// - Normalizes British -> American English spellings via Whisper's `english.json`
/// - Normalizes spoken English cardinals (`one hundred` -> `100`) and collapses adjacent digits
/// - Drops hesitation fillers (`uh`, `um`, `umm`, `uhh`)
pub fn normalize_text_for_wer(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut cleaned = String::with_capacity(text.len() + 8);
    let mut last_space = true;
    for (idx, &ch) in chars.iter().enumerate() {
        match ch {
            '\u{2018}' | '\u{2019}' | '\'' => {
                cleaned.push('\'');
                last_space = false;
            }
            'ß' | 'ẞ' => {
                cleaned.push_str("ss");
                last_space = false;
            }
            'œ' | 'Œ' => {
                cleaned.push_str("oe");
                last_space = false;
            }
            'æ' | 'Æ' => {
                cleaned.push_str("ae");
                last_space = false;
            }
            '-' if is_alnum_code_hyphen(&chars, idx) => {
                // Join hyphenated alphanumeric codes (UA-882 -> ua882) without
                // affecting ordinary hyphenated English words (real-time).
            }
            '.' if is_am_pm_dot(&chars, idx) => {
                // Join `a.m.` -> `am` and `p.m.` -> `pm`.
            }
            '+' if chars.get(idx + 1).is_some_and(char::is_ascii_digit) => {
                if !last_space {
                    cleaned.push(' ');
                }
                cleaned.push_str("plus ");
                last_space = true;
            }
            c if c.is_alphanumeric() => {
                for lc in c.to_lowercase() {
                    cleaned.push(lc);
                }
                last_space = false;
            }
            _ => {
                if !last_space {
                    cleaned.push(' ');
                    last_space = true;
                }
            }
        }
    }

    let spelling = english_spelling_map();
    let mut tokens: Vec<&str> = Vec::new();
    for raw in cleaned.split_whitespace() {
        let tok = raw.trim_matches('\'');
        if tok.is_empty() || matches!(tok, "uh" | "um" | "umm" | "uhh") {
            continue;
        }
        if let Some(expanded) = expand_english_token(tok) {
            tokens.extend(expanded.split_whitespace());
        } else if let Some(us_spelling) = spelling.get(tok) {
            tokens.push(us_spelling.as_str());
        } else {
            tokens.push(tok);
        }
    }
    let with_numbers = normalize_spoken_numbers(&tokens);
    collapse_adjacent_digits(with_numbers).join(" ")
}

fn spoken_unit(tok: &str) -> Option<u64> {
    match tok {
        "zero" | "oh" => Some(0),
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

fn spoken_teen(tok: &str) -> Option<u64> {
    match tok {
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

fn spoken_ten(tok: &str) -> Option<u64> {
    match tok {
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

fn is_number_word(tok: &str) -> bool {
    spoken_unit(tok).is_some()
        || spoken_teen(tok).is_some()
        || spoken_ten(tok).is_some()
        || matches!(tok, "hundred" | "thousand")
}

/// Convert spoken English cardinal sequences (`"one hundred"`, `"a hundred"`,
/// `"hundred"`, `"two hundred and fifty"`, `"four eight two"`, `"twenty twenty six"`)
/// into ASCII digit strings so equivalent pronunciations score identically.
fn normalize_spoken_numbers(tokens: &[&str]) -> Vec<String> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while let Some(&tok) = tokens.get(i) {
        // Handle `"a hundred"` / `"a thousand"` without touching `"a cat"`.
        if tok == "a"
            && let Some(&next) = tokens.get(i + 1)
            && matches!(next, "hundred" | "thousand")
        {
            i += 1;
            let (val, consumed) = consume_cardinal(&tokens[i..]);
            out.push(val.to_string());
            i += consumed;
            continue;
        }
        if is_number_word(tok) {
            let (val, consumed) = consume_cardinal(&tokens[i..]);
            out.push(val.to_string());
            i += consumed;
            continue;
        }
        out.push(tok.to_string());
        i += 1;
    }
    out
}

/// Consume one coherent spoken cardinal from `slice` (which must start with a
/// number word) and return `(value, tokens_consumed)`.
fn consume_cardinal(slice: &[&str]) -> (u64, usize) {
    let mut total: u64 = 0;
    let mut current: u64 = 0;
    let mut has_current = false;
    let mut last_was_ten = false;
    let mut last_was_scale = false;
    let mut consumed = 0;

    while let Some(&tok) = slice.get(consumed) {
        if tok == "and"
            && last_was_scale
            && slice.get(consumed + 1).is_some_and(|n| is_number_word(n))
        {
            consumed += 1;
            continue;
        }
        if let Some(u) = spoken_unit(tok) {
            if has_current && !last_was_ten && !last_was_scale {
                break;
            }
            current = current.saturating_add(u);
            has_current = true;
            last_was_ten = false;
            last_was_scale = false;
            consumed += 1;
        } else if let Some(t) = spoken_teen(tok) {
            if has_current && !last_was_scale {
                break;
            }
            current = current.saturating_add(t);
            has_current = true;
            last_was_ten = false;
            last_was_scale = false;
            consumed += 1;
        } else if let Some(t) = spoken_ten(tok) {
            if has_current && !last_was_scale {
                break;
            }
            current = current.saturating_add(t);
            has_current = true;
            last_was_ten = true;
            last_was_scale = false;
            consumed += 1;
        } else if tok == "hundred" {
            let base = if has_current { current } else { 1 };
            current = base.saturating_mul(100);
            has_current = true;
            last_was_ten = false;
            last_was_scale = true;
            consumed += 1;
        } else if tok == "thousand" {
            let base = if has_current { current } else { 1 };
            total = total.saturating_add(base.saturating_mul(1000));
            current = 0;
            has_current = false;
            last_was_ten = false;
            last_was_scale = true;
            consumed += 1;
        } else {
            break;
        }
    }

    (total.saturating_add(current), consumed.max(1))
}

/// Merge adjacent ASCII digit-only tokens (`["4", "8", "2"]` -> `["482"]`,
/// `["20", "26"]` -> `["2026"]`) so digit-grouping whitespace never inflates WER.
fn collapse_adjacent_digits(tokens: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(tokens.len());
    for tok in tokens {
        let is_digits = !tok.is_empty() && tok.chars().all(|c| c.is_ascii_digit());
        if is_digits
            && let Some(prev) = out.last_mut()
            && !prev.is_empty()
            && prev.chars().all(|c| c.is_ascii_digit())
        {
            prev.push_str(&tok);
            continue;
        }
        out.push(tok);
    }
    out
}

fn expand_english_token(tok: &str) -> Option<&'static str> {
    match tok {
        "don't" => Some("do not"),
        "can't" => Some("cannot"),
        "won't" => Some("will not"),
        "isn't" => Some("is not"),
        "aren't" => Some("are not"),
        "wasn't" => Some("was not"),
        "weren't" => Some("were not"),
        "didn't" => Some("did not"),
        "doesn't" => Some("does not"),
        "haven't" => Some("have not"),
        "hasn't" => Some("has not"),
        "hadn't" => Some("had not"),
        "wouldn't" => Some("would not"),
        "couldn't" => Some("could not"),
        "shouldn't" => Some("should not"),
        "i'm" => Some("i am"),
        "i've" => Some("i have"),
        "i'll" => Some("i will"),
        "i'd" => Some("i would"),
        "it's" => Some("it is"),
        "that's" => Some("that is"),
        "there's" => Some("there is"),
        "we're" => Some("we are"),
        "they're" => Some("they are"),
        "you're" => Some("you are"),
        "you've" => Some("you have"),
        "you'll" => Some("you will"),
        "we've" => Some("we have"),
        "we'll" => Some("we will"),
        "let's" => Some("let us"),
        "he's" => Some("he is"),
        "she's" => Some("she is"),
        "what's" => Some("what is"),
        "who's" => Some("who is"),
        "where's" => Some("where is"),
        _ => None,
    }
}

/// Compute a word-level diff over the exact normalized token streams produced
/// by [`normalize_text_for_wer`], so UI highlights are guaranteed to agree with
/// [`compute_wer`].
pub fn compute_word_diff(reference: &str, hypothesis: &str) -> Vec<DiffToken> {
    let ref_norm = normalize_text_for_wer(reference);
    let hyp_norm = normalize_text_for_wer(hypothesis);
    let ref_words: Vec<&str> = ref_norm.split_whitespace().collect();
    let hyp_words: Vec<&str> = hyp_norm.split_whitespace().collect();
    let ref_len = ref_words.len();
    let hyp_len = hyp_words.len();

    let mut dp = vec![vec![0usize; hyp_len + 1]; ref_len + 1];
    for row_idx in (0..ref_len).rev() {
        for col_idx in (0..hyp_len).rev() {
            let val = if ref_words.get(row_idx) == hyp_words.get(col_idx) {
                dp.get(row_idx + 1)
                    .and_then(|row| row.get(col_idx + 1))
                    .copied()
                    .unwrap_or(0)
                    + 1
            } else {
                let down = dp
                    .get(row_idx + 1)
                    .and_then(|row| row.get(col_idx))
                    .copied()
                    .unwrap_or(0);
                let right = dp
                    .get(row_idx)
                    .and_then(|row| row.get(col_idx + 1))
                    .copied()
                    .unwrap_or(0);
                down.max(right)
            };
            if let Some(cell) = dp.get_mut(row_idx).and_then(|row| row.get_mut(col_idx)) {
                *cell = val;
            }
        }
    }

    let mut tokens = Vec::with_capacity(ref_len.max(hyp_len));
    let mut ref_idx = 0;
    let mut hyp_idx = 0;
    while ref_idx < ref_len && hyp_idx < hyp_len {
        if let (Some(&rt), Some(&ht)) = (ref_words.get(ref_idx), hyp_words.get(hyp_idx)) {
            if rt == ht {
                tokens.push(DiffToken {
                    text: ht.to_string(),
                    kind: DiffKind::Same,
                });
                ref_idx += 1;
                hyp_idx += 1;
            } else {
                let down = dp
                    .get(ref_idx + 1)
                    .and_then(|row| row.get(hyp_idx))
                    .copied()
                    .unwrap_or(0);
                let right = dp
                    .get(ref_idx)
                    .and_then(|row| row.get(hyp_idx + 1))
                    .copied()
                    .unwrap_or(0);
                if down >= right {
                    tokens.push(DiffToken {
                        text: rt.to_string(),
                        kind: DiffKind::Del,
                    });
                    ref_idx += 1;
                } else {
                    tokens.push(DiffToken {
                        text: ht.to_string(),
                        kind: DiffKind::Ins,
                    });
                    hyp_idx += 1;
                }
            }
        } else {
            break;
        }
    }
    while let Some(&rt) = ref_words.get(ref_idx) {
        tokens.push(DiffToken {
            text: rt.to_string(),
            kind: DiffKind::Del,
        });
        ref_idx += 1;
    }
    while let Some(&ht) = hyp_words.get(hyp_idx) {
        tokens.push(DiffToken {
            text: ht.to_string(),
            kind: DiffKind::Ins,
        });
        hyp_idx += 1;
    }
    tokens
}

/// Word error rate: Levenshtein distance on normalized word tokens
/// divided by the reference length. Returns `0.0` when both sides are
/// empty and `1.0` when only the hypothesis is empty (or vice versa).
pub fn compute_wer(reference: &str, hypothesis: &str) -> f64 {
    let ref_norm = normalize_text_for_wer(reference);
    let hyp_norm = normalize_text_for_wer(hypothesis);
    let r: Vec<&str> = ref_norm.split_whitespace().collect();
    let h: Vec<&str> = hyp_norm.split_whitespace().collect();
    levenshtein_normalised(&r, &h)
}

/// Character error rate: Levenshtein on normalized chars (whitespace
/// preserved). Normalised by reference length.
pub fn compute_cer(reference: &str, hypothesis: &str) -> f64 {
    let r: Vec<char> = normalize_text_for_wer(reference).chars().collect();
    let h: Vec<char> = normalize_text_for_wer(hypothesis).chars().collect();
    levenshtein_normalised(&r, &h)
}

fn levenshtein_normalised<T: Eq>(reference: &[T], hypothesis: &[T]) -> f64 {
    if reference.is_empty() {
        return if hypothesis.is_empty() { 0.0 } else { 1.0 };
    }
    let n = reference.len();
    let m = hypothesis.len();
    // Two-row DP -- O(n) memory.
    let mut prev: Vec<usize> = (0..=m).collect();
    let mut curr = vec![0usize; m + 1];
    for i in 1..=n {
        curr[0] = i;
        for j in 1..=m {
            let cost = usize::from(reference[i - 1] != hypothesis[j - 1]);
            curr[j] = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    // Safe: distance <= max(n, m); we tolerate the precision floor at
    // ~= 2^53 tokens, which is unreachable for benchmark inputs.
    prev[m] as f64 / n as f64
}

#[cfg(test)]
#[path = "tests/scoring.rs"]
mod tests;
