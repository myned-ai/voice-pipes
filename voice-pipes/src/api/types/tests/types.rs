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
            include_str!("../../../../config/orchestrator.toml"),
        ),
        (
            "deploy/docker/config/orchestrator.toml",
            include_str!("../../../../deploy/docker/config/orchestrator.toml"),
        ),
        (
            "examples/orchestrate/orchestrator.toml",
            include_str!("../../../../examples/orchestrate/orchestrator.toml"),
        ),
    ] {
        let config: OrchestratorConfig =
            toml::from_str(text).unwrap_or_else(|e| panic!("{name}: {e}"));
        config.validate().unwrap_or_else(|e| panic!("{name}: {e}"));
    }
}

/// A provider name outside the set is refused when the config is read. It
/// used to be caught only when the store was built, and a blank or misspelt
/// name must never become an in-memory store that loses history on restart.
#[test]
fn an_unknown_session_store_provider_is_refused_at_load() {
    for name in ["sqlit", "", "Memory"] {
        let toml = format!("[sessions.store]\nprovider = \"{name}\"\n");
        let error = toml::from_str::<OrchestratorConfig>(&toml)
            .expect_err(&format!("provider {name:?} should be refused"))
            .to_string();
        assert!(error.contains("memory"), "{name:?}: {error}");
    }
    for (name, provider) in [
        ("memory", SessionStoreProvider::Memory),
        ("fs", SessionStoreProvider::Fs),
        ("sqlite", SessionStoreProvider::Sqlite),
    ] {
        let toml = format!("[sessions.store]\nprovider = \"{name}\"\n");
        let config: OrchestratorConfig = toml::from_str(&toml).expect(name);
        assert_eq!(config.sessions.store.provider, provider);
    }
    assert_eq!(
        OrchestratorConfig::default().sessions.store.provider,
        SessionStoreProvider::Memory
    );
}

/// A misspelt policy used to mean least-connections without saying so.
#[test]
fn an_unknown_dispatch_policy_is_refused_at_load() {
    for name in ["round_robin", "least-conn", ""] {
        let toml = format!("[dispatch]\npolicy = \"{name}\"\n");
        let error = toml::from_str::<OrchestratorConfig>(&toml)
            .expect_err(&format!("policy {name:?} should be refused"))
            .to_string();
        assert!(error.contains("least-connections"), "{name:?}: {error}");
    }
    for (name, policy) in [
        ("least-connections", DispatchPolicy::LeastConnections),
        ("round-robin", DispatchPolicy::RoundRobin),
        ("random", DispatchPolicy::Random),
    ] {
        let toml = format!("[dispatch]\npolicy = \"{name}\"\n");
        let config: OrchestratorConfig = toml::from_str(&toml).expect(name);
        assert_eq!(config.dispatch.policy, policy);
        // The same spelling on a request, and back out again.
        let request: AcquireDispatchRequest =
            serde_json::from_str(&format!("{{\"policy\":\"{name}\"}}")).expect(name);
        assert_eq!(request.policy, Some(policy));
        assert_eq!(serde_json::to_value(policy).unwrap(), name);
    }
    assert_eq!(
        OrchestratorConfig::default().dispatch.policy,
        DispatchPolicy::LeastConnections
    );
}

#[test]
fn least_connections_picks_the_idlest_and_the_first_on_a_tie() {
    let untouched = || -> usize { panic!("least-connections has no rotation to advance") };
    assert_eq!(
        DispatchPolicy::LeastConnections.pick(&[3, 1, 2], untouched),
        1
    );
    assert_eq!(
        DispatchPolicy::LeastConnections.pick(&[2, 1, 1], untouched),
        1
    );
    assert_eq!(DispatchPolicy::LeastConnections.pick(&[], untouched), 0);
}

#[test]
fn round_robin_follows_the_callers_counter() {
    let loads = [9, 0, 0];
    let picks: Vec<usize> = (0..5)
        .map(|turn| DispatchPolicy::RoundRobin.pick(&loads, || turn))
        .collect();
    assert_eq!(picks, [0, 1, 2, 0, 1]);
}

#[test]
fn random_stays_in_range_and_reaches_every_worker() {
    let loads = [0, 0, 0];
    let mut seen = [false; 3];
    for turn in 0..300 {
        let index = DispatchPolicy::Random.pick(&loads, || turn);
        seen[index] = true;
    }
    assert_eq!(seen, [true; 3]);
    assert_eq!(DispatchPolicy::Random.pick(&[], || 7), 0);
}
