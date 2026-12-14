//! TTS-only corpus runner: drives `ScenarioInput::TtsOnlyCorpus` over one
//! shared session so cold/warm start tracking stays meaningful.

use super::*;

/// Drive a [`ScenarioInput::TtsOnlyCorpus`] against a worker.
///
/// Opens a single WebSocket session, then sends one
/// `tts_only_synthesize` per take (every corpus entry, `repetitions` times)
/// and awaits the matching `tts_only_result` / `tts_only_error`.  Sharing the
/// WS across all takes keeps cold-start tracking meaningful -- the first take
/// hits the cold path, subsequent takes are warm.
pub(super) async fn run_tts_only_scenario(
    ws_url: &str,
    variant: &Variant,
    scenario: &TestScenario,
    corpus: &[TtsCorpusEntry],
    repetitions: u32,
    config: &RunnerConfig,
) -> ScenarioResult {
    let takes = expand_takes(corpus, repetitions);
    let entries = takes.as_slice();
    let mut outcomes = match drive_tts_only_session(ws_url, entries, repetitions, config).await {
        Ok(v) => v,
        Err(e) => {
            warn!(
                scenario = %scenario.name,
                variant = %variant.name,
                error = %e,
                "tts_only session setup failed"
            );
            return ScenarioResult {
                scenario_id: scenario.id.clone(),
                scenario_name: scenario.name.clone(),
                session_ids: Vec::new(),
                status: ScenarioRunStatus::Error,
                metrics: ScenarioMetrics::default(),
                latency_samples: Vec::new(),
                scoring: None,
                error_message: Some(format!("tts_only session failed: {e:#}")),
                repetitions_failed: Some(entries.len() as u32),
                tts_entries: None,
                turns: None,
                barge_in: None,
                synthetic_caller: None,
                gym: None,
                tool_wait: None,
            };
        }
    };

    if let Some(registry) = config.tts_scorers.as_ref().filter(|r| !r.is_empty()) {
        apply_multi_judge_scoring(registry, entries, &mut outcomes).await;
    } else if let Some(scorer) = config.tts_scorer.as_ref() {
        apply_tts_scoring(scorer.as_ref(), entries, &mut outcomes).await;
    }

    aggregate_tts_only_outcomes(scenario, entries, &outcomes)
}

/// The corpus spoken `repetitions` times, one whole pass after another, so a
/// machine that slows down during the run affects every utterance alike.
///
/// The first take keeps the corpus entry's id; later ones append `-take2`,
/// `-take3` and so on. The id addresses a take's WAV, score and review, so one
/// the corpus already uses gets another `x`.
pub(super) fn expand_takes(corpus: &[TtsCorpusEntry], repetitions: u32) -> Vec<TtsCorpusEntry> {
    let mut used: std::collections::HashSet<String> = corpus.iter().map(|e| e.id.clone()).collect();
    let mut takes = corpus.to_vec();
    for rep in 2..=repetitions {
        for entry in corpus {
            let mut id = format!("{}-take{rep}", entry.id);
            while !used.insert(id.clone()) {
                id.push('x');
            }
            takes.push(TtsCorpusEntry {
                id,
                ..entry.clone()
            });
        }
    }
    takes
}

/// Extract the relative path under `captures/` from an absolute or relative
/// host/container path (handling both Windows `\` and POSIX `/` separators).
/// Returns `None` if no `captures/` segment is present or if any traversal
/// segment (`..`) is detected.
pub(crate) fn extract_captures_rel_path(path_str: &str) -> Option<std::path::PathBuf> {
    if path_str.contains("..") {
        return None;
    }
    let normalized = path_str.replace('\\', "/");
    let suffix = normalized
        .rsplit_once("/captures/")
        .map(|(_, rest)| rest)
        .or_else(|| normalized.strip_prefix("captures/"))?;
    let mut rel = std::path::PathBuf::new();
    for seg in suffix.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || seg.contains(':') {
            return None;
        }
        rel.push(seg);
    }
    (!rel.as_os_str().is_empty()).then_some(rel)
}

