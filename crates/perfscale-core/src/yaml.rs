//! YAML parsing for test-definition and config files, validated against a
//! JSON Schema first so errors point at the offending field/path instead of
//! a raw serde error dump.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::step::{RunConfig, Step, TestDef};

/// Where to forward run metrics: the aggregated summary after `perfscale run`
/// finishes, and — with `during_run: true` — cumulative metric snapshots
/// while the run is in progress. See [crate::report].
///
/// Unknown keys are rejected (`deny_unknown_fields`) — a typo'd knob
/// (`duringrun: true`) must fail at load time, not silently disable
/// streaming.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReportConfig {
    /// Base URL of a running `perfscale serve` instance, e.g. `http://localhost:7999`.
    /// May be omitted when the block exists only for `reporters`/`labels`.
    #[serde(default)]
    pub url: String,

    /// Stream metric snapshots during the run (batched POSTs to the same
    /// endpoint), not just the summary at the end. Off by default.
    #[serde(default)]
    pub during_run: bool,

    /// Snapshot/flush interval in milliseconds (default 5000, min 100).
    #[serde(default = "crate::report::default_interval_ms")]
    pub interval_ms: u64,

    /// Flush a batch once it holds this many samples (default 500).
    #[serde(default = "crate::report::default_batch_size")]
    pub batch_size: usize,

    /// CPU gate for during-run shipping: while the host's busy CPU% is at or
    /// above this value batches are held (no POSTs) and snapshots deferred —
    /// queued into the bounded backlog (drop-oldest past `max_pending`),
    /// shipped once the gate opens. `0` disables the gate (default 90);
    /// off-Linux the gate is inert.
    #[serde(default = "crate::report::default_max_cpu_percent")]
    pub max_cpu_percent: f64,

    /// RAM gate: pause delivery at or above this host memory utilization.
    /// `0` disables the gate.
    #[serde(default)]
    pub max_ram_percent: f64,

    /// Disk gate: pause delivery at or above this filesystem utilization.
    /// `0` disables the gate.
    #[serde(default)]
    pub max_disk_percent: f64,

    /// Network gate: pause delivery at or above this combined host throughput
    /// in megabits per second. `0` disables the gate.
    #[serde(default)]
    pub max_network_mbps: f64,

    /// Bounded backlog for the legacy serve stream: overflow drops the
    /// OLDEST snapshot/batch and counts it in
    /// `perfscale_report_dropped_snapshots_total` (default 24).
    #[serde(default = "crate::report::default_max_pending")]
    pub max_pending: usize,

    /// End-of-run reporters (issue #9): `[{ use: "std/report/json@v1", with:
    /// { path: out.json } }]` — the same `use:`/`with:` shape as steps.
    /// Validated fail-fast at lint and before the run starts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reporters: Vec<crate::report::ReporterConfig>,

    /// User labels stamped on the report's run identity.
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub labels: serde_json::Map<String, serde_json::Value>,
}

impl Default for ReportConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            during_run: false,
            interval_ms: crate::report::default_interval_ms(),
            batch_size: crate::report::default_batch_size(),
            max_cpu_percent: crate::report::default_max_cpu_percent(),
            max_ram_percent: 0.0,
            max_disk_percent: 0.0,
            max_network_mbps: 0.0,
            max_pending: crate::report::default_max_pending(),
            reporters: Vec::new(),
            labels: serde_json::Map::new(),
        }
    }
}

impl ReportConfig {
    /// Fold the config-file block into the engine's run-level report config.
    pub fn to_run_config(&self) -> crate::report::ReportRunConfig {
        crate::report::ReportRunConfig {
            url: if self.url.is_empty() {
                None
            } else {
                Some(self.url.clone())
            },
            during_run: self.during_run,
            interval_ms: self.interval_ms,
            batch_size: self.batch_size,
            max_cpu_percent: self.max_cpu_percent,
            max_ram_percent: self.max_ram_percent,
            max_disk_percent: self.max_disk_percent,
            max_network_mbps: self.max_network_mbps,
            max_pending: self.max_pending,
            reporters: self.reporters.clone(),
            labels: self.labels.clone(),
        }
    }
}

/// One STUN/TURN server entry of the `webrtc:` config block (RFC 007).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WebRtcIceServer {
    /// Server URIs, e.g. `["stun:stun.l.google.com:19302"]` or
    /// `["turn:turn.example.com:3478"]`.
    pub urls: Vec<String>,

    /// TURN username (omit for STUN-only servers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,

    /// TURN credential (omit for STUN-only servers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

