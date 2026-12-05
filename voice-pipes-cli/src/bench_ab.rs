//! Native `voice-pipes bench-ab` subcommand: one-command A/B TTS benchmarking.
//!
//! Spawns (or reuses) the orchestrator with configured ASR judges, spins up
//! ephemeral Variant A and Variant B workers (and `pocket-tts` sidecars when
//! `pocket:...` is given), runs the corpus, prints a head-to-head comparison
//! table, and optionally opens/keeps the Admin Console alive.

use std::fmt::Write as _;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Args;
use serde::Deserialize;
use serde_json::{Value, json};
use tempfile::TempDir;

#[derive(Args, Debug)]
pub(crate) struct BenchAbArgs {
    /// Variant A spec: pocket:<lang|yaml|url>, piper:<onnx>, kokoro:<dir>, openai:<url>, or <path.toml>
    #[arg(long)]
    pub(crate) a: String,

    /// Variant B spec: pocket:<lang|yaml|url>, piper:<onnx>, kokoro:<dir>, openai:<url>, or <path.toml>
    #[arg(long)]
    pub(crate) b: String,

    /// Display name for Variant A
    #[arg(long, default_value = "")]
    pub(crate) name_a: String,

    /// Display name for Variant B
    #[arg(long, default_value = "")]
    pub(crate) name_b: String,

    /// Voice name for Variant A
    #[arg(long, default_value = "alba")]
    pub(crate) voice_a: String,

    /// Voice name for Variant B
    #[arg(long, default_value = "alba")]
    pub(crate) voice_b: String,

    /// Path to a corpus TOML file (defaults to built-in 8-utterance suite)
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

    /// Keep running with the Admin Console (:8000 / :5173) until Ctrl+C
    #[arg(long)]
    pub(crate) ui: bool,
}

