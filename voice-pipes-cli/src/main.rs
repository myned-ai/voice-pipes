#![forbid(unsafe_code)]
#![expect(
    clippy::doc_markdown,
    reason = "doc comments on the clap types are the --help text, where backticks would print literally"
)]

use mimalloc::MiMalloc;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

use anyhow::Result;
use voice_pipes::audit;
use voice_pipes::config;
use voice_pipes::telemetry;

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use tracing::error;

use audit::AuditSink;
use config::PipelineConfig;

mod bench_ab;
mod bench_ab_report;
mod bench_ab_verdict;
mod verify_audio;

/// Voice Pipes -- local voice pipeline
#[derive(Parser)]
#[command(name = "voice-pipes", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,

    /// Log format. Without it, `[pipeline] log_format` in the config
    /// decides, and compact lines when that is unset.
    #[arg(long, value_enum, global = true)]
    log_format: Option<LogFormat>,

    /// Enable audit trail and write to this directory
    #[arg(long, global = true)]
    captures_dir: Option<PathBuf>,

    /// Record audio around resampling stages for auditing.
    /// Values: before, after, both
    #[arg(long, global = true, value_name = "SIDE")]
    audit_tap: Option<String>,

    /// Directory for audit tap WAV files (default: audit_tap/)
    #[arg(long, global = true, default_value = "audit_tap")]
    audit_tap_dir: PathBuf,

    /// Path to a TOML configuration file. Auto-discovers voice-pipes.toml
    /// in the current directory when not specified.
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Command {
    /// Synthesize text to speech (text -> WAV)
    Tts {
        /// Text to synthesize
        #[arg(short, long)]
        text: String,

        /// Output WAV file path
        #[arg(short, long, default_value = "output.wav")]
        output: PathBuf,
    },

    /// Run every component of a pipeline against known fixtures and report
    /// whether each did its job.
    ///
    /// Builds the components from the config file, so nothing needs to be
    /// running. Exits non-zero when a stage fails, so it can gate a deploy.
    /// Reports functional failures as well as measurement faults
    /// (`measurement.zero_with_work`, `measurement.invalid_numeric`).
    Check {
        /// Fixture to use, by name. Defaults to one with speech and one
        /// without, which test different failures.
        #[arg(long, value_name = "NAME")]
        fixture: Option<String>,
    },

    /// Transcribe speech to text (WAV -> text)
    Stt {
        /// Input WAV file path
        #[arg(short, long)]
        input: PathBuf,
    },

    /// Round-trip pipeline: STT -> TTS (WAV -> text -> WAV)
    Pipe {
        /// Input WAV file path (audio to transcribe)
        #[arg(short, long)]
        input: PathBuf,

        /// Output WAV file path (re-synthesized audio)
        #[arg(short, long, default_value = "output.wav")]
        output: PathBuf,

        /// Resample TTS output to this sample rate (e.g. 16000, 48000).
        /// By default, keeps the TTS model's native rate.
        #[arg(long)]
        output_rate: Option<u32>,
    },

    /// Run pipeline from a config file (WAV -> STT -> TTS -> WAV)
    Run {
        /// Input WAV file path
        #[arg(short, long)]
        input: PathBuf,

        /// Output WAV file path (default: output.wav)
        #[arg(short, long, default_value = "output.wav")]
        output: PathBuf,
    },

    /// Start as a worker node (serves the pipeline + debug API)
    Serve {
        /// Path to worker config TOML
        #[arg(long, value_name = "PATH")]
        worker_config: Option<PathBuf>,
    },

    /// Start as the orchestrator (admin API + internal API)
    Orchestrate {
        /// Path to orchestrator config TOML
        #[arg(long, value_name = "PATH")]
        orchestrator_config: Option<PathBuf>,

        /// Optional pipeline config TOML(s) whose [stt] provider(s) score
        /// synthesised TTS benchmark utterances for round-trip WER/CER.
        /// May be repeated for multi-judge consensus scoring (falls back to
        /// comma-separated VP_BENCH_TTS_SCORER_CONFIG when unset).
        #[arg(long, value_name = "PATH")]
        tts_scorer_config: Vec<PathBuf>,

        /// Optional pipeline config TOML whose last [[text_processor]] judges
        /// interruption benchmarks: whether the agent repeated, continued,
        /// answered or dropped its reply, when the words alone do not tell
        /// (falls back to VP_BENCH_REACTION_JUDGE_CONFIG when unset).
        #[arg(long, value_name = "PATH")]
        reaction_judge_config: Option<PathBuf>,
    },

    /// One-command TTS benchmark for a single model (`--a`) or A/B comparison (`--a` + `--b`)
    BenchAb(bench_ab::BenchAbArgs),

    /// Live mic->STT->TTS->speaker loop (Ctrl+C to stop)
    #[cfg(feature = "audio-device")]
    Live {
        /// Silence duration (ms) to detect end of utterance
        /// Silence duration (ms) to detect end of utterance.
        /// If omitted, falls back to [vad].min_silence_ms from config.
        #[arg(long)]
        silence_ms: Option<u64>,

        /// Save captured audio to this directory: one WAV per utterance, plus
        /// a continuous stereo session_audio.wav when `[pipeline.audit]
        /// record_session_audio` is set
        #[arg(long)]
        save_input: Option<PathBuf>,

        /// Save TTS output to this directory (one WAV per utterance)
        #[arg(long)]
        save_output: Option<PathBuf>,
    },

    /// Listen: mic->STT only -- prints transcriptions (no LLM/TTS)
    #[cfg(feature = "audio-device")]
    Listen {
        /// Silence duration (ms) to detect end of utterance
        /// Silence duration (ms) to detect end of utterance.
        /// If omitted, falls back to [vad].min_silence_ms from config.
        #[arg(long)]
        silence_ms: Option<u64>,

        /// Save captured mic audio to this directory
        #[arg(long)]
        save_input: Option<PathBuf>,
    },

    /// Interactive real-time S2S voice loop client
    #[cfg(all(feature = "realtime", feature = "audio-device"))]
    Interactive {
        /// Speech-to-speech provider, by name or alias (gemini, openai,
        /// elevenlabs, or any other this binary registers). If omitted,
        /// falls back to [realtime_provider].provider from the configuration file.
        #[arg(long)]
        provider: Option<String>,

        /// Silence duration (ms) to detect end of utterance
        #[arg(long)]
        silence_ms: Option<u64>,

        /// Disable Echo Gating (audio-out gates audio-in is disabled).
        /// Default is `true` (gating enabled). Use this flag if testing with headphones
        /// and you want voice-based interruptions (server-side VAD barge-in).
        #[arg(long = "no-echo-gating", action = clap::ArgAction::SetFalse)]
        echo_gating: bool,
    },

    /// Run text through the text-processor chain (for testing LLM / echo / custom processors)
    Text {
        /// Input text (reads from stdin if omitted)
        #[arg(short, long)]
        input: Option<String>,
    },

    /// List compiled-in providers, or print one provider's parameter schema.
    Inspect {
        /// Filter by kind
        #[arg(long, value_enum, default_value_t = Kind::All)]
        kind: Kind,

        /// Show details + parameter schema for a single provider by name
        #[arg(long, value_name = "NAME")]
        provider: Option<String>,

        /// Print canonical metric registry descriptors (alias for --kind metrics)
        #[arg(long)]
        metrics: bool,

        /// Output format
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },

    /// Validate a TOML config file: load it, run the same validation pass
    /// every other subcommand uses, and print a report. Exits non-zero on
    /// any validation error so it can be wired into CI.
    ValidateConfig {
        /// Path to the config file to validate.
        #[arg(value_name = "PATH")]
        path: PathBuf,

        /// Output format
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },

    /// Probe a health endpoint and exit 0 only on a success answer: the
    /// container images' `HEALTHCHECK`, which has no other HTTP client.
    Healthz {
        /// The URL to probe.
        #[arg(long, default_value = voice_pipes::commands::DEFAULT_HEALTHZ_URL)]
        url: String,

        /// Give up after this many seconds.
        #[arg(long, default_value_t = 3)]
        timeout_s: u64,
    },

    /// Launch interactive fleet configurator wizard to generate TOML configurations
    #[cfg(feature = "wizard")]
    ConfigWizard,

    /// Download local model files, or list them, without the wizard
    #[cfg(feature = "wizard")]
    Models {
        #[command(subcommand)]
        action: ModelsAction,
    },

    /// Verify synthesized audio quality (acoustics, noise/crackle, prosody, STT pronunciation,
    /// and golden WAV comparison). Exits non-zero when any verification gate fails.
    VerifyAudio {
        /// Path to a candidate WAV file to verify
        #[arg(long, value_name = "PATH")]
        audio: Option<PathBuf>,

        /// Optional pre-approved golden WAV file for Log-Mel DTW & MCD comparison
        #[arg(long, value_name = "PATH")]
        golden: Option<PathBuf>,

        /// Optional expected transcript for round-trip STT word alignment
        #[arg(long, value_name = "TEXT")]
        expected_text: Option<String>,

        /// Optional TOML pipeline config providing an [stt] provider for round-trip transcription
        #[arg(long, value_name = "PATH")]
        stt_config: Option<PathBuf>,

        /// Optional golden.toml suite manifest for batch verification
        #[arg(long, value_name = "PATH")]
        suite: Option<PathBuf>,

        /// Write the structured JSON report to this file
        #[arg(long, value_name = "PATH")]
        json_out: Option<PathBuf>,

        /// Output format on stdout
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,

        /// Copy `--audio` to this golden WAV path if all verification gates pass
        #[arg(long, value_name = "DEST_WAV")]
        approve_to: Option<PathBuf>,
    },
}