/// Resolve a persisted TTS audio path on the local filesystem.
///
/// Checks the recorded path verbatim first, then falls back to remapping the
/// suffix after `captures/` onto the local captures directory so WAVs written
/// by a Windows host worker can be read by a Linux Docker orchestrator (and
/// vice versa) when both share the `captures/` volume.
pub(crate) fn resolve_audio_path(path_str: &str) -> Option<std::path::PathBuf> {
    if path_str.contains("..") {
        return None;
    }
    let direct = std::path::PathBuf::from(path_str);
    if direct.is_file() {
        return Some(direct);
    }
    let rel = extract_captures_rel_path(path_str)?;
    let mut roots: Vec<std::path::PathBuf> = Vec::with_capacity(4);
    if let Some(env_dir) = std::env::var_os("VP_CAPTURES_DIR") {
        roots.push(std::path::PathBuf::from(env_dir));
    }
    roots.push(std::path::PathBuf::from("captures"));
    roots.push(std::path::PathBuf::from("voice-pipes/captures"));
    roots.push(std::path::PathBuf::from("/app/captures"));

    roots
        .into_iter()
        .map(|r| r.join(&rel))
        .find(|p| p.is_file())
}

/// Run the configured scorer against every successful outcome (those
/// with a persisted `audio_ref`). Scoring failures are swallowed and
/// surfaced as `score = None` for that entry -- they do not fail the
/// benchmark since the scorer is auxiliary.
pub(super) async fn apply_tts_scoring(
    scorer: &dyn TtsScorer,
    entries: &[TtsCorpusEntry],
    outcomes: &mut [TtsOnlyEntryOutcome],
) {
    let judge_name = scorer.name().to_string();
    for (entry, outcome) in entries.iter().zip(outcomes.iter_mut()) {
        let Some(audio_ref) = outcome.audio_ref.as_ref() else {
            continue;
        };
        let path = resolve_audio_path(&audio_ref.path)
            .unwrap_or_else(|| std::path::PathBuf::from(&audio_ref.path));
        match scorer.score(&entry.text, &path).await {
            Ok(score) => {
                outcome.judge_scores.insert(
                    judge_name.clone(),
                    JudgeScore {
                        wer: score.wer,
                        cer: score.cer,
                        transcript: score.transcript.clone(),
                        diff: score.diff.clone(),
                    },
                );
                outcome.score = Some(score);
            }
            Err(e) => warn!(
                entry_id = %entry.id,
                judge = %judge_name,
                error = %e,
                "tts scoring failed"
            ),
        }
    }
}

/// Run every registered judge in `registry` against every successful outcome,
/// populating per-judge scores and setting the top-level `score` to the median
/// consensus WER/CER across judges.
pub(super) async fn apply_multi_judge_scoring(
    registry: &crate::scoring::ScorerRegistry,
    entries: &[TtsCorpusEntry],
    outcomes: &mut [TtsOnlyEntryOutcome],
) {
    let selected = registry.select(None);
    for (entry, outcome) in entries.iter().zip(outcomes.iter_mut()) {
        let Some(audio_ref) = outcome.audio_ref.as_ref() else {
            continue;
        };
        let path = resolve_audio_path(&audio_ref.path)
            .unwrap_or_else(|| std::path::PathBuf::from(&audio_ref.path));
        let mut primary_transcript: Option<String> = None;
        for (judge_name, scorer) in &selected {
            match scorer.score(&entry.text, &path).await {
                Ok(score) => {
                    if primary_transcript.is_none() {
                        primary_transcript = Some(score.transcript.clone());
                    }
                    outcome.judge_scores.insert(
                        judge_name.clone(),
                        JudgeScore {
                            wer: score.wer,
                            cer: score.cer,
                            transcript: score.transcript,
                            diff: score.diff,
                        },
                    );
                }
                Err(e) => warn!(
                    entry_id = %entry.id,
                    judge = %judge_name,
                    error = %e,
                    "tts multi-judge scoring failed"
                ),
            }
        }
        if let Some((wer, cer)) = crate::scoring::consensus_from_judges(&outcome.judge_scores) {
            outcome.score = Some(TtsScore {
                wer,
                cer,
                transcript: primary_transcript.unwrap_or_default(),
                diff: Vec::new(),
            });
        }
    }
}

