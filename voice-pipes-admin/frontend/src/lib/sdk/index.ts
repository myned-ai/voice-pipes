// Public headless entrypoint for `@voice-pipes/client`.
// Framework-agnostic (zero React / DOM-framework / Admin Console dependencies).

export {
  VoicePipesSessionCore,
  DEFAULT_MIC_SAMPLE_RATE,
  type ClientPlaybackMetrics,
  type VoicePipesSessionEventMap,
} from "./VoicePipesSessionCore";
export {
  PureVoicePipesClientFsm,
  type ClientFsmEvent,
  type ClientFsmAction,
} from "./PureVoicePipesClientFsm";
export {
  interruptReducer,
  initialInterruptState,
  shouldDropAudio,
  shouldDropFinalText,
  blockedMessageIdFor,
  type InterruptAction,
  type InterruptReason,
  type InterruptState,
} from "./interruptReducer";
export {
  transcriptReducer,
  initialTranscriptState,
  type TranscriptAction,
  type TranscriptState,
} from "./transcriptReducer";
export { mergePlaybackMetrics } from "./metricsMerge";
export {
  DEFAULT_PREBUFFER_MS,
  type ClientVadOptions,
  type HighlightInfo,
  type PlaybackOptions,
  type SessionState,
  type StateTransition,
  type TranscriptEntry,
  type TranscriptEntryType,
  type TurnMetricsEntry,
  type WireEvent,
} from "./types";

// Transport layer
export {
  createTransport,
  EXPERIMENTAL_TRANSPORTS,
  WebSocketAdapter,
  WebRtcAdapter,
  WebTransportAdapter,
  type TransportType,
} from "../transport";
export {
  type InboundAudioStats,
  type TransportAdapter,
  type TransportCloseInfo,
  type TransportConnectOptions,
  type TransportState,
} from "../transport/adapter";
export {
  decodeDataChannelEnvelope,
  parseWhipIceLinkHeaders,
} from "../transport/webrtc-adapter";
export type {
  AudioAnnotation,
  AudioMeta,
  CaptionMeta,
  ClientControl,
  ComponentMetricDescriptor,
  ErrorComponent,
  ErrorSeverity,
  PipelineMessage,
  PipelineState,
  PlaybackQuality,
  QualityTier,
  ServerControl,
  ServerMessage,
  SessionConfig,
  SessionMode,
  TurnMetricsSnapshot,
  WordTiming,
} from "../transport/types";

// Audio & playback sync layer
export {
  AudioCaptureService,
  DEFAULT_AUDIO_PROCESSING,
  type AudioCaptureCallback,
  type AudioProcessingOptions,
} from "../audio/capture";
export { AudioPlaybackService, type PlaybackChunk } from "../audio/playback";
export { type PlaybackBackend } from "../audio/playback-backend";
export {
  WebRtcPlaybackMonitor,
  SPEECH_ONSET_RMS,
} from "../audio/webrtc-playback-monitor";
export {
  DefaultPlaybackClock,
  type ClockSnapshot,
  type PlaybackClock,
  type PlaybackSource,
} from "../audio/playback-clock";
export { createPlaybackSource } from "../audio/playback-source";
export { WordTimingTable, timingsForFragment } from "../audio/word-timing-table";
export { CaptionSync } from "../audio/caption-sync";
export { EnergyEndpointer, type EndpointingEvent } from "../audio/endpointing";