/// What `models` does.
#[cfg(feature = "wizard")]
#[derive(Subcommand)]
enum ModelsAction {
    /// Download missing files to their default locations. With no names,
    /// fetches what examples/minimal.toml needs (Parakeet, Silero VAD, Piper,
    /// SmolLM2-360M).
    Fetch {
        /// Model names as `models list` prints them, e.g. smollm2-1.7b
        #[arg(value_name = "NAME")]
        names: Vec<String>,
    },
    /// List every known model, where it goes and whether it is on disk
    List,
}

/// How log lines are written.
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum LogFormat {
    Compact,
    Json,
}

impl LogFormat {
    /// The same choice as the config file spells it.
    fn in_config(self) -> config::LogFormat {
        match self {
            Self::Compact => config::LogFormat::Compact,
            Self::Json => config::LogFormat::Json,
        }
    }
}

/// How a report is printed.
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum OutputFormat {
    Text,
    Json,
}

/// Which providers `inspect` lists.
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Kind {
    All,
    Stt,
    Tts,
    Vad,
    #[value(alias = "text_processor")]
    Text,
    #[value(alias = "turn_detection")]
    Turn,
    #[value(alias = "s2s")]
    Realtime,
    Metrics,
}

impl From<Kind> for voice_pipes::commands::InspectKind {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::All => Self::All,
            Kind::Stt => Self::Stt,
            Kind::Tts => Self::Tts,
            Kind::Vad => Self::Vad,
            Kind::Text => Self::Text,
            Kind::Turn => Self::Turn,
            Kind::Realtime => Self::Realtime,
            Kind::Metrics => Self::Metrics,
        }
    }
}

