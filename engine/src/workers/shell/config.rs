// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExecConfig {
    pub watch: Option<Vec<String>>,
    pub exec: Vec<String>,
    /// Optional crash-respawn policy for the long-lived (last) command. With
    /// no `restart`, the daemon is spawned once and never respawned — the
    /// legacy behavior.
    #[serde(default)]
    pub restart: Option<RestartPolicy>,
    /// Optional liveness probe for the long-lived command. With no `health`,
    /// the daemon is never probed.
    #[serde(default)]
    pub health: Option<HealthCheck>,
    /// The entry name from engine-workers.yaml. The engine overwrites this
    /// on every create (`WorkerEntry::create_worker`), so a stanza cannot
    /// claim another stanza's name. Recorded in each pid record.
    #[serde(default)]
    pub stanza: Option<String>,
    /// stanzaenv1117: extra environment for every command spawned from
    /// `exec` (pre-steps and the long-lived command; not health probes).
    /// Meant for a host that builds the engine config in memory and hands a
    /// stanza a secret no other child may see. Never serialized, and Debug
    /// prints the names only, so no engine log, state write or pid record
    /// holds a value. The engine cannot tell a host-set `env` from one in a
    /// config file; a host that loads a file refuses or drops `env` there.
    #[serde(default, skip_serializing)]
    pub env: StanzaEnv,
}

/// Name to value map applied to a stanza's `exec` children. Has no
/// `Serialize`, and its Debug shows the variable names only.
#[derive(Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct StanzaEnv(pub BTreeMap<String, String>);

impl std::fmt::Debug for StanzaEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StanzaEnv")
            .field("names", &self.0.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl StanzaEnv {
    pub fn iter(&self) -> impl Iterator<Item = (&String, &String)> {
        self.0.iter()
    }
}

/// Respawn the long-lived command when it exits, with exponential backoff.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RestartPolicy {
    /// Respawn when the daemon exits on its own (for any reason). When false,
    /// an exit is observed and logged but not acted on.
    pub on_crash: bool,
    /// Initial delay before the first respawn. Doubles on each consecutive
    /// crash up to `max_backoff_secs`.
    #[serde(default = "default_backoff_secs")]
    pub backoff_secs: u64,
    /// Ceiling for the exponential backoff.
    #[serde(default = "default_max_backoff_secs")]
    pub max_backoff_secs: u64,
}

/// Liveness probe. Exactly one of `url` (HTTP 2xx = healthy) or `command`
/// (exit 0 = healthy) should be set; `command` wins if both are present.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HealthCheck {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default = "default_interval_secs")]
    pub interval_secs: u64,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// Consecutive probe failures before the daemon is killed and respawned.
    #[serde(default = "default_failure_threshold")]
    pub failure_threshold: u32,
}

fn default_backoff_secs() -> u64 {
    5
}
fn default_max_backoff_secs() -> u64 {
    60
}
fn default_interval_secs() -> u64 {
    30
}
fn default_timeout_secs() -> u64 {
    5
}
fn default_failure_threshold() -> u32 {
    3
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exec_config_roundtrip() {
        let json = json!({"exec": ["node", "index.js"], "watch": ["src"]});
        let config: ExecConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.exec, vec!["node", "index.js"]);
        assert_eq!(config.watch, Some(vec!["src".to_string()]));
        let back = serde_json::to_value(&config).unwrap();
        assert_eq!(back["exec"][0], "node");
    }

    #[test]
    fn exec_config_optional_watch() {
        let json = json!({"exec": ["python", "main.py"]});
        let config: ExecConfig = serde_json::from_value(json).unwrap();
        assert!(config.watch.is_none());
    }

    /// The full supervised-daemon config (as written in engine-workers.yaml's
    /// `config:` block) deserializes into ExecConfig with restart + health
    /// populated — the passthrough the worker relies on.
    #[test]
    fn exec_config_parses_restart_and_health() {
        let json = json!({
            "exec": ["pkill x", "headroom proxy"],
            "restart": { "on_crash": true, "backoff_secs": 5, "max_backoff_secs": 60 },
            "health": {
                "url": "http://127.0.0.1:8787/health",
                "interval_secs": 30,
                "timeout_secs": 5,
                "failure_threshold": 3
            }
        });
        let config: ExecConfig = serde_json::from_value(json).unwrap();

        let restart = config.restart.expect("restart parsed");
        assert!(restart.on_crash);
        assert_eq!(restart.backoff_secs, 5);
        assert_eq!(restart.max_backoff_secs, 60);

        let health = config.health.expect("health parsed");
        assert_eq!(health.url.as_deref(), Some("http://127.0.0.1:8787/health"));
        assert_eq!(health.command, None);
        assert_eq!(health.interval_secs, 30);
        assert_eq!(health.failure_threshold, 3);
    }

    /// Omitted restart/health stay None, and a partial restart block fills the
    /// documented defaults (backoff 5/60).
    #[test]
    fn exec_config_restart_health_defaults() {
        let bare: ExecConfig = serde_json::from_value(json!({ "exec": ["x"] })).unwrap();
        assert!(bare.restart.is_none() && bare.health.is_none());

        let partial: ExecConfig =
            serde_json::from_value(json!({ "exec": ["x"], "restart": { "on_crash": true } }))
                .unwrap();
        let restart = partial.restart.unwrap();
        assert_eq!(restart.backoff_secs, 5);
        assert_eq!(restart.max_backoff_secs, 60);
    }

    const ENV_VALUE: &str = "made-up-stanza-env-value-7c1e"; // FIXTURE-NOT-A-SECRET

    /// stanzaenv1117: `env` parses from the host's in-memory config, and its
    /// values never reach Debug (engine logs) or Serialize (any state write).
    #[test]
    fn stanzaenv1117_env_parses_and_never_debugs_or_serializes() {
        let config: ExecConfig = serde_json::from_value(json!({
            "exec": ["x"],
            "env": { "HEX_STANZA_TEST": ENV_VALUE }
        }))
        .unwrap();
        assert_eq!(
            config.env.0.get("HEX_STANZA_TEST").map(String::as_str),
            Some(ENV_VALUE)
        );
        let debug = format!("{config:?} {config:#?}");
        assert!(!debug.contains(ENV_VALUE), "Debug shows the value: {debug}");
        assert!(debug.contains("HEX_STANZA_TEST"), "{debug}");
        let ser = serde_json::to_string(&config).unwrap();
        assert!(!ser.contains(ENV_VALUE), "Serialize holds the value: {ser}");
        assert!(!ser.contains("env"), "{ser}");
        let bare: ExecConfig = serde_json::from_value(json!({ "exec": ["x"] })).unwrap();
        assert!(bare.env.0.is_empty());
    }
}
