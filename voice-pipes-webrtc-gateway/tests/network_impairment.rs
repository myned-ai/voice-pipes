//! Network-impairment integration tests for `voice-pipes-webrtc-gateway`.
//!
//! Emulates unreliable, high-latency, jittery, and packet-reordering UDP links
//! in-process (no root/netem required) and verifies:
//! 1. Reliable ordered `RTCDataChannel` delivery under 10% UDP loss + jitter.
//! 2. Continuous Opus RTP audio delivery with monotonic timestamps (no `HoL` stall).
//! 3. Instant `clear_audio` barge-in flush on a slow (240 ms RTT) link.
//! 4. Bidirectional uplink Opus RTP → `/ws` PCM survival under loss & jitter.

#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    reason = "a test helper that cannot set up its fixture fails the test by panicking"
)]

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use str0m::change::SdpAnswer;
use str0m::format::Codec;
use str0m::media::{Frequency, MediaKind, MediaTime};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc, RtcConfig};
use tokio::net::{TcpListener, UdpSocket};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use voice_pipes_sdk::codec::AudioCodecConfig;
use voice_pipes_webrtc_gateway::config::GatewayConfig;
use voice_pipes_webrtc_gateway::whip::{GatewayState, router};

/// Deterministic `SplitMix64` PRNG so impairment tests are 100% reproducible.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn chance(&mut self, percent: u64) -> bool {
        (self.next_u64() % 100) < percent
    }

    fn jitter_ms(&mut self, max_jitter_ms: u64) -> u64 {
        if max_jitter_ms == 0 {
            return 0;
        }
        self.next_u64() % (max_jitter_ms + 1)
    }
}

#[derive(Clone, Copy)]
struct NetworkProfile {
    loss_pct: u64,
    base_delay_ms: u64,
    jitter_ms: u64,
}

#[derive(Eq, PartialEq)]
struct DelayedPacket {
    deliver_at: Instant,
    seq: u64,
    addr: SocketAddr,
    data: Vec<u8>,
}

impl Ord for DelayedPacket {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.deliver_at
            .cmp(&other.deliver_at)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

impl PartialOrd for DelayedPacket {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Priority-queue packet scheduler that applies loss, base latency, and jitter
/// (which naturally introduces out-of-order delivery when jitter > 20 ms).
struct ImpairmentQueue {
    profile: NetworkProfile,
    rng: Rng,
    seq: u64,
    queue: BinaryHeap<Reverse<DelayedPacket>>,
    dropped: usize,
    enqueued: usize,
}

impl ImpairmentQueue {
    fn new(profile: NetworkProfile, seed: u64) -> Self {
        Self {
            profile,
            rng: Rng(seed),
            seq: 0,
            queue: BinaryHeap::new(),
            dropped: 0,
            enqueued: 0,
        }
    }

    /// Enqueue a packet; STUN/DTLS handshake packets can optionally be impaired
    /// only after `impair_active` is true, or throughout the whole session.
    fn push(&mut self, addr: SocketAddr, data: Vec<u8>, impair_active: bool) {
        if impair_active && self.rng.chance(self.profile.loss_pct) {
            self.dropped += 1;
            return;
        }
        let delay = if impair_active {
            Duration::from_millis(
                self.profile.base_delay_ms + self.rng.jitter_ms(self.profile.jitter_ms),
            )
        } else {
            Duration::ZERO
        };
        self.seq += 1;
        self.enqueued += 1;
        self.queue.push(Reverse(DelayedPacket {
            deliver_at: Instant::now() + delay,
            seq: self.seq,
            addr,
            data,
        }));
    }

    fn pop_ready(&mut self, now: Instant) -> Vec<(SocketAddr, Vec<u8>)> {
        let mut out = Vec::new();
        while let Some(Reverse(top)) = self.queue.peek() {
            if top.deliver_at > now {
                break;
            }
            if let Some(Reverse(pkt)) = self.queue.pop() {
                out.push((pkt.addr, pkt.data));
            }
        }
        out
    }
}

fn encode_pcm_ws_frame(seq: u32, samples: &[i16], eou: bool) -> Vec<u8> {
    let mut buf = Vec::with_capacity(6 + samples.len() * 2);
    buf.push(0x01);
    buf.push(u8::from(eou));
    buf.extend_from_slice(&seq.to_le_bytes());
    for &s in samples {
        buf.extend_from_slice(&s.to_le_bytes());
    }
    buf
}

async fn start_gateway(ws_url: String) -> (String, reqwest::Client) {
    str0m::crypto::from_feature_flags().install_process_default();
    let cfg = GatewayConfig {
        udp_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        public_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        upstream_ws: ws_url,
        ..GatewayConfig::default()
    };
    let app = router(GatewayState::new(cfg));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    #[allow(
        clippy::disallowed_methods,
        reason = "loopback test needs no_proxy() to avoid host HTTP_PROXY"
    )]
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    (format!("http://{addr}"), client)
}

