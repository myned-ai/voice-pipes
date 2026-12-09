//! Provider-agnostic, language-aware TTS text normalization (verbalization).
//!
//! Local neural TTS models such as Pocket TTS, Piper, and Kokoro have little
//! or no built-in text normalization: raw symbols, currencies, emails, IBANs,
//! phone numbers, long digit codes, and technical acronyms are fed straight
//! into the tokenizer and often cause high WER, looping, or hallucinations.
//!
//! [`NormalizingTtsProvider`] wraps any [`TtsProvider`] at the engine seam so
//! chat transcripts, UI captions, and audit logs preserve the original text
//! while the TTS engine receives clean, speakable text tailored to the active
//! language (`[pipeline.tts_normalize]`).

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use voice_pipes_sdk::audio::AudioFrame;
use voice_pipes_sdk::component::{Component, DeviceInfo, ModelIdentity};
use voice_pipes_sdk::tts::{
    SynthesisHints, SynthesisRequest, TtsError, TtsProvider, TtsSession, TtsSessionConfig,
};

use super::normalize_lexicon::{CurrencyUnits, LanguageLexicon, WordOverrides};

fn default_language() -> String {
    "en".to_string()
}

fn default_true() -> bool {
    true
}

/// Per-rule switches inside `[pipeline.tts_normalize]`. All default to `true`
/// when `enabled = true`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "Independent per-rule feature flags for operator TOML configuration"
)]
pub struct TtsNormalizeRules {
    #[serde(default = "default_true")]
    pub currencies: bool,
    #[serde(default = "default_true")]
    pub percentages: bool,
    #[serde(default = "default_true")]
    pub emails: bool,
    #[serde(default = "default_true")]
    pub urls: bool,
    #[serde(default = "default_true")]
    pub times: bool,
    #[serde(default = "default_true")]
    pub phone_numbers: bool,
    #[serde(default = "default_true")]
    pub codes: bool,
    #[serde(default = "default_true")]
    pub long_digits: bool,
    #[serde(default = "default_true")]
    pub acronyms: bool,
    #[serde(default = "default_true")]
    pub punctuation: bool,
}

impl Default for TtsNormalizeRules {
    fn default() -> Self {
        Self {
            currencies: true,
            percentages: true,
            emails: true,
            urls: true,
            times: true,
            phone_numbers: true,
            codes: true,
            long_digits: true,
            acronyms: true,
            punctuation: true,
        }
    }
}

/// Configuration for pipeline-level TTS text normalization (`[pipeline.tts_normalize]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TtsNormalizeConfig {
    /// Enable provider-agnostic text normalization before TTS synthesis (default: `false`).
    #[serde(default)]
    pub enabled: bool,
    /// Default language code (`"en"`, `"de"`, `"fr"`, `"es"`, `"it"`, `"pt"`,
    /// `"nl"`, `"hr"`, `"el"`, or any custom code paired with `[words]`).
    /// Overridden per-turn when `SynthesisHints::language` is set.
    #[serde(default = "default_language")]
    pub language: String,
    /// Per-rule enable/disable switches (all default `true`).
    #[serde(default)]
    pub rules: TtsNormalizeRules,
    /// Optional spoken connector/unit overrides (`[pipeline.tts_normalize.words]`)
    /// layered on top of the language preset.
    #[serde(default)]
    pub words: WordOverrides,
    /// Optional token-level pronunciation overrides (e.g. `{ "gRPC" = "G R P C" }`).
    /// Checked before built-in rules.
    #[serde(default)]
    pub overrides: BTreeMap<String, String>,
}

impl Default for TtsNormalizeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            language: default_language(),
            rules: TtsNormalizeRules::default(),
            words: WordOverrides::default(),
            overrides: BTreeMap::new(),
        }
    }
}

/// Built-in spoken expansions for technical acronyms and airport/code tokens
/// that local TTS models frequently mispronounce when fed raw.
fn builtin_acronym(token: &str) -> Option<&'static str> {
    match token {
        "gRPC" | "GRPC" => Some("G R P C"),
        "SQLite" | "SQLITE" => Some("S Q Lite"),
        "API" => Some("A P I"),
        "APIs" => Some("A P Is"),
        "HTTP" => Some("H T T P"),
        "HTTPS" => Some("H T T P S"),
        "URL" => Some("U R L"),
        "URLs" => Some("U R Ls"),
        "CPU" => Some("C P U"),
        "CPUs" => Some("C P Us"),
        "GPU" => Some("G P U"),
        "GPUs" => Some("G P Us"),
        "SDK" => Some("S D K"),
        "CLI" => Some("C L I"),
        "STT" => Some("S T T"),
        "TTS" => Some("T T S"),
        "VAD" => Some("V A D"),
        "LLM" => Some("L L M"),
        "LLMs" => Some("L L Ms"),
        "JWT" => Some("J W T"),
        "SFO" => Some("S F O"),
        "JFK" => Some("J F K"),
        "LAX" => Some("L A X"),
        "AM" | "a.m." | "A.M." => Some("A M"),
        "PM" | "p.m." | "P.M." => Some("P M"),
        _ => None,
    }
}

