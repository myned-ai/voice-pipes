use super::*;

fn sample_claims(now: u64) -> ClientJwtClaims {
    ClientJwtClaims {
        iss: Some("voice-pipes".to_string()),
        aud: None,
        sub: "user-42".to_string(),
        iat: now,
        exp: now + 300,
        nbf: Some(now),
        jti: Some("tok-1".to_string()),
        tenant_id: Some("acme-corp".to_string()),
        pipeline: Some("support-agent".to_string()),
        max_session_duration_s: Some(600),
        scopes: vec!["ws:connect".to_string()],
    }
}

#[test]
fn sign_and_verify_round_trip() {
    let secret = b"super-secret-signing-key-32-bytes!";
    let signer = JwtSigner::new(secret, Some("voice-pipes".to_string()));
    let verifier = JwtVerifier::new(secret, Some("voice-pipes".to_string()), 30);

    let now = 1_800_000_000;
    let claims = sample_claims(now);
    let token = signer.sign(&claims).unwrap();
    let verified = verifier.verify_at(&token, now + 60).unwrap();
    assert_eq!(verified, claims);
}

#[test]
fn rejects_wrong_secret_and_tampered_payload() {
    let signer = JwtSigner::new(b"secret-a", None);
    let verifier = JwtVerifier::new(b"secret-b", None, 30);
    let now = 1_800_000_000;
    let token = signer.sign(&sample_claims(now)).unwrap();
    assert_eq!(
        verifier.verify_at(&token, now),
        Err(JwtError::InvalidSignature)
    );

    // Tamper with the payload segment while keeping the original signature.
    let same_verifier = JwtVerifier::new(b"secret-a", None, 30);
    let parts: Vec<&str> = token.split('.').collect();
    let mut bad_claims = sample_claims(now);
    bad_claims.tenant_id = Some("victim-corp".to_string());
    let bad_payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&bad_claims).unwrap());
    let tampered = format!("{}.{}.{}", parts[0], bad_payload, parts[2]);
    assert_eq!(
        same_verifier.verify_at(&tampered, now),
        Err(JwtError::InvalidSignature)
    );
}

#[test]
fn a_signing_secret_below_the_hash_size_is_refused_without_printing_it() {
    assert!(check_secret_length("VP_X", MIN_JWT_SECRET_BYTES).is_ok());
    let error = check_secret_length("VP_X", "hunter2".len())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("VP_X") && error.contains("7 bytes"),
        "{error}"
    );
    assert!(!error.contains("hunter2"));
}

#[test]
fn enforces_the_audience_when_one_is_configured() {
    let secret = b"audience-test-secret-of-32-bytes!";
    let signer = JwtSigner::new(secret, None);
    let now = 1_700_000_000;
    let token_for = |aud: Option<&str>| {
        signer
            .sign(&ClientJwtClaims {
                aud: aud.map(str::to_string),
                ..sample_claims(now)
            })
            .unwrap()
    };
    let issuer = Some("voice-pipes".to_string());

    let strict =
        JwtVerifier::new(secret, issuer.clone(), 30).with_audience(Some("prod-eu".to_string()));
    assert!(strict.verify_at(&token_for(Some("prod-eu")), now).is_ok());
    assert_eq!(
        strict.verify_at(&token_for(Some("staging")), now),
        Err(JwtError::InvalidAudience)
    );
    assert_eq!(
        strict.verify_at(&token_for(None), now),
        Err(JwtError::InvalidAudience)
    );

    // No audience configured: any audience, or none, passes.
    let lax = JwtVerifier::new(secret, issuer, 30).with_audience(Some("  ".to_string()));
    assert!(lax.verify_at(&token_for(Some("staging")), now).is_ok());
    assert!(lax.verify_at(&token_for(None), now).is_ok());
}

#[test]
fn rejects_alg_none_attack() {
    let verifier = JwtVerifier::new(b"secret", None, 30);
    let now = 1_800_000_000;
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&sample_claims(now)).unwrap());
    let forged = format!("{header}.{payload}.");
    assert_eq!(
        verifier.verify_at(&forged, now),
        Err(JwtError::UnsupportedAlgorithm)
    );
}

#[test]
fn enforces_exp_nbf_and_leeway() {
    let secret = b"secret-key";
    let signer = JwtSigner::new(secret, None);
    let verifier = JwtVerifier::new(secret, None, 30);
    let now = 1_800_000_000;
    let mut claims = sample_claims(now);
    claims.nbf = Some(now + 100);
    claims.exp = now + 200;
    let token = signer.sign(&claims).unwrap();

    // Too early (outside 30s leeway)
    assert_eq!(
        verifier.verify_at(&token, now + 69),
        Err(JwtError::NotYetValid)
    );
    // Within nbf leeway
    assert!(verifier.verify_at(&token, now + 70).is_ok());
    // Within exp leeway
    assert!(verifier.verify_at(&token, now + 230).is_ok());
    // Past exp + leeway
    assert_eq!(
        verifier.verify_at(&token, now + 231),
        Err(JwtError::Expired)
    );
}

#[test]
fn enforces_issuer_and_non_empty_subject() {
    let secret = b"secret-key";
    let signer = JwtSigner::new(secret, None);
    let verifier = JwtVerifier::new(secret, Some("expected-iss".to_string()), 30);
    let now = 1_800_000_000;

    let wrong_iss = signer.sign(&sample_claims(now)).unwrap();
    assert_eq!(
        verifier.verify_at(&wrong_iss, now),
        Err(JwtError::InvalidIssuer)
    );

    let mut empty_sub = sample_claims(now);
    empty_sub.iss = Some("expected-iss".to_string());
    empty_sub.sub = "   ".to_string();
    let token = signer.sign(&empty_sub).unwrap();
    assert_eq!(verifier.verify_at(&token, now), Err(JwtError::EmptySubject));
}