/// WebRTC media-plane configuration (`webrtc:`, RFC 007) — consumed by the
/// pro `pro/webrtc-*` action module. Declaring the block on a build without
/// the pro module is a configuration error.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WebRtcConfig {
    /// STUN/TURN servers for ICE. Default (when absent):
    /// `[stun:stun.l.google.com:19302]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ice_servers: Option<Vec<WebRtcIceServer>>,

    /// Optional guardrail on concurrent peer connections per engine
    /// instance: new connects fail fast with a clear error once reached.
    /// Absent = unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_peer_connections: Option<u32>,
}

/// Top-level `-c config.yaml` document.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default)]
pub struct ConfigFile {
    /// Base document to inherit from — a relative path, an `http(s)://` URL,
    /// or `{ git, ref, file }`. The base loads first (recursively), then this
    /// document deep-merges on top: objects merge, scalars/arrays here win.
    /// Remote sources require the caller's `--allow-remote-import`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import: Option<crate::import::ImportSpec>,

    #[serde(flatten)]
    pub run: RunConfig,
    pub report: Option<ReportConfig>,

    /// Value-generator libraries for `${alias.fn(...)}` tokens (RFC 005).
    /// Concatenates with the test file's and with imported documents'
    /// declarations; a duplicate alias is a validation error. Every entry
    /// must declare `capabilities:` (`[]` for no grants); non-empty grants
    /// require `allow_library_capabilities: true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub libraries: Option<Vec<crate::library::LibraryRef>>,

    /// Setup steps run **once** before the load starts (not per VU iteration).
    /// Each step's `outputs` is exposed to test steps under the `config`
    /// namespace, e.g. a `before` step with `outputs: fix_config` is read in a
    /// test as `${{ config.fix_config.<field> }}`. If any setup step fails, the
    /// run aborts before spawning VUs.
    #[serde(default)]
    pub before: Vec<Step>,

    /// Teardown steps run **once** after the load stops — on a normal finish,
    /// on a failed run, on a failed `before`, and on Ctrl-C/SIGTERM alike.
    /// They see `${{ config.* }}` and `${{ vars.* }}` like test steps do.
    /// Unlike `before`, a failing teardown step is logged but does not abort
    /// the remaining steps (best-effort cleanup).
    #[serde(default)]
    pub after: Vec<Step>,

    /// Static variables exposed to `before` and test steps under the `vars`
    /// namespace, e.g. `${{ vars.region }}`. Values may themselves be objects.
    #[serde(default)]
    pub variables: serde_json::Map<String, serde_json::Value>,

    /// Typed run inputs (issue #11): `${{ inputs.<name> }}` interpolation
    /// targets with `-i key=value` CLI overrides. See [`crate::inputs`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<std::collections::BTreeMap<String, crate::inputs::InputDecl>>,

    /// Library-claimed config extension blocks (issue #10): top-level keys
    /// the static schema does not know land in this catch-all and are
    /// validated — fail-fast — against the claiming libraries'
    /// `config-schema` at lint and run start
    /// ([`crate::library::validate_config_extensions`]). A key no loaded
    /// library claims is the same "unknown config key" error the closed
    /// schema used to produce at parse time.
    #[serde(flatten)]
    pub extensions: serde_json::Map<String, serde_json::Value>,

    /// Shared mutable variables for `std/set_shared_variable@v1` /
    /// `std/get_shared_variable@v1`: a map of name → initial JSON value,
    /// shared by every VU of the run. Declaration is mandatory — a step
    /// referencing an undeclared name (or an op incompatible with the type
    /// inferred from the initial value) fails validation before the run
    /// starts.
    #[serde(default)]
    pub shared_variables: serde_json::Map<String, serde_json::Value>,

    /// WebRTC media-plane configuration (RFC 007). Requires the pro
    /// `pro/webrtc-*` action module; on builds without it, declaring this
    /// block fails validation with a "pro module required" error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webrtc: Option<WebRtcConfig>,
}

/// Parse a test-definition YAML document (`-f test.yaml`).
pub fn parse_test_file(yaml: &str) -> Result<TestDef, String> {
    let test: TestDef = parse_with_schema(yaml, crate::schema::compiled_test_schema())?;
    crate::library::require_explicit_capabilities(test.libraries.as_deref().unwrap_or(&[]))?;
    Ok(test)
}

