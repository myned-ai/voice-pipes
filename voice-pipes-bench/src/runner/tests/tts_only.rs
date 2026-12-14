use super::*;

/// First entry is cold; subsequent entries are warm. The aggregator
/// must surface both means separately and treat the cold entry as the
/// scenario-level cold flag.
#[test]
fn tts_only_aggregator_splits_cold_and_warm() {
    use voice_pipes::transport::{AudioRef, TtsOnlyMetrics};
    let scenario = TestScenario {
        id: "tts-corpus".into(),
        name: "tts-corpus".into(),
        input: ScenarioInput::TtsOnlyCorpus { entries: vec![] },
        expected: None,
    };
    let entries = vec![
        TtsCorpusEntry {
            id: "e1".into(),
            text: "hello".into(),
            language: None,
            bucket: TtsLengthBucket::Short,
            class: TtsContentClass::Plain,
        },
        TtsCorpusEntry {
            id: "e2".into(),
            text: "world".into(),
            language: None,
            bucket: TtsLengthBucket::Short,
            class: TtsContentClass::Plain,
        },
        TtsCorpusEntry {
            id: "e3".into(),
            text: "again".into(),
            language: None,
            bucket: TtsLengthBucket::Short,
            class: TtsContentClass::Plain,
        },
    ];
    let make = |id: &str, synth_ms: u64, cold: bool| TtsOnlyEntryOutcome {
        session_id: Some("s".into()),
        metrics: Some(TtsOnlyMetrics {
            ttfb_ms: Some(synth_ms / 2),
            synthesis_ms: Some(synth_ms),
            audio_duration_ms: Some(1000),
            sample_rate: Some(22_050),
            chars: Some(5),
            rtf: Some(synth_ms as f32 / 1000.0),
            provider: Some("piper".into()),
            cold_start: cold,
            error: None,
            voice: None,
            peak_amplitude: Some(3300),
            speech_ratio: Some(0.4),
        }),
        audio_ref: Some(AudioRef {
            path: format!("{id}.wav"),
            format: "wav".into(),
            sample_rate: 22_050,
            channels: 1,
            duration_ms: 1000,
        }),
        error: None,
        score: None,
        judge_scores: std::collections::BTreeMap::new(),
    };
    let outcomes = vec![
        make("e1", 800, true),
        make("e2", 100, false),
        make("e3", 200, false),
    ];
    let result = aggregate_tts_only_outcomes(&scenario, &entries, &outcomes);
    assert_eq!(result.status, ScenarioRunStatus::Passed);
    assert_eq!(result.repetitions_failed, None);
    assert!(result.metrics.tts_cold_start, "cold flag must propagate");
    assert_eq!(result.metrics.tts_provider.as_deref(), Some("piper"));
    // Mean synthesis = (800 + 100 + 200) / 3 ~= 366.67
    assert!((result.metrics.tts_synthesis_ms.unwrap() - 366.667).abs() < 0.1);
    // Mean TTFB = (400 + 50 + 100) / 3 ~= 183.33
    assert!((result.metrics.tts_ttfb_ms.unwrap() - 183.333).abs() < 0.1);
    assert_eq!(result.session_ids, vec!["s".to_string()]);
}

