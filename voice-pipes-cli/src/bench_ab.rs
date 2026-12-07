//! Native `voice-pipes bench-ab` subcommand: provider-agnostic one-command TTS benchmarking.
//!
//! Spawns (or reuses) the orchestrator with configured ASR judges, spins up
//! lightweight TTS-only Variant A (and optional Variant B) workers (zero unused
//! STT/VAD models), runs a preset or custom corpus, prints live progress and a
//! summary / head-to-head winner table, and optionally writes a self-contained
//! offline HTML report (`--report`) with embedded playable WAV audio.

use std::fmt::Write as _;
use std::fs::File;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Args, ValueEnum};
use serde::Deserialize;
use serde_json::{Value, json};
use tempfile::TempDir;

#[derive(ValueEnum, Clone, Copy, Debug)]
pub(crate) enum CorpusPreset {
    /// Clean conversational baseline across short, medium, and long lengths (4 utterances)
    Plain,
    /// Numbers, phone numbers, currencies, SEPA IBANs, routing/PIN & flight codes (6 utterances)
    HardNumerics,
    /// Plain control + hard numerics + multilingual names + acronyms + punctuation (10 utterances)
    FullStress,
}

#[derive(Args, Debug)]
pub(crate) struct BenchAbArgs {
    /// Variant A spec: piper:<onnx>, kokoro:<dir>, pocket-candle:<dir>, openai:<url>, pocket-http:<url>, elevenlabs:<voice>, gemini:<voice>, or <path.toml>
    #[arg(long)]
    pub(crate) a: String,

    /// Optional Variant B spec (omit to benchmark a single model): piper:<onnx>, kokoro:<dir>, pocket-candle:<dir>, openai:<url>, pocket-http:<url>, elevenlabs:<voice>, gemini:<voice>, or <path.toml>
    #[arg(long)]
    pub(crate) b: Option<String>,

    /// Display name for Variant A
    #[arg(long, default_value = "")]
    pub(crate) name_a: String,

    /// Display name for Variant B
    #[arg(long, default_value = "")]
    pub(crate) name_b: String,

    /// Optional voice override for Variant A (provider-specific default when omitted)
    #[arg(long)]
    pub(crate) voice_a: Option<String>,

    /// Optional voice override for Variant B (provider-specific default when omitted)
    #[arg(long)]
    pub(crate) voice_b: Option<String>,

    /// Built-in corpus preset (used when --corpus is not specified)
    #[arg(long, value_enum, default_value_t = CorpusPreset::HardNumerics)]
    pub(crate) preset: CorpusPreset,

    /// Path to a custom corpus TOML file (overrides --preset)
    #[arg(long)]
    pub(crate) corpus: Option<PathBuf>,

    /// Comma-separated ASR judges (whisper, parakeet, moonshine, or none)
    #[arg(long, default_value = "whisper,parakeet")]
    pub(crate) judges: String,

    /// Repetitions per utterance
    #[arg(long, default_value_t = 1)]
    pub(crate) reps: u32,

    /// Orchestrator URL (starts a local orchestrator automatically if unreachable)
    #[arg(long, default_value = "http://127.0.0.1:9090")]
    pub(crate) orchestrator_url: String,

    /// Write a self-contained offline HTML report (with embedded WAV players) to this path
    #[arg(long, value_name = "PATH")]
    pub(crate) report: Option<PathBuf>,

    /// Hostname/IP the spawned Variant A/B workers advertise to the orchestrator
    /// (defaults to `host.docker.internal` when reusing an authenticated stack orchestrator,
    /// or `127.0.0.1` for a local host orchestrator)
    #[arg(long, value_name = "HOST")]
    pub(crate) advertise_host: Option<String>,
}

struct ChildGuard(Vec<(String, Child, PathBuf)>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        for (_, child, _) in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[derive(Deserialize)]
struct CorpusFile {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    entries: Vec<Value>,
}

struct PreparedVariant {
    display_name: String,
    pipeline_toml: PathBuf,
    worker_toml: PathBuf,
    tag: String,
}

fn load_token(workdir: &Path, key: &str) -> Option<String> {
    if let Ok(val) = std::env::var(key) {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    for candidate in [workdir.join(".env"), PathBuf::from(".env")] {
        let Ok(raw) = std::fs::read_to_string(&candidate) else {
            continue;
        };
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=')
                && k.trim() == key
            {
                let unquoted = v.trim().trim_matches('"').trim_matches('\'').trim();
                if !unquoted.is_empty() {
                    return Some(unquoted.to_string());
                }
            }
        }
    }
    None
}

fn with_auth(req: reqwest::RequestBuilder, token: Option<&str>) -> reqwest::RequestBuilder {
    match token {
        Some(t) if !t.is_empty() => req.bearer_auth(t),
        _ => req,
    }
}

fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").context("bind ephemeral port")?;
    Ok(listener.local_addr()?.port())
}

fn http_client() -> Result<reqwest::Client> {
    voice_pipes_net::http_client(&voice_pipes_net::HttpOptions::request(Duration::from_secs(
        30,
    )))
    .context("build HTTP client")
}

