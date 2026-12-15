//! End-to-end WebRTC (DTLS-SRTP + `DataChannel`) <-> mock `/ws` loopback test.

#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    reason = "a test helper that cannot set up its fixture fails the test by panicking"
)]

use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use str0m::change::SdpAnswer;
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, RtcConfig};
use tokio::net::{TcpListener, UdpSocket};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use voice_pipes_webrtc_gateway::config::GatewayConfig;
use voice_pipes_webrtc_gateway::whip::{GatewayState, router};

fn encode_pcm_ws_frame(seq: u32, samples: &[i16]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(6 + samples.len() * 2);
    buf.push(0x01); // MSG_TYPE_AUDIO_PCM_I16
    buf.push(0x01); // FLAG_END_OF_UTTERANCE
    buf.extend_from_slice(&seq.to_le_bytes());
    for &s in samples {
        buf.extend_from_slice(&s.to_le_bytes());
    }
    buf
}

async fn spawn_mock_ws_worker() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        while let Some(Ok(msg)) = ws.next().await {
            if let WsMessage::Text(txt) = msg
                && txt.contains("hello-webrtc")
            {
                let _ = ws
                    .send(WsMessage::Text(
                        r#"{"type":"transcript","text":"echo-ws"}"#.into(),
                    ))
                    .await;
                let _ = ws.send(WsMessage::Text(
                    r#"{"type":"audio_annotation","payload":{"utterance_id":1,"start_ms":0,"duration_ms":160,"kind":"blendshapes","extras":{"fps":30,"names":["jawOpen"],"frames":[[0.4]]}}}"#.into(),
                )).await;
                // Send 40 ms of 16 kHz PCM (640 samples = 2 Opus frames) so gateway encodes & sends RTP.
                let pcm = vec![1000_i16; 640];
                let _ = ws
                    .send(WsMessage::Binary(encode_pcm_ws_frame(1, &pcm).into()))
                    .await;
            }
        }
    });
    format!("ws://{addr}/ws")
}

#[tokio::test]
async fn e2e_dtls_srtp_datachannel_and_rtp_loopback() {
    str0m::crypto::from_feature_flags().install_process_default();
    let ws_url = spawn_mock_ws_worker().await;

    let cfg = GatewayConfig {
        // Bind wildcard 0.0.0.0 while advertising 127.0.0.1 to prove str0m receives
        // packets with `destination == advertised_addr` instead of `0.0.0.0`.
        udp_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        public_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        udp_port_min: 41_100,
        udp_port_max: 41_120,
        upstream_ws: ws_url,
        stun_urls: vec!["stun:stun.example.org:3478".to_string()],
        client_token: Some("e2e-token".to_string()),
        ..GatewayConfig::default()
    };
    let app = router(GatewayState::new(cfg));
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(http_listener, app).await;
    });

    #[allow(
        clippy::disallowed_methods,
        reason = "loopback test needs no_proxy() to avoid host HTTP_PROXY"
    )]
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://{http_addr}");

    // 1. RFC 9725 OPTIONS /whip ICE discovery
    let opt = client
        .request(reqwest::Method::OPTIONS, format!("{base}/whip"))
        .send()
        .await
        .unwrap();
    assert!(opt.status().is_success(), "OPTIONS status={}", opt.status());
    let link_hdr = opt
        .headers()
        .get("link")
        .expect("missing Link header on OPTIONS /whip")
        .to_str()
        .unwrap();
    assert!(
        link_hdr.contains("stun:stun.example.org:3478"),
        "link={link_hdr}"
    );

    // 2. Client str0m peer + UDP socket
    let client_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client_udp_addr = client_udp.local_addr().unwrap();
    let mut client_rtc = RtcConfig::new().build(Instant::now());
    client_rtc.add_local_candidate(Candidate::host(client_udp_addr, "udp").unwrap());
    let mut change = client_rtc.sdp_api();
    let _mid = change.add_media(
        str0m::media::MediaKind::Audio,
        str0m::media::Direction::SendRecv,
        None,
        None,
        None,
    );
    let _cid = change.add_channel("voice-pipes".to_string());
    let (offer, pending) = change.apply().unwrap();

    // 3. POST /whip
    let resp = client
        .post(format!("{base}/whip"))
        .bearer_auth("e2e-token")
        .header("content-type", "application/sdp")
        .body(offer.to_sdp_string())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let location = resp
        .headers()
        .get("location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let answer_sdp = resp.text().await.unwrap();
    client_rtc
        .sdp_api()
        .accept_answer(pending, SdpAnswer::from_sdp_string(&answer_sdp).unwrap())
        .unwrap();

    // 4. Drive DTLS-SRTP + DataChannel + RTP until JSON, blendshape annotation, and Opus RTP arrive
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut got_json = false;
    let mut got_blendshapes = false;
    let mut got_rtp = false;
    let mut udp_buf = vec![0u8; 4096];

    while !(got_json && got_blendshapes && got_rtp) && Instant::now() < deadline {
        let timeout = loop {
            match client_rtc.poll_output().unwrap() {
                Output::Timeout(t) => break t,
                Output::Transmit(tx) => {
                    let _ = client_udp.send_to(&tx.contents, tx.destination).await;
                }
                Output::Event(Event::ChannelOpen(cid, _)) => {
                    if let Some(mut ch) = client_rtc.channel(cid) {
                        let _ = ch.write(false, br#"{"type":"text","text":"hello-webrtc"}"#);
                    }
                }
                Output::Event(Event::ChannelData(d)) => {
                    let text = String::from_utf8_lossy(&d.data);
                    if text.contains("echo-ws") {
                        got_json = true;
                    }
                    if text.contains("audio_annotation") && text.contains("blendshapes") {
                        got_blendshapes = true;
                    }
                }
                Output::Event(Event::MediaData(m)) if !m.data.is_empty() => {
                    got_rtp = true;
                }
                Output::Event(_) => {}
            }
        };
        let sleep_dur = timeout
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(50));
        tokio::select! {
            res = client_udp.recv_from(&mut udp_buf) => {
                if let Ok((n, src)) = res && let Ok(contents) = udp_buf[..n].try_into() {
                    client_rtc.handle_input(Input::Receive(Instant::now(), Receive {
                        proto: Protocol::Udp, source: src, destination: client_udp_addr, contents,
                    })).unwrap();
                }
            }
            () = tokio::time::sleep(sleep_dur) => {
                client_rtc.handle_input(Input::Timeout(Instant::now())).unwrap();
            }
        }
    }

    assert!(
        got_json,
        "expected echoed JSON over RTCDataChannel from mock /ws"
    );
    assert!(
        got_blendshapes,
        "expected audio_annotation (blendshapes) over RTCDataChannel from mock /ws"
    );
    assert!(
        got_rtp,
        "expected Opus RTP packet over DTLS-SRTP from mock /ws PCM"
    );

    // 5. DELETE session with auth
    let del = client
        .delete(format!("{base}{location}"))
        .bearer_auth("e2e-token")
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 200);
}