/// The Croatian Pocket-TTS failure: the worker reports a successful
/// synthesis whose audio is near-silent noise. Timing metrics cannot see
/// it; the speech stats must flag the entry, count it, and fail the
/// scenario — without confusing it with a provider error.
#[test]
fn silent_audio_counts_as_a_failed_entry() {
    use voice_pipes::transport::{AudioRef, TtsOnlyMetrics};
    let scenario = TestScenario {
        id: "hr".into(),
        name: "hr".into(),
        input: ScenarioInput::TtsOnlyCorpus { entries: vec![] },
        expected: None,
    };
    let entry = |id: &str| TtsCorpusEntry {
        id: id.into(),
        text: "Moj najdraži izum je sustav izmjenične struje.".into(),
        language: Some("hr".into()),
        bucket: TtsLengthBucket::Short,
        class: TtsContentClass::Plain,
    };
    let entries = vec![entry("a"), entry("b"), entry("c")];
    let make = |peak: u16, ratio: f32| TtsOnlyEntryOutcome {
        session_id: Some("s".into()),
        metrics: Some(TtsOnlyMetrics {
            ttfb_ms: Some(900),
            synthesis_ms: Some(6000),
            audio_duration_ms: Some(7240),
            sample_rate: Some(24_000),
            chars: Some(46),
            rtf: Some(0.83),
            provider: Some("pocket-http".into()),
            cold_start: false,
            error: None,
            voice: None,
            peak_amplitude: Some(peak),
            speech_ratio: Some(ratio),
        }),
        audio_ref: Some(AudioRef {
            path: "x.wav".into(),
            format: "wav".into(),
            sample_rate: 24_000,
            channels: 1,
            duration_ms: 7240,
        }),
        error: None,
        score: None,
        judge_scores: std::collections::BTreeMap::new(),
    };
    // Measured values: silent run (peak 282, ratio 0), good runs (peak
    // > 3000, ratio ≈ 0.4), and an old worker without the fields.
    let mut legacy = make(0, 0.0);
    legacy.metrics.as_mut().unwrap().peak_amplitude = None;
    legacy.metrics.as_mut().unwrap().speech_ratio = None;
    let outcomes = vec![make(282, 0.0), make(3300, 0.41), legacy];

    let result = aggregate_tts_only_outcomes(&scenario, &entries, &outcomes);
    assert_eq!(result.status, ScenarioRunStatus::Failed);
    assert_eq!(result.metrics.tts_silent_entries, Some(1));
    assert!(
        result
            .error_message
            .as_deref()
            .unwrap()
            .contains("1/3 entries silent"),
        "{:?}",
        result.error_message
    );
    // Not a provider error: `tts_error` stays clear.
    assert!(result.metrics.tts_error.is_none());
    let e = result.tts_entries.as_ref().unwrap();
    assert!(e[0].silent);
    assert_eq!(e[0].peak_amplitude, Some(282));
    assert!(!e[1].silent);
    assert!((e[1].speech_ratio.unwrap() - 0.41).abs() < 1e-6);
    assert!(!e[2].silent, "legacy workers are never flagged");
}

/// All entries fail -> scenario is Error and `tts_error` is populated.
#[test]
fn tts_only_aggregator_marks_all_failed_as_error() {
    let scenario = TestScenario {
        id: "tts-corpus".into(),
        name: "tts-corpus".into(),
        input: ScenarioInput::TtsOnlyCorpus { entries: vec![] },
        expected: None,
    };
    let entries = vec![TtsCorpusEntry {
        id: "e1".into(),
        text: "hello".into(),
        language: None,
        bucket: TtsLengthBucket::Short,
        class: TtsContentClass::Plain,
    }];
    let outcomes = vec![TtsOnlyEntryOutcome {
        session_id: Some("s".into()),
        metrics: None,
        audio_ref: None,
        error: Some("boom".into()),
        score: None,
        judge_scores: std::collections::BTreeMap::new(),
    }];
    let result = aggregate_tts_only_outcomes(&scenario, &entries, &outcomes);
    assert_eq!(result.status, ScenarioRunStatus::Error);
    assert_eq!(result.repetitions_failed, Some(1));
    assert!(
        result
            .metrics
            .tts_error
            .as_deref()
            .unwrap()
            .contains("boom")
    );
    assert!(result.metrics.tts_synthesis_ms.is_none());
}