/// Open one WS, speak every take in `entries` (`repetitions` equal passes over
/// the corpus), return per-take outcomes.
pub(super) async fn drive_tts_only_session(
    ws_url: &str,
    entries: &[TtsCorpusEntry],
    repetitions: u32,
    config: &RunnerConfig,
) -> anyhow::Result<Vec<TtsOnlyEntryOutcome>> {
    let ws_stream = connect_worker(ws_url).await?;

    let (mut sink, mut stream) = ws_stream.split();

    // Configure (text_in_voice_out so lightweight TTS-only workers without [stt]
    // are accepted cleanly by the classic session runner).
    let configure_msg = serde_json::json!({
        "type": "control",
        "payload": {
            "action": "configure",
            "mode": "text_in_voice_out",
            "audio_format": "pcm_i16_le",
            "sample_rate": 16000,
            "tags": ["benchmark", "tts_only"]
        }
    });
    sink.send(Message::Text(configure_msg.to_string().into()))
        .await?;

    // Wait for SessionReady.
    let mut session_id: Option<String> = None;
    let ready = timeout(Duration::from_secs(10), async {
        while let Some(msg) = stream.next().await {
            if let Ok(Message::Text(text)) = msg
                && let Ok(env) = serde_json::from_str::<JsonEnvelope>(&text)
                && env.msg_type == "control"
                && env.payload.get("action").and_then(|v| v.as_str()) == Some("session_ready")
            {
                session_id = env
                    .payload
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                return Ok(());
            }
        }
        Err(anyhow::anyhow!("WS closed before SessionReady"))
    })
    .await;
    match ready {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(e),
        Err(_) => anyhow::bail!("SessionReady timeout"),
    }

    let mut outcomes = Vec::with_capacity(entries.len());
    let total_entries = u32::try_from(entries.len()).unwrap_or(u32::MAX);
    let reps_total = repetitions.max(1);
    let entries_per_rep = (total_entries / reps_total).max(1);
    for (entry_idx, entry) in entries.iter().enumerate() {
        if config.progress.as_ref().is_some_and(|p| p.is_cancelled()) {
            anyhow::bail!("cancelled");
        }
        let req = serde_json::json!({
            "type": "control",
            "payload": {
                "action": "tts_only_synthesize",
                "id": entry.id,
                "text": entry.text,
                "language": entry.language,
            }
        });
        sink.send(Message::Text(req.to_string().into())).await?;
        let outcome = collect_tts_only_outcome(
            &mut stream,
            &entry.id,
            session_id.clone(),
            config.scenario_timeout,
        )
        .await?;
        if let Some(ref prog) = config.progress {
            let step = u32::try_from(entry_idx + 1).unwrap_or(u32::MAX);
            prog.emit(crate::progress::RunProgressEvent {
                experiment_id: String::new(),
                phase: crate::progress::RunPhase::EntryDone,
                variant_id: None,
                variant_name: None,
                variant_index: 0,
                variants_total: 0,
                scenario_id: None,
                rep: step.div_ceil(entries_per_rep),
                reps_total,
                entry_id: Some(entry.id.clone()),
                completed_steps: step,
                total_steps: total_entries,
                ttfb_ms: outcome.metrics.as_ref().and_then(|m| m.ttfb_ms),
                rtf: outcome.metrics.as_ref().and_then(|m| m.rtf.map(f64::from)),
                message: Some(format!("Synthesised {} ({step}/{total_entries})", entry.id)),
            });
        }
        outcomes.push(outcome);
    }

    Ok(outcomes)
}

/// Per-entry result from a `tts_only_synthesize` round-trip.
pub(super) struct TtsOnlyEntryOutcome {
    session_id: Option<String>,
    metrics: Option<voice_pipes::transport::TtsOnlyMetrics>,
    /// On-disk WAV pointer used by the WER round-trip scorer to read the
    /// produced audio without re-streaming bytes over the wire.
    audio_ref: Option<voice_pipes::transport::AudioRef>,
    error: Option<String>,
    /// Populated by [`apply_tts_scoring`] / [`apply_multi_judge_scoring`].
    score: Option<TtsScore>,
    judge_scores: std::collections::BTreeMap<String, JudgeScore>,
}