/// Normalize raw text into speakable text according to `cfg` and an optional
/// per-turn language override (falling back to `cfg.language`).
#[must_use]
pub fn normalize_for_tts(
    text: &str,
    cfg: &TtsNormalizeConfig,
    lang_override: Option<&str>,
) -> String {
    let lang = lang_override.unwrap_or(&cfg.language);
    let lex = LanguageLexicon::for_language(lang, &cfg.words);
    normalize_with_lexicon(text, cfg, &lex)
}

fn normalize_with_lexicon(text: &str, cfg: &TtsNormalizeConfig, lex: &LanguageLexicon) -> String {
    let cleaned = if cfg.rules.punctuation {
        normalize_punctuation(text)
    } else {
        text.to_string()
    };
    let raw_tokens: Vec<&str> = cleaned.split_whitespace().collect();
    if raw_tokens.is_empty() {
        return String::new();
    }

    let is_digit_group: Vec<bool> = raw_tokens
        .iter()
        .map(|tok| {
            let (_, core, _) = split_affixes(tok);
            (2..=4).contains(&core.len()) && core.bytes().all(|b| b.is_ascii_digit())
        })
        .collect();

    let mut out = Vec::with_capacity(raw_tokens.len());
    for (idx, tok) in raw_tokens.iter().enumerate() {
        let in_digit_run = is_digit_group.get(idx).copied().unwrap_or(false)
            && (idx
                .checked_sub(1)
                .and_then(|i| is_digit_group.get(i))
                .copied()
                .unwrap_or(false)
                || is_digit_group.get(idx + 1).copied().unwrap_or(false));

        let (lead, core, trail) = split_affixes(tok);
        let core_expanded = if core.is_empty() {
            String::new()
        } else if let Some(custom) = cfg.overrides.get(core) {
            custom.clone()
        } else {
            normalize_token(core, in_digit_run, &cfg.rules, lex)
        };

        let mut assembled = String::with_capacity(lead.len() + core_expanded.len() + trail.len());
        assembled.push_str(lead);
        assembled.push_str(&core_expanded);
        assembled.push_str(trail);
        out.push(assembled);
    }

    collapse_spaces_and_commas(&out.join(" "))
}

/// Replace punctuation that causes TTS pauses, skips, or prosody breaks.
fn normalize_punctuation(text: &str) -> String {
    let mut s = text
        .replace("...", ", ")
        .replace(['\u{2026}', '\u{2014}', '\u{2013}', ';'], ", ");
    s = s
        .replace(['\u{2018}', '\u{2019}'], "'")
        .replace(['\u{201C}', '\u{201D}'], "\"");
    s
}