/// When per-entry `score` is populated, the aggregator must surface
/// mean WER/CER and a `quality_score = 1 - wer` in the scoring slot.
#[test]
fn tts_only_aggregator_folds_round_trip_scores() {
    use crate::scoring::TtsScore;
    use voice_pipes::transport::{AudioRef, TtsOnlyMetrics};
    let scenario = TestScenario {
        id: "tts-corpus".into(),
        name: "tts-corpus".into(),
        input: ScenarioInput::TtsOnlyCorpus { entries: vec![] },
        expected: None,
    };
    let entries = vec![
        TtsCorpusEntry {
            id: "e1".into(),
            text: "hello world".into(),
            language: None,
            bucket: TtsLengthBucket::Short,
            class: TtsContentClass::Plain,
        },
        TtsCorpusEntry {
            id: "e2".into(),
            text: "again please".into(),
            language: None,
            bucket: TtsLengthBucket::Short,
            class: TtsContentClass::Plain,
        },
    ];
    let mk = |id: &str, wer: f64| TtsOnlyEntryOutcome {
        session_id: Some("s".into()),
        metrics: Some(TtsOnlyMetrics {
            ttfb_ms: Some(50),
            synthesis_ms: Some(100),
            audio_duration_ms: Some(1000),
            sample_rate: Some(22_050),
            chars: Some(11),
            rtf: Some(0.1),
            provider: Some("piper".into()),
            cold_start: false,
            error: None,
            voice: None,
            peak_amplitude: Some(3300),
            speech_ratio: Some(0.4),
        }),
        audio_ref: Some(AudioRef {
            path: format!("{id}.wav"),
            format: "wav".into(),
            sample_rate: 22_050,
            channels: 1,
            duration_ms: 1000,
        }),
        error: None,
        score: Some(TtsScore {
            wer,
            cer: wer / 2.0,
            transcript: "stub".into(),
            diff: Vec::new(),
        }),
        judge_scores: std::collections::BTreeMap::new(),
    };
    let outcomes = vec![mk("e1", 0.2), mk("e2", 0.4)];
    let result = aggregate_tts_only_outcomes(&scenario, &entries, &outcomes);
    let scoring = result.scoring.expect("scoring populated");
    // Mean WER = 0.3 -> quality_score = 0.7.
    assert!((scoring.wer.unwrap() - 0.3).abs() < 1e-9);
    assert!((scoring.quality_score.unwrap() - 0.7).abs() < 1e-9);
    assert!((scoring.cer.unwrap() - 0.15).abs() < 1e-9);
    assert!(scoring.expectations_met);
}

// ── Worker resolution (regression coverage) ─────────────

use voice_pipes::api::types::{ComponentSnapshot, WorkerCapacity};

fn mk_worker(
    id: &str,
    address: &str,
    status: WorkerStatus,
    active: u32,
    max: u32,
    tags: &[&str],
    transport: Option<&str>,
) -> WorkerRecord {
    WorkerRecord {
        id: id.to_string(),
        address: address.to_string(),
        registered_at: Utc::now(),
        last_heartbeat: Utc::now(),
        status,
        capacity: WorkerCapacity {
            max_concurrent: max,
            active_sessions: active,
        },
        pipeline_config_hash: String::new(),
        pipeline_name: None,
        version: "test".into(),
        sessions_processed: 0,
        errors_total: 0,
        tags: tags.iter().map(|s| (*s).to_string()).collect(),
        transport_address: transport.map(std::string::ToString::to_string),
        public_transport_address: None,
        pipeline_config: None,
        available_configs: Vec::new(),
        components: Vec::<ComponentSnapshot>::new(),
        aggregate_health: None,
    }
}

fn fleet(workers: Vec<WorkerRecord>) -> Arc<DashMap<String, WorkerRecord>> {
    let map: DashMap<String, WorkerRecord> = DashMap::new();
    for w in workers {
        map.insert(w.id.clone(), w);
    }
    Arc::new(map)
}

#[test]
fn worker_ws_url_swaps_zero_bind_for_loopback() {
    let w = mk_worker("w", "0.0.0.0:8080", WorkerStatus::Active, 0, 1, &[], None);
    assert_eq!(worker_ws_url(&w), "ws://127.0.0.1:8080/ws");
}