/// Plugin providers are registered here, before the engine runs, so its
/// factory lists carry them like the built-in ones, and their setup-wizard
/// entries with them. The engine never names a plugin; the binary that
/// links it does. Safe to call more than once: the first call registers,
/// later ones return its outcome. The wizard orders entries by their own
/// `menu_rank`, not by the order here.
///
/// # Errors
/// A plugin whose provider name is already taken, or a second entry that
/// claims to be its stage's default: registering it would silently shadow
/// the other.
fn register_plugins() -> Result<(), String> {
    static OUTCOME: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
    OUTCOME
        .get_or_init(|| {
            register_each_plugin()
                .map_err(|e: voice_pipes::plugins::RegistrationError| e.to_string())
        })
        .clone()
}

/// For each stage, the features of this crate that give it something to
/// offer, which the setup wizard names when a build has none. A test holds
/// every name to a feature this crate has.
const BUILD_HINTS: &[(voice_pipes::plugins::Stage, &str)] = {
    use voice_pipes::plugins::Stage;
    &[
        (
            Stage::Stt,
            "stt-parakeet, stt-moonshine, stt-whisper, stt-nemotron35, stt-assemblyai or stt-google",
        ),
        (Stage::Llm, "llm-gguf or llm-openai-compat"),
        (
            Stage::Tts,
            "tts-piper, tts-kokoro, tts-openai, tts-elevenlabs, tts-gemini, tts-pocket, tts-pocket-candle or tts-neutts",
        ),
        (Stage::Realtime, "s2s-gemini, s2s-openai or s2s-elevenlabs"),
        (Stage::Turn, "turn-smart or turn-vap"),
    ]
};