async fn url_reachable(client: &reqwest::Client, url: &str) -> bool {
    matches!(
        client.get(url).timeout(Duration::from_secs(2)).send().await,
        Ok(resp) if resp.status().as_u16() < 500
    )
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for nc in chars.by_ref() {
                if nc.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn tail_log(path: &Path) -> String {
    let Ok(text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let clean = strip_ansi(&text);
    let lines: Vec<&str> = clean.lines().collect();
    let start = lines.len().saturating_sub(15);
    lines.get(start..).unwrap_or(&[]).join("\n")
}

async fn wait_for_url(
    client: &reqwest::Client,
    url: &str,
    label: &str,
    timeout: Duration,
    children: &mut ChildGuard,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if url_reachable(client, url).await {
            return Ok(());
        }
        for (name, child, log_path) in &mut children.0 {
            if let Ok(Some(status)) = child.try_wait() {
                let tail = tail_log(log_path);
                bail!("{name} exited early ({status}):\n{tail}");
            }
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    bail!("timed out waiting for {label} at {url}");
}

fn preset_entries(preset: CorpusPreset) -> (&'static str, Vec<Value>) {
    match preset {
        CorpusPreset::Plain => (
            "Plain Conversational (4)",
            vec![
                json!({"id": "plain-short-01", "bucket": "short", "class": "plain", "text": "Hello there, how can I help you today?"}),
                json!({"id": "plain-short-02", "bucket": "short", "class": "plain", "text": "Sure, give me just a moment to check that."}),
                json!({"id": "plain-medium-01", "bucket": "medium", "class": "plain", "text": "I checked the latest weather forecast for the weekend, and it looks like mild temperatures, light winds, and a small chance of rain on Saturday afternoon."}),
                json!({"id": "plain-long-01", "bucket": "long", "class": "plain", "text": "Voice technology has come a long way over the past decade. What used to require expensive cloud infrastructure can now run entirely on a laptop, with latency low enough to feel like a natural conversation. Done well, the user forgets that they are talking to a machine at all."}),
            ],
        ),
        CorpusPreset::HardNumerics => (
            "Hard Numerics & Codes (6)",
            vec![
                json!({"id": "num-order-01", "bucket": "short", "class": "numerics", "text": "Your order number is 4 8 2 1 9 7."}),
                json!({"id": "num-phone-01", "bucket": "medium", "class": "numerics", "text": "You can reach our support desk at +1 415 890 2743 between 8:30 AM and 6:00 PM."}),
                json!({"id": "num-currency-01", "bucket": "medium", "class": "numerics", "text": "Your account ending in 7421 was charged $129.95 on April 30th, 2026; the new monthly rate is $14.99, a 12.5% discount."}),
                json!({"id": "num-iban-01", "bucket": "short", "class": "numerics", "text": "Please confirm the destination IBAN: DE89 3704 0044 0532 0130 00."}),
                json!({"id": "num-routing-01", "bucket": "short", "class": "numerics", "text": "The routing number is 021000021 and the verification PIN is 904812."}),
                json!({"id": "mixed-flight-01", "bucket": "medium", "class": "mixed", "text": "I booked the 9:30 AM flight UA-882 from SFO to JFK on June 12th. Confirmation code: A4K-7H2. Total cost was $478.20."}),
            ],
        ),
        CorpusPreset::FullStress => (
            "Full Mixed Stress Test (10)",
            vec![
                json!({"id": "plain-short-01", "bucket": "short", "class": "plain", "text": "Hello there, how can I help you today?"}),
                json!({"id": "plain-medium-01", "bucket": "medium", "class": "plain", "text": "I checked the latest weather forecast for the weekend, and it looks like mild temperatures and light winds."}),
                json!({"id": "num-order-01", "bucket": "short", "class": "numerics", "text": "Your order number is 4 8 2 1 9 7."}),
                json!({"id": "num-currency-01", "bucket": "medium", "class": "numerics", "text": "Your account ending in 7421 was charged $129.95 on April 30th, 2026; the new monthly rate is $14.99, a 12.5% discount."}),
                json!({"id": "num-iban-01", "bucket": "short", "class": "numerics", "text": "Please confirm the destination IBAN: DE89 3704 0044 0532 0130 00."}),
                json!({"id": "num-routing-01", "bucket": "short", "class": "numerics", "text": "The routing number is 021000021 and the verification PIN is 904812."}),
                json!({"id": "mixed-flight-01", "bucket": "medium", "class": "mixed", "text": "I booked the 9:30 AM flight UA-882 from SFO to JFK on June 12th. Confirmation code: A4K-7H2."}),
                json!({"id": "mixed-names-01", "bucket": "medium", "class": "mixed", "text": "Dr. Wojciech Zielinski and Sofia Lindqvist are scheduled to meet Jean-Luc Moreau in Zurich at 2:15 PM."}),
                json!({"id": "mixed-acronyms-01", "bucket": "medium", "class": "mixed", "text": "The voice pipeline runs over gRPC or WebSockets alongside ONNX VAD and SQLite telemetry on CPU."}),
                json!({"id": "punct-short-01", "bucket": "short", "class": "punctuation", "text": "Wait — really? That's... interesting!"}),
            ],
        ),
    }
}

fn load_corpus(path: Option<&Path>, preset: CorpusPreset) -> Result<(String, Vec<Value>)> {
    let Some(path) = path else {
        let (name, entries) = preset_entries(preset);
        return Ok((name.to_string(), entries));
    };
    let raw =
        std::fs::read_to_string(path).with_context(|| format!("read corpus {}", path.display()))?;
    let parsed: CorpusFile =
        toml::from_str(&raw).with_context(|| format!("parse corpus {}", path.display()))?;
    if parsed.entries.is_empty() {
        bail!("no [[entries]] found in corpus {}", path.display());
    }
    let name = parsed
        .name
        .or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "Custom Corpus".into());
    Ok((name, parsed.entries))
}

fn find_vp_workdir() -> PathBuf {
    if Path::new("examples/stt/parakeet.toml").exists() {
        return PathBuf::from(".");
    }
    if Path::new("voice-pipes/examples/stt/parakeet.toml").exists() {
        return PathBuf::from("voice-pipes");
    }
    PathBuf::from(".")
}

fn judge_config_path(workdir: &Path, judge: &str) -> Option<PathBuf> {
    let rel = match judge {
        "whisper" => "examples/stt/whisper.toml",
        "parakeet" => "examples/stt/parakeet.toml",
        "moonshine" => "examples/live/moonshine.toml",
        _ => return None,
    };
    let candidate = workdir.join(rel);
    candidate.is_file().then_some(candidate)
}

/// Minimal TTS-only worker TOML: energy VAD (zero ONNX) and no `[stt]` block
/// so workers start in milliseconds without loading unused recognisers.
fn build_tts_only_pipeline_toml(name: &str, ws_port: u16, tts_block: &str) -> String {
    format!(
        "[pipeline]\nname = \"{name}\"\n\n[pipeline.audit]\nenabled = true\ncaptures_dir = \"captures\"\n\n[transport]\nenabled = true\nport = {ws_port}\n\n[vad]\nmode = \"energy\"\n\n[turn_detection]\nmode = \"layered\"\nsilence_timeout_ms = 1000\n\n{tts_block}\n\n[[text_processor]]\ntype = \"echo\"\n"
    )
}

fn rewrite_transport_port(raw: &str, ws_port: u16) -> String {
    let mut out = String::with_capacity(raw.len() + 32);
    let mut in_transport = false;
    let mut replaced = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_transport = trimmed == "[transport]";
        }
        if in_transport && !replaced && trimmed.starts_with("port") && trimmed.contains('=') {
            let _ = writeln!(out, "port = {ws_port}");
            replaced = true;
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !replaced {
        let _ = writeln!(out, "\n[transport]\nenabled = true\nport = {ws_port}");
    }
    out
}

fn resolve_abs_posix(p: &Path) -> String {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| p.to_path_buf(), |cwd| cwd.join(p))
    };
    abs.to_string_lossy().replace('\\', "/")
}

fn resolve_display_name(custom_name: &str, default_name: String) -> String {
    if custom_name.is_empty() {
        default_name
    } else {
        custom_name.to_string()
    }
}

fn build_local_tts_variant(
    kind: &str,
    value: &str,
    label: &str,
    custom_name: &str,
    voice: Option<&str>,
    ws_port: u16,
) -> Result<(String, String)> {
    match kind {
        "toml" => {
            let p = Path::new(value);
            let raw = std::fs::read_to_string(p)
                .with_context(|| format!("read pipeline TOML {}", p.display()))?;
            let default_name = p.file_stem().map_or_else(
                || format!("Variant {label}"),
                |s| s.to_string_lossy().into_owned(),
            );
            Ok((
                resolve_display_name(custom_name, default_name),
                rewrite_transport_port(&raw, ws_port),
            ))
        }
        "piper" => {
            let posix = resolve_abs_posix(Path::new(value));
            let tts = format!("[tts]\nprovider = \"piper\"\nmodel = \"{posix}\"");
            let stem = Path::new(value)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(value);
            Ok((
                resolve_display_name(custom_name, format!("Piper ({stem})")),
                build_tts_only_pipeline_toml(&format!("bench-{label}"), ws_port, &tts),
            ))
        }
        "kokoro" => {
            let raw_path = Path::new(value);
            let (model_path, voices_path) = if raw_path.is_dir() {
                (
                    raw_path.join("kokoro-v1.0.onnx"),
                    raw_path.join("voices-v1.0.bin"),
                )
            } else {
                let parent = raw_path.parent().unwrap_or_else(|| Path::new("."));
                (raw_path.to_path_buf(), parent.join("voices-v1.0.bin"))
            };
            let model_posix = resolve_abs_posix(&model_path);
            let voices_block = if voices_path.is_file() {
                format!(
                    "\n\n[tts.options]\nvoices = \"{}\"",
                    resolve_abs_posix(&voices_path)
                )
            } else {
                String::new()
            };
            let v = voice.unwrap_or("af_heart");
            let tts = format!(
                "[tts]\nprovider = \"kokoro\"\nmodel = \"{model_posix}\"\nvoice = \"{v}\"{voices_block}"
            );
            Ok((
                resolve_display_name(custom_name, format!("Kokoro ({v})")),
                build_tts_only_pipeline_toml(&format!("bench-{label}"), ws_port, &tts),
            ))
        }
        _ => bail!("unexpected local variant kind {kind:?}"),
    }
}

fn build_remote_tts_variant(
    kind: &str,
    value: &str,
    spec: &str,
    label: &str,
    custom_name: &str,
    voice: Option<&str>,
    ws_port: u16,
) -> Result<(String, String)> {
    let (default_name, tts) = match kind {
        "openai" | "http" => {
            let v = voice.unwrap_or("alloy");
            (
                format!("OpenAI-Compat ({value})"),
                format!("[tts]\nprovider = \"openai\"\nendpoint = \"{value}\"\nvoice = \"{v}\""),
            )
        }
        "pocket-candle" | "pocket" => {
            let model_posix = resolve_abs_posix(Path::new(value));
            let v = voice.unwrap_or("alba");
            let tts = format!(
                "[tts]\nprovider = \"pocket-candle\"\nmodel = \"{model_posix}\"\nvoice = \"{v}\""
            );
            let name = if custom_name.is_empty() {
                format!("Pocket-Candle ({v})")
            } else {
                custom_name.to_string()
            };
            (
                name,
                build_tts_only_pipeline_toml(&format!("bench-{label}"), ws_port, &tts),
            )
        }
        "pocket-http" => {
            let voice_line = voice.map_or_else(String::new, |v| format!("\nvoice = \"{v}\""));
            (
                format!("Pocket-HTTP ({value})"),
                format!(
                    "[tts]\nprovider = \"pocket-http\"\nendpoint = \"{value}\"{voice_line}\n\n[tts.options]\nmax_concurrent = 1"
                ),
            )
        }
        "elevenlabs" => {
            let v = voice.unwrap_or(value);
            (
                format!("ElevenLabs ({v})"),
                format!("[tts]\nprovider = \"elevenlabs\"\nvoice = \"{v}\""),
            )
        }
        "gemini" => {
            let v = voice.unwrap_or(value);
            (
                format!("Gemini TTS ({v})"),
                format!("[tts]\nprovider = \"gemini\"\nvoice = \"{v}\""),
            )
        }
        _ => bail!(
            "unsupported spec {spec:?}; expected piper:, kokoro:, pocket-candle:, openai:, pocket-http:, elevenlabs:, gemini:, or <path.toml>"
        ),
    };
    Ok((
        resolve_display_name(custom_name, default_name),
        build_tts_only_pipeline_toml(&format!("bench-{label}"), ws_port, &tts),
    ))
}

fn prepare_variant(
    spec: &str,
    label: &str,
    custom_name: &str,
    voice: Option<&str>,
    tmp_dir: &Path,
    orch_url: &str,
    advertise_host: Option<&str>,
) -> Result<PreparedVariant> {
    let ws_port = free_port()?;
    let dbg_port = free_port()?;
    let tag = format!("bench-{}", label.to_lowercase());
    let worker_id = format!("bench-worker-{}-{ws_port}", label.to_lowercase());
    let pipeline_toml = tmp_dir.join(format!("variant-{label}.toml"));
    let worker_toml = tmp_dir.join(format!("variant-{label}.worker.toml"));

    let (kind, value) = if !Path::new(spec).exists()
        && let Some((k, v)) = spec.split_once(':')
    {
        (k.to_lowercase(), v)
    } else {
        ("toml".to_string(), spec)
    };

    let (display_name, pipeline_body) = match kind.as_str() {
        "toml" | "piper" | "kokoro" => {
            build_local_tts_variant(&kind, value, label, custom_name, voice, ws_port)?
        }
        _ => build_remote_tts_variant(&kind, value, spec, label, custom_name, voice, ws_port)?,
    };

    std::fs::write(&pipeline_toml, pipeline_body)?;
    let (debug_bind, adv_lines) = match advertise_host {
        Some(host) => (
            "0.0.0.0",
            format!(
                "advertise_address = \"{host}:{dbg_port}\"\ntransport_advertise_address = \"{host}:{ws_port}\"\n"
            ),
        ),
        None => ("127.0.0.1", String::new()),
    };
    std::fs::write(
        &worker_toml,
        format!(
            "id = \"{worker_id}\"\nmax_concurrent = 2\ndebug_port = {dbg_port}\ndebug_bind = \"{debug_bind}\"\n{adv_lines}tags = [\"bench\", \"{tag}\"]\n\n[orchestrator]\nendpoint = \"{orch_url}\"\nheartbeat_interval_s = 5\nregister_timeout_s = 10\n"
        ),
    )?;

    Ok(PreparedVariant {
        display_name,
        pipeline_toml,
        worker_toml,
        tag,
    })
}

fn spawn_vp_logged(
    exe: &Path,
    workdir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    log_path: &Path,
) -> Result<Child> {
    let stderr_file = File::create(log_path)?;
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .current_dir(workdir)
        .env("NO_COLOR", "1")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file));
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.spawn()
        .with_context(|| format!("spawn {} {}", exe.display(), args.join(" ")))
}