#[test]
fn worker_ws_url_wildcard_transport_uses_advertised_host() {
    // Containerized fleet: debug API advertised as a compose service name,
    // transport registered with its wildcard bind. The runner must dial the
    // service name, not loopback (which is the orchestrator's own container).
    let w = mk_worker(
        "w",
        "worker-s2s-openai:8085",
        WorkerStatus::Active,
        0,
        1,
        &[],
        Some("0.0.0.0:8800"),
    );
    assert_eq!(worker_ws_url(&w), "ws://worker-s2s-openai:8800/ws");
}

#[test]
fn worker_ws_url_prefers_transport_address() {
    let w = mk_worker(
        "w",
        "0.0.0.0:8080",
        WorkerStatus::Active,
        0,
        1,
        &[],
        Some("10.0.0.5:9000"),
    );
    assert_eq!(worker_ws_url(&w), "ws://10.0.0.5:9000/ws");
}

#[test]
fn worker_ws_url_uses_address_when_no_transport() {
    let w = mk_worker(
        "w",
        "192.168.1.10:7000",
        WorkerStatus::Active,
        0,
        1,
        &[],
        None,
    );
    assert_eq!(worker_ws_url(&w), "ws://192.168.1.10:7000/ws");
}

#[test]
fn resolve_worker_ws_filters_by_tags() {
    let workers = fleet(vec![
        mk_worker(
            "w1",
            "127.0.0.1:1",
            WorkerStatus::Active,
            0,
            1,
            &["a"],
            None,
        ),
        mk_worker(
            "w2",
            "127.0.0.1:2",
            WorkerStatus::Active,
            0,
            1,
            &["a", "b"],
            None,
        ),
    ]);
    let got = resolve_worker_ws(&workers, &["b".into()]);
    assert_eq!(got, Some("ws://127.0.0.1:2/ws".into()));
}

#[test]
fn resolve_worker_ws_skips_dead_workers() {
    let workers = fleet(vec![mk_worker(
        "w",
        "127.0.0.1:1",
        WorkerStatus::Dead,
        0,
        1,
        &[],
        None,
    )]);
    assert!(resolve_worker_ws(&workers, &[]).is_none());
}

#[test]
fn resolve_worker_ws_skips_draining_workers() {
    let workers = fleet(vec![mk_worker(
        "w",
        "127.0.0.1:1",
        WorkerStatus::Draining,
        0,
        1,
        &[],
        None,
    )]);
    assert!(resolve_worker_ws(&workers, &[]).is_none());
}

#[test]
fn resolve_worker_ws_skips_full_workers() {
    let workers = fleet(vec![mk_worker(
        "w",
        "127.0.0.1:1",
        WorkerStatus::Active,
        3,
        3,
        &[],
        None,
    )]);
    assert!(resolve_worker_ws(&workers, &[]).is_none());
}

#[test]
fn resolve_worker_ws_prefers_least_loaded() {
    let workers = fleet(vec![
        mk_worker("busy", "127.0.0.1:1", WorkerStatus::Active, 2, 4, &[], None),
        mk_worker("idle", "127.0.0.1:2", WorkerStatus::Active, 0, 4, &[], None),
    ]);
    let got = resolve_worker_ws(&workers, &[]).expect("a worker");
    assert_eq!(got, "ws://127.0.0.1:2/ws");
}

#[test]
fn resolve_with_pin_bypasses_tag_requirements() {
    // Pinned worker has *no* tags, but caller asks for tag "b".
    // Pin must win.
    let workers = fleet(vec![mk_worker(
        "pinned",
        "127.0.0.1:1",
        WorkerStatus::Active,
        0,
        1,
        &[],
        None,
    )]);
    let got = resolve_worker_ws_with_pin(&workers, &["b".into()], Some("pinned"));
    assert_eq!(got, Some("ws://127.0.0.1:1/ws".into()));
}