/// Every linked plugin's factory, then its wizard entries under the name the
/// factory answers to.
#[allow(
    clippy::unnecessary_wraps,
    reason = "a build that links no plugin has nothing that can fail"
)]
fn register_each_plugin() -> Result<(), voice_pipes::plugins::RegistrationError> {
    /// Register a linked plugin's factory and its wizard entries.
    macro_rules! plugin {
        ($feature:literal, $stage:ident, $krate:ident) => {
            #[cfg(feature = $feature)]
            voice_pipes::plugins::register_plugin(
                voice_pipes::plugins::Plugin::$stage($krate::factory),
                $krate::wizard_choices(),
            )?;
        };
        ($feature:literal, $stage:ident, $krate:ident, no wizard entries) => {
            #[cfg(feature = $feature)]
            voice_pipes::plugins::register_plugin(
                voice_pipes::plugins::Plugin::$stage($krate::factory),
                Vec::new(),
            )?;
        };
    }
    plugin!("stt-parakeet", Stt, voice_pipes_stt_parakeet);
    plugin!("stt-moonshine", Stt, voice_pipes_stt_moonshine);
    plugin!("stt-whisper", Stt, voice_pipes_stt_whisper);
    plugin!("stt-google", Stt, voice_pipes_stt_google);
    plugin!("stt-nemotron", Stt, voice_pipes_stt_nemotron);
    plugin!("stt-nemotron35", Stt, voice_pipes_stt_nemotron35);
    plugin!("stt-assemblyai", Stt, voice_pipes_stt_assemblyai);
    plugin!("tts-piper", Tts, voice_pipes_tts_piper);
    plugin!("tts-openai", Tts, voice_pipes_tts_openai);
    plugin!("tts-kokoro", Tts, voice_pipes_tts_kokoro);
    plugin!("tts-pocket", Tts, voice_pipes_tts_pocket);
    plugin!("tts-pocket-candle", Tts, voice_pipes_tts_pocket_candle);
    plugin!("tts-gemini", Tts, voice_pipes_tts_gemini);
    plugin!("tts-elevenlabs", Tts, voice_pipes_tts_elevenlabs);
    plugin!("tts-neutts", Tts, voice_pipes_tts_neutts);
    plugin!("vad-silero", Vad, voice_pipes_vad_silero);
    plugin!("filter-deepfilter", Filter, voice_pipes_filter_deepfilter);
    plugin!("llm-gguf", Text, voice_pipes_llm_gguf);
    plugin!("llm-openai-compat", Text, voice_pipes_llm_openai_compat);
    plugin!("s2s-gemini", Realtime, voice_pipes_s2s_gemini);
    plugin!("s2s-openai", Realtime, voice_pipes_s2s_openai);
    plugin!("s2s-elevenlabs", Realtime, voice_pipes_s2s_elevenlabs);
    plugin!("turn-smart", Turn, voice_pipes_turn_smart);
    plugin!("turn-vap", Turn, voice_pipes_turn_vap, no wizard entries);
    #[cfg(feature = "transport-twilio")]
    voice_pipes::transport::media_stream::register_media_stream_factory(
        voice_pipes_transport_twilio::factory(),
    )
    .map_err(
        |existing| voice_pipes::plugins::RegistrationError::NameTaken {
            stage: "transport",
            provider: "twilio".to_string(),
            name: "twilio".to_string(),
            existing,
        },
    )?;
    #[cfg(feature = "codec-opus")]
    voice_pipes::transport::register_codec_factory(voice_pipes_codec_opus::factory()).map_err(
        |existing| voice_pipes::plugins::RegistrationError::NameTaken {
            stage: "codec",
            provider: "opus".to_string(),
            name: "opus".to_string(),
            existing,
        },
    )?;
    // What a pipeline without `[stt]` or `[tts]` runs: the recogniser and
    // voice this binary ships as its defaults, on the machine, needing no
    // key.
    #[cfg(feature = "stt-parakeet")]
    voice_pipes::plugins::register_fallback(
        voice_pipes::plugins::Stage::Stt,
        voice_pipes_stt_parakeet::factory().name(),
    )?;
    #[cfg(feature = "tts-piper")]
    voice_pipes::plugins::register_fallback(
        voice_pipes::plugins::Stage::Tts,
        voice_pipes_tts_piper::factory().name(),
    )?;
    for (stage, hint) in BUILD_HINTS {
        voice_pipes::plugins::register_build_hint(*stage, *hint);
    }
    // What `[vad] mode = "auto"` runs when its model is on disk.
    #[cfg(feature = "vad-silero")]
    voice_pipes::vad::segmenter::register_auto_backend(voice_pipes_vad_silero::factory().name())?;
    Ok(())
}