async fn ensure_orchestrator(
    client: &reqwest::Client,
    exe: &Path,
    workdir: &Path,
    orch_url: &str,
    judges: &str,
    tmp_dir: &Path,
    children: &mut ChildGuard,
) -> Result<bool> {
    if url_reachable(client, &format!("{orch_url}/api/v1/workers")).await {
        println!("[1/4] Reusing running orchestrator at {orch_url}");
        return Ok(true);
    }
    let log_path = tmp_dir.join("orchestrator.log");
    let stderr_file = File::create(&log_path)?;
    let mut cmd = Command::new(exe);
    cmd.arg("orchestrate");
    if let Ok(parsed) = reqwest::Url::parse(orch_url)
        && let Some(port) = parsed.port()
    {
        let orch_cfg = tmp_dir.join("orchestrator.toml");
        std::fs::write(&orch_cfg, format!("bind = \"127.0.0.1\"\nport = {port}\n"))?;
        cmd.arg("--orchestrator-config").arg(&orch_cfg);
    }
    if !judges.eq_ignore_ascii_case("none") {
        for j in judges
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
        {
            if let Some(cfg) = judge_config_path(workdir, &j) {
                cmd.arg("--tts-scorer-config").arg(resolve_abs_posix(&cfg));
            } else {
                eprintln!("  [warn] Unknown or missing judge config for '{j}', skipping.");
            }
        }
    }
    cmd.current_dir(workdir)
        .env("NO_COLOR", "1")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file));
    println!("[1/4] Starting orchestrator at {orch_url} ...");
    children.0.push((
        "orchestrator".into(),
        cmd.spawn().context("spawn orchestrator")?,
        log_path,
    ));
    wait_for_url(
        client,
        &format!("{orch_url}/api/v1/workers"),
        "orchestrator",
        Duration::from_secs(60),
        children,
    )
    .await?;
    Ok(false)
}

