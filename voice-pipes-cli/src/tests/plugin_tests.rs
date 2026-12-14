/// Every shipped example and pipeline config resolves with the plugins
/// linked: its providers (speech-to-speech ones too) and turn mode are
/// registered and its plugin settings are ones the plugin reads. The
/// engine's own tests cannot check these (`mode = "smart"` is a plugin
/// now). Each file is read as the schema its name says it holds, and
/// one that does not parse fails; missing keys and model files are
/// ignored. Run with the images' features, as CI's image-features job
/// does.
#[cfg(all(
    feature = "turn-smart",
    feature = "stt-nemotron",
    feature = "stt-assemblyai",
    feature = "tts-kokoro",
    feature = "tts-openai",
    feature = "tts-pocket",
    feature = "llm-openai-compat",
    feature = "llm-gguf",
    feature = "s2s-gemini",
    feature = "s2s-openai",
    feature = "s2s-elevenlabs",
))]
#[test]
fn shipped_configs_resolve_with_their_plugins() {
    fn tomls(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("readable dir") {
            let path = entry.expect("dir entry").path();
            // `deploy/docker/config/archive/` holds the copies the config
            // wizard keeps of files it replaced on this machine. It is
            // not in the repository and nothing starts from it.
            if path.is_dir() && path.file_name().is_some_and(|n| n == "archive") {
                continue;
            }
            if path.is_dir() {
                tomls(&path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("toml") {
                out.push(path);
            }
        }
    }
    super::register_plugins().expect("the linked plugins register");
    let root = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../voice-pipes"));
    let mut files = Vec::new();
    tomls(&root.join("examples"), &mut files);
    tomls(&root.join("config"), &mut files);
    // The compose stack's own pipelines: a worker image refuses to start
    // on one that fails validation, in a restart loop.
    tomls(&root.join("deploy/docker/config"), &mut files);

    let mut checked = Vec::new();
    let mut problems = Vec::new();
    for path in &files {
        let text = std::fs::read_to_string(path).expect("read config");
        let name = path
            .strip_prefix(root)
            .unwrap_or(path)
            .display()
            .to_string();
        let file = path.file_name().and_then(|f| f.to_str()).unwrap_or("");
        let dir = path
            .parent()
            .and_then(|d| d.file_name())
            .and_then(|d| d.to_str())
            .unwrap_or("");
        // Orchestrator and worker-process configs hold their own
        // schemas: the orchestrator's file, the fleet workers' in
        // `config/` and `examples/orchestrate/` (a speech-to-speech
        // worker's file there is a pipeline), and `*.worker.toml`.
        // The gRPC examples' `worker-*` files are component-server
        // pipelines.
        let worker = file.ends_with(".worker.toml")
            || (matches!(dir, "config" | "orchestrate")
                && file.starts_with("worker")
                && !file.starts_with("worker-realtime-"));
        let parsed = if file == "orchestrator.toml" {
            toml::from_str::<voice_pipes::api::types::OrchestratorConfig>(&text).map(|_| None)
        } else if worker {
            toml::from_str::<voice_pipes::api::types::WorkerConfig>(&text).map(|_| None)
        } else {
            toml::from_str::<voice_pipes::config::PipelineConfig>(&text).map(Some)
        };
        let cfg = match parsed {
            Ok(Some(cfg)) => cfg,
            Ok(None) => continue,
            Err(e) => {
                problems.push(format!("{name}: does not parse: {e}"));
                continue;
            }
        };
        let provider = |p: Option<&str>| p == Some("grpc");
        for e in voice_pipes::config::validate(&cfg) {
            use voice_pipes::config::ConfigErrorKind;
            let unresolved = matches!(
                e.kind,
                ConfigErrorKind::UnknownName | ConfigErrorKind::UnknownKey
            );
            // The gRPC client providers are engine features the images
            // do not build; a config naming one needs that feature.
            let grpc_not_built = (e.field == "stt.provider"
                && provider(cfg.stt.as_ref().map(|s| s.provider.as_str()))
                && !cfg!(feature = "stt-grpc"))
                || (e.field == "tts.provider"
                    && provider(cfg.tts.as_ref().map(|t| t.provider.as_str()))
                    && !cfg!(feature = "tts-grpc"));
            if unresolved && !grpc_not_built {
                problems.push(format!("{name}: {}: {}", e.field, e.message));
            }
        }
        checked.push((name, cfg));
    }
    assert!(problems.is_empty(), "{problems:#?}");
    assert!(
        checked.len() >= 10,
        "only {} configs parsed as pipelines",
        checked.len()
    );
    assert!(
        checked
            .iter()
            .any(|(_, c)| c.turn_detection.as_ref().is_some_and(|t| t.mode == "smart")),
        "no shipped config uses the Smart Turn plugin, so this checked none"
    );
    assert!(
        checked
            .iter()
            .filter(|(_, c)| c.realtime_provider.is_some())
            .count()
            >= 3,
        "the speech-to-speech configs were not checked"
    );
}

/// Every choice a plugin offers in the setup wizard names a feature this
/// crate declares and every worker image is built with. The engine's
/// wizard tests hold the built-in choices to the same rule but cannot see
/// a plugin; this crate links them. Run with the images' features (CI's
/// `image-features` job does) so the plugins are compiled in.
#[test]
fn every_plugin_wizard_choice_names_a_feature_the_images_build() {
    super::register_plugins().expect("the linked plugins register");
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
    let compose = std::fs::read_to_string(format!(
        "{root}/voice-pipes/deploy/docker/docker-compose.yml"
    ))
    .expect("docker-compose.yml");
    let manifest = std::fs::read_to_string(format!("{root}/voice-pipes-cli/Cargo.toml"))
        .expect("CLI Cargo.toml");
    let defaults = manifest
        .lines()
        .find_map(|l| l.strip_prefix("default = ["))
        .expect("CLI default features")
        .split(',')
        .map(|f| f.trim().trim_matches(|c| c == '"' || c == ']'))
        .collect::<Vec<_>>();
    // The workers' list, defined once (`- &name FEATURES=...`), and the
    // other images' lists. The CUDA image builds the workers' list with
    // the GPU switches on top, so a feature in it is in both images.
    let images: Vec<Vec<&str>> = compose
        .lines()
        .filter_map(|l| {
            let item = l.trim().strip_prefix("- ")?;
            let item = item
                .strip_prefix('&')
                .and_then(|a| a.split_once(' ').map(|(_, rest)| rest))
                .unwrap_or(item);
            item.strip_prefix("FEATURES=")
        })
        .map(|l| l.split(',').map(str::trim).collect::<Vec<_>>())
        .collect();

    use voice_pipes::plugins::{Stage, wizard_choices};
    let choices = Stage::ALL
        .into_iter()
        .flat_map(wizard_choices)
        .map(|(_, choice)| choice)
        .collect::<Vec<_>>();
    for choice in &choices {
        let Some(feature) = choice.feature.as_deref() else {
            continue;
        };
        assert!(
            manifest.contains(&format!("\n{feature} = [")),
            "{:?}: feature `{feature}` is not declared in voice-pipes-cli/Cargo.toml",
            choice.label
        );
        // Every image builds this crate's default features on top of its
        // FEATURES, so a default one is in all of them.
        if defaults.contains(&feature) {
            continue;
        }
        // Some images build only what a speech-to-speech worker needs,
        // so, as the engine's own coverage test does, the feature must be
        // in one image's list, not in every one.
        assert!(
            images.iter().any(|list| list.contains(&feature)),
            "{:?}: no worker image's FEATURES has `{feature}`",
            choice.label
        );
    }
    #[cfg(feature = "stt-nemotron35")]
    assert!(
        choices
            .iter()
            .any(|c| c.feature.as_deref() == Some("stt-nemotron35")),
        "the Nemotron 3.5 plugin is compiled in but offers no wizard choice"
    );
    #[cfg(feature = "tts-kokoro")]
    assert!(
        choices
            .iter()
            .any(|c| c.feature.as_deref() == Some("tts-kokoro")),
        "the Kokoro plugin is compiled in but offers no wizard choice"
    );
}

/// Every sidecar a plugin's wizard entry declares exists in the compose
/// file under the declared profile, and the variable that hands it the
/// model is consumed by both launcher scripts, so the wizard never
/// declares something nothing starts. The engine checks its own manifest
/// keys; only this crate sees the plugins' sidecars.
#[test]
fn every_plugin_sidecar_is_in_compose_and_the_launchers() {
    use voice_pipes_sdk::WizardDeploy;
    super::register_plugins().expect("the linked plugins register");
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
    let read = |rel: &str| {
        std::fs::read_to_string(format!("{root}/{rel}")).unwrap_or_else(|e| panic!("{rel}: {e}"))
    };
    let compose = read("voice-pipes/deploy/docker/docker-compose.yml");
    let launchers = [read("launch-stack.ps1"), read("launch-stack.sh")];

    use voice_pipes::plugins::{Stage, wizard_choices};
    for (_, choice) in Stage::ALL.into_iter().flat_map(wizard_choices) {
        let (profile, service, model_env) = match &choice.deploy {
            WizardDeploy::DockerSidecar {
                profile,
                service,
                model_env,
                ..
            } => (profile, service, model_env.clone()),
            WizardDeploy::DockerSidecarModel {
                profile,
                service,
                model_env,
                ..
            } => (profile, service, Some(model_env.clone())),
            _ => continue,
        };
        assert!(
            compose.contains(&format!("{service}:")),
            "{:?}: compose service {service:?} not found",
            choice.label
        );
        assert!(
            compose.contains(&format!("profiles: [\"{profile}\"]")),
            "{:?}: compose profile {profile:?} not found",
            choice.label
        );
        if let Some(env) = model_env {
            for launcher in &launchers {
                assert!(
                    launcher.contains(&env),
                    "{:?}: a launcher does not consume {env}",
                    choice.label
                );
            }
        }
    }
}

/// Each stage's menu opens with its out-of-the-box entry, with every
/// plugin this binary links in the menu: the built-in voice and turn
/// mode, and Parakeet for recognition, ahead of every plugin.
#[cfg(feature = "wizard")]
#[test]
fn each_wizard_menu_opens_with_its_out_of_the_box_entry() {
    use voice_pipes::commands::config_wizard::menu;
    use voice_pipes::plugins::Stage;
    super::register_plugins().expect("the linked plugins register");
    let first = |stage| menu(stage).first().map(|(provider, _)| provider.clone());
    #[cfg(feature = "stt-parakeet")]
    assert_eq!(first(Stage::Stt).as_deref(), Some("parakeet-tdt"));
    #[cfg(feature = "tts-piper")]
    assert_eq!(first(Stage::Tts).as_deref(), Some("piper"));
    #[cfg(feature = "turn-smart")]
    assert_eq!(first(Stage::Turn).as_deref(), Some("smart"));
    #[cfg(not(feature = "turn-smart"))]
    assert_eq!(first(Stage::Turn).as_deref(), Some("layered"));
}

/// A pipeline without `[stt]` or `[tts]` runs Parakeet and Piper, which
/// this binary registers as the fallbacks, whatever else it links
/// (`AssemblyAI`'s wizard entry claims the preselection, not the
/// fallback).
#[cfg(all(feature = "stt-parakeet", feature = "tts-piper"))]
#[test]
fn a_pipeline_without_stt_or_tts_runs_parakeet_and_piper() {
    super::register_plugins().expect("the linked plugins register");
    let bare: voice_pipes::config::PipelineConfig =
        toml::from_str("[pipeline]\nname = \"bare\"\n").expect("parses");
    assert_eq!(
        voice_pipes::config::stt_provider_name(&bare).as_deref(),
        Some("parakeet-tdt")
    );
    assert_eq!(
        voice_pipes::config::tts_provider_name(&bare).as_deref(),
        Some("piper")
    );
}

/// Every factory this binary registers, plugin and built-in, refuses an
/// option it does not read at build as at validate, as a config refusal
/// naming the same fields: a config that does not validate never starts
/// a pipeline, and a refused build says why as validation does. The
/// option needs nothing on disk or on the network to refuse, so a build
/// that fails on a missing model or key instead has skipped a check.
#[test]
fn every_factory_builds_only_what_validates() {
    use voice_pipes_sdk::testing::build_refuses_what_validate_refuses;
    use voice_pipes_sdk::{
        BuildContext, SttConfig, TextProcessorConfig, TtsConfig, VadConfig, turn::TurnConfig,
    };
    super::register_plugins().expect("the linked plugins register");
    let unread = || {
        std::collections::HashMap::from([(
            "an_option_no_factory_reads".to_string(),
            serde_json::json!(1),
        )])
    };
    let mut failures = Vec::new();
    let mut check = |what: String, run: &dyn Fn()| {
        if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) {
            let why = e
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_string()))
                .unwrap_or_default();
            failures.push(format!("{what}: {why}"));
        }
    };
    let ctx = BuildContext::new();
    for f in voice_pipes::stt::stt_factories() {
        let cfg = SttConfig::new(f.name()).with_options(unread());
        check(format!("STT {}", f.name()), &|| {
            build_refuses_what_validate_refuses(
                std::slice::from_ref(&cfg),
                |c| f.validate(c),
                |c| f.build(c, &ctx),
            );
        });
    }
    for f in voice_pipes::tts::tts_factories() {
        let cfg = TtsConfig::new(f.name()).with_options(unread());
        check(format!("TTS {}", f.name()), &|| {
            build_refuses_what_validate_refuses(
                std::slice::from_ref(&cfg),
                |c| f.validate(c),
                |c| f.build(c, &ctx),
            );
        });
    }
    for f in voice_pipes::text::text_processor_factories() {
        let cfg = TextProcessorConfig::new(f.name()).with_options(unread());
        check(format!("text processor {}", f.name()), &|| {
            build_refuses_what_validate_refuses(
                std::slice::from_ref(&cfg),
                |c| f.validate(c),
                |c| f.build(c, &ctx),
            );
        });
    }
    for f in voice_pipes::vad::segmenter::vad_factories() {
        let cfg = VadConfig::new(f.name()).with_options(unread());
        check(format!("VAD {}", f.name()), &|| {
            build_refuses_what_validate_refuses(
                std::slice::from_ref(&cfg),
                |c| f.validate(c),
                |c| f.build(c, &ctx),
            );
        });
    }
    for f in voice_pipes::stt::turn::turn_detector_factories() {
        let cfg = TurnConfig::new(f.name(), 700).with_options(unread());
        check(format!("turn detector {}", f.name()), &|| {
            build_refuses_what_validate_refuses(
                std::slice::from_ref(&cfg),
                |c| f.validate(c),
                |c| f.build(c, &ctx),
            );
        });
    }
    #[cfg(feature = "realtime")]
    for f in voice_pipes::realtime::realtime_factories() {
        let cfg = voice_pipes::realtime::RealtimeConfig::new(f.name()).with_options(unread());
        check(format!("speech-to-speech {}", f.name()), &|| {
            build_refuses_what_validate_refuses(
                std::slice::from_ref(&cfg),
                |c| f.validate(c),
                |c| f.build(c, &ctx),
            );
        });
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Each feature the wizard's build hints name is a feature of this crate,
/// and every stage has a hint.
#[test]
fn the_build_hints_name_this_crates_features() {
    let manifest: toml::Table = toml::from_str(include_str!("../../Cargo.toml")).expect("parses");
    let features = manifest["features"].as_table().expect("a features table");
    for (stage, hint) in super::BUILD_HINTS {
        for name in hint
            .split([',', ' '])
            .filter(|w| !w.is_empty() && *w != "or")
        {
            assert!(
                features.contains_key(name),
                "{stage:?}: no feature {name:?}"
            );
        }
    }
    for stage in voice_pipes::plugins::Stage::ALL {
        assert!(
            super::BUILD_HINTS.iter().any(|(s, _)| *s == stage),
            "{stage:?} has no build hint"
        );
    }
}

/// `[vad] mode = "auto"` runs Silero, which this binary names auto's
/// backend, once its model is on disk; the wizard writes Silero's model
/// under `[vad]` and fetches it.
#[cfg(feature = "vad-silero")]
#[test]
fn auto_vad_is_silero() {
    super::register_plugins().expect("the linked plugins register");
    assert_eq!(
        voice_pipes::vad::segmenter::auto_backend().as_deref(),
        Some("silero")
    );
    let entry = voice_pipes::plugins::vad_wizard_entry("silero").expect("Silero's settings");
    assert!(matches!(
        entry.deploy,
        voice_pipes_sdk::WizardDeploy::Registry { ref key } if key == "silero"
    ));
}