/// Wait for the `tts_only_result` (or `tts_only_error`) matching `expected_id`.
pub(super) async fn collect_tts_only_outcome<S>(
    stream: &mut S,
    expected_id: &str,
    session_id: Option<String>,
    scenario_timeout: Duration,
) -> anyhow::Result<TtsOnlyEntryOutcome>
where
    S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let deadline = Instant::now() + scenario_timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("tts_only_synthesize timeout for id {expected_id}");
        }
        let msg = match timeout(remaining, stream.next()).await {
            Ok(Some(Ok(m))) => m,
            Ok(Some(Err(e))) => return Err(e.into()),
            Ok(None) => anyhow::bail!("WS closed before tts_only_result for id {expected_id}"),
            Err(_) => anyhow::bail!("tts_only_synthesize timeout for id {expected_id}"),
        };
        let text = match msg {
            Message::Text(t) => t,
            Message::Close(_) => {
                anyhow::bail!("WS closed before tts_only_result for id {expected_id}");
            }
            _ => continue,
        };
        let env: JsonEnvelope = match serde_json::from_str(&text) {
            Ok(e) => e,
            Err(_) => continue,
        };
        if env.msg_type != "control" {
            continue;
        }
        let action = env
            .payload
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let payload_id = env.payload.get("id").and_then(|v| v.as_str()).unwrap_or("");
        match action {
            "tts_only_result" if payload_id == expected_id => {
                let metrics: voice_pipes::transport::TtsOnlyMetrics = serde_json::from_value(
                    env.payload
                        .get("metrics")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                )?;
                let audio_ref: voice_pipes::transport::AudioRef = serde_json::from_value(
                    env.payload
                        .get("audio_ref")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                )?;
                return Ok(TtsOnlyEntryOutcome {
                    session_id,
                    metrics: Some(metrics),
                    audio_ref: Some(audio_ref),
                    error: None,
                    score: None,
                    judge_scores: std::collections::BTreeMap::new(),
                });
            }
            "tts_only_error" if payload_id == expected_id => {
                let error = env
                    .payload
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                return Ok(TtsOnlyEntryOutcome {
                    session_id,
                    metrics: None,
                    audio_ref: None,
                    error: Some(error),
                    score: None,
                    judge_scores: std::collections::BTreeMap::new(),
                });
            }
            _ => {}
        }
    }
}

/// Audio came back, speech did not. Workers that predate the
/// `peak_amplitude` / `speech_ratio` fields report neither, and are never
/// counted as silent.
fn is_silent(m: &voice_pipes::transport::TtsOnlyMetrics) -> bool {
    match (m.speech_ratio, m.peak_amplitude) {
        (Some(ratio), _) if f64::from(ratio) < TTS_SILENT_SPEECH_RATIO => true,
        (_, Some(peak)) if peak < TTS_SILENT_PEAK => true,
        _ => false,
    }
}

/// Measure leading silence (ms before the first audible speech frame) from a
/// persisted WAV on disk using the pure-Rust acoustic verifier. Returns `None`
/// when the file does not exist or cannot be decoded.
fn measure_wav_leading_silence_ms(path: &str) -> Option<u64> {
    let p = resolve_audio_path(path)?;
    let frame = voice_pipes::audio::wav_reader::read_wav(&p).ok()?;
    let ch = usize::from(frame.channels.max(1));
    let mut mono = Vec::with_capacity(frame.samples.len() / ch);
    for chunk in frame.samples.chunks(ch) {
        let sum: f32 = chunk.iter().map(|&s| f32::from(s) / 32768.0).sum();
        mono.push(sum / (chunk.len() as f32));
    }
    let metrics = crate::audio_verify::acoustic::analyze_acoustics(&mono, frame.sample_rate);
    if metrics.active_speech_ratio <= 0.0 {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "leading_silence_ms is non-negative and bounded by clip duration"
    )]
    Some(metrics.leading_silence_ms.max(0.0).round() as u64)
}