async fn wait_for_workers(
    client: &reqwest::Client,
    orch_url: &str,
    admin_token: Option<&str>,
    required_tags: &[&str],
    children: &mut ChildGuard,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        for (name, child, log_path) in &mut children.0 {
            if let Ok(Some(status)) = child.try_wait() {
                bail!("{name} exited early ({status}):\n{}", tail_log(log_path));
            }
        }
        if let Ok(resp) = with_auth(
            client.get(format!("{orch_url}/api/v1/workers")),
            admin_token,
        )
        .send()
        .await
            && let Ok(body) = resp.json::<Value>().await
            && let Some(arr) = body
                .pointer("/data/items")
                .or_else(|| body.get("data"))
                .and_then(Value::as_array)
        {
            let all_ready = required_tags.iter().all(|req_tag| {
                arr.iter().any(|w| {
                    w.get("status").and_then(Value::as_str) == Some("active")
                        && w.get("tags").and_then(Value::as_array).is_some_and(|tags| {
                            tags.iter().filter_map(Value::as_str).any(|t| t == *req_tag)
                        })
                })
            });
            if all_ready {
                return Ok(());
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let logs: String = children
        .0
        .iter()
        .map(|(n, _, p)| format!("--- {n} ---\n{}", tail_log(p)))
        .collect::<Vec<_>>()
        .join("\n");
    let worker_desc = if required_tags.len() == 1 {
        "Variant A worker"
    } else {
        "Variant A and Variant B workers"
    };
    bail!("timed out waiting for {worker_desc} to register:\n{logs}");
}

fn compute_winner_line(results: &Value) -> String {
    let Some(variants) = results.get("variant_results").and_then(Value::as_array) else {
        return "Benchmark complete".into();
    };
    if variants.iter().any(|v| {
        v.pointer("/summary/scenarios_failed")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0
    }) {
        return "Benchmark failed — see error details above".into();
    }
    let Some(a) = variants.first() else {
        return "Benchmark complete".into();
    };
    let name_a = a
        .get("variant_name")
        .and_then(Value::as_str)
        .unwrap_or("Variant A");
    let sa = a.get("summary").unwrap_or(&Value::Null);

    let Some(b) = variants.get(1) else {
        let mut metrics: Vec<String> = Vec::new();
        if let Some(wer) = sa.get("avg_wer").and_then(Value::as_f64) {
            metrics.push(format!("Avg WER {:.1}%", wer * 100.0));
        }
        if let Some(ttfb) = sa
            .get("p50_tts_audible_ttfb_ms")
            .or_else(|| sa.get("p50_tts_ttfb_ms"))
            .and_then(Value::as_f64)
        {
            metrics.push(format!("P50 TTFB {ttfb:.0} ms"));
        }
        if let Some(rtf) = sa.get("avg_tts_rtf").and_then(Value::as_f64) {
            metrics.push(format!("Avg RTF {rtf:.3}"));
        }
        return if metrics.is_empty() {
            format!("{name_a}: Benchmark complete")
        } else {
            format!("{name_a}: {}", metrics.join(", "))
        };
    };
    let name_b = b
        .get("variant_name")
        .and_then(Value::as_str)
        .unwrap_or("Variant B");
    let sb = b.get("summary").unwrap_or(&Value::Null);

    if let (Some(wa), Some(wb)) = (
        sa.get("avg_wer").and_then(Value::as_f64),
        sb.get("avg_wer").and_then(Value::as_f64),
    ) && (wa - wb).abs() > 0.002
    {
        return if wb < wa {
            format!("Winner: {name_b} ({:.1} pp lower WER)", (wa - wb) * 100.0)
        } else {
            format!("Winner: {name_a} ({:.1} pp lower WER)", (wb - wa) * 100.0)
        };
    }
    if let (Some(la), Some(lb)) = (
        sa.get("p50_tts_audible_ttfb_ms")
            .or_else(|| sa.get("p50_tts_ttfb_ms"))
            .and_then(Value::as_f64),
        sb.get("p50_tts_audible_ttfb_ms")
            .or_else(|| sb.get("p50_tts_ttfb_ms"))
            .and_then(Value::as_f64),
    ) && (la - lb).abs() >= 5.0
    {
        return if lb < la {
            format!("Winner: {name_b} ({:.0} ms faster P50 TTFB)", la - lb)
        } else {
            format!("Winner: {name_a} ({:.0} ms faster P50 TTFB)", lb - la)
        };
    }
    format!("Close tie between {name_a} and {name_b}")
}

fn print_summary(results: &Value, winner_line: &str) {
    let variants = results
        .get("variant_results")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let name_w = variants
        .iter()
        .filter_map(|vr| vr.get("variant_name").and_then(Value::as_str))
        .map(str::len)
        .max()
        .unwrap_or(20)
        .max(20);
    let divider = "-".repeat(name_w + 45);
    println!("\n[4/4] Results:");
    println!(
        "{:<name_w$} {:>8} {:>8} {:>7} {:>9} {:>6}",
        "Variant", "TTFB ms", "Audible", "RTF", "Avg WER", "Fail%"
    );
    println!("{divider}");
    for vr in variants {
        let name = vr
            .get("variant_name")
            .and_then(Value::as_str)
            .unwrap_or("—");
        let s = vr.get("summary").unwrap_or(&Value::Null);
        let ttfb = s
            .get("p50_tts_ttfb_ms")
            .and_then(Value::as_f64)
            .map_or("—".into(), |v| format!("{v:.0}"));
        let aud = s
            .get("p50_tts_audible_ttfb_ms")
            .and_then(Value::as_f64)
            .map_or("—".into(), |v| format!("{v:.0}"));
        let rtf = s
            .get("avg_tts_rtf")
            .and_then(Value::as_f64)
            .map_or("—".into(), |v| format!("{v:.3}"));
        let wer = s
            .get("avg_wer")
            .and_then(Value::as_f64)
            .map_or("—".into(), |v| format!("{:.1}%", v * 100.0));
        let scenarios_run = s.get("scenarios_run").and_then(Value::as_u64).unwrap_or(0);
        let scenarios_failed = s
            .get("scenarios_failed")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let fail_rate = s
            .get("tts_failure_rate")
            .and_then(Value::as_f64)
            .filter(|&r| r > 0.0)
            .unwrap_or_else(|| {
                if scenarios_run > 0 && scenarios_failed > 0 {
                    scenarios_failed as f64 / scenarios_run as f64
                } else {
                    0.0
                }
            });
        let fail = format!("{:.0}%", fail_rate * 100.0);
        println!("{name:<name_w$} {ttfb:>8} {aud:>8} {rtf:>7} {wer:>9} {fail:>6}");
        if let Some(scenarios) = vr.get("scenarios").and_then(Value::as_array) {
            for sc in scenarios {
                if let Some(err) = sc.get("error_message").and_then(Value::as_str) {
                    println!("   [error] {err}");
                }
            }
        }
    }
    println!("\n=> {winner_line}");
}

fn spawn_variant_worker(
    exe: &Path,
    workdir: &Path,
    tmp_dir: &Path,
    label: &str,
    variant: &PreparedVariant,
    worker_env: &[(&str, &str)],
    children: &mut ChildGuard,
) -> Result<String> {
    let cfg = variant.pipeline_toml.to_string_lossy().into_owned();
    let wcfg = variant.worker_toml.to_string_lossy().into_owned();
    let log = tmp_dir.join(format!("worker-{label}.log"));
    children.0.push((
        format!("worker-{label}"),
        spawn_vp_logged(
            exe,
            workdir,
            &["--config", &cfg, "serve", "--worker-config", &wcfg],
            worker_env,
            &log,
        )?,
        log,
    ));
    Ok(cfg)
}

async fn run_experiment_and_fetch_results(
    client: &reqwest::Client,
    orch_url: &str,
    admin_token: Option<&str>,
    corpus_name: &str,
    entries: &[Value],
    title: &str,
    description: &str,
    reps: u32,
    variants_json: &[Value],
) -> Result<(String, Value)> {
    let suite_resp: Value = with_auth(
        client.post(format!("{orch_url}/api/v1/benchmark/suites")),
        admin_token,
    )
    .json(&json!({
        "name": corpus_name,
        "description": "Created by `voice-pipes bench-ab`",
        "scenarios": [{"id": "tts-corpus", "name": corpus_name, "input": {"type": "tts_only_corpus", "entries": entries}}]
    }))
    .send()
    .await?
    .error_for_status()?
    .json()
    .await?;
    let suite_id = suite_resp
        .pointer("/data/id")
        .and_then(Value::as_str)
        .context("missing suite id")?
        .to_string();

    let exp_resp: Value = with_auth(
        client.post(format!("{orch_url}/api/v1/benchmark/experiments")),
        admin_token,
    )
    .json(&json!({
        "name": title,
        "description": description,
        "test_suite_id": suite_id,
        "repetitions": reps,
        "variants": variants_json,
    }))
    .send()
    .await?
    .error_for_status()?
    .json()
    .await?;
    let exp_id = exp_resp
        .pointer("/data/id")
        .and_then(Value::as_str)
        .context("missing experiment id")?
        .to_string();

    with_auth(
        client.post(format!(
            "{orch_url}/api/v1/benchmark/experiments/{exp_id}/run"
        )),
        admin_token,
    )
    .json(&json!({}))
    .send()
    .await?
    .error_for_status()?;

    let mut ticks: u32 = 0;
    loop {
        let st_resp: Value = with_auth(
            client.get(format!("{orch_url}/api/v1/benchmark/experiments/{exp_id}")),
            admin_token,
        )
        .send()
        .await?
        .json()
        .await?;
        if matches!(
            st_resp.pointer("/data/status").and_then(Value::as_str),
            Some("complete" | "failed")
        ) {
            break;
        }
        ticks = ticks.saturating_add(1);
        if ticks.is_multiple_of(3) {
            println!("      still running ({}s) ...", ticks * 2);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    let res_resp: Value = with_auth(
        client.get(format!(
            "{orch_url}/api/v1/benchmark/experiments/{exp_id}/results"
        )),
        admin_token,
    )
    .send()
    .await?
    .json()
    .await?;
    let results = res_resp
        .get("data")
        .cloned()
        .context("missing results data")?;
    Ok((exp_id, results))
}

struct PreparedExperiment {
    title: String,
    description: String,
    variants_json: Vec<Value>,
}

async fn start_bench_workers(
    client: &reqwest::Client,
    exe: &Path,
    workdir: &Path,
    tmp_dir: &Path,
    orch_url: &str,
    admin_token: Option<&str>,
    internal_token: Option<&str>,
    effective_advertise: Option<&str>,
    corpus_name: &str,
    args: &BenchAbArgs,
    children: &mut ChildGuard,
) -> Result<PreparedExperiment> {
    if args.b.is_some() {
        println!("[2/4] Starting lightweight TTS-only Variant A and Variant B workers ...");
    } else {
        println!("[2/4] Starting lightweight TTS-only Variant A worker ...");
    }
    let va = prepare_variant(
        &args.a,
        "A",
        &args.name_a,
        args.voice_a.as_deref(),
        tmp_dir,
        orch_url,
        effective_advertise,
    )?;
    let vb = args
        .b
        .as_deref()
        .map(|b_spec| {
            prepare_variant(
                b_spec,
                "B",
                &args.name_b,
                args.voice_b.as_deref(),
                tmp_dir,
                orch_url,
                effective_advertise,
            )
        })
        .transpose()?;

    let mut worker_env: Vec<(&str, &str)> = Vec::new();
    if let Some(t) = internal_token {
        worker_env.push(("VP_INTERNAL_TOKEN", t));
    }

    let va_cfg = spawn_variant_worker(exe, workdir, tmp_dir, "A", &va, &worker_env, children)?;
    let mut required_tags = vec![va.tag.as_str()];
    let vb_cfg = if let Some(vb) = &vb {
        let cfg = spawn_variant_worker(exe, workdir, tmp_dir, "B", vb, &worker_env, children)?;
        required_tags.push(vb.tag.as_str());
        Some(cfg)
    } else {
        None
    };

    wait_for_workers(client, orch_url, admin_token, &required_tags, children).await?;

    let mut variants_json = vec![json!({
        "id": "variant-a",
        "name": va.display_name,
        "config_path": va_cfg,
        "config_hash": "",
        "tags": [va.tag],
    })];
    let (title, description) =
        if let (Some(vb), Some(vb_cfg), Some(b_spec)) = (&vb, vb_cfg, args.b.as_deref()) {
            variants_json.push(json!({
                "id": "variant-b",
                "name": vb.display_name,
                "config_path": vb_cfg,
                "config_hash": "",
                "tags": [vb.tag],
            }));
            (
                format!("{} vs {}", va.display_name, vb.display_name),
                format!("Quick A/B: {} vs {b_spec}", args.a),
            )
        } else {
            (
                format!("{} ({corpus_name})", va.display_name),
                format!("Single-model benchmark: {}", args.a),
            )
        };
    Ok(PreparedExperiment {
        title,
        description,
        variants_json,
    })
}

pub(crate) async fn run_bench_ab(args: BenchAbArgs) -> Result<()> {
    let client = http_client()?;
    let exe = std::env::current_exe().context("resolve current voice-pipes executable")?;
    let workdir = find_vp_workdir();
    let orch_url = args.orchestrator_url.trim_end_matches('/').to_string();
    let (corpus_name, entries) = load_corpus(args.corpus.as_deref(), args.preset)?;

    let tmp = TempDir::new().context("create temp dir for bench-ab configs")?;
    let mut children = ChildGuard(Vec::new());

    let reused_orch = ensure_orchestrator(
        &client,
        &exe,
        &workdir,
        &orch_url,
        &args.judges,
        tmp.path(),
        &mut children,
    )
    .await?;

    let admin_token = reused_orch
        .then(|| load_token(&workdir, "VP_ADMIN_TOKEN"))
        .flatten();
    let internal_token = reused_orch
        .then(|| load_token(&workdir, "VP_INTERNAL_TOKEN"))
        .flatten();
    // When attaching to a running authenticated orchestrator on localhost (such as
    // `launch-stack.ps1 -Bench` in Docker), advertise `host.docker.internal` unless
    // the user explicitly overrides `--advertise-host`.
    let effective_advertise: Option<String> = args.advertise_host.clone().or_else(|| {
        (reused_orch
            && internal_token.is_some()
            && (orch_url.contains("127.0.0.1") || orch_url.contains("localhost")))
        .then(|| "host.docker.internal".to_string())
    });

    let prepared = start_bench_workers(
        &client,
        &exe,
        &workdir,
        tmp.path(),
        &orch_url,
        admin_token.as_deref(),
        internal_token.as_deref(),
        effective_advertise.as_deref(),
        &corpus_name,
        &args,
        &mut children,
    )
    .await?;

    println!(
        "[3/4] Running '{corpus_name}' ({} utterances x {} reps) ...",
        entries.len(),
        args.reps
    );
    let (exp_id, results) = run_experiment_and_fetch_results(
        &client,
        &orch_url,
        admin_token.as_deref(),
        &corpus_name,
        &entries,
        &prepared.title,
        &prepared.description,
        args.reps,
        &prepared.variants_json,
    )
    .await?;
    let winner_line = compute_winner_line(&results);
    print_summary(&results, &winner_line);

    if let Some(report_path) = &args.report {
        crate::bench_ab_report::write_html_report(
            report_path,
            &prepared.title,
            &winner_line,
            &results,
        )?;
        println!("HTML Report: {}", report_path.display());
    }
    if url_reachable(&client, "http://127.0.0.1:5173").await {
        println!("Admin UI   : http://127.0.0.1:5173/benchmarks/{exp_id}");
    } else if url_reachable(&client, "http://127.0.0.1:3000").await {
        println!("Admin UI   : http://localhost:3000/benchmarks/{exp_id}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        bench: BenchAbArgs,
    }

    #[test]
    fn bench_ab_args_allows_single_model_without_b() {
        let parsed = TestCli::try_parse_from([
            "bench-ab",
            "--a",
            "piper:models/en_US-lessac-medium.onnx",
            "--preset",
            "plain",
        ])
        .expect("single-model args should parse");
        assert_eq!(parsed.bench.a, "piper:models/en_US-lessac-medium.onnx");
        assert!(parsed.bench.b.is_none());
    }

    #[test]
    fn bench_ab_args_parses_two_models() {
        let parsed = TestCli::try_parse_from([
            "bench-ab",
            "--a",
            "piper:models/a.onnx",
            "--b",
            "kokoro:models/kokoro",
        ])
        .expect("two-model args should parse");
        assert_eq!(parsed.bench.a, "piper:models/a.onnx");
        assert_eq!(parsed.bench.b.as_deref(), Some("kokoro:models/kokoro"));
    }

    #[test]
    fn compute_winner_line_single_model_summary() {
        let results = json!({
            "variant_results": [{
                "variant_name": "Piper (lessac)",
                "summary": {
                    "scenarios_failed": 0,
                    "avg_wer": 0.025,
                    "p50_tts_audible_ttfb_ms": 142.4,
                    "avg_tts_rtf": 0.185
                }
            }]
        });
        assert_eq!(
            compute_winner_line(&results),
            "Piper (lessac): Avg WER 2.5%, P50 TTFB 142 ms, Avg RTF 0.185"
        );
    }

    #[test]
    fn compute_winner_line_single_model_failure() {
        let results = json!({
            "variant_results": [{
                "variant_name": "Piper (lessac)",
                "summary": {
                    "scenarios_failed": 1
                }
            }]
        });
        assert_eq!(
            compute_winner_line(&results),
            "Benchmark failed — see error details above"
        );
    }
}
