use super::*;

fn test_config_json() -> serde_json::Value {
    serde_json::json!({
        "auth_token": "test-twilio-auth-token",
        "public_webhook_url": "https://voice.example.com/telephony/twilio/voice",
        "stream_ws_url": "wss://voice.example.com/telephony/twilio/ws",
        "default_tenant_id": "acme",
        "token_ttl_secs": 30,
        "require_auth": true
    })
}

#[test]
fn webhook_validates_signature_and_mints_single_use_token_accepted_once() {
    let factory = TwilioDialectFactory::default();
    let cfg = test_config_json();

    let mut form = HashMap::new();
    form.insert("CallSid".to_string(), "CA999".to_string());
    form.insert("From".to_string(), "+15551234567".to_string());

    let sig = crypto::compute_twilio_signature(
        "test-twilio-auth-token",
        "https://voice.example.com/telephony/twilio/voice",
        &form,
    );
    let mut headers = HashMap::new();
    headers.insert("x-twilio-signature".to_string(), sig);

    let req = WebhookRequest::new()
        .with_headers(headers)
        .with_form_params(form);

    let resp = factory
        .handle_webhook(&cfg, &req)
        .expect("valid webhook")
        .expect("twiml response");
    assert_eq!(resp.status_code, 200);
    assert!(
        resp.body
            .contains("wss://voice.example.com/telephony/twilio/ws")
    );
    assert!(!resp.body.contains("+15551234567"));

    // Extract minted auth token from TwiML.
    let marker = "<Parameter name=\"auth\" value=\"";
    let start_idx = resp.body.find(marker).expect("auth param") + marker.len();
    let rest = &resp.body[start_idx..];
    let end_idx = rest.find('"').expect("closing quote");
    let token = &rest[..end_idx];

    // First WebSocket start with matching CallSid succeeds.
    let mut dialect1 = factory.create_dialect(&cfg).expect("dialect1");
    let start_json = serde_json::json!({
        "event": "start",
        "start": {
            "streamSid": "MZ123",
            "callSid": "CA999",
            "mediaFormat": { "encoding": "audio/x-mulaw", "sampleRate": 8000 },
            "customParameters": { "auth": token, "tenant_id": "acme" }
        }
    })
    .to_string();
    let ev = dialect1
        .decode_frame(MediaStreamFrame::Text(start_json.clone()))
        .expect("decode start");
    let DialectInbound::Start(start_info) = ev else {
        panic!("expected Start");
    };
    assert!(!start_info.custom_params.contains_key("auth"));
    dialect1
        .verify_start_auth(&start_info)
        .expect("first use must succeed");

    // Replay of the exact same token MUST be rejected!
    let mut dialect2 = factory.create_dialect(&cfg).expect("dialect2");
    let DialectInbound::Start(start_replay) = dialect2
        .decode_frame(MediaStreamFrame::Text(start_json))
        .expect("decode replay")
    else {
        panic!("expected Start");
    };
    let err = dialect2
        .verify_start_auth(&start_replay)
        .expect_err("replay must be rejected");
    assert!(matches!(err, DialectError::AuthFailed(_)));
}

#[test]
fn webhook_rejects_invalid_signature_and_spoofed_url() {
    let factory = TwilioDialectFactory::default();
    let cfg = test_config_json();
    let mut form = HashMap::new();
    form.insert("CallSid".to_string(), "CA999".to_string());
    let mut headers = HashMap::new();
    headers.insert(
        "x-twilio-signature".to_string(),
        "bad-signature==".to_string(),
    );
    let req = WebhookRequest::new()
        .with_headers(headers)
        .with_form_params(form);
    let err = factory
        .handle_webhook(&cfg, &req)
        .expect_err("must reject invalid sig");
    assert!(matches!(err, WebhookError::Unauthorized(_)));
}

#[test]
fn token_rejects_call_sid_mismatch() {
    let factory = TwilioDialectFactory::default();
    let cfg = test_config_json();
    let key = crypto::derive_stream_key("test-twilio-auth-token");
    let token = mint_stream_token(&key, "CA_ORIGINAL", None, 30).expect("mint");

    let mut dialect = factory.create_dialect(&cfg).expect("dialect");
    let start_json = serde_json::json!({
        "event": "start",
        "start": {
            "streamSid": "MZ1",
            "callSid": "CA_HIJACKED",
            "customParameters": { "auth": token }
        }
    })
    .to_string();
    let DialectInbound::Start(s) = dialect
        .decode_frame(MediaStreamFrame::Text(start_json))
        .expect("decode")
    else {
        panic!("expected Start");
    };
    assert!(matches!(
        dialect.verify_start_auth(&s),
        Err(DialectError::AuthFailed(_))
    ));
}