/// Parse a config YAML document (`-c config.yaml`).
pub fn parse_config_file(yaml: &str) -> Result<ConfigFile, String> {
    let cfg: ConfigFile = parse_with_schema(yaml, crate::schema::compiled_config_schema())?;
    crate::library::require_explicit_capabilities(cfg.libraries.as_deref().unwrap_or(&[]))?;
    require_webrtc_module(&cfg)?;
    Ok(cfg)
}

/// Validate an already-parsed (import-merged) JSON value as a test definition.
pub fn test_from_value(value: serde_json::Value) -> Result<TestDef, String> {
    let test: TestDef = validate_with_schema(value, crate::schema::compiled_test_schema())?;
    crate::library::require_explicit_capabilities(test.libraries.as_deref().unwrap_or(&[]))?;
    Ok(test)
}

/// Validate an already-parsed (import-merged) JSON value as a config document.
pub fn config_from_value(value: serde_json::Value) -> Result<ConfigFile, String> {
    let cfg: ConfigFile = validate_with_schema(value, crate::schema::compiled_config_schema())?;
    crate::library::require_explicit_capabilities(cfg.libraries.as_deref().unwrap_or(&[]))?;
    require_webrtc_module(&cfg)?;
    Ok(cfg)
}

/// Off-agent variant of [`test_from_value`] / [`config_from_value`] for
/// validation-only surfaces (the controlplane BFF validating a stored test
/// at save time): identical checks — schema, `capabilities:` presence — but
/// pro-module gates ([`require_webrtc_module`]) do not fire, because the
/// validating process deliberately registers no pro actions. The agent that
/// later runs the document carries them (and re-validates with the gates on).
pub fn test_from_value_off_agent(value: serde_json::Value) -> Result<TestDef, String> {
    let test: TestDef = validate_with_schema(value, crate::schema::compiled_test_schema())?;
    crate::library::require_explicit_capabilities(test.libraries.as_deref().unwrap_or(&[]))?;
    Ok(test)
}

/// See [`test_from_value_off_agent`].
pub fn config_from_value_off_agent(value: serde_json::Value) -> Result<ConfigFile, String> {
    let cfg: ConfigFile = validate_with_schema(value, crate::schema::compiled_config_schema())?;
    crate::library::require_explicit_capabilities(cfg.libraries.as_deref().unwrap_or(&[]))?;
    Ok(cfg)
}

/// The `webrtc:` block is pro-only: fail loudly on builds without the
/// pro/webrtc module, the same posture as other pro capability gates.
/// "Registered" means a handler for the family's connect action was
/// registered at process start ([`crate::step::actions::action_registered`]).
fn require_webrtc_module(cfg: &ConfigFile) -> Result<(), String> {
    if cfg.webrtc.is_some() && !crate::step::actions::action_registered("pro/webrtc-connect@v1") {
        return Err("the 'webrtc:' config block requires the pro webrtc module (pro/webrtc-* actions) — this build does not include it".into());
    }
    Ok(())
}

fn parse_with_schema<T: serde::de::DeserializeOwned>(
    yaml: &str,
    compiled: &jsonschema::JSONSchema,
) -> Result<T, String> {
    let value: serde_json::Value =
        serde_yaml::from_str(yaml).map_err(|e| format!("invalid YAML: {e}"))?;
    validate_with_schema(value, compiled)
}