#[tokio::main]
async fn main() {
    // Parsed first, so `--help` and `--version` answer whatever the plugins do.
    let cli = Cli::parse();
    // One TLS stack for the whole process, chosen before anything connects.
    voice_pipes_net::install_crypto_provider();
    if let Err(e) = register_plugins() {
        eprintln!("error: {e}");
        std::process::exit(2);
    }

    let json_logs = match cli.log_format {
        Some(format) => format == LogFormat::Json,
        None => config::log_format_hint(cli.config.as_deref()).as_deref() == Some("json"),
    };
    #[cfg_attr(
        not(feature = "telemetry"),
        allow(
            clippy::let_unit_value,
            reason = "without OpenTelemetry export the provider handle is the unit type"
        )
    )]
    let otel_provider = telemetry::init(json_logs);

    let result = run(cli).await;
    if let Err(e) = &result {
        // The whole chain: the outermost context alone rarely says why.
        error!("{e:#}");
    }
    // Spans buffered for export go out before the process ends, also on
    // the error path.
    telemetry::shutdown(otel_provider);
    if result.is_err() {
        std::process::exit(1);
    }
}

/// Validate a merged [`PipelineConfig`] and convert any validation errors
/// into a structured [`anyhow::Error`].  This lets every CLI subcommand
/// fail through the single `Err` path in [`main`] instead of calling
/// `std::process::exit(1)` inline.
fn require_valid_config(cfg: &PipelineConfig) -> Result<(), anyhow::Error> {
    let errors = config::validate(cfg);
    if errors.is_empty() {
        return Ok(());
    }
    let joined = errors
        .iter()
        .map(|e| format!("  - {e}"))
        .collect::<Vec<_>>()
        .join("\n");
    anyhow::bail!("config validation failed:\n{joined}")
}

/// A judge of interruption reactions that asks the last text processor of the
/// pipeline config at `path`, built anew for every case.
fn build_reaction_judge(
    path: &std::path::Path,
) -> Result<std::sync::Arc<dyn voice_pipes_bench::reaction::ReactionJudge>, anyhow::Error> {
    let cfg = config::merge(config::load(Some(path))?, config::CliOverrides::default());
    let build = move || {
        config::build_text_processors(&cfg, None, None)?
            .pop()
            .ok_or_else(|| anyhow::anyhow!("the reaction judge config has no [[text_processor]]"))
    };
    // Report a bad config at startup, not at the first unclear reaction.
    let judge = build()?.name().to_string();
    tracing::info!(%judge, config = %path.display(), "interruption reaction judge enabled");
    Ok(std::sync::Arc::new(
        voice_pipes_bench::reaction::LlmReactionJudge::new(std::sync::Arc::new(build)),
    ))
}