#[test]
fn rejects_oversized_and_malformed_tokens() {
    let verifier = JwtVerifier::new(b"secret", None, 30);
    let huge = "a".repeat(MAX_JWT_BYTES + 1);
    assert_eq!(verifier.verify_at(&huge, 0), Err(JwtError::TooLarge));
    assert_eq!(verifier.verify_at("not-a-jwt", 0), Err(JwtError::Malformed));
    assert_eq!(verifier.verify_at("a.b.c.d", 0), Err(JwtError::Malformed));
}

#[test]
fn scope_matching_rules() {
    let now = 1_800_000_000;
    let mut claims = sample_claims(now);
    claims.scopes.clear();
    assert!(claims.allows_scope("ws:connect"));

    claims.scopes = vec!["metrics:read".to_string()];
    assert!(!claims.allows_scope("ws:connect"));

    claims.scopes = vec!["*".to_string()];
    assert!(claims.allows_scope("ws:connect"));
}

#[test]
fn hmac_handles_keys_longer_than_block_size() {
    let long_secret = vec![0x42u8; 128];
    let signer = JwtSigner::new(&long_secret, None);
    let verifier = JwtVerifier::new(&long_secret, None, 30);
    let now = 1_800_000_000;
    let token = signer.sign(&sample_claims(now)).unwrap();
    assert!(verifier.verify_at(&token, now).is_ok());
}

// ── Property tests: the verifier takes whatever a client sends ───────

mod properties {
    use super::*;
    use proptest::prelude::*;

    const SECRET: &[u8] = b"property-test-signing-key-32-bytes!!";
    const NOW: u64 = 1_800_000_000;

    fn claims() -> impl Strategy<Value = ClientJwtClaims> {
        (
            "[a-zA-Z0-9_.@-]{1,32}",
            proptest::option::of("[a-z0-9-]{1,24}"),
            proptest::option::of("[a-z0-9-]{1,24}"),
            proptest::option::of(1u64..86_400),
            proptest::collection::vec("[a-z:]{1,12}", 0..4),
            1u64..3_600,
        )
            .prop_map(
                |(sub, tenant_id, pipeline, max_session_duration_s, scopes, ttl)| ClientJwtClaims {
                    iss: Some("voice-pipes".to_string()),
                    aud: None,
                    sub,
                    iat: NOW,
                    exp: NOW + ttl,
                    nbf: Some(NOW),
                    jti: None,
                    tenant_id,
                    pipeline,
                    max_session_duration_s,
                    scopes,
                },
            )
    }

    proptest! {
        /// Arbitrary text is never a valid token and never a panic.
        #[test]
        fn arbitrary_text_is_refused(token in ".{0,512}") {
            let verifier = JwtVerifier::new(SECRET, None, 30);
            prop_assert!(verifier.verify_at(&token, NOW).is_err());
        }

        /// Three arbitrary base64url-looking segments are refused too:
        /// the shape of a token is not a signature.
        #[test]
        fn token_shaped_text_is_refused(
            header in "[A-Za-z0-9_-]{0,64}",
            body in "[A-Za-z0-9_-]{0,256}",
            signature in "[A-Za-z0-9_-]{0,64}",
        ) {
            let verifier = JwtVerifier::new(SECRET, None, 30);
            let token = format!("{header}.{body}.{signature}");
            prop_assert!(verifier.verify_at(&token, NOW).is_err());
        }

        /// What the signer signs, the verifier reads back unchanged.
        #[test]
        fn signed_claims_round_trip(claims in claims()) {
            let signer = JwtSigner::new(SECRET, Some("voice-pipes".to_string()));
            let verifier = JwtVerifier::new(SECRET, Some("voice-pipes".to_string()), 30);
            let token = signer.sign(&claims).unwrap();
            prop_assert_eq!(verifier.verify_at(&token, NOW).unwrap(), claims);
        }

        /// Changing any one character of a signed token invalidates it.
        #[test]
        fn a_changed_character_invalidates_the_token(
            claims in claims(),
            at in any::<proptest::sample::Index>(),
            replacement in "[A-Za-z0-9_-]",
        ) {
            let signer = JwtSigner::new(SECRET, Some("voice-pipes".to_string()));
            let verifier = JwtVerifier::new(SECRET, Some("voice-pipes".to_string()), 30);
            let token = signer.sign(&claims).unwrap();
            let position = at.index(token.len());
            let mut changed = token.clone().into_bytes();
            let Some(slot) = changed.get_mut(position) else {
                return Err(TestCaseError::fail("index out of the token"));
            };
            *slot = replacement.as_bytes().first().copied().unwrap_or(b'A');
            let changed = String::from_utf8(changed).unwrap();
            prop_assume!(changed != token);
            prop_assert!(verifier.verify_at(&changed, NOW).is_err());
        }

        /// A token signed with another key never verifies.
        #[test]
        fn another_key_never_verifies(claims in claims(), key in proptest::collection::vec(any::<u8>(), 32..64)) {
            prop_assume!(key.as_slice() != SECRET);
            let signer = JwtSigner::new(&key, Some("voice-pipes".to_string()));
            let verifier = JwtVerifier::new(SECRET, Some("voice-pipes".to_string()), 30);
            let token = signer.sign(&claims).unwrap();
            prop_assert!(verifier.verify_at(&token, NOW).is_err());
        }
    }
}