struct ChildGuard(Vec<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        for child in &mut self.0 {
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

fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").context("bind ephemeral port")?;
    Ok(listener.local_addr()?.port())
}

fn http_client() -> Result<reqwest::Client> {
    voice_pipes_net::http_client(&voice_pipes_net::HttpOptions::request(
        Duration::from_secs(30),
    ))
    .context("build HTTP client")
}

async fn url_reachable(client: &reqwest::Client, url: &str) -> bool {
    matches!(
        client.get(url).timeout(Duration::from_secs(2)).send().await,
        Ok(resp) if resp.status().as_u16() < 500
    )
}

async fn wait_for_url(client: &reqwest::Client, url: &str, label: &str, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if url_reachable(client, url).await {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    bail!("timed out waiting for {label} at {url}");
}

fn default_entries() -> Vec<Value> {
    vec![
        json!({"id": "plain-01", "bucket": "short", "class": "plain", "text": "Hello there, how can I help you today?"}),
        json!({"id": "plain-02", "bucket": "medium", "class": "plain", "text": "I checked the weather forecast for the weekend, and it looks mild with light winds."}),
        json!({"id": "num-order-01", "bucket": "short", "class": "numerics", "text": "Your order number is 4 8 2 1 9 7."}),
        json!({"id": "num-price-01", "bucket": "short", "class": "numerics", "text": "Your total comes to $149.95, including tax."}),
        json!({"id": "num-date-01", "bucket": "short", "class": "numerics", "text": "Your appointment is confirmed for March 14, 2026 at 3:30 PM."}),
        json!({"id": "num-phone-01", "bucket": "short", "class": "numerics", "text": "Please call us back at 415-890-2314."}),
        json!({"id": "mixed-code-01", "bucket": "medium", "class": "mixed", "text": "Flight LH 402 departs at gate B12; your confirmation code is XK9-4M2."}),
        json!({"id": "punct-01", "bucket": "short", "class": "punctuation", "text": "Wait — did you say fifteen, or fifty?"}),
    ]
}

fn load_corpus(path: Option<&Path>) -> Result<(String, Vec<Value>)> {
    let Some(path) = path else {
        return Ok(("Quick A/B Corpus (8 utterances)".into(), default_entries()));
    };
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read corpus {}", path.display()))?;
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

fn build_pipeline_toml(name: &str, ws_port: u16, tts_block: &str) -> String {
    format!(
        "[pipeline]\nname = \"{name}\"\n\n[pipeline.audit]\nenabled = true\ncaptures_dir = \"captures\"\n\n[transport]\nenabled = true\nport = {ws_port}\n\n[vad]\nmode = \"silero\"\nmodel = \"models/silero_vad.onnx\"\n\n[stt]\nprovider = \"parakeet-tdt\"\nmodel_dir = \"models/parakeet-tdt\"\n\n[turn_detection]\nmode = \"layered\"\nsilence_timeout_ms = 1000\n\n{tts_block}\n\n[[text_processor]]\ntype = \"echo\"\n"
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

fn derive_pocket_voice(yaml_path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(yaml_path).ok()?;
    for line in text.lines() {
        if let Some(pos) = line.find("hf://") {
            let rest = line.get(pos..)?;
            let token = rest.split_whitespace().next()?;
            if let Some(slash) = token.rfind('/') {
                let prefix = token.get(..=slash)?;
                return Some(format!("{prefix}embeddings/alba.safetensors"));
            }
        }
    }
    None
}

async fn start_pocket_sidecar(
    value: &str,
    label: &str,
    voice: &str,
    client: &reqwest::Client,
    children: &mut ChildGuard,
) -> Result<String> {
    if value.starts_with("http://") || value.starts_with("https://") {
        return Ok(value.trim_end_matches('/').to_string());
    }
    let port = free_port()?;
    let endpoint = format!("http://127.0.0.1:{port}");
    let mut cmd = Command::new("uvx");
    cmd.args(["pocket-tts", "serve", "--host", "127.0.0.1", "--port", &port.to_string()]);
    let is_yaml = Path::new(value)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml"));
    if is_yaml {
        let yaml = Path::new(value).canonicalize().with_context(|| format!("find {value}"))?;
        let def_voice = derive_pocket_voice(&yaml).unwrap_or_else(|| voice.to_string());
        cmd.arg("--config").arg(&yaml).arg("--default-voice").arg(def_voice);
    } else {
        cmd.args(["--language", value, "--default-voice", voice]);
    }
    cmd.env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .env("HF_HUB_DISABLE_XET", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    println!("  Starting pocket-tts sidecar ({value}) on {endpoint} ...");
    children.0.push(cmd.spawn().context("spawn `uvx pocket-tts serve`")?);
    wait_for_url(client, &format!("{endpoint}/health"), label, Duration::from_secs(180)).await?;
    Ok(endpoint)
}

async fn prepare_variant(
    spec: &str,
    label: &str,
    custom_name: &str,
    voice: &str,
    tmp_dir: &Path,
    orch_url: &str,
    client: &reqwest::Client,
    children: &mut ChildGuard,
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
        "toml" => {
            let p = Path::new(value);
            let raw = std::fs::read_to_string(p)
                .with_context(|| format!("read pipeline TOML {}", p.display()))?;
            let name = if custom_name.is_empty() {
                p.file_stem()
                    .map_or_else(|| format!("Variant {label}"), |s| s.to_string_lossy().into_owned())
            } else {
                custom_name.to_string()
            };
            (name, rewrite_transport_port(&raw, ws_port))
        }
        "pocket" => {
            let endpoint = start_pocket_sidecar(value, label, voice, client, children).await?;
            let tts = format!(
                "[tts]\nprovider = \"pocket-http\"\nendpoint = \"{endpoint}\"\nvoice = \"{voice}\"\n\n[tts.options]\nmax_concurrent = 1"
            );
            let name = if custom_name.is_empty() {
                format!("Pocket ({value})")
            } else {
                custom_name.to_string()
            };
            (name, build_pipeline_toml(&format!("bench-{label}"), ws_port, &tts))
        }
        "piper" => {
            let posix = value.replace('\\', "/");
            let tts = format!("[tts]\nprovider = \"piper\"\nmodel_path = \"{posix}\"");
            let name = if custom_name.is_empty() {
                format!("Piper ({value})")
            } else {
                custom_name.to_string()
            };
            (name, build_pipeline_toml(&format!("bench-{label}"), ws_port, &tts))
        }
        "kokoro" => {
            let posix = value.replace('\\', "/");
            let tts = format!("[tts]\nprovider = \"kokoro\"\nmodel_dir = \"{posix}\"\nvoice = \"{voice}\"");
            let name = if custom_name.is_empty() {
                format!("Kokoro ({voice})")
            } else {
                custom_name.to_string()
            };
            (name, build_pipeline_toml(&format!("bench-{label}"), ws_port, &tts))
        }
        "openai" | "http" => {
            let tts = format!("[tts]\nprovider = \"openai\"\nendpoint = \"{value}\"\nvoice = \"{voice}\"");
            let name = if custom_name.is_empty() {
                format!("OpenAI-Compat ({value})")
            } else {
                custom_name.to_string()
            };
            (name, build_pipeline_toml(&format!("bench-{label}"), ws_port, &tts))
        }
        _ => bail!("unsupported spec {spec:?}; expected pocket:, piper:, kokoro:, openai:, or <path.toml>"),
    };

    std::fs::write(&pipeline_toml, pipeline_body)?;
    std::fs::write(
        &worker_toml,
        format!(
            "id = \"{worker_id}\"\nmax_concurrent = 2\ndebug_port = {dbg_port}\ndebug_bind = \"127.0.0.1\"\ntags = [\"bench\", \"{tag}\"]\n\n[orchestrator]\nendpoint = \"{orch_url}\"\nheartbeat_interval_s = 5\nregister_timeout_s = 10\n"
        ),
    )?;

    Ok(PreparedVariant {
        display_name,
        pipeline_toml,
        worker_toml,
        tag,
    })
}

fn spawn_vp(exe: &Path, workdir: &Path, args: &[&str]) -> Result<Child> {
    Command::new(exe)
        .args(args)
        .current_dir(workdir)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("spawn {} {}", exe.display(), args.join(" ")))
}

async fn ensure_orchestrator(
    client: &reqwest::Client,
    exe: &Path,
    workdir: &Path,
    orch_url: &str,
    judges: &str,
    children: &mut ChildGuard,
) -> Result<()> {
    if url_reachable(client, &format!("{orch_url}/api/v1/workers")).await {
        println!("[1/4] Reusing running orchestrator at {orch_url}");
        return Ok(());
    }
    let mut cmd = Command::new(exe);
    cmd.arg("orchestrate");
    if !judges.eq_ignore_ascii_case("none") {
        for j in judges.split(',').map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()) {
            if let Some(cfg) = judge_config_path(workdir, &j) {
                cmd.arg("--tts-scorer-config").arg(cfg);
            } else {
                eprintln!("  [warn] Unknown or missing judge config for '{j}', skipping.");
            }
        }
    }
    cmd.current_dir(workdir)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    println!("[1/4] Starting orchestrator at {orch_url} ...");
    children.0.push(cmd.spawn().context("spawn orchestrator")?);
    wait_for_url(client, &format!("{orch_url}/api/v1/workers"), "orchestrator", Duration::from_secs(60)).await
}

async fn wait_for_workers(
    client: &reqwest::Client,
    orch_url: &str,
    tag_a: &str,
    tag_b: &str,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        if let Ok(resp) = client.get(format!("{orch_url}/api/v1/workers")).send().await
            && let Ok(body) = resp.json::<Value>().await
            && let Some(arr) = body.get("data").and_then(Value::as_array)
        {
            let mut has_a = false;
            let mut has_b = false;
            for w in arr {
                if w.get("status").and_then(Value::as_str) != Some("active") {
                    continue;
                }
                if let Some(tags) = w.get("tags").and_then(Value::as_array) {
                    for t in tags.iter().filter_map(Value::as_str) {
                        if t == tag_a { has_a = true; }
                        if t == tag_b { has_b = true; }
                    }
                }
            }
            if has_a && has_b {
                return Ok(());
            }
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
    }
    bail!("timed out waiting for Variant A and Variant B workers to register");
}

fn print_summary(results: &Value, exp_id: &str, orch_url: &str) {
    println!("\n[4/4] Results:");
    println!("{:<34} {:>8} {:>8} {:>7} {:>9} {:>6}", "Variant", "TTFB ms", "Audible", "RTF", "Avg WER", "Fail%");
    println!("{}", "-".repeat(78));
    if let Some(variants) = results.get("variant_results").and_then(Value::as_array) {
        for vr in variants {
            let name = vr.get("variant_name").and_then(Value::as_str).unwrap_or("—");
            let s = vr.get("summary").unwrap_or(&Value::Null);
            let ttfb = s.get("p50_tts_ttfb_ms").and_then(Value::as_f64).map_or("—".into(), |v| format!("{v:.0}"));
            let aud = s.get("p50_tts_audible_ttfb_ms").and_then(Value::as_f64).map_or("—".into(), |v| format!("{v:.0}"));
            let rtf = s.get("avg_tts_rtf").and_then(Value::as_f64).map_or("—".into(), |v| format!("{v:.3}"));
            let wer = s.get("avg_wer").and_then(Value::as_f64).map_or("—".into(), |v| format!("{:.1}%", v * 100.0));
            let fail = format!("{:.0}%", s.get("tts_failure_rate").and_then(Value::as_f64).unwrap_or(0.0) * 100.0);
            println!("{name:<34} {ttfb:>8} {aud:>8} {rtf:>7} {wer:>9} {fail:>6}");
        }
    }
    println!("\nAdmin UI: http://127.0.0.1:5173/benchmarks/{exp_id}");
    println!("JSON API: {orch_url}/api/v1/benchmark/experiments/{exp_id}/results");
}

pub(crate) async fn run_bench_ab(args: BenchAbArgs) -> Result<()> {
    let client = http_client()?;
    let exe = std::env::current_exe().context("resolve current voice-pipes executable")?;
    let workdir = find_vp_workdir();
    let orch_url = args.orchestrator_url.trim_end_matches('/').to_string();
    let (corpus_name, entries) = load_corpus(args.corpus.as_deref())?;

    let tmp = TempDir::new().context("create temp dir for bench-ab configs")?;
    let mut children = ChildGuard(Vec::new());

    ensure_orchestrator(&client, &exe, &workdir, &orch_url, &args.judges, &mut children).await?;

    println!("[2/4] Preparing & starting Variant A and Variant B workers ...");
    let va = prepare_variant(&args.a, "A", &args.name_a, &args.voice_a, tmp.path(), &orch_url, &client, &mut children).await?;
    let vb = prepare_variant(&args.b, "B", &args.name_b, &args.voice_b, tmp.path(), &orch_url, &client, &mut children).await?;

    let va_cfg = va.pipeline_toml.to_string_lossy().into_owned();
    let va_wcfg = va.worker_toml.to_string_lossy().into_owned();
    let vb_cfg = vb.pipeline_toml.to_string_lossy().into_owned();
    let vb_wcfg = vb.worker_toml.to_string_lossy().into_owned();
    children.0.push(spawn_vp(&exe, &workdir, &["--config", &va_cfg, "serve", "--worker-config", &va_wcfg])?);
    children.0.push(spawn_vp(&exe, &workdir, &["--config", &vb_cfg, "serve", "--worker-config", &vb_wcfg])?);
    wait_for_workers(&client, &orch_url, &va.tag, &vb.tag).await?;

    println!("[3/4] Running '{corpus_name}' ({} utterances x {} reps) ...", entries.len(), args.reps);
    let suite_resp: Value = client
        .post(format!("{orch_url}/api/v1/benchmark/suites"))
        .json(&json!({
            "name": corpus_name,
            "description": "Created by `voice-pipes bench-ab`",
            "scenarios": [{"id": "tts-corpus", "name": corpus_name, "input": {"type": "tts_only_corpus", "entries": entries}}]
        }))
        .send().await?.error_for_status()?.json().await?;
    let suite_id = suite_resp.pointer("/data/id").and_then(Value::as_str).context("missing suite id")?.to_string();

    let exp_resp: Value = client
        .post(format!("{orch_url}/api/v1/benchmark/experiments"))
        .json(&json!({
            "name": format!("{} vs {}", va.display_name, vb.display_name),
            "description": format!("Quick A/B: {} vs {}", args.a, args.b),
            "test_suite_id": suite_id,
            "repetitions": args.reps,
            "variants": [
                {"id": "variant-a", "name": va.display_name, "config_path": va_cfg, "tags": [va.tag]},
                {"id": "variant-b", "name": vb.display_name, "config_path": vb_cfg, "tags": [vb.tag]},
            ]
        }))
        .send().await?.error_for_status()?.json().await?;
    let exp_id = exp_resp.pointer("/data/id").and_then(Value::as_str).context("missing experiment id")?.to_string();

    client.post(format!("{orch_url}/api/v1/benchmark/experiments/{exp_id}/run")).json(&json!({})).send().await?.error_for_status()?;

    loop {
        let st_resp: Value = client.get(format!("{orch_url}/api/v1/benchmark/experiments/{exp_id}")).send().await?.json().await?;
        match st_resp.pointer("/data/status").and_then(Value::as_str) {
            Some("complete" | "failed") => break,
            _ => tokio::time::sleep(Duration::from_secs(2)).await,
        }
    }

    let res_resp: Value = client.get(format!("{orch_url}/api/v1/benchmark/experiments/{exp_id}/results")).send().await?.json().await?;
    let results = res_resp.get("data").context("missing results data")?;
    print_summary(results, &exp_id, &orch_url);

    if args.ui {
        println!("\nPress Ctrl+C to stop the orchestrator & workers ...");
        let _ = tokio::signal::ctrl_c().await;
    }
    Ok(())
}