/// Build per-entry results (including measured leading silence and audible TTFB)
/// so the UI and summary aggregator can operate on raw per-entry samples.
fn build_tts_entry_results(
    entries: &[TtsCorpusEntry],
    outcomes: &[TtsOnlyEntryOutcome],
) -> Vec<TtsEntryResult> {
    entries
        .iter()
        .zip(outcomes.iter())
        .map(|(entry, outcome)| {
            let metrics = outcome.metrics.as_ref();
            let audio_path = outcome.audio_ref.as_ref().map(|a| a.path.clone());
            let audio_available = audio_path
                .as_deref()
                .is_some_and(|p| resolve_audio_path(p).is_some());
            let ttfb_ms = metrics.and_then(|m| m.ttfb_ms);
            let leading_silence_ms = audio_path
                .as_deref()
                .and_then(measure_wav_leading_silence_ms);
            let audible_ttfb_ms = match (ttfb_ms, leading_silence_ms) {
                (Some(t), Some(lead)) => Some(t.saturating_add(lead)),
                _ => None,
            };
            TtsEntryResult {
                entry_id: entry.id.clone(),
                text: entry.text.clone(),
                bucket: entry.bucket,
                class: entry.class,
                ttfb_ms,
                leading_silence_ms,
                audible_ttfb_ms,
                synthesis_ms: metrics.and_then(|m| m.synthesis_ms),
                audio_duration_ms: metrics.and_then(|m| m.audio_duration_ms),
                sample_rate: metrics.and_then(|m| m.sample_rate),
                chars: metrics.and_then(|m| m.chars),
                rtf: metrics.and_then(|m| m.rtf.map(f64::from)),
                cold_start: metrics.is_some_and(|m| m.cold_start),
                provider: metrics.and_then(|m| m.provider.clone()),
                audio_path,
                audio_available,
                error: outcome.error.clone(),
                peak_amplitude: metrics.and_then(|m| m.peak_amplitude),
                speech_ratio: metrics.and_then(|m| m.speech_ratio.map(f64::from)),
                silent: metrics.is_some_and(is_silent),
                transcript: outcome.score.as_ref().map(|s| s.transcript.clone()),
                wer: outcome.score.as_ref().map(|s| s.wer),
                cer: outcome.score.as_ref().map(|s| s.cer),
                judge_scores: outcome.judge_scores.clone(),
                human_verdict: None,
                human_note: None,
            }
        })
        .collect()
}

