//! Language lexicons and custom word overrides for [`super::normalize`].
//!
//! Ships zero-allocation (`Cow<'static, str>`) built-in spoken connector/unit
//! tables for English and the languages supported by Pocket TTS and Voice Pipes
//! deployments (`en`, `de`, `fr`, `es`, `it`, `pt`, `nl`, `hr`, `el`), and
//! allows any unlisted language to be configured purely in TOML via
//! `[pipeline.tts_normalize.words]`.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

/// Spoken words for a currency's major and minor units (singular / plural).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrencyUnits {
    pub major_singular: Cow<'static, str>,
    pub major_plural: Cow<'static, str>,
    pub minor_singular: Cow<'static, str>,
    pub minor_plural: Cow<'static, str>,
}

impl CurrencyUnits {
    const fn borrowed(
        ms: &'static str,
        mp: &'static str,
        ns: &'static str,
        np: &'static str,
    ) -> Self {
        Self {
            major_singular: Cow::Borrowed(ms),
            major_plural: Cow::Borrowed(mp),
            minor_singular: Cow::Borrowed(ns),
            minor_plural: Cow::Borrowed(np),
        }
    }
}

/// Spoken connector and unit words used by the TTS normalizer for a language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageLexicon {
    pub at: Cow<'static, str>,
    pub dot: Cow<'static, str>,
    pub dash: Cow<'static, str>,
    pub underscore: Cow<'static, str>,
    pub slash: Cow<'static, str>,
    pub plus: Cow<'static, str>,
    pub point: Cow<'static, str>,
    pub percent: Cow<'static, str>,
    pub and: Cow<'static, str>,
    pub oh: Cow<'static, str>,
    pub usd: CurrencyUnits,
    pub eur: CurrencyUnits,
    pub gbp: CurrencyUnits,
}

/// Optional TOML overrides (`[pipeline.tts_normalize.words]`) layered on top
/// of the selected language's built-in lexicon.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WordOverrides {
    pub at: Option<String>,
    pub dot: Option<String>,
    pub dash: Option<String>,
    pub underscore: Option<String>,
    pub slash: Option<String>,
    pub plus: Option<String>,
    pub point: Option<String>,
    pub percent: Option<String>,
    pub and: Option<String>,
    pub oh: Option<String>,
}

impl LanguageLexicon {
    /// Resolve a language code (e.g. `"en"`, `"en-US"`, `"de"`, `"hr"`, `"el"`)
    /// to its built-in lexicon, falling back to English for unknown codes, and
    /// apply any operator-configured [`WordOverrides`].
    #[must_use]
    pub fn for_language(lang: &str, words: &WordOverrides) -> Self {
        let primary = lang
            .split(['-', '_'])
            .next()
            .unwrap_or("en")
            .to_ascii_lowercase();
        let mut lex = match primary.as_str() {
            "de" => Self::german(),
            "fr" => Self::french(),
            "es" => Self::spanish(),
            "it" => Self::italian(),
            "pt" => Self::portuguese(),
            "nl" => Self::dutch(),
            "hr" => Self::croatian(),
            "el" => Self::greek(),
            _ => Self::english(),
        };
        lex.apply_overrides(words);
        lex
    }

    fn apply_overrides(&mut self, w: &WordOverrides) {
        if let Some(v) = &w.at {
            self.at = Cow::Owned(v.clone());
        }
        if let Some(v) = &w.dot {
            self.dot = Cow::Owned(v.clone());
        }
        if let Some(v) = &w.dash {
            self.dash = Cow::Owned(v.clone());
        }
        if let Some(v) = &w.underscore {
            self.underscore = Cow::Owned(v.clone());
        }
        if let Some(v) = &w.slash {
            self.slash = Cow::Owned(v.clone());
        }
        if let Some(v) = &w.plus {
            self.plus = Cow::Owned(v.clone());
        }
        if let Some(v) = &w.point {
            self.point = Cow::Owned(v.clone());
        }
        if let Some(v) = &w.percent {
            self.percent = Cow::Owned(v.clone());
        }
        if let Some(v) = &w.and {
            self.and = Cow::Owned(v.clone());
        }
        if let Some(v) = &w.oh {
            self.oh = Cow::Owned(v.clone());
        }
    }