#[test]
fn resolve_with_pin_rejects_unknown_worker_id() {
    let workers = fleet(vec![mk_worker(
        "real",
        "127.0.0.1:1",
        WorkerStatus::Active,
        0,
        1,
        &[],
        None,
    )]);
    let got = resolve_worker_ws_with_pin(&workers, &[], Some("ghost"));
    assert!(got.is_none(), "unknown pin must NOT fall back to auto-pick");
}

#[test]
fn resolve_with_pin_rejects_inactive_pinned_worker() {
    let workers = fleet(vec![mk_worker(
        "pinned",
        "127.0.0.1:1",
        WorkerStatus::Draining,
        0,
        1,
        &[],
        None,
    )]);
    assert!(resolve_worker_ws_with_pin(&workers, &[], Some("pinned")).is_none());
}

#[test]
fn resolve_with_pin_rejects_full_pinned_worker() {
    let workers = fleet(vec![mk_worker(
        "pinned",
        "127.0.0.1:1",
        WorkerStatus::Active,
        2,
        2,
        &[],
        None,
    )]);
    assert!(resolve_worker_ws_with_pin(&workers, &[], Some("pinned")).is_none());
}

#[test]
fn resolve_with_pin_none_falls_back_to_tag_selection() {
    let workers = fleet(vec![
        mk_worker(
            "w1",
            "127.0.0.1:1",
            WorkerStatus::Active,
            0,
            1,
            &["a"],
            None,
        ),
        mk_worker(
            "w2",
            "127.0.0.1:2",
            WorkerStatus::Active,
            0,
            1,
            &["b"],
            None,
        ),
    ]);
    let got = resolve_worker_ws_with_pin(&workers, &["b".into()], None);
    assert_eq!(got, Some("ws://127.0.0.1:2/ws".into()));
}

#[test]
fn runner_config_default_has_no_pinned_worker() {
    let cfg = RunnerConfig::default();
    assert!(
        cfg.target_worker_id.is_none(),
        "default RunnerConfig must not pin a worker"
    );
}