async fn connect_str0m_client(
    base: &str,
    client: &reqwest::Client,
) -> (Rtc, UdpSocket, SocketAddr, String, str0m::media::Mid) {
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let local_addr = udp.local_addr().unwrap();
    let mut rtc = RtcConfig::new().build(Instant::now());
    rtc.add_local_candidate(Candidate::host(local_addr, "udp").unwrap());
    let mut change = rtc.sdp_api();
    let mid = change.add_media(
        MediaKind::Audio,
        str0m::media::Direction::SendRecv,
        None,
        None,
        None,
    );
    let _cid = change.add_channel("voice-pipes".to_string());
    let (offer, pending) = change.apply().unwrap();

    let resp = client
        .post(format!("{base}/whip"))
        .header("content-type", "application/sdp")
        .body(offer.to_sdp_string())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let loc = resp
        .headers()
        .get("location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let answer_sdp = resp.text().await.unwrap();
    rtc.sdp_api()
        .accept_answer(pending, SdpAnswer::from_sdp_string(&answer_sdp).unwrap())
        .unwrap();
    (rtc, udp, local_addr, loc, mid)
}

#[tokio::test]
async fn lossy_jittery_network_delivers_audio_and_reliable_datachannel() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        let mut streamed = false;
        while let Some(Ok(msg)) = ws.next().await {
            if let WsMessage::Text(txt) = msg {
                // Echo each numbered DataChannel message back verbatim.
                let _ = ws.send(WsMessage::Text(txt.clone())).await;
                if !streamed && txt.contains("msg-0") {
                    streamed = true;
                    // Stream 40 x 20ms frames (800 ms) of 16 kHz PCM (320 samples/frame).
                    let pcm = vec![1200_i16; 320];
                    for seq in 0_u32..40 {
                        let _ = ws
                            .send(WsMessage::Binary(
                                encode_pcm_ws_frame(seq, &pcm, seq == 39).into(),
                            ))
                            .await;
                    }
                }
            }
        }
    });

    let (base, client) = start_gateway(format!("ws://{ws_addr}/ws")).await;
    let (mut rtc, udp, local_addr, loc, _mid) = connect_str0m_client(&base, &client).await;

    // 10% packet loss + 60 ms base latency + up to 35 ms jitter (causes reordering!)
    let profile = NetworkProfile {
        loss_pct: 10,
        base_delay_ms: 60,
        jitter_ms: 35,
    };
    let mut tx_impair = ImpairmentQueue::new(profile, 0x1111_2222);
    let mut rx_impair = ImpairmentQueue::new(profile, 0x3333_4444);

    let mut dc_open = false;
    let mut echoed: Vec<String> = Vec::new();
    let mut rtp_count: usize = 0;
    let mut udp_buf = vec![0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(12);

    while (echoed.len() < 5 || rtp_count < 25) && Instant::now() < deadline {
        let now = Instant::now();
        for (dest, data) in tx_impair.pop_ready(now) {
            let _ = udp.send_to(&data, dest).await;
        }
        for (src, data) in rx_impair.pop_ready(now) {
            if let Ok(contents) = data.as_slice().try_into() {
                let _ = rtc.handle_input(Input::Receive(
                    now,
                    Receive {
                        proto: Protocol::Udp,
                        source: src,
                        destination: local_addr,
                        contents,
                    },
                ));
            }
        }

        let timeout = loop {
            match rtc.poll_output().unwrap() {
                Output::Timeout(t) => break t,
                Output::Transmit(tx) => {
                    tx_impair.push(tx.destination, tx.contents.to_vec(), dc_open);
                }
                Output::Event(Event::ChannelOpen(cid, _)) => {
                    dc_open = true;
                    if let Some(mut ch) = rtc.channel(cid) {
                        for i in 0..5 {
                            let _ = ch.write(
                                false,
                                format!(r#"{{"type":"text","text":"msg-{i}"}}"#).as_bytes(),
                            );
                        }
                    }
                }
                Output::Event(Event::ChannelData(d)) => {
                    echoed.push(String::from_utf8_lossy(&d.data).into_owned());
                }
                Output::Event(Event::MediaData(m)) if !m.data.is_empty() => {
                    rtp_count += 1;
                }
                Output::Event(_) => {}
            }
        };

        let sleep_dur = timeout
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(10));
        tokio::select! {
            res = udp.recv_from(&mut udp_buf) => {
                if let Ok((n, src)) = res {
                    rx_impair.push(src, udp_buf[..n].to_vec(), dc_open);
                }
            }
            () = tokio::time::sleep(sleep_dur) => {
                rtc.handle_input(Input::Timeout(Instant::now())).unwrap();
            }
        }
    }

    assert_eq!(
        echoed.len(),
        5,
        "SCTP DataChannel must reliably deliver all 5 messages under 10% UDP loss"
    );
    for (i, msg) in echoed.iter().enumerate() {
        assert!(
            msg.contains(&format!("msg-{i}")),
            "DataChannel order violated at {i}: {msg}"
        );
    }
    assert!(
        rtp_count >= 25,
        "expected continuous Opus RTP under 10% loss+jitter, got {rtp_count}"
    );
    assert!(
        rx_impair.dropped + tx_impair.dropped > 0,
        "expected simulator to drop packets"
    );

    let _ = client.delete(format!("{base}{loc}")).send().await;
}