    const fn english() -> Self {
        Self {
            at: Cow::Borrowed("at"),
            dot: Cow::Borrowed("dot"),
            dash: Cow::Borrowed("dash"),
            underscore: Cow::Borrowed("underscore"),
            slash: Cow::Borrowed("slash"),
            plus: Cow::Borrowed("plus"),
            point: Cow::Borrowed("point"),
            percent: Cow::Borrowed("percent"),
            and: Cow::Borrowed("and"),
            oh: Cow::Borrowed("oh"),
            usd: CurrencyUnits::borrowed("dollar", "dollars", "cent", "cents"),
            eur: CurrencyUnits::borrowed("euro", "euros", "cent", "cents"),
            gbp: CurrencyUnits::borrowed("pound", "pounds", "penny", "pence"),
        }
    }

    const fn german() -> Self {
        Self {
            at: Cow::Borrowed("ät"),
            dot: Cow::Borrowed("Punkt"),
            dash: Cow::Borrowed("Bindestrich"),
            underscore: Cow::Borrowed("Unterstrich"),
            slash: Cow::Borrowed("Schrägstrich"),
            plus: Cow::Borrowed("plus"),
            point: Cow::Borrowed("Komma"),
            percent: Cow::Borrowed("Prozent"),
            and: Cow::Borrowed("und"),
            oh: Cow::Borrowed("null"),
            usd: CurrencyUnits::borrowed("Dollar", "Dollar", "Cent", "Cent"),
            eur: CurrencyUnits::borrowed("Euro", "Euro", "Cent", "Cent"),
            gbp: CurrencyUnits::borrowed("Pfund", "Pfund", "Penny", "Pence"),
        }
    }

    const fn french() -> Self {
        Self {
            at: Cow::Borrowed("arobase"),
            dot: Cow::Borrowed("point"),
            dash: Cow::Borrowed("tiret"),
            underscore: Cow::Borrowed("tiret bas"),
            slash: Cow::Borrowed("barre oblique"),
            plus: Cow::Borrowed("plus"),
            point: Cow::Borrowed("virgule"),
            percent: Cow::Borrowed("pour cent"),
            and: Cow::Borrowed("et"),
            oh: Cow::Borrowed("zéro"),
            usd: CurrencyUnits::borrowed("dollar", "dollars", "cent", "cents"),
            eur: CurrencyUnits::borrowed("euro", "euros", "centime", "centimes"),
            gbp: CurrencyUnits::borrowed("livre", "livres", "penny", "pence"),
        }
    }

    const fn spanish() -> Self {
        Self {
            at: Cow::Borrowed("arroba"),
            dot: Cow::Borrowed("punto"),
            dash: Cow::Borrowed("guion"),
            underscore: Cow::Borrowed("guion bajo"),
            slash: Cow::Borrowed("barra"),
            plus: Cow::Borrowed("más"),
            point: Cow::Borrowed("coma"),
            percent: Cow::Borrowed("por ciento"),
            and: Cow::Borrowed("con"),
            oh: Cow::Borrowed("cero"),
            usd: CurrencyUnits::borrowed("dólar", "dólares", "centavo", "centavos"),
            eur: CurrencyUnits::borrowed("euro", "euros", "céntimo", "céntimos"),
            gbp: CurrencyUnits::borrowed("libra", "libras", "penique", "peniques"),
        }
    }