#[tokio::test]
async fn rescore_experiment_merges_multiple_judges_and_updates_rollups() {
    use async_trait::async_trait;
    use std::path::Path;
    use voice_pipes::audio::AudioFrame;
    use voice_pipes::audio::wav_writer::write_wav;

    struct StaticJudge {
        name: &'static str,
        wer: f64,
        cer: f64,
        transcript: &'static str,
    }
    #[async_trait]
    impl TtsScorer for StaticJudge {
        fn name(&self) -> &str {
            self.name
        }
        async fn score(&self, _expected: &str, _audio_path: &Path) -> anyhow::Result<TtsScore> {
            Ok(TtsScore {
                wer: self.wer,
                cer: self.cer,
                transcript: self.transcript.to_string(),
                diff: Vec::new(),
            })
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let wav_path = tmp.path().join("sample.wav");
    write_wav(
        &AudioFrame {
            samples: vec![0i16; 1600],
            sample_rate: 16_000,
            channels: 1,
        },
        &wav_path,
    )
    .unwrap();

    let store = BenchmarkStore::new(tmp.path());
    let exp_id = "exp-rescore-test";
    let initial = ExperimentResults {
        experiment_id: exp_id.into(),
        completed_at: chrono::Utc::now(),
        injection_speed: Some(1.0),
        variant_results: vec![VariantResults {
            variant_id: "v1".into(),
            variant_name: "Variant 1".into(),
            config_summary: None,
            error_reason: None,
            scenarios: vec![ScenarioResult {
                scenario_id: "s1".into(),
                scenario_name: "S1".into(),
                session_ids: vec![],
                status: ScenarioRunStatus::Passed,
                metrics: ScenarioMetrics::default(),
                latency_samples: vec![],
                scoring: None,
                error_message: None,
                repetitions_failed: None,
                tts_entries: Some(vec![TtsEntryResult {
                    entry_id: "e1".into(),
                    text: "hello world".into(),
                    bucket: TtsLengthBucket::Short,
                    class: TtsContentClass::Plain,
                    ttfb_ms: Some(100),
                    leading_silence_ms: None,
                    audible_ttfb_ms: None,
                    synthesis_ms: Some(200),
                    audio_duration_ms: Some(1000),
                    sample_rate: Some(16_000),
                    chars: Some(11),
                    rtf: Some(0.2),
                    cold_start: true,
                    provider: Some("stub".into()),
                    audio_path: Some(wav_path.to_string_lossy().into_owned()),
                    audio_available: true,
                    error: None,
                    peak_amplitude: Some(3000),
                    speech_ratio: Some(0.5),
                    silent: false,
                    transcript: None,
                    wer: None,
                    cer: None,
                    judge_scores: std::collections::BTreeMap::new(),
                    human_verdict: None,
                    human_note: None,
                }]),
                turns: None,
                barge_in: None,
                synthetic_caller: None,
                gym: None,
                tool_wait: None,
            }],
            summary: VariantSummary::default(),
        }],
    };
    store.save_results(&initial).await.unwrap();

    // Pass 1: two judges (0.10 and 0.50 -> median 0.30).
    let mut reg = crate::scoring::ScorerRegistry::new();
    reg.insert(
        "judge-a",
        Arc::new(StaticJudge {
            name: "judge-a",
            wer: 0.10,
            cer: 0.04,
            transcript: "hello world a",
        }),
    );
    reg.insert(
        "judge-b",
        Arc::new(StaticJudge {
            name: "judge-b",
            wer: 0.50,
            cer: 0.20,
            transcript: "hello world b",
        }),
    );

    let updated = rescore_experiment(&store, exp_id, &reg, None)
        .await
        .unwrap()
        .expect("results exist");
    let vr = &updated.variant_results[0];
    let entry = &vr.scenarios[0].tts_entries.as_ref().unwrap()[0];
    assert_eq!(entry.judge_scores.len(), 2);
    assert!((entry.wer.unwrap() - 0.30).abs() < 1e-9);
    assert!((entry.cer.unwrap() - 0.12).abs() < 1e-9);
    assert!((vr.summary.avg_wer.unwrap() - 0.30).abs() < 1e-9);

    // Pass 2: add a 3rd judge (0.20) via filter — merges with existing 2 -> median 0.20.
    reg.insert(
        "judge-c",
        Arc::new(StaticJudge {
            name: "judge-c",
            wer: 0.20,
            cer: 0.08,
            transcript: "hello world c",
        }),
    );
    let updated2 = rescore_experiment(&store, exp_id, &reg, Some(&["judge-c".into()]))
        .await
        .unwrap()
        .expect("results exist");
    let vr2 = &updated2.variant_results[0];
    let entry2 = &vr2.scenarios[0].tts_entries.as_ref().unwrap()[0];
    assert_eq!(entry2.judge_scores.len(), 3);
    assert!((entry2.wer.unwrap() - 0.20).abs() < 1e-9);
    assert!((vr2.summary.avg_wer.unwrap() - 0.20).abs() < 1e-9);
}

#[test]
fn recompute_human_adjusted_wer_overrides_pass_and_fail_entries() {
    let mut vr = VariantResults {
        variant_id: "v1".into(),
        variant_name: "v1".into(),
        scenarios: vec![ScenarioResult {
            scenario_id: "s1".into(),
            scenario_name: "s1".into(),
            session_ids: vec![],
            status: ScenarioRunStatus::Passed,
            metrics: ScenarioMetrics::default(),
            latency_samples: vec![],
            scoring: None,
            error_message: None,
            repetitions_failed: None,
            tts_entries: Some(vec![
                TtsEntryResult {
                    entry_id: "e1".into(),
                    text: "a".into(),
                    bucket: TtsLengthBucket::Short,
                    class: TtsContentClass::Plain,
                    ttfb_ms: None,
                    leading_silence_ms: None,
                    audible_ttfb_ms: None,
                    synthesis_ms: None,
                    audio_duration_ms: None,
                    sample_rate: None,
                    chars: Some(1),
                    rtf: None,
                    cold_start: false,
                    provider: None,
                    audio_path: None,
                    audio_available: false,
                    error: None,
                    peak_amplitude: None,
                    speech_ratio: None,
                    silent: false,
                    transcript: None,
                    wer: Some(0.5),
                    cer: None,
                    judge_scores: std::collections::BTreeMap::new(),
                    human_verdict: None,
                    human_note: None,
                },
                TtsEntryResult {
                    entry_id: "e2".into(),
                    text: "b".into(),
                    bucket: TtsLengthBucket::Short,
                    class: TtsContentClass::Plain,
                    ttfb_ms: None,
                    leading_silence_ms: None,
                    audible_ttfb_ms: None,
                    synthesis_ms: None,
                    audio_duration_ms: None,
                    sample_rate: None,
                    chars: Some(1),
                    rtf: None,
                    cold_start: false,
                    provider: None,
                    audio_path: None,
                    audio_available: false,
                    error: None,
                    peak_amplitude: None,
                    speech_ratio: None,
                    silent: false,
                    transcript: None,
                    wer: Some(0.4),
                    cer: None,
                    judge_scores: std::collections::BTreeMap::new(),
                    human_verdict: None,
                    human_note: None,
                },
            ]),
            turns: None,
            barge_in: None,
            synthetic_caller: None,
            gym: None,
            tool_wait: None,
        }],
        summary: VariantSummary::default(),
        config_summary: None,
        error_reason: None,
    };

    recompute_human_adjusted_wer(&mut vr);
    assert_eq!(vr.summary.avg_human_adjusted_wer, None);
    assert_eq!(vr.summary.human_reviewed_count, None);

    // Mark e1 Pass -> (0.0 + 0.4) / 2 = 0.2
    vr.scenarios[0].tts_entries.as_mut().unwrap()[0].human_verdict = Some(HumanVerdict::Pass);
    recompute_human_adjusted_wer(&mut vr);
    assert!((vr.summary.avg_human_adjusted_wer.unwrap() - 0.2).abs() < 1e-9);
    assert_eq!(vr.summary.human_reviewed_count, Some(1));

    // Mark e2 Fail -> (0.0 + 1.0) / 2 = 0.5
    vr.scenarios[0].tts_entries.as_mut().unwrap()[1].human_verdict = Some(HumanVerdict::Fail);
    recompute_human_adjusted_wer(&mut vr);
    assert!((vr.summary.avg_human_adjusted_wer.unwrap() - 0.5).abs() < 1e-9);
    assert_eq!(vr.summary.human_reviewed_count, Some(2));
}

#[test]
fn extract_captures_rel_path_handles_windows_and_posix_paths() {
    let win = extract_captures_rel_path(
        r"C:\projects\myned\voice-pipes\voice-pipes\captures\abc-123\tts-only\num-order-01.wav",
    )
    .expect("windows captures path");
    assert_eq!(
        win,
        std::path::PathBuf::from("abc-123")
            .join("tts-only")
            .join("num-order-01.wav")
    );

    let posix = extract_captures_rel_path("/app/captures/abc-123/tts-only/num-order-01.wav")
        .expect("posix captures path");
    assert_eq!(posix, win);

    assert!(extract_captures_rel_path("/app/captures/../etc/passwd").is_none());
    assert!(extract_captures_rel_path("/tmp/other/file.wav").is_none());
}

fn corpus_entry(id: &str, text: &str) -> TtsCorpusEntry {
    TtsCorpusEntry {
        id: id.into(),
        text: text.into(),
        language: None,
        bucket: TtsLengthBucket::Short,
        class: TtsContentClass::Plain,
    }
}

#[test]
fn takes_repeat_the_whole_corpus_under_unique_ids() {
    let corpus = [corpus_entry("a", "one"), corpus_entry("b", "two")];
    let takes = expand_takes(&corpus, 3);
    let ids: Vec<&str> = takes.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(
        ids,
        ["a", "b", "a-take2", "b-take2", "a-take3", "b-take3"],
        "whole passes, first take under the corpus id"
    );
    assert_eq!(takes[4].text, "one");
    assert_eq!(expand_takes(&corpus, 1).len(), 2);
    assert_eq!(expand_takes(&corpus, 0).len(), 2, "0 still runs once");

    let clashing = [corpus_entry("a", "one"), corpus_entry("a-take2", "two")];
    let ids: std::collections::HashSet<String> = expand_takes(&clashing, 2)
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(ids.len(), 4, "an id the corpus already uses is not reused");
}

/// A worker that answers every `tts_only_synthesize`, the n-th request with a
/// TTFB of n x 100 ms, and returns the (id, text) pairs it was asked to speak.
async fn fake_tts_worker() -> (String, tokio::task::JoinHandle<Vec<(String, String)>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    let worker = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let mut spoken = Vec::new();
        while let Some(Ok(msg)) = ws.next().await {
            let Message::Text(text) = msg else { continue };
            let req: serde_json::Value = serde_json::from_str(&text).unwrap();
            let payload = &req["payload"];
            let reply = match payload["action"].as_str().unwrap() {
                "configure" => serde_json::json!({"action": "session_ready", "session_id": "s"}),
                "tts_only_synthesize" => {
                    let id = payload["id"].as_str().unwrap().to_string();
                    spoken.push((id.clone(), payload["text"].as_str().unwrap().to_string()));
                    serde_json::json!({
                        "action": "tts_only_result",
                        "id": id,
                        "metrics": {
                            "ttfb_ms": spoken.len() * 100,
                            "cold_start": spoken.len() == 1,
                        },
                        "audio_ref": {
                            "path": format!("{id}.wav"), "format": "wav",
                            "sample_rate": 16000, "channels": 1, "duration_ms": 1000,
                        },
                    })
                }
                other => panic!("unexpected action {other}"),
            };
            let envelope = serde_json::json!({"type": "control", "payload": reply});
            ws.send(Message::Text(envelope.to_string().into()))
                .await
                .unwrap();
        }
        spoken
    });
    (url, worker)
}