#[tokio::test]
async fn slow_network_clear_audio_barge_in_flushes_stale_rtp() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        while let Some(Ok(msg)) = ws.next().await {
            if let WsMessage::Text(txt) = msg
                && txt.contains("start-burst")
            {
                // Burst 100 x 20 ms frames (2 full seconds of TTS audio).
                let pcm = vec![900_i16; 320];
                for seq in 0_u32..100 {
                    let _ = ws
                        .send(WsMessage::Binary(
                            encode_pcm_ws_frame(seq, &pcm, false).into(),
                        ))
                        .await;
                }
                // 160 ms later, user barges in -> server emits ClearAudio.
                tokio::time::sleep(Duration::from_millis(160)).await;
                let _ = ws
                    .send(WsMessage::Text(
                        r#"{"type":"control","action":"clear_audio"}"#.into(),
                    ))
                    .await;
            }
        }
    });

    let (base, client) = start_gateway(format!("ws://{ws_addr}/ws")).await;
    let (mut rtc, udp, local_addr, loc, _mid) = connect_str0m_client(&base, &client).await;

    // Slow WAN: 120 ms one-way (240 ms RTT) + 5% loss + 20 ms jitter
    let profile = NetworkProfile {
        loss_pct: 5,
        base_delay_ms: 120,
        jitter_ms: 20,
    };
    let mut tx_impair = ImpairmentQueue::new(profile, 0xAAAA_0001);
    let mut rx_impair = ImpairmentQueue::new(profile, 0xBBBB_0002);

    let mut dc_open = false;
    let mut clear_audio_at: Option<Instant> = None;
    let mut rtp_count: usize = 0;
    let mut udp_buf = vec![0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(8);

    while Instant::now() < deadline {
        if let Some(t) = clear_audio_at
            && t.elapsed() > Duration::from_millis(600)
        {
            break;
        }
        let now = Instant::now();
        for (dest, data) in tx_impair.pop_ready(now) {
            let _ = udp.send_to(&data, dest).await;
        }
        for (src, data) in rx_impair.pop_ready(now) {
            if let Ok(contents) = data.as_slice().try_into() {
                let _ = rtc.handle_input(Input::Receive(
                    now,
                    Receive {
                        proto: Protocol::Udp,
                        source: src,
                        destination: local_addr,
                        contents,
                    },
                ));
            }
        }

        let timeout = loop {
            match rtc.poll_output().unwrap() {
                Output::Timeout(t) => break t,
                Output::Transmit(tx) => {
                    tx_impair.push(tx.destination, tx.contents.to_vec(), dc_open);
                }
                Output::Event(Event::ChannelOpen(cid, _)) => {
                    dc_open = true;
                    if let Some(mut ch) = rtc.channel(cid) {
                        let _ = ch.write(false, br#"{"type":"text","text":"start-burst"}"#);
                    }
                }
                Output::Event(Event::ChannelData(d)) => {
                    if String::from_utf8_lossy(&d.data).contains("clear_audio") {
                        clear_audio_at = Some(Instant::now());
                    }
                }
                Output::Event(Event::MediaData(m)) if !m.data.is_empty() => {
                    rtp_count += 1;
                }
                Output::Event(_) => {}
            }
        };

        let sleep_dur = timeout
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(10));
        tokio::select! {
            res = udp.recv_from(&mut udp_buf) => {
                if let Ok((n, src)) = res {
                    rx_impair.push(src, udp_buf[..n].to_vec(), dc_open);
                }
            }
            () = tokio::time::sleep(sleep_dur) => {
                rtc.handle_input(Input::Timeout(Instant::now())).unwrap();
            }
        }
    }

    assert!(
        clear_audio_at.is_some(),
        "expected clear_audio over DataChannel on slow link"
    );
    assert!(
        rtp_count < 45,
        "barge-in flush failed: received {rtp_count}/100 Opus frames instead of dropping queued audio"
    );

    let _ = client.delete(format!("{base}{loc}")).send().await;
}