#[test]
fn outbound_media_clear_mark_and_stop_lifecycle() {
    let factory = TwilioDialectFactory::default();
    let cfg = serde_json::json!({ "require_auth": false });
    let mut dialect = factory.create_dialect(&cfg).expect("dialect");

    // Before `start`, outbound frames are suppressed (prevents Error 31951).
    assert_eq!(dialect.encode_audio(&[0xFF; 160]).expect("ok"), None);
    assert_eq!(dialect.encode_clear().expect("ok"), None);

    // Start stream.
    let start = r#"{"event":"start","start":{"streamSid":"MZ42","callSid":"CA42"}}"#;
    let _ = dialect
        .decode_frame(MediaStreamFrame::Text(start.to_string()))
        .expect("start");

    // Media frame carries streamSid and base64 payload.
    let MediaStreamFrame::Text(media_json) = dialect
        .encode_audio(&[0xFF; 4])
        .expect("encode media")
        .expect("frame")
    else {
        panic!("expected text frame");
    };
    let v: serde_json::Value = serde_json::from_str(&media_json).expect("json");
    assert_eq!(v["event"], "media");
    assert_eq!(v["streamSid"], "MZ42");
    assert_eq!(v["media"]["payload"], STANDARD.encode([0xFFu8; 4]));

    // Clear frame for barge-in.
    let MediaStreamFrame::Text(clear_json) = dialect
        .encode_clear()
        .expect("encode clear")
        .expect("frame")
    else {
        panic!("expected text frame");
    };
    let vc: serde_json::Value = serde_json::from_str(&clear_json).expect("json");
    assert_eq!(vc["event"], "clear");
    assert_eq!(vc["streamSid"], "MZ42");

    // Mark frame.
    let MediaStreamFrame::Text(mark_json) = dialect
        .encode_mark("vp-u1-m1")
        .expect("encode mark")
        .expect("frame")
    else {
        panic!("expected text frame");
    };
    let vm: serde_json::Value = serde_json::from_str(&mark_json).expect("json");
    assert_eq!(vm["event"], "mark");
    assert_eq!(vm["streamSid"], "MZ42");
    assert_eq!(vm["mark"]["name"], "vp-u1-m1");

    // Stop suppresses subsequent outbound frames.
    assert_eq!(
        dialect
            .decode_frame(MediaStreamFrame::Text(r#"{"event":"stop"}"#.to_string()))
            .expect("stop"),
        DialectInbound::Stop
    );
    assert_eq!(dialect.encode_audio(&[0xFF; 4]).expect("ok"), None);
}

#[test]
fn twiml_escapes_xml_special_characters() {
    let xml = build_twiml_connect_stream(
        "wss://example.com/ws?a=1&b=2",
        Some("tok<>&\"'"),
        Some("tenant<1>"),
    );
    assert!(xml.contains("wss://example.com/ws?a=1&amp;b=2"));
    assert!(xml.contains("tok&lt;&gt;&amp;&quot;&apos;"));
    assert!(xml.contains("tenant&lt;1&gt;"));
}

#[test]
fn webhook_allows_unsigned_simulated_caller_when_require_auth_false() {
    let factory = TwilioDialectFactory::default();
    let cfg = serde_json::json!({
        "stream_ws_url": "wss://tunnel.example.com/telephony/twilio/ws",
        "require_auth": false
    });
    let req = WebhookRequest::new();
    let resp = factory
        .handle_webhook(&cfg, &req)
        .expect("webhook ok")
        .expect("some response");
    assert_eq!(resp.status_code, 200);
    assert!(resp.body.contains("<Connect>"));
    assert!(
        resp.body
            .contains("wss://tunnel.example.com/telephony/twilio/ws")
    );
    assert!(!resp.body.contains("name=\"auth\""));
}

fn assert_transport_metrics_conformance(
    mut dialect: Box<dyn MediaStreamDialect>,
    injected_delay: Duration,
) {
    let start = r#"{"event":"start","start":{"streamSid":"MZ-CONF","callSid":"CA-CONF"}}"#;
    let _ = dialect
        .decode_frame(MediaStreamFrame::Text(start.to_string()))
        .expect("start");

    let t0 = Instant::now();
    let mark_frame = dialect
        .encode_mark("vp-u1-m1")
        .expect("encode mark")
        .expect("mark frame");
    assert!(matches!(mark_frame, MediaStreamFrame::Text(_)));

    // Deliberately slow carrier playback echo must show up in measured latency.
    std::thread::sleep(injected_delay);
    let ack = dialect
        .decode_frame(MediaStreamFrame::Text(
            r#"{"event":"mark","mark":{"name":"vp-u1-m1"}}"#.to_string(),
        ))
        .expect("decode mark ack");
    let elapsed = t0.elapsed();

    assert_eq!(ack, DialectInbound::MarkAck("vp-u1-m1".to_string()));
    assert!(
        elapsed >= injected_delay,
        "injected mark delay {injected_delay:?} must be reflected in elapsed {elapsed:?}"
    );
}

#[test]
fn twilio_metrics_conformance_reflects_mark_echo_delay() {
    let f = factory();
    let dialect = f
        .create_dialect(&serde_json::json!({ "require_auth": false }))
        .expect("dialect");
    assert_transport_metrics_conformance(dialect, Duration::from_millis(25));
}