fn validate_with_schema<T: serde::de::DeserializeOwned>(
    value: serde_json::Value,
    compiled: &jsonschema::JSONSchema,
) -> Result<T, String> {
    if let Err(errors) = compiled.validate(&value) {
        let messages: Vec<String> = errors
            .map(|e| format!("{} — {e}", e.instance_path))
            .collect();
        return Err(format!(
            "schema validation failed:\n  {}",
            messages.join("\n  ")
        ));
    }

    serde_json::from_value(value).map_err(|e| format!("invalid document: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_test_file() {
        let yaml = r#"
steps:
  - name: ping
    use: std/http@v1
    with:
      method: GET
      url: https://example.com
    check:
      status: 200
"#;
        let test = parse_test_file(yaml).unwrap();
        assert_eq!(test.steps.len(), 1);
        assert_eq!(test.steps[0].action, "std/http@v1");
    }

    #[test]
    fn when_is_an_alias_for_if() {
        let test = parse_test_file("steps:\n  - use: std/log@v1\n    when: '1 == 1'\n").unwrap();
        assert_eq!(test.steps[0].condition.as_deref(), Some("1 == 1"));

        let err =
            parse_test_file("steps:\n  - use: std/log@v1\n    if: '1 == 1'\n    when: '1 == 1'\n")
                .unwrap_err();
        assert!(err.contains("duplicate"), "unexpected error: {err}");
    }

    #[test]
    fn rejects_test_file_missing_use() {
        let yaml = r#"
steps:
  - name: ping
    with:
      url: https://example.com
"#;
        let err = parse_test_file(yaml).unwrap_err();
        assert!(
            err.contains("schema validation failed"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_malformed_yaml() {
        let yaml = "steps: [this is not valid: yaml: at all";
        let err = parse_test_file(yaml).unwrap_err();
        assert!(err.contains("invalid YAML"), "unexpected error: {err}");
    }

    #[test]
    fn rejects_config_with_unknown_key() {
        // The issue-#8 case: a typo'd key in `-c config.yaml` must fail
        // loudly, naming the key, instead of silently changing the load
        // profile. Since issue #10 the top level is open at parse time
        // (library-claimed extension keys are unknowable until libraries
        // load): unknown keys land in `ConfigFile::extensions`, and
        // `validate_config_extensions` — called at lint and run start — is
        // what rejects them, naming the key.
        let cfg = parse_config_file("vus: 2\niterations: 1\n").unwrap();
        assert_eq!(cfg.run.vus, 2);
        assert!(cfg.extensions.contains_key("iterations"));
        let err = crate::library::validate_config_extensions(&cfg.extensions, &[]).unwrap_err();
        assert!(err.contains("iterations"), "key named: {err}");
        // Same for a key that only exists on the wrong nesting level.
        let cfg = parse_config_file("vus: 2\nurl: http://x\n").unwrap();
        let err = crate::library::validate_config_extensions(&cfg.extensions, &[]).unwrap_err();
        assert!(err.contains("url"), "key named: {err}");
    }

    #[test]
    fn rejects_test_file_with_unknown_keys() {
        // A typo'd step key (`output:` for `outputs:`) fails, naming the key.
        let err = parse_test_file("steps:\n  - use: std/log@v1\n    output: resp\n").unwrap_err();
        assert!(err.contains("output"), "key named: {err}");
        // A typo'd top-level key fails too.
        let err = parse_test_file("steps: []\nstep_defaults: {}\n").unwrap_err();
        assert!(err.contains("step_defaults"), "key named: {err}");
    }

    #[test]
    fn rejects_unknown_keys_in_nested_config_blocks() {
        for (yaml, key) in [
            ("report:\n  url: http://x\n  duringrun: true\n", "duringrun"),
            ("gpu:\n  enabled: true\n  interval: 500\n", "interval"),
            (
                "stages:\n  - duration: 30s\n    target: 5\n    ramp: true\n",
                "ramp",
            ),
            (
                "arrival:\n  max_vus: 5\n  rate: 1\n  stages:\n    - duration: 30s\n      rate: 1\n",
                "rate",
            ),
            (
                "libraries:\n  - use: '@std/random@v1'\n    capabilities: []\n    allows: [uuid4]\n",
                "allows",
            ),
        ] {
            let err = parse_config_file(yaml).unwrap_err();
            assert!(err.contains(key), "'{yaml}' → {err}");
        }
    }

    #[test]
    fn parses_config_file_with_defaults() {
        let cfg = parse_config_file("vus: 10\nduration: 30s\n").unwrap();
        assert_eq!(cfg.run.vus, 10);
        assert_eq!(cfg.run.duration, "30s");
        assert!(cfg.report.is_none());
    }

    #[test]
    fn parses_config_file_with_report() {
        let yaml = "vus: 5\nduration: 1m\nreport:\n  url: http://localhost:7999\n";
        let cfg = parse_config_file(yaml).unwrap();
        assert_eq!(cfg.report.unwrap().url, "http://localhost:7999");
    }

    #[test]
    fn report_block_defaults_keep_old_configs_compatible() {
        // A pre-streaming config with only `url` parses with streaming off
        // and all shipper knobs at their defaults.
        let cfg = parse_config_file("report:\n  url: http://localhost:7999\n").unwrap();
        let report = cfg.report.unwrap();
        assert!(!report.during_run);
        assert_eq!(report.interval_ms, 5000);
        assert_eq!(report.batch_size, 500);
        assert_eq!(report.max_cpu_percent, 90.0);
        assert_eq!(report.max_pending, 24);
    }

    #[test]
    fn parses_report_block_with_during_run_fields() {
        let yaml = r#"
report:
  url: http://localhost:7999
  during_run: true
  interval_ms: 2000
  batch_size: 100
  max_cpu_percent: 75.5
  max_ram_percent: 80
  max_disk_percent: 85
  max_network_mbps: 100
  max_pending: 8
"#;
        let cfg = parse_config_file(yaml).unwrap();
        let report = cfg.report.unwrap();
        assert!(report.during_run);
        assert_eq!(report.interval_ms, 2000);
        assert_eq!(report.batch_size, 100);
        assert_eq!(report.max_cpu_percent, 75.5);
        assert_eq!(report.max_ram_percent, 80.0);
        assert_eq!(report.max_disk_percent, 85.0);
        assert_eq!(report.max_network_mbps, 100.0);
        assert_eq!(report.max_pending, 8);

        // The mapping into the engine's run config keeps every field.
        let run = report.to_run_config();
        assert_eq!(run.url.as_deref(), Some("http://localhost:7999"));
        assert!(run.during_run);
        assert_eq!(run.interval_ms, 2000);
        assert_eq!(run.batch_size, 100);
        assert_eq!(run.max_cpu_percent, 75.5);
        assert_eq!(run.max_ram_percent, 80.0);
        assert_eq!(run.max_disk_percent, 85.0);
        assert_eq!(run.max_network_mbps, 100.0);
        assert_eq!(run.max_pending, 8);
    }

    #[test]
    fn empty_config_file_uses_run_config_defaults() {
        let cfg = parse_config_file("{}").unwrap();
        assert_eq!(cfg.run.vus, 1);
        assert_eq!(cfg.run.duration, "1m");
    }

    #[test]
    fn rejects_config_with_wrong_field_type() {
        let err = parse_config_file("vus: not-a-number\n").unwrap_err();
        assert!(
            err.contains("schema validation failed"),
            "unexpected error: {err}"
        );
    }

    /// Since issue #9 the `report:` block may exist without `url` — a block
    /// carrying only `reporters`/`labels` (file/HTTP-push reports with no
    /// `perfscale serve` target) is valid.
    #[test]
    fn report_block_without_url_parses_when_it_carries_reporters() {
        let cfg = parse_config_file(
            "report:\n  reporters:\n    - use: std/report/junit@v1\n      with: { path: out.xml }\n",
        )
        .unwrap();
        let report = cfg.report.expect("report block parsed");
        assert!(report.url.is_empty());
        assert_eq!(report.reporters.len(), 1);
        let run = report.to_run_config();
        assert_eq!(run.url, None, "empty url maps to None");
        assert_eq!(run.reporters.len(), 1);
    }

    #[test]
    fn cached_schema_still_rejects_after_successful_parse() {
        // The compiled schema is cached process-wide; a warmed cache must not
        // make later invalid documents pass, in either order.
        let valid = "vus: 10\nduration: 30s\n";
        let invalid = "vus: not-a-number\n";
        parse_config_file(valid).unwrap();
        assert!(parse_config_file(invalid).is_err());
        assert!(parse_config_file(invalid).is_err());
        parse_config_file(valid).unwrap();

        let valid_test = "steps:\n  - use: std/log@v1\n    with: { message: hi }\n";
        let invalid_test = "steps: not-a-list\n";
        parse_test_file(valid_test).unwrap();
        assert!(parse_test_file(invalid_test).is_err());
        assert!(parse_test_file(invalid_test).is_err());
        parse_test_file(valid_test).unwrap();
    }

    #[test]
    fn rejects_test_file_with_wrong_steps_type() {
        let err = parse_test_file("steps: not-a-list\n").unwrap_err();
        assert!(
            err.contains("schema validation failed"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_test_file_with_no_steps_key() {
        let err = parse_test_file("name: whoops\n").unwrap_err();
        assert!(
            err.contains("schema validation failed"),
            "unexpected error: {err}"
        );
    }

    /// `${{ ... }}` placeholders (GitHub-Actions-style) must survive YAML
    /// parsing verbatim — quoted or plain — so the runtime interpolator
    /// receives them untouched.
    #[test]
    fn placeholders_survive_yaml_parsing_verbatim() {
        let yaml = r#"
steps:
  - use: std/http@v1
    with:
      url: "https://api.example.com/users/${{ login.body }}"
      headers:
        authorization: Bearer ${{ login.body }}
    check:
      body_contains: "${{ login.body }}"
    outputs: user
"#;
        let test = parse_test_file(yaml).unwrap();
        let with = test.steps[0].with.as_ref().unwrap();
        assert_eq!(
            with["url"],
            "https://api.example.com/users/${{ login.body }}"
        );
        assert_eq!(with["headers"]["authorization"], "Bearer ${{ login.body }}");
        assert_eq!(
            test.steps[0].check.as_ref().unwrap()["body_contains"],
            "${{ login.body }}"
        );
    }

    #[test]
    fn parses_test_file_with_every_builtin_action() {
        let yaml = r#"
steps:
  - use: std/http@v1
    with: { url: https://example.com }
    outputs: resp
  - use: std/check@v1
    with: { on: resp, status: 200 }
  - use: std/sleep@v1
    with: { ms: 5 }
  - use: std/log@v1
    with: { message: done }
"#;
        let test = parse_test_file(yaml).unwrap();
        assert_eq!(test.steps.len(), 4);
        assert_eq!(test.steps[0].outputs.as_deref(), Some("resp"));
    }

    #[test]
    fn config_file_round_trips_through_serde() {
        let cfg = ConfigFile {
            import: None,
            run: RunConfig {
                vus: 7,
                duration: "2m".into(),
                ..Default::default()
            },
            report: Some(ReportConfig {
                url: "http://localhost:7999".into(),
                ..ReportConfig::default()
            }),
            libraries: None,
            before: Vec::new(),
            after: Vec::new(),
            variables: serde_json::Map::new(),
            inputs: None,
            extensions: serde_json::Map::new(),
            shared_variables: serde_json::Map::new(),
            webrtc: None,
        };
        let json = serde_json::to_value(&cfg).unwrap();
        let back: ConfigFile = serde_json::from_value(json).unwrap();
        assert_eq!(back.run.vus, 7);
        assert_eq!(back.report.unwrap().url, "http://localhost:7999");
    }

    #[test]
    fn parses_config_with_before_and_variables() {
        let yaml = r#"
vus: 50
variables:
  region: eu
  retries: 3
before:
  - uses: std/http@v1
    with:
      url: https://example.com/token
    outputs: auth
"#;
        let cfg = parse_config_file(yaml).unwrap();
        assert_eq!(cfg.run.vus, 50);
        assert_eq!(cfg.variables["region"], "eu");
        assert_eq!(cfg.variables["retries"], 3);
        assert_eq!(cfg.before.len(), 1);
        // `uses:` alias resolves to the same action field as `use:`.
        assert_eq!(cfg.before[0].action, "std/http@v1");
        assert_eq!(cfg.before[0].outputs.as_deref(), Some("auth"));
    }

    #[test]
    fn parses_config_with_shared_variables() {
        let yaml = r#"
vus: 4
shared_variables:
  pending_orders: []
  approved_count: 0
"#;
        let cfg = parse_config_file(yaml).unwrap();
        assert_eq!(
            cfg.shared_variables["pending_orders"],
            serde_json::json!([])
        );
        assert_eq!(cfg.shared_variables["approved_count"], 0);
        // Absent by default, and wire-compatible with older configs.
        let cfg = parse_config_file("vus: 1\n").unwrap();
        assert!(cfg.shared_variables.is_empty());
    }

    #[test]
    fn config_without_before_or_variables_defaults_empty() {
        let cfg = parse_config_file("vus: 3\n").unwrap();
        assert!(cfg.before.is_empty());
        assert!(cfg.after.is_empty());
        assert!(cfg.variables.is_empty());
    }

    #[test]
    fn parses_config_with_after_section() {
        let yaml = r#"
vus: 10
after:
  - name: stop-keeper
    uses: std/kill_process@v1
    with:
      name: keeper
"#;
        let cfg = parse_config_file(yaml).unwrap();
        assert_eq!(cfg.after.len(), 1);
        assert_eq!(cfg.after[0].action, "std/kill_process@v1");
        assert_eq!(cfg.after[0].name.as_deref(), Some("stop-keeper"));
        assert_eq!(cfg.after[0].with.as_ref().unwrap()["name"], "keeper");
    }

    #[test]
    fn after_step_pro_action_survives_schema_validation() {
        // pro/* actions are registered at runtime; the config schema must not
        // reject an after step that uses one.
        let yaml = r#"
after:
  - uses: pro/fix-close@v1
    with:
      host: example.com
"#;
        let cfg = parse_config_file(yaml).unwrap();
        assert_eq!(cfg.after[0].action, "pro/fix-close@v1");
    }

    #[test]
    fn parses_allow_process_actions_flag() {
        let cfg = parse_config_file("allow_process_actions: true\n").unwrap();
        assert!(cfg.run.allow_process_actions);
        // Fail-closed default.
        let cfg = parse_config_file("vus: 1\n").unwrap();
        assert!(!cfg.run.allow_process_actions);
    }

    #[test]
    fn parses_libraries_in_config_and_test() {
        let cfg = parse_config_file(
            "allow_library_capabilities: true\nseed: 42\nlibraries:\n  - use: '@std/random@v1'\n    capabilities: []\n  - use: '@std/random@v1'\n    as: ids\n    capabilities: []\n",
        )
        .unwrap();
        assert!(cfg.run.allow_library_capabilities);
        assert_eq!(cfg.run.seed, Some(42));
        let libs = cfg.libraries.unwrap();
        assert_eq!(libs.len(), 2);
        assert_eq!(libs[0].use_, "@std/random@v1");
        assert!(libs[0].r#as.is_none());
        assert_eq!(libs[1].r#as.as_deref(), Some("ids"));

        let test = parse_test_file(
            "libraries:\n  - use: '@std/random@v1'\n    capabilities: []\n    with: { locale: en }\nsteps:\n  - use: std/log@v1\n    with: { message: hi }\n",
        )
        .unwrap();
        let libs = test.libraries.unwrap();
        assert_eq!(libs[0].with.as_ref().unwrap()["locale"], "en");

        // Fail-closed defaults stay wire-compatible.
        let cfg = parse_config_file("vus: 1\n").unwrap();
        assert!(!cfg.run.allow_library_capabilities);
        assert!(cfg.run.seed.is_none());
        assert!(cfg.libraries.is_none());
    }

    #[test]
    fn library_entry_without_capabilities_key_is_rejected_at_load() {
        // Config and test documents share the check and the message.
        for yaml in [
            "libraries:\n  - use: '@std/random@v1'\n",
            "libraries:\n  - use: '@std/random@v1'\n    capabilities: []\n  - use: './x.wasm'\n",
        ] {
            let err = parse_config_file(yaml).unwrap_err();
            assert!(
                err.contains("missing `capabilities:` — declare `capabilities: []` explicitly if the library needs no grants (omitting the key is no longer allowed)"),
                "config → {err}"
            );
            let err = parse_test_file(&format!(
                "{yaml}steps:\n  - use: std/log@v1\n    with: {{ message: hi }}\n"
            ))
            .unwrap_err();
            assert!(err.contains("missing `capabilities:`"), "test → {err}");
        }
        // Import-merged documents go through the same check.
        let value = serde_json::json!({"libraries": [{"use": "@std/random@v1"}]});
        let err = config_from_value(value).unwrap_err();
        assert!(err.contains("missing `capabilities:`"), "{err}");
    }

    #[test]
    fn parses_capability_grants_as_strings_or_net_objects() {
        let yaml = "allow_library_capabilities: true\nlibraries:\n  - use: '@std/random@v1'\n    capabilities: [fs, clock, { net: ['api.example.com', '*.internal'] }]\n";
        let cfg = parse_config_file(yaml).unwrap();
        let caps = cfg.libraries.unwrap().remove(0).capabilities.unwrap();
        assert_eq!(caps.len(), 3);
        assert!(matches!(&caps[2], crate::library::Capability::Net { net } if net.len() == 2));
    }

    #[test]
    fn test_step_accepts_uses_alias() {
        let yaml = r#"
steps:
  - uses: std/log@v1
    with: { message: hi }
"#;
        let test = parse_test_file(yaml).unwrap();
        assert_eq!(test.steps[0].action, "std/log@v1");
    }

    #[test]
    fn step_with_neither_use_nor_uses_is_rejected() {
        let yaml = r#"
steps:
  - with: { message: hi }
"#;
        let err = parse_test_file(yaml).unwrap_err();
        assert!(
            err.contains("schema validation failed"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn before_step_pro_action_survives_schema_validation() {
        // pro/* actions are registered at runtime; the config schema must not
        // reject a before step that uses one.
        let yaml = r#"
vus: 10
before:
  - uses: pro/fix-config@v1
    with:
      host: example.com
      port: 1111
    outputs: fix_config
"#;
        let cfg = parse_config_file(yaml).unwrap();
        assert_eq!(cfg.before[0].action, "pro/fix-config@v1");
    }

    #[test]
    fn config_file_default_has_no_report() {
        let cfg = ConfigFile::default();
        assert_eq!(cfg.run.vus, 1);
        assert!(cfg.report.is_none());
    }

    #[test]
    fn parses_gpu_section_with_defaults() {
        let yaml = r#"
vus: 4
gpu:
  enabled: true
"#;
        let cfg = parse_config_file(yaml).unwrap();
        let gpu = cfg.run.gpu.expect("gpu section parsed");
        assert!(gpu.enabled);
        assert_eq!(gpu.interval_ms, 1000);
        assert_eq!(gpu.source, "nvidia-smi");
        assert!(gpu.dcgm_url.is_none());
        assert!(gpu.devices.is_none());
    }

    #[test]
    fn parses_gpu_section_full() {
        let yaml = r#"
gpu:
  enabled: true
  interval_ms: 500
  source: dcgm
  dcgm_url: http://10.0.0.5:9400/metrics
  devices: [0, 1]
"#;
        let cfg = parse_config_file(yaml).unwrap();
        let gpu = cfg.run.gpu.expect("gpu section parsed");
        assert_eq!(gpu.interval_ms, 500);
        assert_eq!(gpu.source, "dcgm");
        assert_eq!(
            gpu.dcgm_url.as_deref(),
            Some("http://10.0.0.5:9400/metrics")
        );
        assert_eq!(gpu.devices, Some(vec![0, 1]));
    }

    #[test]
    fn config_without_gpu_has_none_and_stays_off_the_wire() {
        let cfg = parse_config_file("vus: 2\n").unwrap();
        assert!(cfg.run.gpu.is_none());
        // Wire-compatible: absent key deserializes, None never serializes
        // (perfscaled embeds RunConfig).
        let json = serde_json::to_value(RunConfig::default()).unwrap();
        assert!(json.get("gpu").is_none());
    }

    #[test]
    fn rejects_gpu_section_with_wrong_types() {
        for bad in [
            "gpu: yes\n",                                 // not an object
            "gpu:\n  enabled: yes please\n",              // enabled not a bool
            "gpu:\n  enabled: true\n  interval_ms: -5\n", // negative interval
            "gpu:\n  enabled: true\n  devices: zero\n",   // devices not a list
        ] {
            let err = parse_config_file(bad).unwrap_err();
            assert!(
                err.contains("schema validation failed"),
                "'{bad}' → unexpected error: {err}"
            );
        }
    }

    #[test]
    fn config_without_webrtc_has_none_and_stays_off_the_wire() {
        let cfg = parse_config_file("vus: 2\n").unwrap();
        assert!(cfg.webrtc.is_none());
        // Wire-compatible: absent key deserializes, None never serializes —
        // same guarantee as the `gpu:` block (perfscaled embeds run config
        // shapes and older consumers must not see a new key).
        let json = serde_json::to_value(ConfigFile::default()).unwrap();
        assert!(json.get("webrtc").is_none());
    }

    #[test]
    fn webrtc_block_round_trips_through_serde() {
        // Shape test via serde only — the pro-module gate lives in the parse
        // entry points, not in Deserialize.
        let cfg: ConfigFile = serde_json::from_value(serde_json::json!({
            "vus": 1,
            "webrtc": {
                "ice_servers": [
                    { "urls": ["turn:turn.example.com:3478"],
                      "username": "u", "credential": "p" },
                    { "urls": ["stun:stun.l.google.com:19302"] }
                ],
                "max_peer_connections": 500
            }
        }))
        .unwrap();
        let json = serde_json::to_value(&cfg).unwrap();
        let back: ConfigFile = serde_json::from_value(json).unwrap();
        assert_eq!(back.webrtc.unwrap().max_peer_connections, Some(500));

        let webrtc = cfg.webrtc.expect("webrtc section parsed");
        let servers = webrtc.ice_servers.unwrap();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].urls, ["turn:turn.example.com:3478"]);
        assert_eq!(servers[0].username.as_deref(), Some("u"));
        assert_eq!(servers[0].credential.as_deref(), Some("p"));
        assert!(servers[1].username.is_none());
        assert!(servers[1].credential.is_none());
        assert_eq!(webrtc.max_peer_connections, Some(500));
    }

    #[test]
    fn webrtc_block_without_the_pro_module_is_a_clear_error() {
        // OSS build: nothing registers a `pro/webrtc-connect@v1` handler, so
        // declaring the block must fail at load with the exact gate message.
        // (The registered-handler case is covered by an integration test —
        // the action registry is process-global, so one binary cannot test
        // both states.)
        let yaml = "webrtc:\n  max_peer_connections: 10\n";
        let err = parse_config_file(yaml).unwrap_err();
        assert_eq!(
            err,
            "the 'webrtc:' config block requires the pro webrtc module (pro/webrtc-* actions) — this build does not include it"
        );
        // Import-merged documents go through the same gate.
        let err = config_from_value(serde_json::json!({"webrtc": {}})).unwrap_err();
        assert!(err.contains("requires the pro webrtc module"), "{err}");
    }
}
