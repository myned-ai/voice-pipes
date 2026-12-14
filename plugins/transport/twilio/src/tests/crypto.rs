use super::*;
use std::collections::HashMap;

#[test]
fn twilio_official_signature_vector() {
    // Official Twilio documentation validation example:
    // https://www.twilio.com/docs/usage/webhooks/webhooks-security
    let auth_token = "12345";
    let url = "https://mycompany.com/myapp.php?foo=1&bar=2";
    let mut params = HashMap::new();
    params.insert("CallSid".to_string(), "CA1234567890ABCDE".to_string());
    params.insert("Caller".to_string(), "+14158675310".to_string());
    params.insert("Digits".to_string(), "1234".to_string());
    params.insert("From".to_string(), "+14158675310".to_string());
    params.insert("To".to_string(), "+18005551212".to_string());

    let sig = compute_twilio_signature(auth_token, url, &params);
    assert_eq!(sig, "GvWf1cFY/Q7PnoempGyD5oXAezc=");
    assert!(verify_twilio_signature(auth_token, url, &params, &sig));
    assert!(!verify_twilio_signature(
        auth_token,
        "https://evil.com/myapp.php?foo=1&bar=2",
        &params,
        &sig
    ));
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[test]
fn hmac_sha1_rfc2202_case1() {
    let key = [0x0bu8; 20];
    let mac = hmac_sha1(&key, b"Hi There");
    assert_eq!(to_hex(&mac), "b617318655057264e28bc0b6fb378c8ef146be00");
}

#[test]
fn hmac_sha256_rfc4231_case1() {
    let key = [0x0bu8; 20];
    let data = b"Hi There";
    let mac = hmac_sha256(&key, data);
    assert_eq!(
        to_hex(&mac),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
}
