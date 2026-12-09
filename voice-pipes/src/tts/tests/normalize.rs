use super::*;

fn en_cfg() -> TtsNormalizeConfig {
    TtsNormalizeConfig {
        enabled: true,
        ..TtsNormalizeConfig::default()
    }
}

fn norm(s: &str) -> String {
    normalize_for_tts(s, &en_cfg(), None)
}

#[test]
fn plain_prose_and_years_unchanged() {
    let s = "Hello there, how can I help you today? April 30th, 2026 looks great.";
    assert_eq!(norm(s), s);
}

#[test]
fn expands_currency_and_percent() {
    let s = "Your account ending in 7421 was charged $129.95 on April 30th, 2026; the new monthly rate is $14.99, a 12.5% discount.";
    assert_eq!(
        norm(s),
        "Your account ending in 7421 was charged 129 dollars and 95 cents on April 30th, 2026, the new monthly rate is 14 dollars and 99 cents, a 12 point 5 percent discount."
    );
}

#[test]
fn expands_email_and_url() {
    assert_eq!(
        norm("Send the invoice to billing.team@acme-corp.com or https://status.acme.io/v2."),
        "Send the invoice to billing dot team at acme dash corp dot com or status dot acme dot io slash v2."
    );
}

#[test]
fn expands_phone_and_times() {
    let s = "Call +1 415 890 2743 between 8:30 AM and 6:00 PM.";
    assert_eq!(
        norm(s),
        "Call plus 1 4 1 5 8 9 0 2 7 4 3 between 8 30 A M and 6 P M."
    );
}

#[test]
fn expands_iban_and_routing_pin() {
    assert_eq!(
        norm("IBAN: DE89 3704 0044 0532 0130 00."),
        "IBAN: D E 8 9 3 7 0 4 0 0 4 4 0 5 3 2 0 1 3 0 0 0."
    );
    assert_eq!(
        norm("The routing number is 021000021 and the verification PIN is 904812."),
        "The routing number is 0 2 1, 0 0 0, 0 2 1 and the verification PIN is 9 0 4, 8 1 2."
    );
}

#[test]
fn expands_flight_and_confirmation_codes() {
    let s = "Flight UA-882 from SFO to JFK. Code: A4K-7H2.";
    assert_eq!(
        norm(s),
        "Flight U A, 8 8 2 from S F O to J F K. Code: A 4 K, 7 H 2."
    );
}

#[test]
fn expands_acronyms_and_punctuation() {
    assert_eq!(
        norm("Wait — really? That's... interesting!"),
        "Wait, really? That's, interesting!"
    );
    assert_eq!(
        norm("Runs over gRPC and SQLite on CPU."),
        "Runs over G R P C and S Q Lite on C P U."
    );
}

#[test]
fn supports_german_croatian_and_french_lexicons() {
    let cfg = en_cfg();
    assert_eq!(
        normalize_for_tts("Preis 14,99€ (12,5%) an info@firma.de.", &cfg, Some("de")),
        "Preis 14 Euro und 99 Cent (12 Komma 5 Prozent) an info ät firma Punkt de."
    );
    assert_eq!(
        normalize_for_tts(
            "Popust 12,5% na 19,50€ za info@tvrtka.hr.",
            &cfg,
            Some("hr")
        ),
        "Popust 12 zarez 5 posto na 19 eura i 50 centi za info et tvrtka točka hr."
    );
    assert_eq!(
        normalize_for_tts("Tarif 14,99€ avec 12,5% à test@site.fr.", &cfg, Some("fr")),
        "Tarif 14 euros et 99 centimes avec 12 virgule 5 pour cent à test arobase site point fr."
    );
}

#[test]
fn respects_per_rule_toggles_and_custom_words() {
    let mut cfg = en_cfg();
    cfg.rules.emails = false;
    cfg.rules.acronyms = false;
    cfg.words.percent = Some("procent".into());
    cfg.overrides.insert("ONNX".into(), "onics".into());
    assert_eq!(
        normalize_for_tts("Mail a@b.com about ONNX, CPU, 50%.", &cfg, None),
        "Mail a@b.com about onics, CPU, 50 procent."
    );
}

#[test]
fn handles_thousands_and_decimal_currency_separators() {
    assert_eq!(
        norm("Total is $1,299.95."),
        "Total is 1299 dollars and 95 cents."
    );
    assert_eq!(norm("Deposit $1,000 today."), "Deposit 1000 dollars today.");
    assert_eq!(
        normalize_for_tts("Betrag 1.299,95€.", &en_cfg(), Some("de")),
        "Betrag 1299 Euro und 95 Cent."
    );
}

#[test]
fn deserializes_toml_config_with_defaults() {
    let cfg: TtsNormalizeConfig = toml::from_str(
        r#"
        enabled = true
        language = "hr"

        [rules]
        acronyms = false

        [words]
        percent = "posto"

        [overrides]
        gRPC = "G R P C"
        "#,
    )
    .expect("valid TtsNormalizeConfig TOML");
    assert!(cfg.enabled);
    assert_eq!(cfg.language, "hr");
    assert!(cfg.rules.emails);
    assert!(!cfg.rules.acronyms);
    assert_eq!(cfg.words.percent.as_deref(), Some("posto"));
    assert_eq!(
        cfg.overrides.get("gRPC").map(String::as_str),
        Some("G R P C")
    );
}

#[tokio::test]
async fn normalizing_provider_transforms_text_and_respects_language_hint() {
    use std::sync::Mutex;

    struct CaptureTts(Arc<Mutex<Vec<String>>>);

    #[async_trait]
    impl TtsProvider for CaptureTts {
        async fn synthesize(&self, text: &str) -> Result<AudioFrame, TtsError> {
            self.0.lock().unwrap().push(text.to_string());
            Ok(AudioFrame {
                samples: vec![0; 160],
                sample_rate: 16_000,
                channels: 1,
            })
        }
        fn sample_rate(&self) -> u32 {
            16_000
        }
        fn name(&self) -> &'static str {
            "capture"
        }
    }

    let seen = Arc::new(Mutex::new(Vec::new()));
    let provider = NormalizingTtsProvider::new(Box::new(CaptureTts(Arc::clone(&seen))), &en_cfg());

    provider.synthesize("Charged $5.00.").await.unwrap();

    let (tx, _rx) = mpsc::channel(4);
    let mut hints = SynthesisHints::default();
    hints.language = Some("de".into());
    provider
        .synthesize_stream(
            SynthesisRequest::new("Preis 14,99€.").with_hints(Some(&hints)),
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    let recorded = seen.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            "Charged 5 dollars.".to_string(),
            "Preis 14 Euro und 99 Cent.".to_string(),
        ]
    );
}