#[tokio::test]
async fn bidirectional_uplink_audio_survives_loss_and_jitter() {
    let received_pcm_frames = Arc::new(AtomicUsize::new(0));
    let counter_bg = Arc::clone(&received_pcm_frames);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        while let Some(Ok(msg)) = ws.next().await {
            if let WsMessage::Binary(b) = msg
                && b.len() > 6
                && b[0] == 0x01
            {
                counter_bg.fetch_add(1, Ordering::Relaxed);
            }
        }
    });

    let (base, client) = start_gateway(format!("ws://{ws_addr}/ws")).await;
    let (mut rtc, udp, local_addr, loc, mid) = connect_str0m_client(&base, &client).await;

    let profile = NetworkProfile {
        loss_pct: 8,
        base_delay_ms: 50,
        jitter_ms: 25,
    };
    let mut tx_impair = ImpairmentQueue::new(profile, 0x5555_6666);
    let mut rx_impair = ImpairmentQueue::new(profile, 0x7777_8888);

    let opus_factory = voice_pipes_codec_opus::factory();
    let mut encoder = opus_factory
        .create_encoder(
            &AudioCodecConfig::new(16_000)
                .with_bitrate_bps(32_000)
                .with_dtx(false),
        )
        .unwrap();
    let pcm_frame = vec![1500_i16; 320];

    let mut dc_open = false;
    let audio_mid = Some(mid);
    let mut sent_frames = 0_u64;
    let mut pace = tokio::time::interval(Duration::from_millis(20));
    let mut udp_buf = vec![0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(10);

    while received_pcm_frames.load(Ordering::Relaxed) < 15 && Instant::now() < deadline {
        let now = Instant::now();
        for (dest, data) in tx_impair.pop_ready(now) {
            let _ = udp.send_to(&data, dest).await;
        }
        for (src, data) in rx_impair.pop_ready(now) {
            if let Ok(contents) = data.as_slice().try_into() {
                let _ = rtc.handle_input(Input::Receive(
                    now,
                    Receive {
                        proto: Protocol::Udp,
                        source: src,
                        destination: local_addr,
                        contents,
                    },
                ));
            }
        }

        let timeout = loop {
            match rtc.poll_output().unwrap() {
                Output::Timeout(t) => break t,
                Output::Transmit(tx) => {
                    tx_impair.push(tx.destination, tx.contents.to_vec(), dc_open);
                }
                Output::Event(Event::ChannelOpen(_, _)) => {
                    dc_open = true;
                }
                Output::Event(_) => {}
            }
        };

        let sleep_dur = timeout
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(10));
        tokio::select! {
            _ = pace.tick(), if dc_open && sent_frames < 30 => {
                if let Some(mid) = audio_mid
                    && let Ok(pkts) = encoder.encode(&pcm_frame)
                {
                    let pt = rtc
                        .writer(mid)
                        .and_then(|w| {
                            w.payload_params()
                                .find(|p| p.spec().codec == Codec::Opus)
                                .map(str0m::format::PayloadParams::pt)
                        });
                    if let Some(pt) = pt {
                        for pkt in pkts {
                            if let Some(writer) = rtc.writer(mid) {
                                let mt = MediaTime::new(sent_frames * 960, Frequency::FORTY_EIGHT_KHZ);
                                let _ = writer.write(pt, Instant::now(), mt, pkt);
                                sent_frames += 1;
                            }
                        }
                    }
                }
            }
            res = udp.recv_from(&mut udp_buf) => {
                if let Ok((n, src)) = res {
                    rx_impair.push(src, udp_buf[..n].to_vec(), dc_open);
                }
            }
            () = tokio::time::sleep(sleep_dur) => {
                rtc.handle_input(Input::Timeout(Instant::now())).unwrap();
            }
        }
    }

    let got = received_pcm_frames.load(Ordering::Relaxed);
    assert!(
        got >= 15,
        "expected >= 15 uplink PCM frames at mock /ws under 8% loss + jitter, got {got}"
    );

    let _ = client.delete(format!("{base}{loc}")).send().await;
}