/// The experiment's repetitions used to be dropped for a TTS-only corpus:
/// three reps of two utterances spoke two takes and reported their median.
#[tokio::test]
async fn repetitions_reach_the_worker_and_the_summary() {
    let (url, worker) = fake_tts_worker().await;
    let scenario = TestScenario {
        id: "tts-corpus".into(),
        name: "tts-corpus".into(),
        input: ScenarioInput::TtsOnlyCorpus {
            entries: vec![corpus_entry("a", "one"), corpus_entry("b", "two")],
        },
        expected: None,
    };
    let variant: Variant = serde_json::from_value(serde_json::json!({
        "id": "v", "name": "v", "config_path": "", "config_hash": "", "tags": [],
    }))
    .unwrap();
    let progress = Arc::new(crate::progress::ActiveRunHandle::new());
    let (_, mut events) = progress.subscribe();
    let config = RunnerConfig {
        progress: Some(progress),
        ..RunnerConfig::default()
    };

    let result = crate::runner::run_scenario(&url, "exp", &variant, &scenario, 3, &config).await;

    let spoken = worker.await.unwrap();
    assert_eq!(spoken.len(), 6);
    assert_eq!(spoken[4], ("a-take3".to_string(), "one".to_string()));
    assert_eq!(result.latency_samples, [100., 200., 300., 400., 500., 600.]);
    let entries = result.tts_entries.as_deref().unwrap();
    assert_eq!(entries.len(), 6);
    assert_eq!(entries.iter().filter(|e| e.cold_start).count(), 1);
    let summary = compute_summary(std::slice::from_ref(&result));
    assert_eq!(summary.avg_tts_ttfb_ms, Some(350.0));

    let mut reps = Vec::new();
    while let Ok(event) = events.try_recv() {
        reps.push((event.rep, event.reps_total));
    }
    assert_eq!(reps, [(1, 3), (1, 3), (2, 3), (2, 3), (3, 3), (3, 3)]);
}