async fn run(cli: Cli) -> Result<(), anyhow::Error> {
    // The pipeline config (explicit or auto-discovered) is read only by the
    // commands that run a pipeline: one that does not parse must not break
    // `inspect`, or `validate-config` on another file.
    let config_path = cli.config.clone();
    let pipeline_config =
        |overrides: config::CliOverrides| -> Result<PipelineConfig, anyhow::Error> {
            let cfg = config::merge(config::load(config_path.as_deref())?, overrides);
            require_valid_config(&cfg)?;
            Ok(cfg)
        };

    // Build CLI overrides -- only populate fields the user actually passed on
    // the command line. For pipe/run we'll add stt/tts/output-rate below.
    let mut cli_overrides = config::CliOverrides {
        log_format: cli.log_format.map(LogFormat::in_config),
        captures_dir: cli.captures_dir.clone(),
        audit_tap: cli.audit_tap.clone(),
        audit_tap_dir: None, // only override if user explicitly passed it
        output_rate: None,
    };

    // If the user changed audit_tap_dir from the default, treat it as an override
    if cli.audit_tap_dir != *"audit_tap" {
        cli_overrides.audit_tap_dir = Some(cli.audit_tap_dir.clone());
    }

    match cli.command {
        Command::Tts { text, output } => {
            let cfg = pipeline_config(cli_overrides)?;
            let audit_sink = build_audit_sink(&cfg);
            voice_pipes::commands::run_tts(&text, &output, &cfg, audit_sink.as_ref()).await
        }
        Command::Check { fixture } => {
            let cfg = pipeline_config(cli_overrides)?;
            voice_pipes::commands::run_check(&cfg, fixture.as_deref()).await
        }
        Command::Stt { input } => {
            let cfg = pipeline_config(cli_overrides)?;
            voice_pipes::commands::run_stt(&input, &cfg).await
        }
        Command::Pipe {
            input,
            output,
            output_rate,
        } => {
            cli_overrides.output_rate = output_rate;
            let cfg = pipeline_config(cli_overrides)?;
            let audit_sink = build_audit_sink(&cfg);
            voice_pipes::commands::run_pipe(&input, &output, &cfg, audit_sink.as_ref()).await
        }
        Command::Run { input, output } => {
            let cfg = pipeline_config(cli_overrides)?;
            let audit_sink = build_audit_sink(&cfg);
            voice_pipes::commands::run_pipe(&input, &output, &cfg, audit_sink.as_ref()).await
        }
        Command::Serve { worker_config } => {
            // The long-running path validates like every other command: a
            // worker must not come up on a config that fails the checks.
            let cfg = pipeline_config(cli_overrides)?;
            voice_pipes::commands::run_serve(cfg, worker_config).await
        }
        Command::Orchestrate {
            orchestrator_config,
            tts_scorer_config,
            reaction_judge_config,
        } => {
            let scorer_paths: Vec<PathBuf> = if tts_scorer_config.is_empty() {
                std::env::var("VP_BENCH_TTS_SCORER_CONFIG")
                    .ok()
                    .map(|raw| {
                        raw.split([',', ';'])
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(PathBuf::from)
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                tts_scorer_config
            };
            let mut scorer_registry = voice_pipes_bench::scoring::ScorerRegistry::new();
            for scorer_path in &scorer_paths {
                let scorer_cfg = config::merge(
                    config::load(Some(scorer_path.as_path()))?,
                    config::CliOverrides::default(),
                );
                let stt = std::sync::Arc::from(config::build_stt_provider(&scorer_cfg, None)?);
                let scorer =
                    std::sync::Arc::new(voice_pipes_bench::scoring::SttRoundTripScorer::new(stt));
                let provider_name = scorer.provider_name().to_string();
                let registered = scorer_registry.insert(provider_name, scorer);
                tracing::info!(
                    judge = %registered,
                    config = %scorer_path.display(),
                    "benchmark TTS round-trip WER/CER scorer enabled"
                );
            }

            let reaction_judge = reaction_judge_config
                .or_else(|| std::env::var_os("VP_BENCH_REACTION_JUDGE_CONFIG").map(PathBuf::from))
                .filter(|path| !path.as_os_str().is_empty())
                .map(|path| build_reaction_judge(&path))
                .transpose()?;

            // Composition root: attach the benchmarking host extension's routes
            // through the orchestrator's neutral `extensions` seam. Dropping the
            // `voice-pipes-bench` dependency (and this closure) yields a
            // benchmark-free build.
            voice_pipes::commands::run_orchestrate(orchestrator_config, move |cfg| {
                vec![voice_pipes_bench::router_with_judges(
                    &cfg.benchmarks_dir,
                    scorer_registry.clone(),
                    reaction_judge.clone(),
                )]
            })
            .await
        }
        Command::BenchAb(args) => bench_ab::run_bench_ab(args).await,
        #[cfg(feature = "audio-device")]
        Command::Live {
            silence_ms,
            save_input,
            save_output,
        } => {
            let cfg = pipeline_config(cli_overrides)?;
            let silence_ms = silence_ms
                .or_else(|| {
                    cfg.vad
                        .as_ref()
                        .and_then(|v| v.min_silence_ms.map(|x| x as u64))
                })
                .unwrap_or(1500);
            let audit_sink = build_audit_sink(&cfg);
            voice_pipes::commands::run_live(
                silence_ms,
                save_input,
                save_output,
                &cfg,
                audit_sink.as_ref(),
            )
            .await
        }
        #[cfg(feature = "audio-device")]
        Command::Listen {
            silence_ms,
            save_input,
        } => {
            let cfg = pipeline_config(cli_overrides)?;
            let silence_ms = silence_ms
                .or_else(|| {
                    cfg.vad
                        .as_ref()
                        .and_then(|v| v.min_silence_ms.map(|x| x as u64))
                })
                .unwrap_or(1500);
            voice_pipes::commands::run_listen(silence_ms, save_input, &cfg).await
        }
        #[cfg(all(feature = "realtime", feature = "audio-device"))]
        Command::Interactive {
            provider,
            silence_ms,
            echo_gating,
        } => {
            let cfg = pipeline_config(cli_overrides)?;
            let provider = provider
                .or_else(|| cfg.realtime_provider.as_ref().map(|rt| rt.provider.clone()))
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "speech-to-speech provider must be specified via `--provider <name>` or `[realtime_provider].provider` in the configuration file"
                    )
                })?;
            let silence_ms = silence_ms
                .or_else(|| {
                    cfg.vad
                        .as_ref()
                        .and_then(|v| v.min_silence_ms.map(|x| x as u64))
                })
                .unwrap_or(1500);
            voice_pipes::commands::run_interactive(provider, silence_ms, echo_gating, &cfg).await
        }
        Command::Text { input } => {
            let cfg = pipeline_config(cli_overrides)?;
            voice_pipes::commands::run_text(input, &cfg).await
        }
        Command::Inspect {
            kind,
            provider,
            metrics,
            format,
        } => {
            // Inspect doesn't need a config file -- it operates on the
            // static factory registries. Run synchronously inside the
            // tokio runtime.
            let effective_kind = if metrics {
                voice_pipes::commands::InspectKind::Metrics
            } else {
                kind.into()
            };
            let format = match format {
                OutputFormat::Text => voice_pipes::commands::InspectFormat::Text,
                OutputFormat::Json => voice_pipes::commands::InspectFormat::Json,
            };
            voice_pipes::commands::run_inspect(effective_kind, provider, format)
        }
        Command::ValidateConfig { path, format } => {
            // Standalone validation: ignore the global --config flag and
            // operate on the explicit path the user passed, so CI can
            // validate arbitrary files.
            let format = match format {
                OutputFormat::Text => voice_pipes::commands::ValidateConfigFormat::Text,
                OutputFormat::Json => voice_pipes::commands::ValidateConfigFormat::Json,
            };
            voice_pipes::commands::run_validate_config(&path, format)
        }
        Command::Healthz { url, timeout_s } => {
            voice_pipes::commands::run_healthz(&url, std::time::Duration::from_secs(timeout_s))
                .await
        }
        #[cfg(feature = "wizard")]
        Command::ConfigWizard => voice_pipes::commands::run_config_wizard().await,
        #[cfg(feature = "wizard")]
        Command::Models { action } => match action {
            ModelsAction::Fetch { names } => voice_pipes::commands::run_models_fetch(&names).await,
            ModelsAction::List => voice_pipes::commands::run_models_list(),
        },
        Command::VerifyAudio {
            audio,
            golden,
            expected_text,
            stt_config,
            suite,
            json_out,
            format,
            approve_to,
        } => {
            verify_audio::run_verify_audio(verify_audio::VerifyAudioArgs {
                audio,
                golden,
                expected_text,
                stt_config,
                suite,
                json_out,
                json_stdout: matches!(format, OutputFormat::Json),
                approve_to,
            })
            .await
        }
    }
}

fn build_audit_sink(cfg: &PipelineConfig) -> Option<AuditSink> {
    cfg.pipeline.audit.enabled.then(|| {
        let dir = cfg
            .pipeline
            .audit
            .captures_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from(config::DEFAULT_CAPTURES_DIR));
        let store: std::sync::Arc<dyn voice_pipes::audit::store::AuditStore> =
            std::sync::Arc::new(voice_pipes::audit::store::LocalFsAuditStore::new(dir));
        AuditSink::spawn(store, cfg.pipeline.audit.buffer_size)
    })
}

#[cfg(test)]
#[path = "tests/plugin_tests.rs"]
mod plugin_tests;