/// Reduce per-entry TTS-only outcomes into a [`ScenarioResult`].
pub(super) fn aggregate_tts_only_outcomes(
    scenario: &TestScenario,
    entries: &[TtsCorpusEntry],
    outcomes: &[TtsOnlyEntryOutcome],
) -> ScenarioResult {
    let mut tts_ttfbs = Vec::new();
    let mut tts_synth_all = Vec::new();
    let mut tts_synth_cold = Vec::new();
    let mut tts_synth_warm = Vec::new();
    let mut tts_audio_durs = Vec::new();
    let mut tts_rtfs = Vec::new();
    let mut tts_chars_total = Vec::new();
    let mut tts_chars_per_sec = Vec::new();
    let mut tts_sample_rate_last = None;
    let mut tts_provider_last: Option<String> = None;
    let mut session_ids = Vec::new();
    let mut failures: u32 = 0;
    let mut silent: u32 = 0;
    let mut last_error: Option<String> = None;

    for outcome in outcomes {
        if let Some(ref sid) = outcome.session_id
            && !session_ids.contains(sid)
        {
            session_ids.push(sid.clone());
        }
        match (&outcome.metrics, &outcome.error) {
            (Some(m), _) => {
                let t = m;
                if is_silent(t) {
                    silent += 1;
                }
                if let Some(v) = t.ttfb_ms {
                    tts_ttfbs.push(v as f64);
                }
                if let Some(v) = t.synthesis_ms {
                    tts_synth_all.push(v as f64);
                    if t.cold_start {
                        tts_synth_cold.push(v as f64);
                    } else {
                        tts_synth_warm.push(v as f64);
                    }
                }
                let secs = t.audio_duration_ms.map_or(0.0, |v| v as f64 / 1000.0);
                if secs > 0.0 {
                    tts_audio_durs.push(secs);
                }
                if let Some(rtf) = t.rtf {
                    tts_rtfs.push(f64::from(rtf));
                }
                if let Some(c) = t.chars {
                    tts_chars_total.push(c);
                    if secs > 0.0 {
                        tts_chars_per_sec.push(f64::from(c) / secs);
                    }
                }
                if let Some(sr) = t.sample_rate {
                    tts_sample_rate_last = Some(sr);
                }
                if let Some(ref p) = t.provider {
                    tts_provider_last = Some(p.clone());
                }
            }
            (None, Some(e)) => {
                failures += 1;
                last_error = Some(e.clone());
            }
            (None, None) => {
                failures += 1;
                last_error = Some("missing metrics and error".to_string());
            }
        }
    }

    let avg_chars = if tts_chars_total.is_empty() {
        None
    } else {
        let sum: u64 = tts_chars_total.iter().map(|c| u64::from(*c)).sum();
        Some((sum / tts_chars_total.len() as u64) as u32)
    };

    // Build per-entry results first so scenario-level leading silence and
    // audible TTFB averages share the exact per-entry measurements.
    let entry_results = build_tts_entry_results(entries, outcomes);
    let leading_silences: Vec<f64> = entry_results
        .iter()
        .filter_map(|e| e.leading_silence_ms.map(|v| v as f64))
        .collect();
    let audible_ttfbs: Vec<f64> = entry_results
        .iter()
        .filter_map(|e| e.audible_ttfb_ms.map(|v| v as f64))
        .collect();

    let metrics = ScenarioMetrics {
        e2e_latency_ms: avg(&tts_synth_all),
        ttft_ms: None,
        ttfb_ms: avg(&tts_ttfbs),
        stt_text: None,
        response_text: None,
        audio_duration_s: avg(&tts_audio_durs),
        stt_latency_ms: None,
        llm_generation_ms: None,
        llm_tokens: None,
        tts_ttfb_ms: avg(&tts_ttfbs),
        tts_leading_silence_ms: avg(&leading_silences),
        tts_audible_ttfb_ms: avg(&audible_ttfbs),
        tts_synthesis_ms: avg(&tts_synth_all),
        tts_audio_duration_s: avg(&tts_audio_durs),
        tts_sample_rate: tts_sample_rate_last,
        tts_chars: avg_chars,
        tts_rtf: avg(&tts_rtfs),
        tts_chars_per_second: avg(&tts_chars_per_sec),
        tts_provider: tts_provider_last,
        tts_cold_start: !tts_synth_cold.is_empty(),
        tts_error: (failures > 0).then(|| {
            format!(
                "{failures}/{} entries failed: {}",
                entries.len(),
                last_error.as_deref().unwrap_or("unknown"),
            )
        }),
        tts_silent_entries: Some(silent),
    };

    let total = entries.len() as u32;
    // Silence is a failed entry: the provider returned audio, but not
    // speech. It is scored separately from transport/provider errors so
    // the two failure classes stay distinguishable in the results.
    let status = if failures == total && total > 0 {
        ScenarioRunStatus::Error
    } else if failures > 0 || silent > 0 {
        ScenarioRunStatus::Failed
    } else {
        ScenarioRunStatus::Passed
    };
    let error_message = match (failures > 0, silent > 0) {
        (true, true) => Some(format!(
            "{failures}/{total} entries failed ({}); {silent}/{total} silent (no speech energy)",
            last_error.as_deref().unwrap_or("unknown")
        )),
        (true, false) => last_error.map(|e| format!("{failures}/{total} entries failed: {e}")),
        (false, true) => Some(format!(
            "{silent}/{total} entries silent: the provider returned audio with no speech energy"
        )),
        (false, false) => None,
    };

    // Fold WER/CER from the round-trip scorer (when configured) into
    // the single ScenarioScoring slot. We average across all scored
    // entries; `expectations_met` is true iff at least one entry was
    // scored and no scoring slot is missing for a successful entry.
    let wers: Vec<f64> = outcomes
        .iter()
        .filter_map(|o| o.score.as_ref().map(|s| s.wer))
        .collect();
    let cers: Vec<f64> = outcomes
        .iter()
        .filter_map(|o| o.score.as_ref().map(|s| s.cer))
        .collect();
    let scoring = if wers.is_empty() {
        None
    } else {
        let avg_wer = avg(&wers).unwrap_or(0.0);
        Some(ScenarioScoring {
            wer: Some(avg_wer),
            cer: avg(&cers),
            quality_score: Some((1.0 - avg_wer).clamp(0.0, 1.0)),
            quality_reasoning: None,
            expectations_met: failures == 0,
            expectation_failures: Vec::new(),
        })
    };

    ScenarioResult {
        scenario_id: scenario.id.clone(),
        scenario_name: scenario.name.clone(),
        session_ids,
        status,
        metrics,
        latency_samples: tts_ttfbs.clone(),
        scoring,
        error_message,
        repetitions_failed: (failures > 0).then_some(failures),
        tts_entries: Some(entry_results),
        turns: None,
        barge_in: None,
        synthetic_caller: None,
        gym: None,
        tool_wait: None,
    }
}