/// Strip leading and trailing punctuation from a whitespace-delimited token,
/// keeping leading currency (`$`, `€`, `£`), `+`, and trailing `%` inside `core`.
fn split_affixes(tok: &str) -> (&str, &str, &str) {
    let mut start = 0usize;
    for (idx, ch) in tok.char_indices() {
        if matches!(ch, '(' | '[' | '"' | '\'' | '«') {
            start = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    let rest = tok.get(start..).unwrap_or("");
    let mut end = rest.len();
    for (idx, ch) in rest.char_indices().rev() {
        let is_trail = matches!(ch, ')' | ']' | '"' | ',' | '?' | '!' | ':' | ';')
            || (ch == '.' && !is_internal_dot_token(rest.get(..idx + 1).unwrap_or("")));
        if is_trail {
            end = idx;
        } else {
            break;
        }
    }
    let lead = tok.get(..start).unwrap_or("");
    let core = rest.get(..end).unwrap_or("");
    let trail = rest.get(end..).unwrap_or("");
    (lead, core, trail)
}

fn is_internal_dot_token(s: &str) -> bool {
    matches!(s, "a.m." | "p.m." | "A.M." | "P.M.")
}

fn normalize_token(
    core: &str,
    in_digit_run: bool,
    rules: &TtsNormalizeRules,
    lex: &LanguageLexicon,
) -> String {
    if rules.acronyms
        && let Some(acronym) = builtin_acronym(core)
    {
        return acronym.to_string();
    }
    if rules.emails
        && let Some(email) = try_expand_email(core, lex)
    {
        return email;
    }
    if rules.urls
        && let Some(url) = try_expand_url(core, lex)
    {
        return url;
    }
    if rules.currencies
        && let Some(currency) = try_expand_currency(core, lex)
    {
        return currency;
    }
    if rules.percentages
        && let Some(pct) = try_expand_percent(core, lex)
    {
        return pct;
    }
    if rules.times
        && let Some(time) = try_expand_time(core, lex)
    {
        return time;
    }
    if rules.phone_numbers
        && let Some(plus_digits) = try_expand_plus_digits(core, lex)
    {
        return plus_digits;
    }
    if rules.codes
        && let Some(code) = try_expand_alnum_code(core, rules.phone_numbers)
    {
        return code;
    }
    if rules.long_digits
        && let Some(digits) = try_expand_digits(core, in_digit_run)
    {
        return digits;
    }
    core.to_string()
}

fn try_expand_email(tok: &str, lex: &LanguageLexicon) -> Option<String> {
    let (local, domain) = tok.split_once('@')?;
    if local.is_empty() || domain.is_empty() || !domain.contains('.') {
        return None;
    }
    let local_spoken = expand_identifier_dots(local, lex);
    let domain_spoken = expand_identifier_dots(domain, lex);
    Some(format!("{local_spoken} {} {domain_spoken}", lex.at))
}

fn try_expand_url(tok: &str, lex: &LanguageLexicon) -> Option<String> {
    let stripped = tok
        .strip_prefix("https://")
        .or_else(|| tok.strip_prefix("http://"))?;
    if stripped.is_empty() {
        return None;
    }
    let parts: Vec<String> = stripped
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|seg| expand_identifier_dots(seg, lex))
        .collect();
    Some(parts.join(&format!(" {} ", lex.slash)))
}

fn expand_identifier_dots(s: &str, lex: &LanguageLexicon) -> String {
    let dash = format!(" {} ", lex.dash);
    let underscore = format!(" {} ", lex.underscore);
    let parts: Vec<String> = s
        .split('.')
        .map(|seg| seg.replace('-', &dash).replace('_', &underscore))
        .collect();
    parts.join(&format!(" {} ", lex.dot))
}

/// Parse a numeric string that may contain thousands separators and/or a
/// decimal separator (e.g. `1,299.95`, `1.299,95`, `1,000`, `14,99`, `12.5`)
/// into `(whole_digits, optional_fractional_digits)`.
fn parse_grouped_number(raw: &str) -> Option<(String, Option<String>)> {
    if raw.is_empty()
        || !raw
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b',' || b == b'.')
    {
        return None;
    }
    let last_comma = raw.rfind(',');
    let last_dot = raw.rfind('.');
    let dec_pos = match (last_comma, last_dot) {
        (Some(c), Some(d)) => Some(c.max(d)),
        (Some(pos), None) | (None, Some(pos)) => {
            let sep = raw.as_bytes().get(pos).copied()?;
            let sep_count = raw.bytes().filter(|&b| b == sep).count();
            let after_len = raw.len().saturating_sub(pos + 1);
            // Multiple occurrences (e.g. `1,000,000`) or a single separator
            // followed by exactly 3 digits (`1,000`) is a thousands separator.
            if sep_count > 1 || after_len == 3 {
                None
            } else {
                Some(pos)
            }
        }
        (None, None) => None,
    };

    if let Some(pos) = dec_pos {
        let whole: String = raw
            .get(..pos)?
            .chars()
            .filter(char::is_ascii_digit)
            .collect();
        let frac: String = raw
            .get(pos + 1..)?
            .chars()
            .filter(char::is_ascii_digit)
            .collect();
        if whole.is_empty() || frac.is_empty() {
            return None;
        }
        Some((whole, Some(frac)))
    } else {
        let whole: String = raw.chars().filter(char::is_ascii_digit).collect();
        if whole.is_empty() {
            return None;
        }
        Some((whole, None))
    }
}