    const fn italian() -> Self {
        Self {
            at: Cow::Borrowed("chiocciola"),
            dot: Cow::Borrowed("punto"),
            dash: Cow::Borrowed("trattino"),
            underscore: Cow::Borrowed("trattino basso"),
            slash: Cow::Borrowed("barra"),
            plus: Cow::Borrowed("più"),
            point: Cow::Borrowed("virgola"),
            percent: Cow::Borrowed("per cento"),
            and: Cow::Borrowed("e"),
            oh: Cow::Borrowed("zero"),
            usd: CurrencyUnits::borrowed("dollaro", "dollari", "centesimo", "centesimi"),
            eur: CurrencyUnits::borrowed("euro", "euro", "centesimo", "centesimi"),
            gbp: CurrencyUnits::borrowed("sterlina", "sterline", "penny", "pence"),
        }
    }

    const fn portuguese() -> Self {
        Self {
            at: Cow::Borrowed("arroba"),
            dot: Cow::Borrowed("ponto"),
            dash: Cow::Borrowed("hífen"),
            underscore: Cow::Borrowed("sublinhado"),
            slash: Cow::Borrowed("barra"),
            plus: Cow::Borrowed("mais"),
            point: Cow::Borrowed("vírgula"),
            percent: Cow::Borrowed("por cento"),
            and: Cow::Borrowed("e"),
            oh: Cow::Borrowed("zero"),
            usd: CurrencyUnits::borrowed("dólar", "dólares", "centavo", "centavos"),
            eur: CurrencyUnits::borrowed("euro", "euros", "cêntimo", "cêntimos"),
            gbp: CurrencyUnits::borrowed("libra", "libras", "penny", "pence"),
        }
    }

    const fn dutch() -> Self {
        Self {
            at: Cow::Borrowed("apenstaartje"),
            dot: Cow::Borrowed("punt"),
            dash: Cow::Borrowed("streepje"),
            underscore: Cow::Borrowed("laag streepje"),
            slash: Cow::Borrowed("schuine streep"),
            plus: Cow::Borrowed("plus"),
            point: Cow::Borrowed("komma"),
            percent: Cow::Borrowed("procent"),
            and: Cow::Borrowed("en"),
            oh: Cow::Borrowed("nul"),
            usd: CurrencyUnits::borrowed("dollar", "dollar", "cent", "cent"),
            eur: CurrencyUnits::borrowed("euro", "euro", "cent", "cent"),
            gbp: CurrencyUnits::borrowed("pond", "pond", "penny", "pence"),
        }
    }

    const fn croatian() -> Self {
        Self {
            at: Cow::Borrowed("et"),
            dot: Cow::Borrowed("točka"),
            dash: Cow::Borrowed("crtica"),
            underscore: Cow::Borrowed("donja crta"),
            slash: Cow::Borrowed("kosa crta"),
            plus: Cow::Borrowed("plus"),
            point: Cow::Borrowed("zarez"),
            percent: Cow::Borrowed("posto"),
            and: Cow::Borrowed("i"),
            oh: Cow::Borrowed("nula"),
            usd: CurrencyUnits::borrowed("dolar", "dolara", "cent", "centi"),
            eur: CurrencyUnits::borrowed("euro", "eura", "cent", "centi"),
            gbp: CurrencyUnits::borrowed("funta", "funti", "peni", "penija"),
        }
    }

    const fn greek() -> Self {
        Self {
            at: Cow::Borrowed("παπάκι"),
            dot: Cow::Borrowed("τελεία"),
            dash: Cow::Borrowed("παύλα"),
            underscore: Cow::Borrowed("κάτω παύλα"),
            slash: Cow::Borrowed("κάθετος"),
            plus: Cow::Borrowed("συν"),
            point: Cow::Borrowed("κόμμα"),
            percent: Cow::Borrowed("τοις εκατό"),
            and: Cow::Borrowed("και"),
            oh: Cow::Borrowed("μηδέν"),
            usd: CurrencyUnits::borrowed("δολάριο", "δολάρια", "σεντ", "σεντς"),
            eur: CurrencyUnits::borrowed("ευρώ", "ευρώ", "λεπτό", "λεπτά"),
            gbp: CurrencyUnits::borrowed("λίρα", "λίρες", "πένα", "πένες"),
        }
    }
}
