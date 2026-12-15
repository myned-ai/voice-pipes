//! Voice Pipes benchmarking & automated voice-testing — a host extension.
//!
//! This crate provides controlled A/B comparison of pipeline configurations
//! against identical audio inputs with reproducible, quantitative metrics:
//! the experiment/suite data model ([`types`]), storage ([`store`]), the
//! runner ([`runner`]), scoring ([`scoring`]), AI-driven synthetic callers
//! ([`synthetic_caller`]), and the orchestrator HTTP surface ([`router`]).
//!
//! It is an optional **host extension**: it depends on the whole `voice-pipes`
//! engine and attaches to the orchestrator through that crate's neutral
//! `extensions` router seam. The core engine has no dependency on this crate,
//! so it can be dropped from a build without touching core.

#![forbid(unsafe_code)]
#![allow(
    clippy::wildcard_imports,
    reason = "the runner is split into files that share one import list through `use super::*` by design"
)]
#![cfg_attr(
    test,
    allow(
        clippy::unimplemented,
        reason = "test fakes leave unused trait methods unimplemented"
    )
)]

pub mod audio_perturb;
pub mod audio_verify;
pub mod clips;
pub mod progress;
pub mod reaction;
pub mod runner;
pub mod scoring;
pub mod store;
pub mod synthetic_caller;
pub mod turn_detection;
pub mod types;

mod http;

use std::path::Path;
use std::sync::Arc;

use axum::Router;
use voice_pipes::api::types::OrchestratorState;

/// Build the benchmark HTTP routes as one mergeable router.
///
/// Owns a [`store::BenchmarkStore`] rooted at `benchmarks_dir` (attached as a
/// request extension) and returns a router to merge into the orchestrator via
/// its `extensions` seam:
///
/// ```ignore
/// voice_pipes::commands::run_orchestrate(
///     cfg_path,
///     |cfg| vec![voice_pipes_bench::router(&cfg.benchmarks_dir)],
/// ).await
/// ```
pub fn router(benchmarks_dir: &Path) -> Router<Arc<OrchestratorState>> {
    router_with_scorers(benchmarks_dir, scoring::ScorerRegistry::new())
}

/// Build the benchmark HTTP routes with a single optional [`scoring::TtsScorer`]
/// used to compute round-trip WER/CER on `TtsOnlyCorpus` benchmark runs.
pub fn router_with_scorer(
    benchmarks_dir: &Path,
    tts_scorer: Option<Arc<dyn scoring::TtsScorer>>,
) -> Router<Arc<OrchestratorState>> {
    let mut registry = scoring::ScorerRegistry::new();
    if let Some(scorer) = tts_scorer {
        let name = scorer.name().to_string();
        registry.insert(name, scorer);
    }
    router_with_scorers(benchmarks_dir, registry)
}

/// Build the benchmark HTTP routes with a multi-judge [`scoring::ScorerRegistry`]
/// used for both live `TtsOnlyCorpus` runs and offline `POST .../rescore`.
pub fn router_with_scorers(
    benchmarks_dir: &Path,
    scorers: scoring::ScorerRegistry,
) -> Router<Arc<OrchestratorState>> {
    router_with_judges(benchmarks_dir, scorers, None)
}

/// As [`router_with_scorers`], with an optional [`reaction::ReactionJudge`] for
/// the interruption reactions that word overlap leaves unclear.
pub fn router_with_judges(
    benchmarks_dir: &Path,
    scorers: scoring::ScorerRegistry,
    reaction_judge: Option<Arc<dyn reaction::ReactionJudge>>,
) -> Router<Arc<OrchestratorState>> {
    http::routes(
        store::BenchmarkStore::new(benchmarks_dir),
        scorers,
        reaction_judge,
    )
}
