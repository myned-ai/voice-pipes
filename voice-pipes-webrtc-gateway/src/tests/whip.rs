use super::*;

#[tokio::test]
async fn whip_accepts_sdp_offer_returns_201_and_deletes_session() {
    str0m::crypto::from_feature_flags().install_process_default();

    // Start a mock upstream WS so WHIP connects eagerly before returning 201.
    let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((stream, _)) = ws_listener.accept().await {
            let _ws = tokio_tungstenite::accept_async(stream).await;
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
    });

    let cfg = GatewayConfig {
        client_token: Some("test-secret".to_string()),
        upstream_ws: format!("ws://{ws_addr}/ws"),
        ..GatewayConfig::default()
    };
    let state = GatewayState::new(cfg);
    let app = router(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    #[allow(
        clippy::disallowed_methods,
        reason = "loopback test needs no_proxy() to avoid host HTTP_PROXY"
    )]
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://{addr}");

    // Build a valid browser-like SDP offer via str0m.
    let mut client_rtc = RtcConfig::new().build(Instant::now());
    let mut change = client_rtc.sdp_api();
    let _mid = change.add_media(
        str0m::media::MediaKind::Audio,
        str0m::media::Direction::SendRecv,
        None,
        None,
        None,
    );
    let _cid = change.add_channel("voice-pipes".to_string());
    let (offer, _pending) = change.apply().unwrap();
    let offer_sdp = offer.to_sdp_string();

    // Unauthenticated request must fail closed (401).
    let unauth = client
        .post(format!("{base}/whip"))
        .header("content-type", "application/sdp")
        .body(offer_sdp.clone())
        .send()
        .await
        .unwrap();
    let unauth_status = unauth.status();
    let unauth_body = unauth.text().await.unwrap();
    assert_eq!(unauth_status, 401, "body={unauth_body}");

    // Authenticated WHIP offer succeeds with 201 Created + application/sdp answer.
    let resp = client
        .post(format!("{base}/whip"))
        .bearer_auth("test-secret")
        .header("content-type", "application/sdp")
        .body(offer_sdp)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let location = resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(location.starts_with("/whip/session/"));
    let answer_sdp = resp.text().await.unwrap();
    assert!(answer_sdp.contains("v=0"));
    assert!(answer_sdp.contains("m=audio"));

    // DELETE tears down the session.
    let del = client
        .delete(format!("{base}{location}"))
        .bearer_auth("test-secret")
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 200);
}
