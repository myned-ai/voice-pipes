use super::*;

type Break<C> = (&'static str, fn(&mut C));

/// The shipped defaults are a config the orchestrator and worker run with.
#[test]
fn default_configs_validate() {
    OrchestratorConfig::default().validate().unwrap();
    WorkerConfig::default().validate().unwrap();
}

/// A zero interval would panic the background task that ticks on it, so it
/// is refused at load, naming the key.
#[test]
fn zero_intervals_are_refused_at_load() {
    let cases: [Break<OrchestratorConfig>; 3] = [
        ("reap_interval_s", |c| c.workers.reap_interval_s = 0),
        ("heartbeat_timeout_s", |c| c.workers.heartbeat_timeout_s = 0),
        ("proxy_timeout_s", |c| c.workers.proxy_timeout_s = 0),
    ];
    for (key, set) in cases {
        let mut cfg = OrchestratorConfig::default();
        set(&mut cfg);
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains(key), "{key}: {err}");
    }

    let cases: [Break<WorkerConfig>; 2] = [
        ("heartbeat_interval_s", |c| {
            c.orchestrator.heartbeat_interval_s = 0;
        }),
        ("register_timeout_s", |c| {
            c.orchestrator.register_timeout_s = 0;
        }),
    ];
    for (key, set) in cases {
        let mut cfg = WorkerConfig::default();
        set(&mut cfg);
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains(key), "{key}: {err}");
    }
}

/// A CORS entry that is not an origin stops the orchestrator at load.
#[test]
fn a_bad_cors_origin_is_refused_at_load() {
    let cfg = OrchestratorConfig {
        cors_origins: vec!["localhost:3000".into()],
        ..OrchestratorConfig::default()
    };
    let err = cfg.validate().unwrap_err().to_string();
    assert!(err.contains("cors_origins"), "{err}");
}

/// A misspelt key in a nested table used to parse and leave the default in
/// force, which reads as "my setting is ignored".
#[test]
fn a_misspelt_key_in_a_nested_orchestrator_table_is_an_error() {
    for (table, key) in [
        ("workers", "heartbeat_timeout"),
        ("sessions", "max_entry"),
        ("sessions.store", "providr"),
        ("dispatch", "polcy"),
        ("dispatch.admission", "max_concurent"),
        ("audit", "enable"),
    ] {
        let toml = format!("[{table}]\n{key} = 1\n");
        let error = toml::from_str::<OrchestratorConfig>(&toml)
            .expect_err(&format!("[{table}] {key} should be refused"))
            .to_string();
        assert!(error.contains(key), "{table}.{key}: {error}");
    }
}

/// The configs the repository ships must load under the strict tables.
#[test]
fn shipped_orchestrator_configs_parse_and_validate() {
    for (name, text) in [
        (
            "config/orchestrator.toml",
            include_str!("../../../config/orchestrator.toml"),
        ),
        (
            "deploy/docker/config/orchestrator.toml",
            include_str!("../../../deploy/docker/config/orchestrator.toml"),
        ),
        (
            "examples/orchestrate/orchestrator.toml",
            include_str!("../../../examples/orchestrate/orchestrator.toml"),
        ),
    ] {
        let config: OrchestratorConfig =
            toml::from_str(text).unwrap_or_else(|e| panic!("{name}: {e}"));
        config.validate().unwrap_or_else(|e| panic!("{name}: {e}"));
    }
}