fn try_expand_currency(tok: &str, lex: &LanguageLexicon) -> Option<String> {
    let (rest, units): (&str, &CurrencyUnits) = if let Some(r) = tok.strip_prefix('$') {
        (r, &lex.usd)
    } else if let Some(r) = tok.strip_prefix('€') {
        (r, &lex.eur)
    } else if let Some(r) = tok.strip_suffix('€') {
        (r, &lex.eur)
    } else {
        let r = tok.strip_prefix('£')?;
        (r, &lex.gbp)
    };

    let (whole, frac_opt) = parse_grouped_number(rest)?;
    let major_unit = if whole == "1" {
        &units.major_singular
    } else {
        &units.major_plural
    };

    if let Some(frac) = frac_opt {
        if frac.len() == 2 {
            let cents_num: u32 = frac.parse().ok()?;
            if cents_num == 0 {
                return Some(format!("{whole} {major_unit}"));
            }
            let minor_unit = if cents_num == 1 {
                &units.minor_singular
            } else {
                &units.minor_plural
            };
            return Some(format!(
                "{whole} {major_unit} {} {cents_num} {minor_unit}",
                lex.and
            ));
        }
        return Some(format!("{whole} {} {frac} {major_unit}", lex.point));
    }

    Some(format!("{whole} {major_unit}"))
}

fn try_expand_percent(tok: &str, lex: &LanguageLexicon) -> Option<String> {
    let num = tok.strip_suffix('%')?;
    let (whole, frac_opt) = parse_grouped_number(num)?;
    if let Some(frac) = frac_opt {
        Some(format!("{whole} {} {frac} {}", lex.point, lex.percent))
    } else {
        Some(format!("{whole} {}", lex.percent))
    }
}

fn try_expand_time(tok: &str, lex: &LanguageLexicon) -> Option<String> {
    let (h, m) = tok.split_once(':')?;
    if !(1..=2).contains(&h.len())
        || m.len() != 2
        || !h.bytes().all(|b| b.is_ascii_digit())
        || !m.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    if m == "00" {
        Some(h.to_string())
    } else if let Some(second) = m.strip_prefix('0') {
        Some(format!("{h} {} {second}", lex.oh))
    } else {
        Some(format!("{h} {m}"))
    }
}

fn try_expand_plus_digits(tok: &str, lex: &LanguageLexicon) -> Option<String> {
    let rest = tok.strip_prefix('+')?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
        return None;
    }
    if rest.contains('-') {
        let groups: Vec<String> = rest
            .split('-')
            .filter(|g| !g.is_empty())
            .map(spell_chars)
            .collect();
        return Some(format!("{} {}", lex.plus, groups.join(", ")));
    }
    Some(format!("{} {}", lex.plus, spell_chars(rest)))
}

fn try_expand_alnum_code(tok: &str, phone_numbers: bool) -> Option<String> {
    let has_digit = tok.bytes().any(|b| b.is_ascii_digit());
    let has_alpha = tok.bytes().any(|b| b.is_ascii_alphabetic());
    let all_code_chars = tok.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !has_digit || !all_code_chars || is_english_ordinal(tok) {
        return None;
    }

    if !has_alpha && tok.contains('-') && phone_numbers {
        let groups: Vec<String> = tok
            .split('-')
            .filter(|g| !g.is_empty())
            .map(spell_chars)
            .collect();
        return Some(groups.join(", "));
    }

    if has_alpha {
        if tok.contains('-') {
            let groups: Vec<String> = tok
                .split('-')
                .filter(|g| !g.is_empty())
                .map(spell_chars)
                .collect();
            return Some(groups.join(", "));
        }
        if tok.bytes().any(|b| b.is_ascii_uppercase()) {
            return Some(spell_chars(tok));
        }
    }

    None
}

fn is_english_ordinal(tok: &str) -> bool {
    let lower = tok.to_ascii_lowercase();
    let Some(prefix) = lower
        .strip_suffix("st")
        .or_else(|| lower.strip_suffix("nd"))
        .or_else(|| lower.strip_suffix("rd"))
        .or_else(|| lower.strip_suffix("th"))
    else {
        return false;
    };
    !prefix.is_empty() && prefix.bytes().all(|b| b.is_ascii_digit())
}

fn try_expand_digits(tok: &str, in_digit_run: bool) -> Option<String> {
    if tok.is_empty() || !tok.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let has_leading_zero = tok.len() >= 2 && tok.starts_with('0');
    if tok.len() >= 5 {
        return Some(spell_digits_grouped(tok));
    }
    if has_leading_zero || in_digit_run {
        return Some(spell_chars(tok));
    }
    None
}

fn spell_chars(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push(ch.to_ascii_uppercase());
    }
    out
}

fn spell_digits_grouped(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let groups: Vec<String> = chars
        .chunks(3)
        .map(|chunk| {
            let mut g = String::with_capacity(chunk.len() * 2);
            for (i, &c) in chunk.iter().enumerate() {
                if i > 0 {
                    g.push(' ');
                }
                g.push(c);
            }
            g
        })
        .collect();
    groups.join(", ")
}

fn collapse_spaces_and_commas(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.replace(" ,", ",")
        .replace(", ,", ",")
        .trim()
        .to_string()
}

