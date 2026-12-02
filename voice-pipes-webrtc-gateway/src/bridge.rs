//! Sans-I/O `str0m` WebRTC ↔ `voice-pipes` `/ws` session bridge.
//!
//! Each accepted WHIP session runs in one Tokio task:
//! - `UdpSocket` receives/sends DTLS-SRTP + ICE/STUN packets for `str0m::Rtc`.
//! - Inbound WebRTC Opus RTP packets are decoded to PCM (or forwarded) over the
//!   upstream `/ws` connection (`MSG_TYPE_AUDIO_PCM_I16 = 0x01`).
//! - Outbound `/ws` audio frames (`0x01` PCM or `0x02` Opus) are encoded into
//!   20 ms Opus frames (48 kHz, 960 samples/frame) and written to `str0m`'s
//!   audio `StreamTx` with monotonic RTP timestamps.
//! - `RTCDataChannel` (`"voice-pipes"`) carries JSON control, transcript,
//!   metrics, and client-tool frames bidirectionally.
//! - On `ServerControl::ClearAudio` (barge-in), the gateway immediately flushes
//!   its outbound RTP queue and resets the Opus encoder so zero stale audio
//!   leaks after an interruption.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use str0m::channel::ChannelId;
use str0m::format::Codec;
use str0m::media::{Frequency, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Event, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use url::Url;
use voice_pipes_sdk::codec::{AudioCodecConfig, AudioDecoder, AudioEncoder};

use crate::auth::AuthenticatedCaller;
use crate::config::{DEFAULT_IDLE_TIMEOUT, MAX_DATA_MESSAGE_BYTES, MAX_OUTBOUND_OPUS_PACKETS};
use crate::rtp_sync::{
    DEFAULT_PLAYOUT_DELAY_MS, HEADLESS_PLAYOUT_TAIL, OutboundOpusPacket, RtpUtteranceTracker,
    audio_meta_utterance_id, clear_audio_utterance_id, playback_complete_json,
    playback_report_json, rtp_timestamp_u32,
};

const WIRE_HEADER_SIZE: usize = 6;
const MSG_TYPE_AUDIO_PCM_I16: u8 = 0x01;
const MSG_TYPE_AUDIO_OPUS: u8 = 0x02;
const FLAG_END_OF_UTTERANCE: u8 = 0x01;

const OPUS_FRAME_SAMPLES_48K: u64 = 960; // 20 ms @ 48 kHz
const PACING_INTERVAL: Duration = Duration::from_millis(20);

/// Parameters needed to spawn one WebRTC-to-WS bridge task.
pub struct BridgeParams {
    pub session_id: String,
    pub rtc: Rtc,
    pub udp_socket: UdpSocket,
    pub local_udp_addr: SocketAddr,
    pub ws_stream: voice_pipes_net::WebSocket,
    pub cancel: CancellationToken,
    pub active_sessions: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl std::fmt::Debug for BridgeParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BridgeParams")
            .field("session_id", &self.session_id)
            .field("local_udp_addr", &self.local_udp_addr)
            .finish_non_exhaustive()
    }
}