/// Offline multi-judge re-scoring for an already-completed experiment.
///
/// Iterates every persisted TTS WAV in `ExperimentResults`, runs the selected
/// judges from `registry`, merges their scores into `entry.judge_scores`,
/// recomputes median consensus `wer`/`cer` plus scenario/variant rollups, and
/// persists the updated results back to `store`.
pub async fn rescore_experiment(
    store: &BenchmarkStore,
    experiment_id: &str,
    registry: &crate::scoring::ScorerRegistry,
    judge_filter: Option<&[String]>,
) -> anyhow::Result<Option<ExperimentResults>> {
    let Some(mut results) = store.load_results(experiment_id).await? else {
        return Ok(None);
    };
    let selected = registry.select(judge_filter);
    if selected.is_empty() {
        anyhow::bail!("no matching TTS scorers configured");
    }

    for vr in &mut results.variant_results {
        let mut variant_wers = Vec::new();
        for scenario in &mut vr.scenarios {
            let Some(entries) = scenario.tts_entries.as_mut() else {
                continue;
            };
            let mut scenario_wers = Vec::new();
            let mut scenario_cers = Vec::new();
            for entry in entries.iter_mut() {
                let Some(ref audio_path) = entry.audio_path else {
                    continue;
                };
                let Some(path) = resolve_audio_path(audio_path) else {
                    continue;
                };
                for (judge_name, scorer) in &selected {
                    match scorer.score(&entry.text, &path).await {
                        Ok(score) => {
                            if entry.transcript.is_none() {
                                entry.transcript = Some(score.transcript.clone());
                            }
                            entry.judge_scores.insert(
                                judge_name.clone(),
                                JudgeScore {
                                    wer: score.wer,
                                    cer: score.cer,
                                    transcript: score.transcript,
                                    diff: score.diff,
                                },
                            );
                        }
                        Err(e) => warn!(
                            entry_id = %entry.entry_id,
                            judge = %judge_name,
                            error = %e,
                            "offline rescore failed"
                        ),
                    }
                }
                if let Some((wer, cer)) = crate::scoring::consensus_from_judges(&entry.judge_scores)
                {
                    entry.wer = Some(wer);
                    entry.cer = Some(cer);
                    scenario_wers.push(wer);
                    scenario_cers.push(cer);
                    variant_wers.push(wer);
                }
            }
            if !scenario_wers.is_empty() {
                let avg_wer = avg(&scenario_wers).unwrap_or(0.0);
                scenario.scoring = Some(ScenarioScoring {
                    wer: Some(avg_wer),
                    cer: avg(&scenario_cers),
                    quality_score: Some((1.0 - avg_wer).clamp(0.0, 1.0)),
                    quality_reasoning: None,
                    expectations_met: scenario.repetitions_failed.unwrap_or(0) == 0,
                    expectation_failures: Vec::new(),
                });
            }
        }
        if !variant_wers.is_empty() {
            vr.summary.avg_wer = avg(&variant_wers);
        }
        recompute_human_adjusted_wer(vr);
    }

    store.save_results(&results).await?;
    Ok(Some(results))
}

/// Recompute `avg_human_adjusted_wer` and `human_reviewed_count` on `vr.summary`
/// from its `tts_entries` (`Pass` -> `0.0`, `Fail` -> `1.0`, unreviewed -> automated `wer`).
pub(crate) fn recompute_human_adjusted_wer(vr: &mut VariantResults) {
    let mut adjusted = Vec::new();
    let mut reviewed: u32 = 0;
    for sc in &vr.scenarios {
        let Some(entries) = sc.tts_entries.as_deref() else {
            continue;
        };
        for e in entries {
            match e.human_verdict {
                Some(HumanVerdict::Pass) => {
                    reviewed = reviewed.saturating_add(1);
                    adjusted.push(0.0);
                }
                Some(HumanVerdict::Fail) => {
                    reviewed = reviewed.saturating_add(1);
                    adjusted.push(1.0);
                }
                None => {
                    if let Some(w) = e.wer {
                        adjusted.push(w);
                    }
                }
            }
        }
    }
    if reviewed == 0 {
        vr.summary.avg_human_adjusted_wer = None;
        vr.summary.human_reviewed_count = None;
    } else {
        vr.summary.avg_human_adjusted_wer = avg(&adjusted);
        vr.summary.human_reviewed_count = Some(reviewed);
    }
}

#[cfg(test)]
#[path = "tests/tts_only.rs"]
mod tests;