/// [`TtsProvider`] decorator that applies [`normalize_for_tts`] to every
/// synthesis request before delegating to the inner provider.
pub struct NormalizingTtsProvider {
    inner: Box<dyn TtsProvider>,
    config: Arc<TtsNormalizeConfig>,
    default_lexicon: Arc<LanguageLexicon>,
}

impl std::fmt::Debug for NormalizingTtsProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NormalizingTtsProvider")
            .field("inner", &self.inner.name())
            .field("language", &self.config.language)
            .field("overrides", &self.config.overrides.len())
            .finish_non_exhaustive()
    }
}

impl NormalizingTtsProvider {
    /// Wrap `inner` with TTS text normalization configured by `cfg`.
    #[must_use]
    pub fn new(inner: Box<dyn TtsProvider>, cfg: &TtsNormalizeConfig) -> Self {
        let default_lexicon = Arc::new(LanguageLexicon::for_language(&cfg.language, &cfg.words));
        Self {
            inner,
            config: Arc::new(cfg.clone()),
            default_lexicon,
        }
    }

    fn normalize(&self, text: &str, lang_override: Option<&str>) -> String {
        match lang_override {
            Some(lang) if !lang.eq_ignore_ascii_case(&self.config.language) => {
                normalize_for_tts(text, &self.config, Some(lang))
            }
            _ => normalize_with_lexicon(text, &self.config, &self.default_lexicon),
        }
    }
}

#[async_trait]
impl TtsProvider for NormalizingTtsProvider {
    async fn synthesize(&self, text: &str) -> Result<AudioFrame, TtsError> {
        let normalized = self.normalize(text, None);
        self.inner.synthesize(&normalized).await
    }

    async fn synthesize_stream(
        &self,
        req: SynthesisRequest<'_>,
        tx: mpsc::Sender<AudioFrame>,
        cancel: CancellationToken,
    ) -> Result<(), TtsError> {
        let lang_override = req.hints.and_then(|h| h.language.as_deref());
        let normalized = self.normalize(req.text, lang_override);
        let forwarded = SynthesisRequest::new(&normalized)
            .with_hints(req.hints)
            .with_word_timing(req.word_tx);
        self.inner.synthesize_stream(forwarded, tx, cancel).await
    }

    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn warm_up(&self) -> Result<(), TtsError> {
        self.inner.warm_up().await
    }

    async fn model_identity(&self) -> Option<ModelIdentity> {
        self.inner.model_identity().await
    }

    async fn device_info(&self) -> Option<DeviceInfo> {
        self.inner.device_info().await
    }

    fn supports_word_timestamps(&self) -> bool {
        self.inner.supports_word_timestamps()
    }

    fn sentence_chunking(&self) -> bool {
        self.inner.sentence_chunking()
    }

    fn supported_inline_tags(&self) -> &'static [&'static str] {
        self.inner.supported_inline_tags()
    }

    async fn open_tts_session(
        &self,
        cfg: &TtsSessionConfig,
    ) -> Result<Option<Box<dyn TtsSession>>, TtsError> {
        let Some(session) = self.inner.open_tts_session(cfg).await? else {
            return Ok(None);
        };
        Ok(Some(Box::new(NormalizingTtsSession {
            inner: session,
            config: Arc::clone(&self.config),
        })))
    }

    fn as_component(&self) -> Option<Arc<dyn Component>> {
        self.inner.as_component()
    }
}

struct NormalizingTtsSession {
    inner: Box<dyn TtsSession>,
    config: Arc<TtsNormalizeConfig>,
}

#[async_trait]
impl TtsSession for NormalizingTtsSession {
    async fn push_user_audio(&mut self, frame: &AudioFrame) -> Result<(), TtsError> {
        self.inner.push_user_audio(frame).await
    }

    async fn commit_user_turn(&mut self) -> Result<(), TtsError> {
        self.inner.commit_user_turn().await
    }

    async fn synthesize_turn(
        &mut self,
        text: &str,
        hints: Option<&SynthesisHints>,
        tx: mpsc::Sender<AudioFrame>,
    ) -> Result<(), TtsError> {
        let lang_override = hints.and_then(|h| h.language.as_deref());
        let normalized = normalize_for_tts(text, &self.config, lang_override);
        self.inner.synthesize_turn(&normalized, hints, tx).await
    }

    async fn cancel(&mut self) -> Result<(), TtsError> {
        self.inner.cancel().await
    }

    async fn close(self: Box<Self>) -> Result<(), TtsError> {
        self.inner.close().await
    }
}

#[cfg(test)]
#[path = "tests/normalize.rs"]
mod tests;