struct ActiveSessionGuard {
    active_sessions: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Drop for ActiveSessionGuard {
    fn drop(&mut self) {
        self.active_sessions
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Connect to the upstream `voice-pipes` worker `/ws` and bridge media +
/// `DataChannel` messages until either side disconnects or `cancel` fires.
pub async fn run_bridge(params: BridgeParams) {
    let _guard = ActiveSessionGuard {
        active_sessions: Arc::clone(&params.active_sessions),
    };
    let session_id = params.session_id.clone();
    if let Err(e) = Box::pin(run_bridge_inner(params)).await {
        warn!(session_id = %session_id, error = %e, "WebRTC bridge ended with error");
    } else {
        info!(session_id = %session_id, "WebRTC bridge closed cleanly");
    }
}

pub(crate) async fn connect_upstream_ws(
    upstream_ws: &Url,
    caller: &AuthenticatedCaller,
) -> Result<voice_pipes_net::WebSocket, anyhow::Error> {
    let mut req = upstream_ws.as_str().into_client_request()?;
    if let Some(tok) = caller.bearer_token.as_deref() {
        let val = format!("Bearer {tok}").parse()?;
        req.headers_mut().insert("Authorization", val);
    }
    if let Some(tenant) = caller.tenant_id.as_deref() {
        let val = tenant.parse()?;
        req.headers_mut().insert("X-Tenant-Id", val);
    }
    let (ws_stream, _) =
        voice_pipes_net::connect_websocket(req, MAX_DATA_MESSAGE_BYTES, Duration::from_secs(10))
            .await?;
    Ok(ws_stream)
}

fn find_opus_pt(rtc: &mut Rtc, mid: Mid) -> Option<Pt> {
    let writer = rtc.writer(mid)?;
    writer
        .payload_params()
        .find(|p| p.spec().codec == Codec::Opus)
        .map(str0m::format::PayloadParams::pt)
}

fn encode_ws_pcm_frame(seq: u32, pcm: &[i16], is_eou: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(WIRE_HEADER_SIZE + pcm.len() * 2);
    out.push(MSG_TYPE_AUDIO_PCM_I16);
    out.push(if is_eou { FLAG_END_OF_UTTERANCE } else { 0 });
    out.extend_from_slice(&seq.to_le_bytes());
    for &sample in pcm {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

fn decode_ws_pcm_samples(payload: &[u8]) -> Vec<i16> {
    let mut out = Vec::with_capacity(payload.len() / 2);
    for &[lo, hi] in payload.as_chunks::<2>().0 {
        out.push(i16::from_le_bytes([lo, hi]));
    }
    out
}

fn negotiated_sample_rates(text: &str) -> Option<(u32, u32)> {
    let val = serde_json::from_str::<Value>(text).ok()?;
    if val.get("type").and_then(Value::as_str) != Some("control") {
        return None;
    }
    let payload = val.get("payload")?;
    if payload.get("action").and_then(Value::as_str) != Some("session_ready") {
        return None;
    }
    let neg = payload.get("negotiated")?;
    let in_rate = neg
        .get("input_sample_rate")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(16_000);
    let out_rate = neg
        .get("output_sample_rate")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(16_000);
    Some((in_rate, out_rate))
}

#[allow(
    clippy::too_many_lines,
    reason = "single-session event loop bridging UDP str0m state and upstream WS"
)]
struct BridgeState {
    session_id: String,
    rtc: Rtc,
    audio_mid: Option<Mid>,
    opus_pt: Option<Pt>,
    data_channel_id: Option<ChannelId>,
    ice_connected: bool,
    last_ice_activity: Instant,
    uplink_seq: u32,
    uplink_decoder: Box<dyn AudioDecoder>,
    downlink_encoder: Box<dyn AudioEncoder>,
    outbound_opus_queue: VecDeque<OutboundOpusPacket>,
    rtp_tracker: RtpUtteranceTracker,
    pending_ws_to_dc: VecDeque<String>,
    pending_dc_to_ws: VecDeque<String>,
    ws_out_tx: mpsc::Sender<WsMessage>,
    rtp_timestamp: u64,
}

impl BridgeState {
    fn new(
        session_id: String,
        rtc: Rtc,
        ws_out_tx: mpsc::Sender<WsMessage>,
        opus_factory: &dyn voice_pipes_sdk::codec::AudioCodecFactory,
    ) -> Result<Self, anyhow::Error> {
        Ok(Self {
            session_id,
            rtc,
            audio_mid: None,
            opus_pt: None,
            data_channel_id: None,
            ice_connected: false,
            last_ice_activity: Instant::now(),
            uplink_seq: 0,
            uplink_decoder: opus_factory.create_decoder(&AudioCodecConfig::new(16_000))?,
            downlink_encoder: opus_factory.create_encoder(
                &AudioCodecConfig::new(16_000)
                    .with_bitrate_bps(32_000)
                    .with_dtx(false),
            )?,
            outbound_opus_queue: VecDeque::new(),
            rtp_tracker: RtpUtteranceTracker::default(),
            pending_ws_to_dc: VecDeque::new(),
            pending_dc_to_ws: VecDeque::new(),
            ws_out_tx,
            rtp_timestamp: 0,
        })
    }

    fn handle_rtc_event(&mut self, ev: Event) -> bool {
        match ev {
            Event::IceConnectionStateChange(state) => {
                debug!(session_id = %self.session_id, ?state, "ICE state changed");
                if matches!(
                    state,
                    IceConnectionState::Connected | IceConnectionState::Completed
                ) {
                    self.ice_connected = true;
                    self.last_ice_activity = Instant::now();
                } else if state == IceConnectionState::Disconnected {
                    info!(session_id = %self.session_id, "ICE disconnected; closing bridge");
                    return true;
                }
            }
            Event::MediaAdded(added) if added.kind == MediaKind::Audio => {
                self.audio_mid = Some(added.mid);
                self.opus_pt = find_opus_pt(&mut self.rtc, added.mid);
                debug!(session_id = %self.session_id, mid = ?added.mid, pt = ?self.opus_pt, "WebRTC audio transceiver ready");
            }
            Event::MediaData(media) => {
                self.last_ice_activity = Instant::now();
                if !media.data.is_empty()
                    && let Ok(pcm) = self.uplink_decoder.decode(&media.data)
                    && !pcm.is_empty()
                {
                    let frame = encode_ws_pcm_frame(self.uplink_seq, &pcm, false);
                    self.uplink_seq = self.uplink_seq.wrapping_add(1);
                    let _ = self.ws_out_tx.try_send(WsMessage::Binary(frame.into()));
                }
            }
            Event::ChannelOpen(cid, label) => {
                debug!(session_id = %self.session_id, %label, "WebRTC DataChannel open");
                self.data_channel_id = Some(cid);
                while let Some(msg) = self.pending_ws_to_dc.pop_front() {
                    if let Some(mut ch) = self.rtc.channel(cid) {
                        let _ = ch.write(false, msg.as_bytes());
                    }
                }
                while let Some(msg) = self.pending_dc_to_ws.pop_front() {
                    let _ = self.ws_out_tx.try_send(WsMessage::Text(msg.into()));
                }
            }
            Event::ChannelData(data) => {
                self.last_ice_activity = Instant::now();
                if !data.binary
                    && data.data.len() <= MAX_DATA_MESSAGE_BYTES
                    && let Ok(text) = String::from_utf8(data.data)
                {
                    let _ = self.ws_out_tx.try_send(WsMessage::Text(text.into()));
                }
            }
            Event::ChannelClose(cid) if self.data_channel_id == Some(cid) => {
                info!(session_id = %self.session_id, "WebRTC DataChannel closed; closing bridge");
                self.data_channel_id = None;
                return true;
            }
            _ => {}
        }
        false
    }

    fn send_dc_text(&mut self, text: String) {
        if let Some(cid) = self.data_channel_id
            && let Some(mut ch) = self.rtc.channel(cid)
        {
            let _ = ch.write(false, text.as_bytes());
        } else if self.pending_ws_to_dc.len() < 128 {
            self.pending_ws_to_dc.push_back(text);
        }
    }

    fn handle_ws_text(
        &mut self,
        text_str: String,
        opus_factory: &dyn voice_pipes_sdk::codec::AudioCodecFactory,
    ) {
        if let Some(clear_utt) = clear_audio_utterance_id(&text_str) {
            self.outbound_opus_queue.clear();
            self.downlink_encoder.reset();
            let report = self
                .rtp_tracker
                .on_clear_audio(clear_utt, DEFAULT_PLAYOUT_DELAY_MS);
            if self.data_channel_id.is_none()
                && let Some((utt_id, heard_ms)) = report
            {
                let _ = self.ws_out_tx.try_send(WsMessage::Text(
                    playback_report_json(utt_id, heard_ms).into(),
                ));
                let _ = self
                    .ws_out_tx
                    .try_send(WsMessage::Text(playback_complete_json(utt_id).into()));
            }
        } else if let Some(utt_id) = audio_meta_utterance_id(&text_str) {
            self.rtp_tracker.note_audio_meta(utt_id);
        } else if let Some((in_rate, out_rate)) = negotiated_sample_rates(&text_str) {
            if in_rate != self.uplink_decoder.sample_rate()
                && let Ok(dec) = opus_factory.create_decoder(&AudioCodecConfig::new(in_rate))
            {
                self.uplink_decoder = dec;
            }
            if out_rate != self.downlink_encoder.sample_rate()
                && let Ok(enc) = opus_factory.create_encoder(
                    &AudioCodecConfig::new(out_rate)
                        .with_bitrate_bps(32_000)
                        .with_dtx(false),
                )
            {
                self.downlink_encoder = enc;
            }
        }
        self.send_dc_text(text_str);
    }

    fn handle_ws_binary(&mut self, bytes: &[u8]) {
        if bytes.len() < WIRE_HEADER_SIZE {
            return;
        }
        let msg_type = bytes.first().copied().unwrap_or(0);
        let flags = bytes.get(1).copied().unwrap_or(0);
        let is_eou = (flags & FLAG_END_OF_UTTERANCE) != 0;
        let payload = bytes.get(WIRE_HEADER_SIZE..).unwrap_or(&[]);
        let mut encoded = Vec::new();
        if msg_type == MSG_TYPE_AUDIO_PCM_I16 {
            let pcm = decode_ws_pcm_samples(payload);
            if let Ok(pkts) = self.downlink_encoder.encode(&pcm) {
                encoded.extend(pkts);
            }
            if is_eou && let Ok(flushed) = self.downlink_encoder.flush() {
                encoded.extend(flushed);
            }
        } else if msg_type == MSG_TYPE_AUDIO_OPUS && !payload.is_empty() {
            encoded.push(payload.to_vec());
        }

        let total = encoded.len();
        for (idx, pkt) in encoded.into_iter().enumerate() {
            let pkt_eou = is_eou && idx + 1 == total;
            self.push_outbound_opus(pkt, pkt_eou);
        }
        if is_eou && total == 0 {
            if let Some(last) = self.outbound_opus_queue.back_mut() {
                last.is_eou = true;
            } else if let Some(sync_end) = self.rtp_tracker.on_empty_eou(Instant::now()) {
                self.send_dc_text(sync_end);
            }
        }
    }

    fn handle_ws_item(
        &mut self,
        ws_item: Option<Result<WsMessage, tokio_tungstenite::tungstenite::Error>>,
        opus_factory: &dyn voice_pipes_sdk::codec::AudioCodecFactory,
    ) -> bool {
        match ws_item {
            Some(Ok(WsMessage::Text(text))) => {
                self.handle_ws_text(text.to_string(), opus_factory);
                false
            }
            Some(Ok(WsMessage::Binary(bytes))) => {
                self.handle_ws_binary(&bytes);
                false
            }
            Some(Ok(WsMessage::Close(_))) | None => {
                info!(session_id = %self.session_id, "upstream worker WS closed");
                true
            }
            Some(Ok(_)) => false,
            Some(Err(e)) => {
                warn!(session_id = %self.session_id, error = %e, "upstream worker WS error");
                true
            }
        }
    }

    fn push_outbound_opus(&mut self, pkt: Vec<u8>, is_eou: bool) {
        if self.outbound_opus_queue.len() >= MAX_OUTBOUND_OPUS_PACKETS {
            self.outbound_opus_queue.pop_front();
        }
        let tagged = self.rtp_tracker.tag_packet(pkt, is_eou);
        self.outbound_opus_queue.push_back(tagged);
    }

    fn send_next_rtp_frame(&mut self) {
        let now = Instant::now();
        if let (Some(mid), Some(pt)) = (self.audio_mid, self.opus_pt)
            && let Some(opus_pkt) = self.outbound_opus_queue.pop_front()
            && let Some(writer) = self.rtc.writer(mid)
        {
            let ts32 = rtp_timestamp_u32(self.rtp_timestamp);
            let media_time = MediaTime::new(self.rtp_timestamp, Frequency::FORTY_EIGHT_KHZ);
            if let Err(e) = writer.write(pt, now, media_time, opus_pkt.payload.clone()) {
                warn!(session_id = %self.session_id, error = %e, "str0m RTP write failed");
            } else {
                self.rtp_timestamp = self.rtp_timestamp.saturating_add(OPUS_FRAME_SAMPLES_48K);
                for sync_msg in self.rtp_tracker.on_frame_paced(&opus_pkt, ts32, now) {
                    self.send_dc_text(sync_msg);
                }
            }
        }
        if self.data_channel_id.is_none()
            && let Some(utt_id) = self
                .rtp_tracker
                .poll_headless_completion(now, HEADLESS_PLAYOUT_TAIL)
        {
            let _ = self
                .ws_out_tx
                .try_send(WsMessage::Text(playback_complete_json(utt_id).into()));
        }
    }
}

async fn run_bridge_inner(params: BridgeParams) -> Result<(), anyhow::Error> {
    let BridgeParams {
        session_id,
        rtc,
        udp_socket,
        local_udp_addr,
        ws_stream,
        cancel,
        ..
    } = params;

    let (mut ws_tx, mut ws_rx) = ws_stream.split();
    let opus_factory = voice_pipes_codec_opus::factory();
    let (ws_out_tx, mut ws_out_rx) = mpsc::channel::<WsMessage>(256);
    let ws_writer_handle = tokio::spawn(async move {
        while let Some(msg) = ws_out_rx.recv().await {
            if ws_tx.send(msg).await.is_err() {
                break;
            }
        }
    });

    let mut st = BridgeState::new(session_id, rtc, ws_out_tx, opus_factory.as_ref())?;
    let mut udp_buf = vec![0u8; 4096];
    let mut pace_ticker = tokio::time::interval(PACING_INTERVAL);
    pace_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    'bridge: loop {
        let next_timeout = loop {
            match st.rtc.poll_output()? {
                Output::Timeout(t) => break t,
                Output::Transmit(tx) => {
                    let _ = udp_socket.send_to(&tx.contents, tx.destination).await;
                }
                Output::Event(ev) => {
                    if st.handle_rtc_event(ev) {
                        break 'bridge;
                    }
                }
            }
        };
        if st.last_ice_activity.elapsed() > DEFAULT_IDLE_TIMEOUT {
            warn!(
                session_id = %st.session_id,
                ice_connected = st.ice_connected,
                "WebRTC peer inactive for >{DEFAULT_IDLE_TIMEOUT:?}; closing bridge"
            );
            break;
        }
        let sleep_dur = next_timeout.saturating_duration_since(Instant::now());
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            recv_res = udp_socket.recv_from(&mut udp_buf) => match recv_res {
                Ok((n, source)) => {
                    st.last_ice_activity = Instant::now();
                    if let Some(slice) = udp_buf.get(..n) && let Ok(contents) = slice.try_into() {
                        st.rtc.handle_input(Input::Receive(Instant::now(), Receive {
                            proto: Protocol::Udp, source, destination: local_udp_addr, contents,
                        }))?;
                    }
                }
                Err(e) if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::Interrupted
                ) => {
                    // On Windows (Winsock), an ICMP Port Unreachable from probing an
                    // unreachable ICE candidate surfaces as WSAECONNRESET (10054) on
                    // the next recv_from() on an unconnected UDP socket. Never tear
                    // down the session for transient per-peer ICMP errors.
                    debug!(session_id = %st.session_id, error = %e, "ignoring transient UDP recv error");
                }
                Err(e) => { warn!(session_id = %st.session_id, error = %e, "UDP recv error"); break; }
            },
            ws_item = ws_rx.next() => {
                if st.handle_ws_item(ws_item, opus_factory.as_ref()) { break; }
            }
            _ = pace_ticker.tick() => { st.send_next_rtp_frame(); }
            () = tokio::time::sleep(sleep_dur) => {
                st.rtc.handle_input(Input::Timeout(Instant::now()))?;
            }
        }
    }

    // Send a clean WebSocket Close frame so the upstream worker immediately
    // marks the session Done instead of waiting for a TCP timeout.
    let _ = st.ws_out_tx.try_send(WsMessage::Close(None));
    drop(st.ws_out_tx);
    let _ = tokio::time::timeout(Duration::from_millis(250), ws_writer_handle).await;
    st.rtc.disconnect();
    Ok(())
}
