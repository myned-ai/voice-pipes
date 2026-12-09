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
