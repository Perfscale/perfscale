//! YAML linting for test-definition and config files.
//!
//! Goes beyond schema validation: every issue carries *where* it is, *what*
//! is wrong, and — where we can tell — *what to use instead* (including
//! did-you-mean suggestions for typo'd field names, which plain schema
//! validation cannot express because unknown fields are legal for forward
//! compatibility at run time).

use serde_json::Value;

/// One problem found in a document.
#[derive(Debug, Clone, PartialEq)]
pub struct LintIssue {
    /// JSON-pointer-ish location, e.g. `/steps/0` or `(file)`.
    pub location: String,
    /// What is wrong.
    pub problem: String,
    /// What to use instead, when we can tell.
    pub suggestion: Option<String>,
}

/// Which schema a document should be linted against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocKind {
    Test,
    Config,
}

/// Guess the document kind: a mapping with a `steps` key is a test
/// definition, anything else is treated as a config.
pub fn detect_kind(yaml: &str) -> DocKind {
    match serde_yaml::from_str::<Value>(yaml) {
        Ok(v) if v.get("steps").is_some() => DocKind::Test,
        _ => DocKind::Config,
    }
}

/// Lint a document. Empty result = valid.
pub fn lint(yaml: &str, kind: DocKind) -> Vec<LintIssue> {
    let value: Value = match serde_yaml::from_str(yaml) {
        Ok(v) => v,
        Err(e) => return vec![invalid_yaml_issue(&e)],
    };
    lint_value(&value, kind, None).0
}

fn invalid_yaml_issue(e: &serde_yaml::Error) -> LintIssue {
    LintIssue {
        location: "(file)".into(),
        problem: format!("invalid YAML: {e}"),
        suggestion: Some(
            "check indentation and quoting — every step list item starts with `- `".into(),
        ),
    }
}

/// Lint several documents of one command together (RFC 009): `libraries:`
/// declared in ANY document are visible to every document's
/// `lib/<alias>/<step>` steps and `${alias.fn(...)}` tokens — the runtime
/// concatenates the declarations (config + test), so linting a test against
/// only its own libraries would report false unknown aliases. Returns
/// `(issues, warnings)` per document, in input order. Components load once
/// for the whole set, not once per document.
pub fn lint_multi(docs: &[(String, DocKind)]) -> Vec<(Vec<LintIssue>, Vec<String>)> {
    let parsed: Vec<Result<Value, LintIssue>> = docs
        .iter()
        .map(|(yaml, _)| serde_yaml::from_str(yaml).map_err(|e| invalid_yaml_issue(&e)))
        .collect();

    // One combined validation of every declared library (the runtime's
    // concatenation semantics). The gate posture mirrors the per-document
    // rule: a test document lints with the capability gates open (the config
    // it will run with is unknown); a config enforces its own keys.
    let any_test = docs.iter().any(|(_, k)| *k == DocKind::Test);
    let gate = |key: &str| {
        any_test
            || parsed
                .iter()
                .flatten()
                .any(|v| v.get(key).and_then(Value::as_bool).unwrap_or(false))
    };
    let mut refs = Vec::new();
    for value in parsed.iter().flatten() {
        if let Some(entries) = value.get("libraries").and_then(|v| v.as_array()) {
            for e in entries {
                if let Ok(r) = serde_json::from_value::<crate::library::LibraryRef>(e.clone()) {
                    refs.push(r);
                }
            }
        }
    }
    let combined: Result<ResolvedProviders, String> = if refs.is_empty() {
        Ok(Vec::new())
    } else {
        crate::library::validate_libraries_with_policy(
            &refs,
            gate("allow_library_capabilities"),
            gate("allow_process_actions"),
            None,
        )
        .map(|resolved| {
            resolved
                .into_iter()
                .map(|r| (r.alias, r.provider, r.rules))
                .collect()
        })
    };

    docs.iter()
        .enumerate()
        .map(|(i, (_, kind))| {
            let value = match &parsed[i] {
                Ok(v) => v,
                Err(issue) => return (vec![issue.clone()], Vec::new()),
            };
            let (mut issues, mut warnings) = lint_value(value, *kind, combined.as_ref().ok());
            // A combined declaration failure lands at /libraries of every
            // document that declares libraries (the run would fail on it).
            if let Err(msg) = &combined {
                if value.get("libraries").is_some() {
                    issues.push(LintIssue {
                        location: "/libraries".into(),
                        problem: msg.clone(),
                        suggestion: None,
                    });
                }
            }
            if *kind == DocKind::Config {
                warnings.extend(profile_warnings(value));
            }
            (issues, warnings)
        })
        .collect()
}

/// The per-document pass. `shared` providers come from [`lint_multi`]'s
/// combined library resolution; `None` resolves the document's own
/// `libraries:` (the single-document behavior).
fn lint_value(
    value: &Value,
    kind: DocKind,
    shared: Option<&ResolvedProviders>,
) -> (Vec<LintIssue>, Vec<String>) {
    let mut issues = Vec::new();
    schema_issues(value, kind, &mut issues);
    match kind {
        DocKind::Test => lint_test_fields(value, &mut issues),
        DocKind::Config => lint_config_fields(value, &mut issues),
    }
    let (lib_issues, token_warnings, providers) = match shared {
        Some(providers) => {
            let (i, w) = scan_tokens_with(value, kind, providers);
            (i, w, providers.clone())
        }
        None => library_checks(value, kind),
    };
    issues.extend(lib_issues);
    lint_lib_step_refs(value, kind, &providers, &mut issues);
    if kind == DocKind::Config {
        lint_inputs(value, &mut issues);
        lint_config_extensions(value, &providers, &mut issues);
    }
    (issues, token_warnings)
}

/// The config-only load-profile advisory (moved out of `lint_warnings` so
/// the multi-document pass reuses it).
fn profile_warnings(value: &Value) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(map) = value.as_object() {
        let has_profile = map.contains_key("stages") || map.contains_key("arrival");
        let has_fixed = map.contains_key("vus") || map.contains_key("duration");
        if has_profile && has_fixed {
            warnings.push(
                "`stages`/`arrival` override `vus`/`duration` — the fixed fields are ignored; remove them to avoid confusion"
                    .into(),
            );
        }
    }
    warnings
}

/// The `inputs:` block (issue #11): the shape is enforced by the config
/// schema; semantics (bounds, options, defaults) fail lint here.
fn lint_inputs(value: &Value, issues: &mut Vec<LintIssue>) {
    let Some(inputs) = value.get("inputs") else {
        return;
    };
    let Ok(decls) = serde_json::from_value::<
        std::collections::BTreeMap<String, crate::inputs::InputDecl>,
    >(inputs.clone()) else {
        return; // the schema pass flags the malformed shape
    };
    if let Err(msg) = crate::inputs::validate_inputs(&decls) {
        issues.push(LintIssue {
            location: "/inputs".into(),
            problem: msg,
            suggestion: None,
        });
    }
}

/// Config extension keys (issue #10): every top-level key the engine does
/// not know must be claimed by a loaded library's `config-schema` export,
/// and the block must satisfy that library's schema. This is also the #8
/// typo guard's home: the schema's top level opened for extensions, so
/// unknown-key strictness is enforced here (and at run start).
fn lint_config_extensions(
    value: &Value,
    providers: &ResolvedProviders,
    issues: &mut Vec<LintIssue>,
) {
    let Some(map) = value.as_object() else {
        return;
    };
    let extensions: serde_json::Map<String, Value> = map
        .iter()
        .filter(|(k, _)| !CONFIG_TOP_FIELDS.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if extensions.is_empty() {
        return;
    }
    for (key, value) in &extensions {
        let claimed = providers
            .iter()
            .find_map(|(_, p, _)| p.config_schema().filter(|(k, _)| *k == key.as_str()));
        match claimed {
            None => issues.push(LintIssue {
                location: "(root)".into(),
                problem: format!("unknown field '{key}'"),
                suggestion: did_you_mean(key, &CONFIG_TOP_FIELDS).or_else(|| {
                    Some(format!(
                        "valid fields here: {}; extension keys are claimed by a loaded library's config-schema (issue #10)",
                        CONFIG_TOP_FIELDS.join(", ")
                    ))
                }),
            }),
            Some((_, schema)) => {
                let compiled = match jsonschema::JSONSchema::compile(schema) {
                    Ok(c) => c,
                    Err(e) => {
                        issues.push(LintIssue {
                            location: format!("/{key}"),
                            problem: format!(
                                "the claiming library's schema does not compile: {e}"
                            ),
                            suggestion: None,
                        });
                        continue;
                    }
                };
                let outcome = compiled.validate(value).map_err(|errors| {
                    errors.map(|e| e.to_string()).collect::<Vec<_>>().join("; ")
                });
                if let Err(details) = outcome {
                    issues.push(LintIssue {
                        location: format!("/{key}"),
                        problem: format!(
                            "config key '{key}' does not match the library's schema: {details}"
                        ),
                        suggestion: None,
                    });
                }
            }
        }
    }
}

/// Network pass for `std/graphql@v1` steps, run by `perfscale lint` after the
/// offline checks: fetch each endpoint's schema via introspection and
/// validate the step's literal query against it — the same gate the run
/// itself applies. Steps with a `schema_file` are validated against the local
/// SDL instead; that part is offline by nature and runs even when `offline`
/// is set (only introspection fetching is skipped then).
///
/// Returns `(issues, notes)`: notes are advisory lines for endpoints that
/// could not be introspected (target down, introspection disabled) and never
/// affect the lint exit code. Interpolated `${{ … }}` values skip the step —
/// they resolve only at run time.
pub async fn lint_graphql_remote(yaml: &str, offline: bool) -> (Vec<LintIssue>, Vec<String>) {
    use crate::step::graphql::{
        introspect_schema, schema_from_sdl, validate_against_schema, GraphqlSchema,
    };

    let mut issues = Vec::new();
    let mut notes = Vec::new();
    let Ok(value) = serde_yaml::from_str::<Value>(yaml) else {
        return (issues, notes);
    };
    let Some(steps) = value.get("steps").and_then(|s| s.as_array()) else {
        return (issues, notes);
    };

    fn literal<'a>(with: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
        with.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.contains("${{"))
    }

    let client = reqwest::Client::new();
    // One fetch per endpoint URL, shared across steps of the file.
    let mut schemas: std::collections::HashMap<String, Option<GraphqlSchema>> =
        std::collections::HashMap::new();

    for (i, step) in steps.iter().enumerate() {
        let action = step
            .get("use")
            .or_else(|| step.get("uses"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !matches!(action, "std/graphql@v1" | "graphql") {
            continue;
        }
        let Some(with) = step.get("with").and_then(Value::as_object) else {
            continue;
        };

        // The document under lint: inline `query`, or the `query_file` read
        // from disk (relative to the lint process CWD, as at run time).
        let query = match literal(with, "query") {
            Some(q) => Some(q.to_string()),
            None => match literal(with, "query_file") {
                Some(path) => match std::fs::read_to_string(path) {
                    Ok(q) => Some(q),
                    Err(e) => {
                        notes.push(format!("/steps/{i}: cannot read query_file '{path}': {e}"));
                        None
                    }
                },
                None => None,
            },
        };

        // SDL source: fully offline validation.
        if let Some(path) = literal(with, "schema_file") {
            match std::fs::read_to_string(path)
                .map_err(|e| e.to_string())
                .and_then(|sdl| schema_from_sdl(&sdl))
            {
                Ok(schema) => {
                    if let Some(q) = &query {
                        if let Err(msg) = validate_against_schema(&schema, q) {
                            issues.push(LintIssue {
                                location: format!("/steps/{i}/with/query"),
                                problem: format!("query fails schema validation: {msg}"),
                                suggestion: None,
                            });
                        }
                    }
                }
                Err(msg) => issues.push(LintIssue {
                    location: format!("/steps/{i}/with/schema_file"),
                    problem: format!("schema_file '{path}': {msg}"),
                    suggestion: Some("expected a valid GraphQL SDL file".into()),
                }),
            }
            continue;
        }

        if with.get("introspection").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        if offline {
            continue;
        }
        let Some(url) = literal(with, "url") else {
            continue;
        };

        let schema = match schemas.get(url) {
            Some(s) => s.clone(),
            None => {
                let headers: Vec<(String, String)> = with
                    .get("headers")
                    .and_then(Value::as_object)
                    .map(|h| {
                        h.iter()
                            .filter_map(|(k, v)| {
                                v.as_str()
                                    .filter(|s| !s.contains("${{"))
                                    .map(|s| (k.clone(), s.to_string()))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let fetched = introspect_schema(&client, url, &headers, 5_000).await.ok();
                if fetched.is_none() {
                    notes.push(format!(
                        "/steps/{i}: could not introspect {url} — schema validation skipped"
                    ));
                }
                schemas.insert(url.to_string(), fetched.clone());
                fetched
            }
        };

        if let (Some(schema), Some(q)) = (&schema, &query) {
            if let Err(msg) = validate_against_schema(schema, q) {
                issues.push(LintIssue {
                    location: format!("/steps/{i}/with/query"),
                    problem: format!("query fails schema validation: {msg}"),
                    suggestion: None,
                });
            }
        }
    }
    (issues, notes)
}

// ---------------------------------------------------------------------------
// Schema validation → issues with suggestions
// ---------------------------------------------------------------------------

fn schema_issues(value: &Value, kind: DocKind, issues: &mut Vec<LintIssue>) {
    let compiled = match kind {
        DocKind::Test => crate::schema::compiled_test_schema(),
        DocKind::Config => crate::schema::compiled_config_schema(),
    };

    let collected: Vec<(String, String)> = match compiled.validate(value) {
        Ok(()) => Vec::new(),
        Err(errors) => errors
            .map(|e| (e.instance_path.to_string(), e.to_string()))
            .collect(),
    };

    for (path, problem) in collected {
        let location = if path.is_empty() {
            "(root)".to_string()
        } else {
            path
        };
        let suggestion = schema_error_suggestion(&problem);
        issues.push(LintIssue {
            location,
            problem,
            suggestion,
        });
    }
}

fn schema_error_suggestion(problem: &str) -> Option<String> {
    // A step missing both `use` and `uses` fails the `anyOf` on the Step
    // definition (see `schema::relax_step_aliases`); the older wording was
    // `"use" is a required property`.
    if problem.contains("\"use\" is a required property") || problem.contains("anyOf") {
        Some("every step must name an action: `use: std/http@v1` (or the `uses:` alias) — `std/http@v1`, `std/graphql@v1`, `std/tcp@v1`, `std/udp@v1`, `std/pubsub@v1`, `std/llm@v1`, `std/ws@v1`, `std/ws-connect@v1`, `std/ws-send@v1`, `std/ws-recv@v1`, `std/ws-ping@v1`, `std/ws-close@v1`, `std/grpc@v1`, `std/grpc-connect@v1`, `std/grpc-call@v1`, `std/grpc-stream-open@v1`, `std/grpc-stream-send@v1`, `std/grpc-stream-recv@v1`, `std/grpc-stream-close@v1`, `std/db-connect@v1`, `std/db-query@v1`, `std/db-tx-begin@v1`, `std/db-tx-commit@v1`, `std/db-tx-rollback@v1`, `std/db-close@v1`, `std/db-tpcab-init@v1`, `std/db-tpcab@v1`, `std/check@v1`, `std/random@v1`, `std/sleep@v1`, `std/log@v1`, `std/file-read@v1`, `std/read-json@v1`, `std/pick@v1`, `std/file-write@v1`, `std/child_process@v1`, `std/kill_process@v1`, `std/thresholds@v1`, `std/set_shared_variable@v1`, or `std/get_shared_variable@v1`".into())
    } else if problem.contains("\"steps\" is a required property") {
        Some("a test definition is a mapping with a `steps:` list at the top level".into())
    } else if problem.contains("\"url\" is a required property") {
        Some("`report:` needs a `url:` pointing at a running `perfscale serve`, e.g. `url: http://localhost:7999`".into())
    } else if problem.contains("is not of type \"integer\"") {
        Some("use a plain number, e.g. `vus: 10`".into())
    } else if problem.contains("is not of type \"string\"") {
        Some("quote the value if it contains special characters, e.g. `duration: \"30s\"`".into())
    } else if problem.contains("is not of type \"array\"") {
        Some("`steps:` is a list — each entry starts with `- `".into())
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Unknown / typo'd fields (beyond what the schema rejects)
// ---------------------------------------------------------------------------

const TEST_TOP_FIELDS: [&str; 2] = ["steps", "libraries"];
const STEP_FIELDS: [&str; 13] = [
    "name",
    "use",
    "uses",
    "with",
    "check",
    "outputs",
    "severity",
    "message",
    "if",
    "when",
    "labels",
    "abort_on_fail",
    "http_debug",
];
const CONFIG_TOP_FIELDS: [&str; 18] = [
    "vus",
    "duration",
    "stages",
    "arrival",
    "gpu",
    "webrtc",
    "report",
    "before",
    "after",
    "variables",
    "shared_variables",
    "allow_file_actions",
    "allow_process_actions",
    "allow_library_capabilities",
    "seed",
    "libraries",
    "inputs",
    "import",
];
const REPORT_FIELDS: [&str; 8] = [
    "url",
    "during_run",
    "interval_ms",
    "batch_size",
    "max_cpu_percent",
    "max_pending",
    "reporters",
    "labels",
];
const REPORTER_FIELDS: [&str; 7] = [
    "use",
    "during_run",
    "interval_ms",
    "labels",
    "max_series",
    "max_samples",
    "with",
];
const REPORTER_WITH_FIELDS: [&str; 12] = [
    "path",
    "url",
    "endpoint",
    "headers",
    "histogram",
    "retry",
    "batch_size",
    "max_pending",
    "final_timeout",
    "max_samples",
    "output",
    "config",
];
const CHECK_FIELDS: [&str; 7] = [
    "on",
    "status",
    "duration_ms_lt",
    "body_contains",
    "message_contains",
    "message_matches",
    "messages_count_gte",
];
const HTTP_WITH_FIELDS: [&str; 10] = [
    "method",
    "url",
    "version",
    "headers",
    "body",
    "timeout",
    "insecure",
    "multipart",
    "pool",
    "source_ips",
];
const GRAPHQL_WITH_FIELDS: [&str; 12] = [
    "url",
    "query",
    "query_file",
    "variables",
    "operation",
    "method",
    "headers",
    "timeout",
    "insecure",
    "introspection",
    "schema_file",
    "pool",
];
const RAW_CONNECT_WITH_FIELDS: [&str; 5] = ["host", "port", "address", "timeout", "scope"];
const RAW_SEND_WITH_FIELDS: [&str; 4] = ["id", "send", "send_base64", "timeout"];
const RAW_RECV_WITH_FIELDS: [&str; 4] = ["id", "read_bytes", "expect", "timeout"];
const RAW_EXCHANGE_WITH_FIELDS: [&str; 6] = [
    "id",
    "send",
    "send_base64",
    "read_bytes",
    "expect",
    "timeout",
];
const RAW_CLOSE_WITH_FIELDS: [&str; 1] = ["id"];

// TCP and UDP share the same `with` fields; `read`/`expect` gate the reply.
const RAW_NET_WITH_FIELDS: [&str; 9] = [
    "host",
    "port",
    "address",
    "send",
    "send_base64",
    "read",
    "read_bytes",
    "expect",
    "timeout",
];
// Shared by std/ws@v1 and std/ws-connect@v1 (the Connection Profile), plus
// per-action extras below.
const WS_PROFILE_FIELDS: [&str; 6] = [
    "connection",
    "url",
    "headers",
    "subprotocols",
    "skipTLSVerify",
    "timeout",
];
const WS_SESSION_WITH_FIELDS: [&str; 7] = [
    "connection",
    "url",
    "headers",
    "subprotocols",
    "skipTLSVerify",
    "timeout",
    "messages",
];
const WS_SEND_WITH_FIELDS: [&str; 6] = [
    "id",
    "send",
    "send_base64",
    "repeat",
    "interval_ms",
    "timeout",
];
const WS_RECV_WITH_FIELDS: [&str; 5] = ["id", "count", "until_contains", "until_json", "timeout"];
const WS_PING_WITH_FIELDS: [&str; 2] = ["id", "timeout"];
const WS_CLOSE_WITH_FIELDS: [&str; 4] = ["id", "code", "reason", "timeout"];
const PUBSUB_WITH_FIELDS: [&str; 5] = ["driver", "subject", "url", "publish", "subscribe"];
const SET_SHARED_VARIABLE_WITH_FIELDS: [&str; 4] = ["driver", "name", "op", "value"];
const GET_SHARED_VARIABLE_WITH_FIELDS: [&str; 5] = ["driver", "name", "op", "wait_for", "extract"];
const LLM_WITH_FIELDS: [&str; 13] = [
    "endpoint",
    "url",
    "model",
    "messages",
    "prompt",
    "prompts",
    "max_tokens",
    "stream",
    "api_key",
    "headers",
    "params",
    "extract",
    "timeout_ms",
];
// Shared by std/grpc@v1 and std/grpc-connect@v1 (the Channel Profile), plus
// per-action extras below.
const GRPC_PROFILE_FIELDS: [&str; 8] = [
    "connection",
    "url",
    "metadata",
    "skipTLSVerify",
    "descriptor_set",
    "reflection",
    "max_recv_size",
    "timeout",
];
const GRPC_UNARY_WITH_FIELDS: [&str; 12] = [
    "connection",
    "url",
    "metadata",
    "skipTLSVerify",
    "descriptor_set",
    "reflection",
    "max_recv_size",
    "timeout",
    "method",
    "payload",
    "payload_base64",
    "expect_status",
];
const GRPC_CALL_WITH_FIELDS: [&str; 7] = [
    "id",
    "method",
    "payload",
    "payload_base64",
    "metadata",
    "expect_status",
    "timeout",
];
const GRPC_STREAM_OPEN_WITH_FIELDS: [&str; 5] =
    ["id", "method", "payload", "payload_base64", "metadata"];
const GRPC_STREAM_SEND_WITH_FIELDS: [&str; 6] = [
    "id",
    "payload",
    "payload_base64",
    "repeat",
    "interval_ms",
    "timeout",
];
const GRPC_STREAM_RECV_WITH_FIELDS: [&str; 5] =
    ["id", "count", "until_contains", "until_json", "timeout"];
const GRPC_STREAM_CLOSE_WITH_FIELDS: [&str; 3] = ["id", "expect_status", "timeout"];
const DB_CONNECT_WITH_FIELDS: [&str; 7] = [
    "driver",
    "dsn",
    "tls",
    "mode",
    "scope",
    "pool_size",
    "timeout_ms",
];
const DB_QUERY_WITH_FIELDS: [&str; 5] = ["id", "query", "params", "max_rows", "timeout_ms"];
const DB_TX_WITH_FIELDS: [&str; 2] = ["id", "timeout_ms"];
const DB_CLOSE_WITH_FIELDS: [&str; 1] = ["id"];
const DB_TPCAB_INIT_WITH_FIELDS: [&str; 6] = [
    "id",
    "branches",
    "accounts_per_branch",
    "tellers_per_branch",
    "drop_existing",
    "timeout_ms",
];
const DB_TPCAB_WITH_FIELDS: [&str; 5] = [
    "id",
    "branches",
    "accounts_per_branch",
    "tellers_per_branch",
    "timeout_ms",
];
const RANDOM_WITH_FIELDS: [&str; 3] = ["type", "min", "max"];
const SLEEP_WITH_FIELDS: [&str; 2] = ["ms", "seconds"];
const LOG_WITH_FIELDS: [&str; 1] = ["message"];
const FILE_READ_WITH_FIELDS: [&str; 3] = ["path", "encoding", "query"];
const PICK_WITH_FIELDS: [&str; 6] = ["from", "file", "index", "index_offset", "key", "remap"];
const FILE_WRITE_WITH_FIELDS: [&str; 5] = ["path", "content", "encoding", "append", "query"];
const READ_JSON_WITH_FIELDS: [&str; 2] = ["file", "query"];
const CHILD_PROCESS_WITH_FIELDS: [&str; 10] = [
    "command",
    "args",
    "env",
    "cwd",
    "port",
    "restart",
    "max_restarts",
    "backoff_ms",
    "waitUntil",
    "buffer_kb",
];
const KILL_PROCESS_WITH_FIELDS: [&str; 5] = ["name", "pid", "signal", "grace_ms", "tree"];
// Nested `waitUntil` object of std/child_process@v1 (the string form is not
// linted — it carries no keys).
const WAIT_UNTIL_FIELDS: [&str; 7] = [
    "stdout_contains",
    "stderr_contains",
    "stdout_matches",
    "stderr_matches",
    "port_open",
    "timeout",
    "on_timeout",
];

fn lint_test_fields(value: &Value, issues: &mut Vec<LintIssue>) {
    if let Some(map) = value.as_object() {
        unknown_field_issues(map, &TEST_TOP_FIELDS, "(root)", issues);
    }

    let Some(steps) = value.get("steps").and_then(|s| s.as_array()) else {
        return;
    };

    for (i, step) in steps.iter().enumerate() {
        lint_step(step, &format!("/steps/{i}"), issues);
    }
}

/// Lint one step map (shared by test `steps` and config `before` steps): known
/// top-level fields, a resolvable action, and per-action `with`/`check` fields.
fn lint_step(step: &Value, loc: &str, issues: &mut Vec<LintIssue>) {
    let Some(map) = step.as_object() else {
        return;
    };

    unknown_field_issues(map, &STEP_FIELDS, loc, issues);
    // Step metric labels (issue #12): reserved engine labels are rejected.
    lint_labels(map.get("labels"), &format!("{loc}/labels"), issues);

    // `use` is canonical; `uses` is an accepted alias.
    let use_key = if map.contains_key("uses") {
        "uses"
    } else {
        "use"
    };
    let action = map
        .get("use")
        .or_else(|| map.get("uses"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    // `pro/*` actions are proprietary and registered at runtime, so the linter
    // can't know them statically — never flag them as unknown. `lib/` step ids
    // (RFC 009) are checked against the declared libraries' probed manifests
    // by `lint_lib_step_refs` (the `library_checks` pass in `lint`), not here.
    if !action.is_empty()
        && !action.starts_with("pro/")
        && !action.starts_with("lib/")
        && !is_known_action(action)
    {
        issues.push(LintIssue {
            location: format!("{loc}/{use_key}"),
            problem: format!("unknown action '{action}'"),
            suggestion: did_you_mean(
                action,
                &[
                    "std/http@v1",
                    "std/graphql@v1",
                    "std/tcp@v1",
                    "std/udp@v1",
                    "std/tcp-connect@v1",
                    "std/tcp-send@v1",
                    "std/tcp-exchange@v1",
                    "std/tcp-recv@v1",
                    "std/tcp-close@v1",
                    "std/udp-connect@v1",
                    "std/udp-send@v1",
                    "std/udp-exchange@v1",
                    "std/udp-recv@v1",
                    "std/udp-close@v1",
                    "std/pubsub@v1",
                    "std/llm@v1",
                    "std/ws@v1",
                    "std/ws-connect@v1",
                    "std/ws-send@v1",
                    "std/ws-recv@v1",
                    "std/ws-ping@v1",
                    "std/ws-close@v1",
                    "std/grpc@v1",
                    "std/grpc-connect@v1",
                    "std/grpc-call@v1",
                    "std/grpc-stream-open@v1",
                    "std/grpc-stream-send@v1",
                    "std/grpc-stream-recv@v1",
                    "std/grpc-stream-close@v1",
                    "std/db-connect@v1",
                    "std/db-query@v1",
                    "std/db-tx-begin@v1",
                    "std/db-tx-commit@v1",
                    "std/db-tx-rollback@v1",
                    "std/db-close@v1",
                    "std/db-tpcab-init@v1",
                    "std/db-tpcab@v1",
                    "std/check@v1",
                    "std/random@v1",
                    "std/sleep@v1",
                    "std/log@v1",
                    "std/file-read@v1",
                    "std/read-json@v1",
                    "std/pick@v1",
                    "std/file-write@v1",
                    "std/child_process@v1",
                    "std/kill_process@v1",
                    "std/thresholds@v1",
                    "std/set_shared_variable@v1",
                    "std/get_shared_variable@v1",
                ],
            )
            .or_else(|| {
                Some(
                    "available actions: std/http@v1, std/graphql@v1, std/tcp@v1, std/udp@v1, std/pubsub@v1, std/llm@v1, std/ws@v1, std/ws-connect@v1, std/ws-send@v1, std/ws-recv@v1, std/ws-ping@v1, std/ws-close@v1, std/grpc@v1, std/grpc-connect@v1, std/grpc-call@v1, std/grpc-stream-open@v1, std/grpc-stream-send@v1, std/grpc-stream-recv@v1, std/grpc-stream-close@v1, std/db-connect@v1, std/db-query@v1, std/db-tx-begin@v1, std/db-tx-commit@v1, std/db-tx-rollback@v1, std/db-close@v1, std/db-tpcab-init@v1, std/db-tpcab@v1, std/check@v1, std/random@v1, std/sleep@v1, std/log@v1, std/file-read@v1, std/read-json@v1, std/pick@v1, std/file-write@v1, std/child_process@v1, std/kill_process@v1, std/thresholds@v1, std/set_shared_variable@v1, std/get_shared_variable@v1"
                        .into(),
                )
            }),
        });
    }

    // `abort_on_fail` / `http_debug` are `std/thresholds@v1`-only fields;
    // the section rules (`after:` only, combination rules) are checked by the
    // caller, which knows where the step lives.
    lint_abort_gate_fields(map, action, loc, issues);

    if let Some(with) = map.get("with").and_then(|v| v.as_object()) {
        let with_fields: Option<&[&str]> = match action {
            "std/http@v1" | "http" => Some(&HTTP_WITH_FIELDS),
            "std/graphql@v1" | "graphql" => Some(&GRAPHQL_WITH_FIELDS),
            "std/tcp@v1" | "tcp" | "std/udp@v1" | "udp" => Some(&RAW_NET_WITH_FIELDS),
            "std/tcp-connect@v1" | "tcp-connect" | "std/udp-connect@v1" | "udp-connect" => {
                Some(&RAW_CONNECT_WITH_FIELDS)
            }
            "std/tcp-send@v1" | "tcp-send" | "std/udp-send@v1" | "udp-send" => {
                Some(&RAW_SEND_WITH_FIELDS)
            }
            "std/tcp-exchange@v1" | "tcp-exchange" | "std/udp-exchange@v1" | "udp-exchange" => {
                Some(&RAW_EXCHANGE_WITH_FIELDS)
            }
            "std/tcp-recv@v1" | "tcp-recv" | "std/udp-recv@v1" | "udp-recv" => {
                Some(&RAW_RECV_WITH_FIELDS)
            }
            "std/tcp-close@v1" | "tcp-close" | "std/udp-close@v1" | "udp-close" => {
                Some(&RAW_CLOSE_WITH_FIELDS)
            }
            "std/pubsub@v1" | "pubsub" => Some(&PUBSUB_WITH_FIELDS),
            "std/llm@v1" | "llm" => Some(&LLM_WITH_FIELDS),
            "std/ws@v1" | "ws" => Some(&WS_SESSION_WITH_FIELDS),
            "std/ws-connect@v1" | "ws-connect" => Some(&WS_PROFILE_FIELDS),
            "std/ws-send@v1" | "ws-send" => Some(&WS_SEND_WITH_FIELDS),
            "std/ws-recv@v1" | "ws-recv" => Some(&WS_RECV_WITH_FIELDS),
            "std/ws-ping@v1" | "ws-ping" => Some(&WS_PING_WITH_FIELDS),
            "std/ws-close@v1" | "ws-close" => Some(&WS_CLOSE_WITH_FIELDS),
            "std/grpc@v1" | "grpc" => Some(&GRPC_UNARY_WITH_FIELDS),
            "std/grpc-connect@v1" | "grpc-connect" => Some(&GRPC_PROFILE_FIELDS),
            "std/grpc-call@v1" | "grpc-call" => Some(&GRPC_CALL_WITH_FIELDS),
            "std/grpc-stream-open@v1" | "grpc-stream-open" => Some(&GRPC_STREAM_OPEN_WITH_FIELDS),
            "std/grpc-stream-send@v1" | "grpc-stream-send" => Some(&GRPC_STREAM_SEND_WITH_FIELDS),
            "std/grpc-stream-recv@v1" | "grpc-stream-recv" => Some(&GRPC_STREAM_RECV_WITH_FIELDS),
            "std/grpc-stream-close@v1" | "grpc-stream-close" => {
                Some(&GRPC_STREAM_CLOSE_WITH_FIELDS)
            }
            "std/db-connect@v1" | "db-connect" => Some(&DB_CONNECT_WITH_FIELDS),
            "std/db-query@v1" | "db-query" => Some(&DB_QUERY_WITH_FIELDS),
            "std/db-tx-begin@v1"
            | "db-tx-begin"
            | "std/db-tx-commit@v1"
            | "db-tx-commit"
            | "std/db-tx-rollback@v1"
            | "db-tx-rollback" => Some(&DB_TX_WITH_FIELDS),
            "std/db-close@v1" | "db-close" => Some(&DB_CLOSE_WITH_FIELDS),
            "std/db-tpcab-init@v1" | "db-tpcab-init" => Some(&DB_TPCAB_INIT_WITH_FIELDS),
            "std/db-tpcab@v1" | "db-tpcab" => Some(&DB_TPCAB_WITH_FIELDS),
            "std/check@v1" | "check" => Some(&CHECK_FIELDS),
            "std/random@v1" | "random" => Some(&RANDOM_WITH_FIELDS),
            "std/sleep@v1" | "sleep" => Some(&SLEEP_WITH_FIELDS),
            "std/log@v1" | "log" => Some(&LOG_WITH_FIELDS),
            "std/file-read@v1" | "file-read" => Some(&FILE_READ_WITH_FIELDS),
            "std/read-json@v1" | "read-json" => Some(&READ_JSON_WITH_FIELDS),
            "std/pick@v1" | "pick" => Some(&PICK_WITH_FIELDS),
            "std/file-write@v1" | "file-write" => Some(&FILE_WRITE_WITH_FIELDS),
            "std/child_process@v1" | "child_process" => Some(&CHILD_PROCESS_WITH_FIELDS),
            "std/kill_process@v1" | "kill_process" => Some(&KILL_PROCESS_WITH_FIELDS),
            "std/set_shared_variable@v1" | "set_shared_variable" => {
                Some(&SET_SHARED_VARIABLE_WITH_FIELDS)
            }
            "std/get_shared_variable@v1" | "get_shared_variable" => {
                Some(&GET_SHARED_VARIABLE_WITH_FIELDS)
            }
            // pro/* and unknown actions: `with` is free-form, don't lint fields.
            _ => None,
        };
        if let Some(fields) = with_fields {
            unknown_field_issues(with, fields, &format!("{loc}/with"), issues);
        }

        // std/child_process@v1's `waitUntil` object gets its own nested lint
        // (the string form carries no keys, so there is nothing to check).
        if matches!(action, "std/child_process@v1" | "child_process") {
            if let Some(wait_until) = with.get("waitUntil").and_then(|v| v.as_object()) {
                unknown_field_issues(
                    wait_until,
                    &WAIT_UNTIL_FIELDS,
                    &format!("{loc}/with/waitUntil"),
                    issues,
                );
            }
        }
    }

    // The DB family additionally lints MISSING required fields and the
    // `driver` value: a db-query without `id`/`query` only fails mid-run, and
    // a typo'd driver fails the whole scenario at its first step — both are
    // cheap to catch here.
    lint_db_with(
        action,
        map.get("with").and_then(|v| v.as_object()),
        loc,
        issues,
    );

    // std/graphql@v1 gets the same treatment: a missing url/query or a
    // malformed GraphQL document otherwise fails only mid-run.
    lint_graphql_with(
        action,
        map.get("with").and_then(|v| v.as_object()),
        loc,
        issues,
    );

    // std/http@v1's `source_ips` list: every entry must parse and the
    // expansion must stay under the cap — a typo'd address otherwise fails
    // only at the first request.
    lint_http_with(
        action,
        map.get("with").and_then(|v| v.as_object()),
        loc,
        issues,
    );

    if let Some(check) = map.get("check").and_then(|v| v.as_object()) {
        unknown_field_issues(check, &CHECK_FIELDS, &format!("{loc}/check"), issues);
    }
}

/// The `abort_on_fail` / `http_debug` step fields (k6-style mid-run abort):
/// both are `std/thresholds@v1`-only, and only on a config file's `after:`
/// steps — the run applies the same rules in
/// [`crate::step::thresholds::validate_abort_gates`]. `section` is one of
/// `steps`, `before`, `after`.
fn lint_abort_gate_fields(
    map: &serde_json::Map<String, Value>,
    action: &str,
    loc: &str,
    issues: &mut Vec<LintIssue>,
) {
    let has_abort = map.contains_key("abort_on_fail");
    let has_debug = map.contains_key("http_debug");
    if !has_abort && !has_debug {
        return;
    }
    if !matches!(action, "std/thresholds@v1" | "thresholds") {
        issues.push(LintIssue {
            location: loc.to_string(),
            problem: format!(
                "'{}' steps do not support abort_on_fail/http_debug",
                if action.is_empty() {
                    "unnamed-action"
                } else {
                    action
                }
            ),
            suggestion: Some(
                "both fields belong on a `std/thresholds@v1` step in the config's `after:` block"
                    .into(),
            ),
        });
        return;
    }
    let section = loc.split('/').nth(1).unwrap_or("");
    if section != "after" {
        issues.push(LintIssue {
            location: loc.to_string(),
            problem: "abort_on_fail/http_debug are only valid on `after:` steps — the gate they arm lives in the config's teardown block".into(),
            suggestion: Some("move the gate to `after:` in the `-c` config file".into()),
        });
        return;
    }
    let abort = map
        .get("abort_on_fail")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(mode) = map.get("http_debug") {
        if !abort {
            issues.push(LintIssue {
                location: format!("{loc}/http_debug"),
                problem: "`http_debug` requires `abort_on_fail: true` on the same step".into(),
                suggestion: None,
            });
        }
        match mode.as_str() {
            Some("error") => {}
            Some(other) => issues.push(LintIssue {
                location: format!("{loc}/http_debug"),
                problem: format!("unknown http_debug '{other}'"),
                suggestion: Some("currently the only mode is `http_debug: error`".into()),
            }),
            None => issues.push(LintIssue {
                location: format!("{loc}/http_debug"),
                problem: "`http_debug` must be a string".into(),
                suggestion: Some("currently the only mode is `http_debug: error`".into()),
            }),
        }
    }
    if abort {
        // The step-level `severity` wins over `with.severity` at run time.
        let severity = map.get("severity").and_then(Value::as_str).or_else(|| {
            map.get("with")
                .and_then(|w| w.get("severity"))
                .and_then(Value::as_str)
        });
        if let Some(severity) = severity.filter(|s| *s != "fail") {
            issues.push(LintIssue {
                location: format!("{loc}/abort_on_fail"),
                problem: format!(
                    "`abort_on_fail` requires `severity: fail` (the default) — a {severity} gate is advisory and never aborts"
                ),
                suggestion: None,
            });
        }
    }
}

fn lint_config_fields(value: &Value, issues: &mut Vec<LintIssue>) {
    let Some(map) = value.as_object() else { return };
    if let Some(report) = map.get("report").and_then(|v| v.as_object()) {
        unknown_field_issues(report, &REPORT_FIELDS, "/report", issues);
        lint_labels(report.get("labels"), "/report/labels", issues);
        lint_reporters(report, issues);
    }

    // Load-profile validation: the schema accepts any stage list shape, but a
    // broken profile (both modes at once, an unparseable/zero stage duration,
    // `arrival` without `max_vus`) must fail at lint time, not mid-run.
    // `stages: []` is checked on the raw document — after serde's defaults it
    // is indistinguishable from an absent key.
    if map
        .get("stages")
        .is_some_and(|v| v.as_array().is_some_and(|a| a.is_empty()))
    {
        issues.push(LintIssue {
            location: "/stages".into(),
            problem: "'stages' must contain at least one stage".into(),
            suggestion: Some("e.g. `stages: [{ duration: 30s, target: 10 }]`".into()),
        });
    }
    if let Ok(cfg) = serde_json::from_value::<crate::yaml::ConfigFile>(value.clone()) {
        if let Err(msg) = cfg.run.resolve_schedule() {
            issues.push(LintIssue {
                location: if map.contains_key("stages") {
                    "/stages".into()
                } else {
                    "/arrival".into()
                },
                problem: msg,
                suggestion: None,
            });
        }
    }

    // Pro capability gate: the `webrtc:` block is dead weight without the
    // pro/webrtc module — fail at lint time, not mid-run (same check the
    // config loader applies, same message).
    if map.contains_key("webrtc")
        && !crate::step::actions::action_registered("pro/webrtc-connect@v1")
    {
        issues.push(LintIssue {
            location: "/webrtc".into(),
            problem: "the 'webrtc:' config block requires the pro webrtc module (pro/webrtc-* actions) — this build does not include it".into(),
            suggestion: None,
        });
    }

    // `before:`/`after:` steps get the same per-step linting as test steps.
    if let Some(before) = map.get("before").and_then(|b| b.as_array()) {
        for (i, step) in before.iter().enumerate() {
            lint_step(step, &format!("/before/{i}"), issues);
        }
    }
    if let Some(after) = map.get("after").and_then(|a| a.as_array()) {
        for (i, step) in after.iter().enumerate() {
            lint_step(step, &format!("/after/{i}"), issues);
        }
    }

    // `before:`/`after:` shared-variable steps can be checked against the
    // declared `shared_variables` right here — they live in the same file.
    // (Test steps live in the test file; the run itself re-validates
    // everything against the declarations before any VU starts.)
    if let Some(decls) = map.get("shared_variables").and_then(|v| v.as_object()) {
        for (key, section) in [("before", "/before"), ("after", "/after")] {
            if let Some(list) = map.get(key).and_then(|v| v.as_array()) {
                for (i, step) in list.iter().enumerate() {
                    let action = step
                        .get("use")
                        .or_else(|| step.get("uses"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let label = step
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{key}/{i}"));
                    if let Err(msg) = crate::step::shared_variable::check_shared_variable_step(
                        action,
                        step.get("with"),
                        &label,
                        decls,
                    ) {
                        issues.push(LintIssue {
                            location: format!("{section}/{i}/with"),
                            problem: msg,
                            suggestion: None,
                        });
                    }
                }
            }
        }
    }
}

/// Module loadability check for `wasm:` reporters at lint time. Without the
/// `wasm-libs` feature a WASM reporter is unsupported at all.
#[cfg(feature = "wasm-libs")]
fn wasm_reporter_module_check(module: &str) -> Result<(), String> {
    crate::report::wasm::WasmReporter::check(std::path::Path::new(module))
}

/// Module loadability check for `wasm:` reporters at lint time. Without the
/// `wasm-libs` feature a WASM reporter is unsupported at all.
#[cfg(not(feature = "wasm-libs"))]
fn wasm_reporter_module_check(_module: &str) -> Result<(), String> {
    Err("WASM reporters need the `wasm-libs` feature, which this build lacks".into())
}

/// Fail-fast linting of the config's `report.reporters` block (issue #9):/// unknown reporter ids, unknown `with` keys, and a missing destination
/// (`path`/`url`) are configuration errors and must surface before the run
/// starts — same contract as `validate_reporters`, which the run applies.
fn lint_reporters(report: &serde_json::Map<String, Value>, issues: &mut Vec<LintIssue>) {
    let Some(reporters) = report.get("reporters") else {
        return;
    };
    let Some(list) = reporters.as_array() else {
        issues.push(LintIssue {
            location: "/report/reporters".into(),
            problem: "'reporters' must be an array of reporter entries".into(),
            suggestion: Some(
                "e.g. `reporters: [{ use: std/report/junit@v1, with: { path: out.xml } }]`".into(),
            ),
        });
        return;
    };
    for (i, entry) in list.iter().enumerate() {
        let loc = format!("/report/reporters/{i}");
        let Some(obj) = entry.as_object() else {
            issues.push(LintIssue {
                location: loc,
                problem: "a reporter entry must be an object".into(),
                suggestion: Some(
                    "e.g. `{ use: std/report/json@v1, with: { path: out.json } }`".into(),
                ),
            });
            continue;
        };
        unknown_field_issues(obj, &REPORTER_FIELDS, &loc, issues);
        let use_ = entry
            .get("use")
            .or_else(|| entry.get("uses"))
            .and_then(Value::as_str);
        let is_wasm = use_.and_then(crate::report::wasm_reporter_module);
        match (use_, is_wasm) {
            (None, _) => issues.push(LintIssue {
                location: loc.clone(),
                problem: "a reporter entry needs `use:` naming the reporter".into(),
                suggestion: Some(format!(
                    "built-ins: {}; or wasm:./path/to/reporter.wasm",
                    crate::report::reporters::BUILTIN_REPORTER_IDS
                )),
            }),
            (Some(u), None) if crate::report::reporter_kind(u).is_none() => {
                issues.push(LintIssue {
                    location: format!("{loc}/use"),
                    problem: format!("unknown reporter '{u}'"),
                    suggestion: Some(format!(
                        "built-ins: {}; or wasm:./path/to/reporter.wasm",
                        crate::report::reporters::BUILTIN_REPORTER_IDS
                    )),
                });
            }
            _ => {}
        }
        // Engine-owned keys (issue #12): capability and label checks.
        let during_run = entry
            .get("during_run")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if during_run
            && is_wasm.is_none()
            && use_
                .and_then(crate::report::reporter_kind)
                .is_some_and(|k| !k.capabilities().stream)
        {
            let u = use_.expect("checked above");
            issues.push(LintIssue {
                location: format!("{loc}/during_run"),
                problem: format!(
                    "reporter '{u}' is final-only and does not support `during_run`"
                ),
                suggestion: Some(
                    "streaming reporters: std/report/serve@v1, std/report/prometheus-rw@v1, std/report/otel@v1"
                        .into(),
                ),
            });
        }
        if during_run && is_wasm.is_some() {
            issues.push(LintIssue {
                location: format!("{loc}/during_run"),
                problem: "WASM reporters are final-only — `during_run` does not apply".into(),
                suggestion: None,
            });
        }
        lint_labels(obj.get("labels"), &format!("{loc}/labels"), issues);
        let with = entry.get("with").and_then(Value::as_object);
        // WASM reporters deliver through the guest's emit-file; the
        // destination check is replaced by a module loadability check.
        if let Some(module) = is_wasm {
            if let Some(w) = with {
                unknown_field_issues(w, &REPORTER_WITH_FIELDS, &format!("{loc}/with"), issues);
                if w.get("path").and_then(Value::as_str).is_some()
                    || w.get("url").and_then(Value::as_str).is_some()
                {
                    issues.push(LintIssue {
                        location: format!("{loc}/with"),
                        problem: "`path`/`url` do not apply to WASM reporters — the guest writes through emit-file into `with.output`".into(),
                        suggestion: None,
                    });
                }
            }
            // Fail-fast: the module must exist, compile and export the
            // perfscale:reporter world before the run starts.
            if let Err(e) = wasm_reporter_module_check(module) {
                issues.push(LintIssue {
                    location: format!("{loc}/use"),
                    problem: e,
                    suggestion: None,
                });
            }
            continue;
        }
        let kind = use_.and_then(crate::report::reporter_kind);
        match with {
            None if kind.is_some() => {
                let problem = match kind.expect("checked") {
                    crate::report::ReporterKind::Otel => {
                        "reporter std/report/otel@v1 needs `with.endpoint` (the OTLP/gRPC collector, e.g. http://localhost:4317)"
                    }
                    crate::report::ReporterKind::Serve
                    | crate::report::ReporterKind::PrometheusRw => {
                        "a streaming reporter needs a target: `with.url`"
                    }
                    _ => {
                        "a reporter needs a destination: `with.path` (file) or `with.url` (HTTP push)"
                    }
                };
                issues.push(LintIssue {
                    location: loc.clone(),
                    problem: problem.into(),
                    suggestion: None,
                });
            }
            None => {}
            Some(w) => {
                unknown_field_issues(w, &REPORTER_WITH_FIELDS, &format!("{loc}/with"), issues);
                let has_path = w
                    .get("path")
                    .and_then(Value::as_str)
                    .is_some_and(|p| !p.is_empty());
                let has_url = w
                    .get("url")
                    .and_then(Value::as_str)
                    .is_some_and(|u| !u.is_empty());
                let has_endpoint = w
                    .get("endpoint")
                    .and_then(Value::as_str)
                    .is_some_and(|u| !u.is_empty());
                match kind {
                    Some(crate::report::ReporterKind::Serve)
                    | Some(crate::report::ReporterKind::PrometheusRw) => {
                        if !has_url || has_path || has_endpoint {
                            issues.push(LintIssue {
                                location: format!("{loc}/with"),
                                problem: "a streaming reporter needs exactly `url` (no `path`/`endpoint`)".into(),
                                suggestion: None,
                            });
                        }
                        if kind == Some(crate::report::ReporterKind::Serve)
                            && w.contains_key("histogram")
                        {
                            issues.push(LintIssue {
                                location: format!("{loc}/with/histogram"),
                                problem: "`histogram` only applies to std/report/prometheus-rw@v1"
                                    .into(),
                                suggestion: None,
                            });
                        }
                        if let Some(h) = w.get("histogram").and_then(Value::as_str) {
                            if h != "classic" && h != "native" {
                                issues.push(LintIssue {
                                    location: format!("{loc}/with/histogram"),
                                    problem: format!(
                                        "unknown histogram mode '{h}' — expected `classic` or `native`"
                                    ),
                                    suggestion: None,
                                });
                            }
                        }
                    }
                    Some(crate::report::ReporterKind::Otel) => {
                        if !has_endpoint || has_path || has_url {
                            issues.push(LintIssue {
                                location: format!("{loc}/with"),
                                problem:
                                    "std/report/otel@v1 needs exactly `endpoint` (no `path`/`url`)"
                                        .into(),
                                suggestion: None,
                            });
                        }
                    }
                    Some(_) => {
                        if has_path == has_url {
                            issues.push(LintIssue {
                                location: format!("{loc}/with"),
                                problem:
                                    "exactly one of `path` (file) or `url` (HTTP push) is required"
                                        .into(),
                                suggestion: None,
                            });
                        }
                        if has_endpoint {
                            issues.push(LintIssue {
                                location: format!("{loc}/with/endpoint"),
                                problem: "`endpoint` only applies to std/report/otel@v1".into(),
                                suggestion: None,
                            });
                        }
                    }
                    None => {}
                }
                // Delivery knobs shared by all kinds.
                if let Some(retry) = w.get("retry").and_then(Value::as_object) {
                    if let Some(b) = retry.get("backoff").and_then(Value::as_str) {
                        if let Err(e) = crate::report::reporters::parse_backoff_range(b) {
                            issues.push(LintIssue {
                                location: format!("{loc}/with/retry/backoff"),
                                problem: e,
                                suggestion: Some("e.g. `backoff: 1s..30s`".into()),
                            });
                        }
                    }
                    if retry
                        .get("max_attempts")
                        .and_then(Value::as_u64)
                        .is_some_and(|n| n == 0)
                    {
                        issues.push(LintIssue {
                            location: format!("{loc}/with/retry/max_attempts"),
                            problem: "`max_attempts` must be ≥ 1".into(),
                            suggestion: None,
                        });
                    }
                }
                if let Some(ft) = w.get("final_timeout").and_then(Value::as_str) {
                    if let Err(e) = crate::step::parse_duration_ms_strict(ft) {
                        issues.push(LintIssue {
                            location: format!("{loc}/with/final_timeout"),
                            problem: e,
                            suggestion: Some("e.g. `final_timeout: 30s`".into()),
                        });
                    }
                }
                if w.get("max_pending")
                    .and_then(Value::as_u64)
                    .is_some_and(|n| n == 0)
                {
                    issues.push(LintIssue {
                        location: format!("{loc}/with/max_pending"),
                        problem: "`max_pending` must be ≥ 1".into(),
                        suggestion: None,
                    });
                }
            }
        }
    }
}

/// Label-map linting (issue #12), shared by reporter labels, run
/// `report.labels` and step `labels:`: reserved engine labels can never be
/// user-set, and values must be scalars.
fn lint_labels(labels: Option<&Value>, loc: &str, issues: &mut Vec<LintIssue>) {
    let Some(labels) = labels.and_then(Value::as_object) else {
        return;
    };
    for (k, v) in labels {
        if crate::report::reporters::RESERVED_LABELS.contains(&k.as_str()) {
            issues.push(LintIssue {
                location: format!("{loc}/{k}"),
                problem: format!(
                    "label '{k}' is reserved — the engine always sets `run_id` and `worker`"
                ),
                suggestion: None,
            });
        }
        if !v.is_string() && !v.is_number() && !v.is_boolean() {
            issues.push(LintIssue {
                location: format!("{loc}/{k}"),
                problem: "label values must be scalars (string, number or boolean)".into(),
                suggestion: None,
            });
        }
    }
}

/// Advisory findings that must NOT fail `perfscale lint` (unlike
/// [`lint`] issues): printed as warnings by the CLI, exit code unaffected.
///
/// Currently: a config that sets both a load profile (`stages:`/`arrival:`)
/// and explicit `vus:`/`duration:` — the profile wins and the fixed fields
/// are silently ignored at run time, which usually isn't what the author
/// meant; and `${alias.fn(...)}` tokens whose alias is not declared — the
/// runtime leaves those verbatim (backward compatibility), which is legal
/// but almost always a typo worth surfacing.
pub fn lint_warnings(yaml: &str, kind: DocKind) -> Vec<String> {
    let Ok(value) = serde_yaml::from_str::<Value>(yaml) else {
        return Vec::new();
    };
    let mut warnings = Vec::new();
    if kind == DocKind::Config {
        warnings.extend(profile_warnings(&value));
    }
    let (_, lib_warnings) = library_token_checks(&value, kind);
    warnings.extend(lib_warnings);
    warnings
}

// ---------------------------------------------------------------------------
// Library declarations and `${alias.fn(...)}` tokens (RFC 005)
// ---------------------------------------------------------------------------

/// Validate a document's `libraries:` block with the same rule the run
/// applies ([`crate::library::validate_libraries`]) — lint surfaces its
/// error instead of duplicating the checks. Returns the declaration issues
/// plus the resolved `alias → provider` bindings for token checking.
///
/// The `allow_library_capabilities` gate lives in the config file, so a test
/// document cannot know it; the test pass validates with the gate open (the
/// run itself stays fail-closed either way) and the config pass enforces it.
type ResolvedProviders = Vec<(
    String,
    std::sync::Arc<dyn crate::library::LibraryProvider>,
    crate::library::LibraryRules,
)>;

fn declared_libraries(value: &Value, kind: DocKind) -> (Vec<LintIssue>, ResolvedProviders) {
    let Some(entries) = value.get("libraries").and_then(|v| v.as_array()) else {
        return (Vec::new(), Vec::new());
    };
    let refs: Vec<crate::library::LibraryRef> = entries
        .iter()
        .filter_map(|e| serde_json::from_value(e.clone()).ok())
        .collect();
    if refs.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let allow = kind == DocKind::Test
        || value
            .get("allow_library_capabilities")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let allow_process = kind == DocKind::Test
        || value
            .get("allow_process_actions")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    match crate::library::validate_libraries_with_policy(&refs, allow, allow_process, None) {
        Ok(resolved) => (
            Vec::new(),
            resolved
                .into_iter()
                .map(|r| (r.alias, r.provider, r.rules))
                .collect(),
        ),
        Err(msg) => (
            vec![LintIssue {
                location: "/libraries".into(),
                problem: msg,
                suggestion: None,
            }],
            Vec::new(),
        ),
    }
}

/// Check `${alias.fn(...)}` tokens in step `with:` payloads against the
/// document's declared libraries. Returns `(issues, warnings)`:
///
/// - an invalid declaration is an issue (the run refuses to start);
/// - a **known alias with an unknown function** — or a malformed call — is an
///   issue (the run fails the step);
/// - an **unknown alias** is a warning: the runtime leaves the token verbatim
///   (backward compatibility), so lint must not fail on it — but it almost
///   always means a typo'd or undeclared alias.
///
/// Only the cheap checks run here: the call shape (`fn(args)`, balanced
/// parens/quotes) and the function name. Arguments are never evaluated, and
/// `${{ … }}` interpolation is the engine's business, not lint's.
fn library_token_checks(value: &Value, kind: DocKind) -> (Vec<LintIssue>, Vec<String>) {
    let (issues, warnings, _) = library_checks(value, kind);
    (issues, warnings)
}

/// Library declaration validation + token scanning, returning the resolved
/// providers so other lint passes (config extensions, issue #10) don't load
/// the components twice.
fn library_checks(
    value: &Value,
    kind: DocKind,
) -> (Vec<LintIssue>, Vec<String>, ResolvedProviders) {
    let (mut issues, aliases) = declared_libraries(value, kind);
    let (token_issues, warnings) = scan_tokens_with(value, kind, &aliases);
    issues.extend(token_issues);
    (issues, warnings, aliases)
}

/// The `${alias.fn(...)}` token scan over the document's step lists against
/// the given providers — shared by the single-document pass (providers from
/// the document itself) and [`lint_multi`] (the combined set).
fn scan_tokens_with(
    value: &Value,
    kind: DocKind,
    aliases: &ResolvedProviders,
) -> (Vec<LintIssue>, Vec<String>) {
    let mut issues = Vec::new();
    let mut warnings = Vec::new();
    if aliases.is_empty() {
        return (issues, warnings);
    }

    let step_lists: &[&str] = match kind {
        DocKind::Test => &["steps"],
        DocKind::Config => &["before", "after"],
    };
    for key in step_lists {
        let Some(steps) = value.get(key).and_then(|v| v.as_array()) else {
            continue;
        };
        for (i, step) in steps.iter().enumerate() {
            if let Some(with) = step.get("with") {
                scan_library_tokens(
                    with,
                    &format!("/{key}/{i}/with"),
                    aliases,
                    &mut issues,
                    &mut warnings,
                );
            }
        }
    }
    (issues, warnings)
}

/// Recursive walk over a `with:` value — string leaves only, the same
/// traversal `generate::expand_tokens` applies at run time.
fn scan_library_tokens(
    v: &Value,
    loc: &str,
    aliases: &[(
        String,
        std::sync::Arc<dyn crate::library::LibraryProvider>,
        crate::library::LibraryRules,
    )],
    issues: &mut Vec<LintIssue>,
    warnings: &mut Vec<String>,
) {
    match v {
        Value::String(s) => lint_string_tokens(s, loc, aliases, issues, warnings),
        Value::Array(a) => {
            for x in a {
                scan_library_tokens(x, loc, aliases, issues, warnings);
            }
        }
        Value::Object(m) => {
            for x in m.values() {
                scan_library_tokens(x, loc, aliases, issues, warnings);
            }
        }
        _ => {}
    }
}

/// Extract every `${…}` token from one string (skipping `${{ … }}`) the same
/// way `Gen::expand` scans at run time, and check each against the aliases.
fn lint_string_tokens(
    s: &str,
    loc: &str,
    aliases: &[(
        String,
        std::sync::Arc<dyn crate::library::LibraryProvider>,
        crate::library::LibraryRules,
    )],
    issues: &mut Vec<LintIssue>,
    warnings: &mut Vec<String>,
) {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'{'
            && bytes.get(i + 2) != Some(&b'{')
        {
            if let Some(close) = s[i + 2..].find('}') {
                let token = &s[i + 2..i + 2 + close];
                lint_library_token(token, loc, aliases, issues, warnings);
                i = i + 2 + close + 1;
                continue;
            }
        }
        i += 1;
    }
}

fn lint_library_token(
    token: &str,
    loc: &str,
    aliases: &[(
        String,
        std::sync::Arc<dyn crate::library::LibraryProvider>,
        crate::library::LibraryRules,
    )],
    issues: &mut Vec<LintIssue>,
    warnings: &mut Vec<String>,
) {
    // Library tokens carry a dot; bare built-ins (`${seq}`, …) never do.
    let Some(dot) = token.find('.') else {
        return;
    };
    let alias = &token[..dot];
    // A built-in name in the alias position resolves verbatim at run time
    // (built-ins match whole tokens first) — not a library call, not lint's
    // business.
    if crate::library::RESERVED_TOKEN_NAMES.contains(&alias) {
        return;
    }
    let Some((_, provider, rules)) = aliases.iter().find(|(a, _, _)| a == alias) else {
        warnings.push(format!(
            "{loc}: unknown library alias '{alias}' in '${{{token}}}' — the token is left verbatim at runtime"
        ));
        return;
    };

    // Cheap call-shape checks only: `fn(args)`, balanced parens/quotes —
    // arguments are never evaluated.
    let call = &token[dot + 1..];
    let Some((func, inner)) = call_shape(call) else {
        issues.push(LintIssue {
            location: loc.to_string(),
            problem: format!("invalid library call '${{{token}}}'"),
            suggestion: Some("expected `${alias.fn(args)}`".into()),
        });
        return;
    };
    if let Err(msg) = balanced_args(inner) {
        issues.push(LintIssue {
            location: loc.to_string(),
            problem: format!("invalid library call '${{{token}}}': {msg}"),
            suggestion: Some("check the argument list: balanced parens and double quotes".into()),
        });
        return;
    }

    // Call policy (RFC 005 phase 3.5): a token naming a `deny:`-listed or
    // non-`allow:`-listed function fails the step at run time — flag it.
    if let Some(blocked) = rules.blocked(alias, func) {
        issues.push(LintIssue {
            location: loc.to_string(),
            problem: format!("${{{token}}}: {blocked}"),
            suggestion: Some("adjust the library entry's `allow:`/`deny:` lists".into()),
        });
        return;
    }

    if !provider.functions().iter().any(|f| f.name == func) {
        let names: Vec<&str> = provider.functions().iter().map(|f| f.name).collect();
        issues.push(LintIssue {
            location: loc.to_string(),
            problem: format!("unknown function '{alias}.{func}'"),
            suggestion: closest_name(func, names.iter().copied())
                .map(|c| format!("did you mean '{c}'?"))
                .or_else(|| Some(format!("available functions: {}", names.join(", ")))),
        });
    }
}

/// `lib/<alias>/<step>` step ids (RFC 009): lint validates every reference
/// against the probed manifests of the document's declared libraries — a
/// typo'd alias or step name fails before the run, same standard as
/// `${alias.fn(...)}` tokens. Skipped when the `libraries:` block failed to
/// validate (its own issue is already reported at `/libraries`).
fn lint_lib_step_refs(
    value: &Value,
    kind: DocKind,
    providers: &ResolvedProviders,
    issues: &mut Vec<LintIssue>,
) {
    let step_lists: &[&str] = match kind {
        DocKind::Test => &["steps"],
        DocKind::Config => &["before", "after"],
    };
    for key in step_lists {
        let Some(steps) = value.get(key).and_then(|v| v.as_array()) else {
            continue;
        };
        for (i, step) in steps.iter().enumerate() {
            let loc = format!("/{key}/{i}");
            let Some(action) = step
                .as_object()
                .and_then(|m| m.get("use").or_else(|| m.get("uses")))
                .and_then(|v| v.as_str())
            else {
                continue;
            };
            if !action.starts_with("lib/") {
                continue;
            }
            let (alias, step_name) = match crate::step::libstep::parse_step_id(action) {
                Ok(parts) => parts,
                Err(msg) => {
                    issues.push(LintIssue {
                        location: format!("{loc}/use"),
                        problem: msg,
                        suggestion: Some("use `lib/<alias>/<step>` with the library's alias and a step from its manifest".into()),
                    });
                    continue;
                }
            };
            let Some((_, provider, _)) = providers.iter().find(|(a, _, _)| a == alias) else {
                let known: Vec<&str> = providers.iter().map(|(a, _, _)| a.as_str()).collect();
                issues.push(LintIssue {
                    location: format!("{loc}/use"),
                    problem: format!(
                        "unknown library alias '{alias}' in step id '{action}' — declared aliases: {}",
                        if known.is_empty() { "(none)".into() } else { known.join(", ") }
                    ),
                    suggestion: Some("add the library to `libraries:` (or fix the alias)".into()),
                });
                continue;
            };
            if !provider.steps().iter().any(|s| s.name == step_name) {
                let exported: Vec<&str> = provider.steps().iter().map(|s| s.name).collect();
                issues.push(LintIssue {
                    location: format!("{loc}/use"),
                    problem: format!("unknown step '{step_name}' for library '{alias}'"),
                    suggestion: Some(if exported.is_empty() {
                        "this component exports no steps (its info() lists none)".into()
                    } else {
                        format!("exported steps: {}", exported.join(", "))
                    }),
                });
            }
        }
    }
}

/// `fn(args)` → `(fn, args-text)`. The alias is already stripped; anything
/// that is not a plain call shape is `None`.
fn call_shape(call: &str) -> Option<(&str, &str)> {
    let open = call.find('(')?;
    if !call.ends_with(')') {
        return None;
    }
    let name = &call[..open];
    if name.is_empty() {
        return None;
    }
    Some((name, &call[open + 1..call.len() - 1]))
}

/// Balanced-parens/quotes check over the raw argument text (double quotes
/// shield parens, mirroring the runtime's comma-splitting rule).
fn balanced_args(inner: &str) -> Result<(), String> {
    let mut depth = 0i32;
    let mut in_quotes = false;
    for ch in inner.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '(' if !in_quotes => depth += 1,
            ')' if !in_quotes => {
                depth -= 1;
                if depth < 0 {
                    return Err("unbalanced parentheses".into());
                }
            }
            _ => {}
        }
    }
    if in_quotes {
        return Err("unterminated double quote".into());
    }
    if depth != 0 {
        return Err("unbalanced parentheses".into());
    }
    Ok(())
}

fn is_known_action(action: &str) -> bool {
    matches!(
        action,
        "std/http@v1"
            | "http"
            | "std/graphql@v1"
            | "graphql"
            | "std/tcp@v1"
            | "tcp"
            | "std/udp@v1"
            | "udp"
            | "std/tcp-connect@v1"
            | "tcp-connect"
            | "std/tcp-send@v1"
            | "tcp-send"
            | "std/tcp-exchange@v1"
            | "tcp-exchange"
            | "std/tcp-recv@v1"
            | "tcp-recv"
            | "std/tcp-close@v1"
            | "tcp-close"
            | "std/udp-connect@v1"
            | "udp-connect"
            | "std/udp-send@v1"
            | "udp-send"
            | "std/udp-exchange@v1"
            | "udp-exchange"
            | "std/udp-recv@v1"
            | "udp-recv"
            | "std/udp-close@v1"
            | "udp-close"
            | "std/pubsub@v1"
            | "pubsub"
            | "std/llm@v1"
            | "llm"
            | "std/ws@v1"
            | "ws"
            | "std/ws-connect@v1"
            | "ws-connect"
            | "std/ws-send@v1"
            | "ws-send"
            | "std/ws-recv@v1"
            | "ws-recv"
            | "std/ws-ping@v1"
            | "ws-ping"
            | "std/ws-close@v1"
            | "ws-close"
            | "std/grpc@v1"
            | "grpc"
            | "std/grpc-connect@v1"
            | "grpc-connect"
            | "std/grpc-call@v1"
            | "grpc-call"
            | "std/grpc-stream-open@v1"
            | "grpc-stream-open"
            | "std/grpc-stream-send@v1"
            | "grpc-stream-send"
            | "std/grpc-stream-recv@v1"
            | "grpc-stream-recv"
            | "std/grpc-stream-close@v1"
            | "grpc-stream-close"
            | "std/db-connect@v1"
            | "db-connect"
            | "std/db-query@v1"
            | "db-query"
            | "std/db-tx-begin@v1"
            | "db-tx-begin"
            | "std/db-tx-commit@v1"
            | "db-tx-commit"
            | "std/db-tx-rollback@v1"
            | "db-tx-rollback"
            | "std/db-close@v1"
            | "db-close"
            | "std/db-tpcab-init@v1"
            | "db-tpcab-init"
            | "std/db-tpcab@v1"
            | "db-tpcab"
            | "std/check@v1"
            | "check"
            | "std/random@v1"
            | "random"
            | "std/sleep@v1"
            | "sleep"
            | "std/log@v1"
            | "std/file-read@v1"
            | "file-read"
            | "std/read-json@v1"
            | "read-json"
            | "std/pick@v1"
            | "pick"
            | "std/file-write@v1"
            | "file-write"
            | "std/child_process@v1"
            | "child_process"
            | "std/kill_process@v1"
            | "kill_process"
            | "std/thresholds@v1"
            | "thresholds"
            | "std/set_shared_variable@v1"
            | "set_shared_variable"
            | "std/get_shared_variable@v1"
            | "get_shared_variable"
            | "log"
    )
}

fn unknown_field_issues(
    map: &serde_json::Map<String, Value>,
    known: &[&str],
    location: &str,
    issues: &mut Vec<LintIssue>,
) {
    for key in map.keys() {
        if !known.contains(&key.as_str()) {
            issues.push(LintIssue {
                location: location.to_string(),
                problem: format!("unknown field '{key}'"),
                suggestion: did_you_mean(key, known)
                    .or_else(|| Some(format!("valid fields here: {}", known.join(", ")))),
            });
        }
    }
}

/// Required-`with`-field checks for the DB action family, plus validation of
/// `db-connect`'s `driver` value. Other actions leave missing fields to
/// runtime validation; the DB family is checked at lint time because a
/// missing `id`/`query` or a typo'd driver only surfaces mid-run otherwise.
/// `with: None` means the step has no `with:` block at all — every required
/// field is missing.
fn lint_db_with(
    action: &str,
    with: Option<&serde_json::Map<String, Value>>,
    loc: &str,
    issues: &mut Vec<LintIssue>,
) {
    let required: &[&str] = match action {
        "std/db-connect@v1" | "db-connect" => &["driver", "dsn"],
        "std/db-query@v1" | "db-query" => &["id", "query"],
        "std/db-tx-begin@v1"
        | "db-tx-begin"
        | "std/db-tx-commit@v1"
        | "db-tx-commit"
        | "std/db-tx-rollback@v1"
        | "db-tx-rollback"
        | "std/db-close@v1"
        | "db-close"
        | "std/db-tpcab-init@v1"
        | "db-tpcab-init"
        | "std/db-tpcab@v1"
        | "db-tpcab" => &["id"],
        _ => return,
    };
    for field in required {
        if with.is_some_and(|w| w.contains_key(*field)) {
            continue;
        }
        let hint = match *field {
            "driver" => "postgres, mysql, or sqlite",
            "dsn" => "a driver-native connection string",
            "id" => "the output of `std/db-connect@v1`, e.g. `${{ conn.id }}`",
            "query" => "SQL text with driver-native placeholders",
            _ => unreachable!("the required-fields table only lists the above"),
        };
        issues.push(LintIssue {
            location: format!("{loc}/with"),
            problem: format!("missing required field '{field}'"),
            suggestion: Some(format!("`{action}` needs `{field}` — {hint}")),
        });
    }

    // The driver value is checkable only when it is a literal — interpolated
    // `${{ … }}` values resolve at runtime.
    if matches!(action, "std/db-connect@v1" | "db-connect") {
        if let Some(driver) = with.and_then(|w| w.get("driver")).and_then(Value::as_str) {
            if !driver.contains("${{") && !matches!(driver, "postgres" | "mysql" | "sqlite") {
                issues.push(LintIssue {
                    location: format!("{loc}/with/driver"),
                    problem: format!("unknown driver '{driver}'"),
                    suggestion: Some("expected postgres, mysql, or sqlite".into()),
                });
            }
        }
    }
}

/// Value validation for `std/http@v1`: the `source_ips` list (every entry
/// must parse, expansion under the cap) and the `pool` enum — a typo'd
/// value otherwise fails only at the first request. Interpolated
/// `${{ … }}` values resolve at runtime and skip the checks.
fn lint_http_with(
    action: &str,
    with: Option<&serde_json::Map<String, Value>>,
    loc: &str,
    issues: &mut Vec<LintIssue>,
) {
    if !matches!(action, "std/http@v1" | "http") {
        return;
    }
    let source_ips = with.and_then(|w| w.get("source_ips"));
    // A template token resolves at runtime — lint only checks literal lists.
    if let Some(value) = source_ips.filter(|v| !v.as_str().is_some_and(|s| s.contains("${"))) {
        if let Err(msg) = crate::step::http::parse_source_ips(value) {
            issues.push(LintIssue {
                location: format!("{loc}/with/source_ips"),
                problem: msg,
                suggestion: Some(
                    "e.g. `source_ips: [\"10.0.0.2\", \"10.0.0.16/28\"]` — bare IPs or CIDR prefixes"
                        .into(),
                ),
            });
        }
    }
    // A literal `pool` value is checkable here; the runtime parse otherwise
    // fails only at the first request. Interpolated values skip the check.
    if let Some(pool) = with
        .and_then(|w| w.get("pool"))
        .and_then(Value::as_str)
        .filter(|s| !s.contains("${"))
    {
        if let Err(msg) =
            crate::step::http::ClientPool::from_params(&serde_json::json!({ "pool": pool }))
        {
            issues.push(LintIssue {
                location: format!("{loc}/with/pool"),
                problem: msg,
                suggestion: Some("`pool: per-vu` (default), `shared`, or `dedicated`".into()),
            });
        }
    }
}

/// Required-`with`-field checks for `std/graphql@v1`, plus offline validation
/// of literal values: the query/document syntax (via `graphql-parser`), the
/// `method` and `pool` enums. Interpolated `${{ … }}` values resolve at
/// runtime and skip every check here.
fn lint_graphql_with(
    action: &str,
    with: Option<&serde_json::Map<String, Value>>,
    loc: &str,
    issues: &mut Vec<LintIssue>,
) {
    if !matches!(action, "std/graphql@v1" | "graphql") {
        return;
    }

    if !with.is_some_and(|w| w.contains_key("url")) {
        issues.push(LintIssue {
            location: format!("{loc}/with"),
            problem: "missing required field 'url'".into(),
            suggestion: Some("`std/graphql@v1` needs `url` — the GraphQL endpoint, e.g. `http://localhost:4000/graphql`".into()),
        });
    }

    let has_query = with.is_some_and(|w| w.contains_key("query"));
    let has_query_file = with.is_some_and(|w| w.contains_key("query_file"));
    match (has_query, has_query_file) {
        (false, false) => issues.push(LintIssue {
            location: format!("{loc}/with"),
            problem: "missing required field 'query'".into(),
            suggestion: Some(
                "`std/graphql@v1` needs `query` (inline document) or `query_file` (a .graphql file)"
                    .into(),
            ),
        }),
        (true, true) => issues.push(LintIssue {
            location: format!("{loc}/with"),
            problem: "'query' and 'query_file' are mutually exclusive".into(),
            suggestion: Some("keep one: inline `query` for short documents, `query_file` for large ones".into()),
        }),
        _ => {}
    }

    // Literal-only checks below: interpolated values resolve at runtime.
    fn literal<'a>(w: Option<&'a serde_json::Map<String, Value>>, k: &str) -> Option<&'a str> {
        w.and_then(|w| w.get(k))
            .and_then(Value::as_str)
            .filter(|s| !s.contains("${{"))
    }

    if let Some(query) = literal(with, "query") {
        if let Err(msg) = crate::step::graphql::validate_query_syntax(query) {
            issues.push(LintIssue {
                location: format!("{loc}/with/query"),
                problem: msg,
                suggestion: Some(
                    "check the document: balanced braces, valid field names, no stray commas"
                        .into(),
                ),
            });
        }
    }

    if let Some(method) = literal(with, "method") {
        if !matches!(method.to_ascii_uppercase().as_str(), "POST" | "GET") {
            issues.push(LintIssue {
                location: format!("{loc}/with/method"),
                problem: format!("invalid method '{method}'"),
                suggestion: Some("GraphQL over HTTP is POST (default) or GET".into()),
            });
        }
    }

    if let Some(pool) = literal(with, "pool") {
        if !matches!(pool, "per-vu" | "shared") {
            issues.push(LintIssue {
                location: format!("{loc}/with/pool"),
                problem: format!("invalid pool '{pool}'"),
                suggestion: Some("expected per-vu (default) or shared".into()),
            });
        }
    }
}

/// The candidate closest to `input` within edit distance 2, if any — the
/// shared core of every did-you-mean suggestion (lint fields, gRPC method
/// resolution, GraphQL schema-field validation).
pub(crate) fn closest_name<'a>(
    input: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    candidates
        .into_iter()
        .map(|c| (c, edit_distance(input, c)))
        .filter(|(_, d)| *d <= 2)
        .min_by_key(|(_, d)| *d)
        .map(|(c, _)| c)
}

/// `Some("did you mean 'check'?")` when a known name is within edit
/// distance 2 of the typo.
fn did_you_mean(input: &str, candidates: &[&str]) -> Option<String> {
    closest_name(input, candidates.iter().copied()).map(|c| format!("did you mean '{c}'?"))
}

/// Levenshtein distance, used by the linter and by `grpc` method resolution
/// for did-you-mean suggestions.
pub(crate) fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];

    for (i, ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            curr[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(curr[j] + 1);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_test_file_has_no_issues() {
        let yaml = r#"
steps:
  - name: ping
    use: std/http@v1
    with:
      method: GET
      url: https://example.com
    check:
      status: 200
    outputs: resp
"#;
        assert_eq!(lint(yaml, DocKind::Test), vec![]);
    }

    #[test]
    fn http_pool_value_lints_literals() {
        // All three modes lint clean.
        for mode in ["per-vu", "shared", "dedicated"] {
            let yaml = format!(
                "steps:\n  - use: std/http@v1\n    with:\n      url: http://x\n      pool: {mode}\n"
            );
            assert_eq!(lint(&yaml, DocKind::Test), vec![], "pool: {mode}");
        }
        // An unknown value fails at lint, at the field location.
        let yaml =
            "steps:\n  - use: std/http@v1\n    with:\n      url: http://x\n      pool: global\n";
        let issues = lint(yaml, DocKind::Test);
        let issue = issues
            .iter()
            .find(|i| i.location == "/steps/0/with/pool")
            .unwrap();
        assert!(issue.problem.contains("invalid pool 'global'"), "{issue:?}");
        assert!(issue.problem.contains("dedicated"), "{issue:?}");
    }

    #[test]
    fn http_source_ips_lints_values() {
        // A valid list (bare IPs + CIDRs, under the cap) lints clean.
        let yaml = "steps:\n  - use: std/http@v1\n    with:\n      url: http://x\n      source_ips: [\"10.0.0.2\", \"10.0.0.16/28\", \"fd00::/126\"]\n";
        assert_eq!(lint(yaml, DocKind::Test), vec![]);

        // A typo'd entry fails at lint, at the field location.
        let yaml = "steps:\n  - use: std/http@v1\n    with:\n      url: http://x\n      source_ips: [\"10.0.0.999\"]\n";
        let issues = lint(yaml, DocKind::Test);
        let issue = issues
            .iter()
            .find(|i| i.location == "/steps/0/with/source_ips")
            .unwrap();
        assert!(issue.problem.contains("10.0.0.999"), "{issue:?}");

        // Over-cap CIDR fails with the narrowing advice.
        let yaml = "steps:\n  - use: std/http@v1\n    with:\n      url: http://x\n      source_ips: [\"10.0.0.0/8\"]\n";
        let issues = lint(yaml, DocKind::Test);
        assert!(issues
            .iter()
            .any(|i| i.problem.contains("4096") && i.problem.contains("narrow")));

        // An unknown typo near the field still gets the did-you-mean pass.
        let yaml = "steps:\n  - use: std/http@v1\n    with:\n      url: http://x\n      source_ip: [\"10.0.0.2\"]\n";
        let issues = lint(yaml, DocKind::Test);
        assert!(issues
            .iter()
            .any(|i| i.problem.contains("unknown field 'source_ip'")));
    }

    #[test]
    fn valid_config_has_no_issues() {
        let yaml = "vus: 10\nduration: 30s\nreport:\n  url: http://localhost:7999\n";
        assert_eq!(lint(yaml, DocKind::Config), vec![]);
    }

    #[test]
    fn malformed_yaml_is_one_issue_with_suggestion() {
        let issues = lint("steps: [oops: {", DocKind::Test);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].problem.contains("invalid YAML"));
        assert!(issues[0].suggestion.is_some());
    }

    #[test]
    fn missing_use_reports_location_and_fix() {
        let yaml = "steps:\n  - name: ping\n    with:\n      url: https://x\n";
        let issues = lint(yaml, DocKind::Test);
        // The step names no action (neither `use` nor `uses`); the schema
        // reports this at /steps/0 and the linter attaches the action hint.
        let missing = issues
            .iter()
            .find(|i| {
                i.location == "/steps/0"
                    && i.suggestion
                        .as_deref()
                        .is_some_and(|s| s.contains("std/http@v1"))
            })
            .unwrap();
        assert!(missing
            .suggestion
            .as_deref()
            .unwrap()
            .contains("std/http@v1"));
    }

    #[test]
    fn typo_in_step_field_gets_did_you_mean() {
        let yaml = "steps:\n  - use: std/http@v1\n    with:\n      url: https://x\n    chek:\n      status: 200\n";
        let issues = lint(yaml, DocKind::Test);
        let typo = issues
            .iter()
            .find(|i| i.problem.contains("unknown field 'chek'"))
            .unwrap();
        assert_eq!(typo.suggestion.as_deref(), Some("did you mean 'check'?"));
    }

    #[test]
    fn typo_in_check_key_gets_did_you_mean() {
        let yaml = "steps:\n  - use: std/http@v1\n    with:\n      url: https://x\n    check:\n      body_containz: ok\n";
        let issues = lint(yaml, DocKind::Test);
        let typo = issues
            .iter()
            .find(|i| i.problem.contains("unknown field 'body_containz'"))
            .unwrap();
        assert_eq!(typo.location, "/steps/0/check");
        assert_eq!(
            typo.suggestion.as_deref(),
            Some("did you mean 'body_contains'?")
        );
    }

    #[test]
    fn typo_in_http_with_key_gets_did_you_mean() {
        let yaml =
            "steps:\n  - use: std/http@v1\n    with:\n      url: https://x\n      methd: GET\n";
        let issues = lint(yaml, DocKind::Test);
        let typo = issues
            .iter()
            .find(|i| i.problem.contains("unknown field 'methd'"))
            .unwrap();
        assert_eq!(typo.location, "/steps/0/with");
        assert_eq!(typo.suggestion.as_deref(), Some("did you mean 'method'?"));
    }

    #[test]
    fn unknown_action_lists_alternatives() {
        let yaml = "steps:\n  - use: std/htp@v1\n    with:\n      url: https://x\n";
        let issues = lint(yaml, DocKind::Test);
        let bad = issues
            .iter()
            .find(|i| i.problem.contains("unknown action"))
            .unwrap();
        assert_eq!(bad.location, "/steps/0/use");
        assert_eq!(
            bad.suggestion.as_deref(),
            Some("did you mean 'std/http@v1'?")
        );
    }

    #[test]
    fn config_typo_gets_did_you_mean() {
        let yaml = "vsu: 10\nduration: 30s\n";
        let issues = lint(yaml, DocKind::Config);
        let typo = issues
            .iter()
            .find(|i| i.problem.contains("unknown field 'vsu'"))
            .unwrap();
        assert_eq!(typo.suggestion.as_deref(), Some("did you mean 'vus'?"));
    }

    #[test]
    fn config_wrong_type_gets_type_suggestion() {
        let issues = lint("vus: ten\n", DocKind::Config);
        let wrong = issues
            .iter()
            .find(|i| i.problem.contains("is not of type \"integer\""))
            .unwrap();
        assert!(wrong.suggestion.as_deref().unwrap().contains("vus: 10"));
    }

    #[test]
    fn detect_kind_by_steps_key() {
        assert_eq!(detect_kind("steps: []\n"), DocKind::Test);
        assert_eq!(detect_kind("vus: 5\n"), DocKind::Config);
        assert_eq!(detect_kind("not: [valid"), DocKind::Config);
    }

    #[test]
    fn edit_distance_basics() {
        assert_eq!(edit_distance("check", "check"), 0);
        assert_eq!(edit_distance("chek", "check"), 1);
        assert_eq!(edit_distance("vsu", "vus"), 2);
        assert!(edit_distance("completely", "different") > 2);
    }

    #[test]
    fn unrelated_unknown_field_lists_valid_fields() {
        let yaml = "steps:\n  - use: std/log@v1\n    frobnicate: yes\n";
        let issues = lint(yaml, DocKind::Test);
        let unknown = issues
            .iter()
            .find(|i| i.problem.contains("unknown field 'frobnicate'"))
            .unwrap();
        assert!(unknown
            .suggestion
            .as_deref()
            .unwrap()
            .contains("valid fields here"));
    }

    #[test]
    fn grpc_family_lints_clean() {
        let yaml = r#"
steps:
  - name: connect
    use: std/grpc-connect@v1
    with:
      url: grpcs://api.example.com
      reflection: true
      metadata: { authorization: Bearer x }
    outputs: conn
  - name: call
    use: grpc-call
    with:
      id: "${{ conn.id }}"
      method: "pkg.Svc/Method"
      payload: { message: hi }
      expect_status: 0
      timeout: 5000
  - name: open
    use: std/grpc-stream-open@v1
    with: { id: "${{ conn.id }}", method: "pkg.Svc/Stream" }
    outputs: stream
  - name: send
    use: std/grpc-stream-send@v1
    with: { id: "${{ stream.id }}", payload: { message: hi }, repeat: 3, interval_ms: 10 }
  - name: recv
    use: std/grpc-stream-recv@v1
    with: { id: "${{ stream.id }}", until_contains: hi, timeout: 1000 }
  - name: close
    use: std/grpc-stream-close@v1
    with: { id: "${{ stream.id }}", expect_status: 0 }
  - name: oneshot
    use: std/grpc@v1
    with:
      url: grpc://127.0.0.1:50051
      descriptor_set: "AAAA"
      method: "pkg.Svc/Method"
      payload_base64: "CAE="
"#;
        assert_eq!(lint(yaml, DocKind::Test), vec![]);
    }

    #[test]
    fn typo_in_grpc_action_gets_did_you_mean() {
        let yaml = "steps:\n  - use: std/grpc-clal@v1\n    with:\n      id: grpc-1\n";
        let issues = lint(yaml, DocKind::Test);
        let bad = issues
            .iter()
            .find(|i| i.problem.contains("unknown action"))
            .unwrap();
        assert_eq!(
            bad.suggestion.as_deref(),
            Some("did you mean 'std/grpc-call@v1'?")
        );
    }

    #[test]
    fn typo_in_grpc_with_key_gets_did_you_mean() {
        let yaml =
            "steps:\n  - use: std/grpc-call@v1\n    with:\n      id: grpc-1\n      paylod: {}\n";
        let issues = lint(yaml, DocKind::Test);
        let typo = issues
            .iter()
            .find(|i| i.problem.contains("unknown field 'paylod'"))
            .unwrap();
        assert_eq!(typo.location, "/steps/0/with");
        assert_eq!(typo.suggestion.as_deref(), Some("did you mean 'payload'?"));
    }

    // -----------------------------------------------------------------
    // pro capability gates
    // -----------------------------------------------------------------

    #[test]
    fn webrtc_block_without_the_pro_module_is_a_lint_issue() {
        // OSS lint: nothing registered for `pro/webrtc-connect@v1` (the
        // registry is process-global; the registered case lives in the
        // `webrtc_gate` integration test).
        let yaml = "vus: 1\nwebrtc:\n  max_peer_connections: 10\n";
        let issues = lint(yaml, DocKind::Config);
        let issue = issues
            .iter()
            .find(|i| i.location == "/webrtc")
            .expect("gate issue present");
        assert_eq!(
            issue.problem,
            "the 'webrtc:' config block requires the pro webrtc module (pro/webrtc-* actions) — this build does not include it"
        );
    }

    #[test]
    fn config_without_webrtc_lints_clean() {
        assert_eq!(lint("vus: 1\nduration: 10s\n", DocKind::Config), vec![]);
    }

    // -----------------------------------------------------------------
    // std/child_process@v1 / std/kill_process@v1 + config `after`
    // -----------------------------------------------------------------

    #[test]
    fn process_actions_and_after_section_lint_clean() {
        let yaml = r#"
vus: 5
duration: 30s
allow_process_actions: true
before:
  - name: web
    uses: std/child_process@v1
    with:
      command: python3
      args: ["-m", "http.server", "8080"]
      env: { API_URL: http://localhost:8080 }
      cwd: scripts/
      port: 8080
      restart: on-failure
      max_restarts: 3
      backoff_ms: 1000
      buffer_kb: 128
      waitUntil:
        stdout_contains: "Serving HTTP"
        stderr_contains: "warn"
        stdout_matches: "listening on \\d+"
        stderr_matches: "err\\d+"
        port_open: 8080
        timeout: 15s
        on_timeout: fail
    outputs: web
after:
  - name: stop web
    uses: std/kill_process@v1
    with:
      name: web
      signal: TERM
      grace_ms: 5000
      tree: true
"#;
        assert_eq!(lint(yaml, DocKind::Config), vec![]);
    }

    #[test]
    fn process_action_aliases_lint_clean() {
        let yaml = r#"
allow_process_actions: true
before:
  - uses: child_process
    with: { command: sh, args: ["-c", "sleep 5"], waitUntil: 'contains(stdout, "ready")' }
after:
  - uses: kill_process
    with: { pid: 12345 }
"#;
        assert_eq!(lint(yaml, DocKind::Config), vec![]);
    }

    #[test]
    fn typo_in_child_process_with_key_gets_did_you_mean() {
        let yaml = "steps:\n  - use: std/child_process@v1\n    with:\n      comand: sh\n";
        let issues = lint(yaml, DocKind::Test);
        let typo = issues
            .iter()
            .find(|i| i.problem.contains("unknown field 'comand'"))
            .unwrap();
        assert_eq!(typo.location, "/steps/0/with");
        assert_eq!(typo.suggestion.as_deref(), Some("did you mean 'command'?"));
    }

    #[test]
    fn typo_in_kill_process_with_key_gets_did_you_mean() {
        let yaml = "steps:\n  - use: std/kill_process@v1\n    with:\n      name: web\n      siganl: TERM\n";
        let issues = lint(yaml, DocKind::Test);
        let typo = issues
            .iter()
            .find(|i| i.problem.contains("unknown field 'siganl'"))
            .unwrap();
        assert_eq!(typo.location, "/steps/0/with");
        assert_eq!(typo.suggestion.as_deref(), Some("did you mean 'signal'?"));
    }

    #[test]
    fn typo_in_wait_until_key_gets_did_you_mean() {
        let yaml = r#"
steps:
  - use: std/child_process@v1
    with:
      command: sh
      waitUntil:
        stdout_containz: ready
"#;
        let issues = lint(yaml, DocKind::Test);
        let typo = issues
            .iter()
            .find(|i| i.problem.contains("unknown field 'stdout_containz'"))
            .unwrap();
        assert_eq!(typo.location, "/steps/0/with/waitUntil");
        assert_eq!(
            typo.suggestion.as_deref(),
            Some("did you mean 'stdout_contains'?")
        );
    }

    #[test]
    fn after_steps_are_linted_like_before_steps() {
        let yaml = r#"
after:
  - use: std/htp@v1
    with: { url: https://x }
"#;
        let issues = lint(yaml, DocKind::Config);
        let bad = issues
            .iter()
            .find(|i| i.problem.contains("unknown action"))
            .unwrap();
        assert_eq!(bad.location, "/after/0/use");
        assert_eq!(
            bad.suggestion.as_deref(),
            Some("did you mean 'std/http@v1'?")
        );
    }

    #[test]
    fn unknown_config_field_near_after_gets_did_you_mean() {
        let yaml = "vus: 1\naftr: []\n";
        let issues = lint(yaml, DocKind::Config);
        let typo = issues
            .iter()
            .find(|i| i.problem.contains("unknown field 'aftr'"))
            .unwrap();
        assert_eq!(typo.suggestion.as_deref(), Some("did you mean 'after'?"));
    }

    // -----------------------------------------------------------------
    // Config load profiles (stages / arrival)
    // -----------------------------------------------------------------

    #[test]
    fn config_with_stages_lints_clean() {
        let yaml = r#"
stages:
  - { duration: 30s, target: 10 }
  - { duration: 1m, target: 10 }
  - { duration: 30s, target: 0 }
"#;
        assert_eq!(lint(yaml, DocKind::Config), vec![]);
        assert!(lint_warnings(yaml, DocKind::Config).is_empty());
    }

    #[test]
    fn config_with_arrival_lints_clean() {
        let yaml = r#"
arrival:
  max_vus: 100
  pre_allocated_vus: 10
  stages:
    - { duration: 30s, rate: 5 }
    - { duration: 1m, rate: 20 }
"#;
        assert_eq!(lint(yaml, DocKind::Config), vec![]);
    }

    #[test]
    fn config_with_stages_and_arrival_is_an_error() {
        let yaml = r#"
stages:
  - { duration: 30s, target: 10 }
arrival:
  max_vus: 10
  stages:
    - { duration: 30s, rate: 5 }
"#;
        let issues = lint(yaml, DocKind::Config);
        assert!(
            issues
                .iter()
                .any(|i| i.problem.contains("mutually exclusive")),
            "{issues:?}"
        );
    }

    #[test]
    fn config_with_empty_or_broken_stages_is_an_error() {
        let issues = lint("stages: []\n", DocKind::Config);
        assert!(
            issues
                .iter()
                .any(|i| i.location == "/stages" && i.problem.contains("at least one stage")),
            "{issues:?}"
        );

        let issues = lint(
            "stages:\n  - { duration: 0s, target: 5 }\n",
            DocKind::Config,
        );
        assert!(
            issues.iter().any(|i| i.problem.contains("stages[0]")),
            "{issues:?}"
        );

        let issues = lint(
            "arrival:\n  stages:\n    - { duration: 30s, rate: 5 }\n",
            DocKind::Config,
        );
        assert!(
            issues.iter().any(|i| i.problem.contains("max_vus")),
            "{issues:?}"
        );
    }

    #[test]
    fn config_with_stages_and_fixed_fields_warns_but_passes() {
        let yaml = "vus: 10\nduration: 30s\nstages:\n  - { duration: 30s, target: 10 }\n";
        // Not an error — the profile simply wins.
        assert_eq!(lint(yaml, DocKind::Config), vec![]);
        let warnings = lint_warnings(yaml, DocKind::Config);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("override"), "{warnings:?}");
        // Test documents never warn.
        assert!(lint_warnings("steps: []\n", DocKind::Test).is_empty());
    }

    #[test]
    fn thresholds_gate_with_step_level_severity_and_message_lints_clean() {
        let yaml = r#"
vus: 1
duration: 30s
after:
  - name: slo gate
    use: std/thresholds@v1
    with:
      db_query_duration: ["p95<500", "max<2000"]
      db_query_failed: ["rate<0.05"]
      db_errors: ["count==0"]
    severity: warn
    message: "checkout SLO"
"#;
        let issues = lint(yaml, DocKind::Config);
        assert!(issues.is_empty(), "{issues:?}");
    }

    // -----------------------------------------------------------------
    // abort_on_fail / http_debug (k6-style mid-run abort)
    // -----------------------------------------------------------------

    #[test]
    fn abort_gate_with_http_debug_lints_clean() {
        let yaml = r#"
vus: 1
duration: 30s
after:
  - name: slo gate
    use: std/thresholds@v1
    with:
      http_req_failed: ["rate<0.05"]
    abort_on_fail: true
    http_debug: error
"#;
        let issues = lint(yaml, DocKind::Config);
        assert!(issues.is_empty(), "{issues:?}");
    }

    #[test]
    fn http_debug_without_abort_on_fail_is_a_lint_issue() {
        let yaml = r#"
vus: 1
duration: 30s
after:
  - name: slo gate
    use: std/thresholds@v1
    with: { http_req_failed: ["rate<0.05"] }
    http_debug: error
"#;
        let issues = lint(yaml, DocKind::Config);
        let issue = issues
            .iter()
            .find(|i| i.location == "/after/0/http_debug")
            .expect("http_debug issue present");
        assert!(issue.problem.contains("abort_on_fail"), "{issue:?}");
    }

    #[test]
    fn http_debug_unknown_mode_is_a_lint_issue() {
        let yaml = r#"
vus: 1
duration: 30s
after:
  - name: slo gate
    use: std/thresholds@v1
    with: { http_req_failed: ["rate<0.05"] }
    abort_on_fail: true
    http_debug: verbose
"#;
        let issues = lint(yaml, DocKind::Config);
        let issue = issues
            .iter()
            .find(|i| i.location == "/after/0/http_debug")
            .expect("http_debug issue present");
        assert!(
            issue.problem.contains("unknown http_debug 'verbose'"),
            "{issue:?}"
        );
        assert!(
            issue.suggestion.as_deref().unwrap().contains("error"),
            "{issue:?}"
        );
    }

    #[test]
    fn abort_fields_on_a_non_thresholds_step_are_a_lint_issue() {
        let yaml = r#"
vus: 1
duration: 30s
after:
  - name: hit
    use: std/http@v1
    with: { url: http://x }
    abort_on_fail: true
"#;
        let issues = lint(yaml, DocKind::Config);
        assert!(
            issues
                .iter()
                .any(|i| i.problem.contains("do not support abort_on_fail")),
            "{issues:?}"
        );
    }

    #[test]
    fn abort_gate_outside_after_is_a_lint_issue() {
        // Test documents have no `after:` — the field can never be armed.
        let yaml = r#"
steps:
  - name: slo gate
    use: std/thresholds@v1
    with: { http_req_failed: ["rate<0.05"] }
    abort_on_fail: true
"#;
        let issues = lint(yaml, DocKind::Test);
        assert!(
            issues
                .iter()
                .any(|i| i.problem.contains("only valid on `after:` steps")),
            "{issues:?}"
        );

        // Same for a config's `before:` block.
        let yaml = r#"
vus: 1
duration: 30s
before:
  - name: slo gate
    use: std/thresholds@v1
    with: { http_req_failed: ["rate<0.05"] }
    http_debug: error
    abort_on_fail: true
"#;
        let issues = lint(yaml, DocKind::Config);
        assert!(
            issues
                .iter()
                .any(|i| i.problem.contains("only valid on `after:` steps")),
            "{issues:?}"
        );
    }

    #[test]
    fn abort_on_fail_with_advisory_severity_is_a_lint_issue() {
        let yaml = r#"
vus: 1
duration: 30s
after:
  - name: slo gate
    use: std/thresholds@v1
    with: { http_req_failed: ["rate<0.05"] }
    severity: warn
    abort_on_fail: true
"#;
        let issues = lint(yaml, DocKind::Config);
        let issue = issues
            .iter()
            .find(|i| i.location == "/after/0/abort_on_fail")
            .expect("abort_on_fail issue present");
        assert!(issue.problem.contains("severity: fail"), "{issue:?}");
    }

    // -----------------------------------------------------------------
    // std/db-*@v1 family
    // -----------------------------------------------------------------

    #[test]
    fn tpcab_lints_fields_and_required_id() {
        let clean = r#"
steps:
  - use: std/db-tpcab-init@v1
    with: { id: "${{ db.id }}", branches: 1, accounts_per_branch: 100000, tellers_per_branch: 10, drop_existing: true, timeout_ms: 300000 }
  - use: std/db-tpcab@v1
    with: { id: "${{ db.id }}", branches: 1, accounts_per_branch: 100000, tellers_per_branch: 10, timeout_ms: 30000 }
"#;
        let issues = lint(clean, DocKind::Test);
        assert!(issues.is_empty(), "{issues:?}");

        let issues = lint(
            "steps:\n  - use: std/db-tpcab@v1\n    with: { branch: 1 }\n",
            DocKind::Test,
        );
        assert!(issues
            .iter()
            .any(|i| i.problem.contains("missing required field 'id'")));
        assert!(issues
            .iter()
            .any(|i| i.problem.contains("unknown field 'branch'")));
    }

    #[test]
    fn db_family_lints_clean() {
        let yaml = r#"
steps:
  - name: open db
    use: std/db-connect@v1
    with:
      driver: sqlite
      dsn: "sqlite::memory:"
    outputs: db
  - name: begin tx
    use: std/db-tx-begin@v1
    with: { id: "${{ db.id }}" }
  - name: record
    use: std/db-query@v1
    with:
      id: "${{ db.id }}"
      query: INSERT INTO hits (path, status) VALUES (?, ?)
      params: ["/api/checkout", 200]
      max_rows: 100
      timeout_ms: 5000
  - name: commit
    use: std/db-tx-commit@v1
    with: { id: "${{ db.id }}" }
  - name: hang up
    use: std/db-close@v1
    with: { id: "${{ db.id }}" }
"#;
        assert_eq!(lint(yaml, DocKind::Test), vec![]);
    }

    #[test]
    fn db_query_missing_required_fields_is_reported() {
        let yaml = "steps:\n  - use: std/db-query@v1\n    with:\n      timeout_ms: 500\n";
        let issues = lint(yaml, DocKind::Test);
        for field in ["id", "query"] {
            let missing = issues
                .iter()
                .find(|i| i.problem == format!("missing required field '{field}'"))
                .unwrap_or_else(|| panic!("no issue for missing '{field}': {issues:?}"));
            assert_eq!(missing.location, "/steps/0/with");
            assert!(missing.suggestion.is_some());
        }
    }

    #[test]
    fn db_query_without_with_block_reports_every_required_field() {
        let yaml = "steps:\n  - use: std/db-query@v1\n";
        let issues = lint(yaml, DocKind::Test);
        for field in ["id", "query"] {
            assert!(
                issues
                    .iter()
                    .any(|i| i.problem == format!("missing required field '{field}'")),
                "no issue for missing '{field}': {issues:?}"
            );
        }
    }

    #[test]
    fn db_tx_and_close_missing_id_is_reported() {
        let yaml = r#"
steps:
  - use: std/db-tx-begin@v1
    with: { timeout_ms: 100 }
  - use: std/db-tx-rollback@v1
    with: {}
  - use: std/db-close@v1
"#;
        let issues = lint(yaml, DocKind::Test);
        for step in 0..3 {
            let missing = issues
                .iter()
                .find(|i| {
                    i.problem == "missing required field 'id'"
                        && i.location == format!("/steps/{step}/with")
                })
                .unwrap_or_else(|| panic!("no missing-id issue for step {step}: {issues:?}"));
            assert!(missing
                .suggestion
                .as_deref()
                .unwrap()
                .contains("db-connect"));
        }
    }

    #[test]
    fn db_connect_missing_driver_and_dsn_is_reported() {
        let yaml = "steps:\n  - use: std/db-connect@v1\n    with:\n      pool_size: 4\n";
        let issues = lint(yaml, DocKind::Test);
        for field in ["driver", "dsn"] {
            assert!(
                issues
                    .iter()
                    .any(|i| i.problem == format!("missing required field '{field}'")),
                "no issue for missing '{field}': {issues:?}"
            );
        }
    }

    #[test]
    fn db_connect_unknown_driver_is_reported() {
        let yaml =
            "steps:\n  - use: std/db-connect@v1\n    with:\n      driver: oracle\n      dsn: x\n";
        let issues = lint(yaml, DocKind::Test);
        let bad = issues
            .iter()
            .find(|i| i.problem.contains("unknown driver 'oracle'"))
            .unwrap();
        assert_eq!(bad.location, "/steps/0/with/driver");
        assert_eq!(
            bad.suggestion.as_deref(),
            Some("expected postgres, mysql, or sqlite")
        );
    }

    #[test]
    fn db_connect_interpolated_driver_is_not_flagged() {
        // Interpolated values resolve at runtime — lint cannot know them.
        let yaml = "steps:\n  - use: std/db-connect@v1\n    with:\n      driver: \"${{ vars.driver }}\"\n      dsn: \"${{ vars.dsn }}\"\n";
        assert_eq!(lint(yaml, DocKind::Test), vec![]);
    }

    #[test]
    fn graphql_valid_step_has_no_issues() {
        let yaml = r#"
steps:
  - name: fetch viewer
    use: std/graphql@v1
    with:
      url: http://localhost:4000/graphql
      query: |
        query GetViewer { viewer { id name } }
      variables: { "id": "${{ vars.id }}" }
      method: POST
      pool: shared
      introspection: false
"#;
        assert_eq!(lint(yaml, DocKind::Test), vec![]);
    }

    #[test]
    fn graphql_missing_url_and_query_is_reported() {
        let yaml = "steps:\n  - use: std/graphql@v1\n    with:\n      timeout: 500\n";
        let issues = lint(yaml, DocKind::Test);
        for field in ["url", "query"] {
            assert!(
                issues
                    .iter()
                    .any(|i| i.problem == format!("missing required field '{field}'")
                        && i.location == "/steps/0/with"),
                "no issue for missing '{field}': {issues:?}"
            );
        }
    }

    #[test]
    fn graphql_query_and_query_file_conflict_is_reported() {
        let yaml = "steps:\n  - use: std/graphql@v1\n    with:\n      url: http://x/graphql\n      query: \"{ a }\"\n      query_file: q.graphql\n";
        let issues = lint(yaml, DocKind::Test);
        assert!(issues
            .iter()
            .any(|i| i.problem.contains("mutually exclusive")));
    }

    #[test]
    fn graphql_bad_syntax_is_reported_with_location() {
        let yaml = "steps:\n  - use: std/graphql@v1\n    with:\n      url: http://x/graphql\n      query: \"{ broken {{ \"\n";
        let issues = lint(yaml, DocKind::Test);
        let syntax = issues
            .iter()
            .find(|i| i.problem.contains("invalid GraphQL syntax"))
            .unwrap_or_else(|| panic!("no syntax issue: {issues:?}"));
        assert_eq!(syntax.location, "/steps/0/with/query");
    }

    #[test]
    fn graphql_interpolated_query_skips_syntax_check() {
        // A `${{ }}` query resolves at run time — lint must not parse it.
        let yaml = "steps:\n  - use: std/graphql@v1\n    with:\n      url: http://x/graphql\n      query: \"${{ vars.q }}\"\n";
        assert_eq!(lint(yaml, DocKind::Test), vec![]);
    }

    #[test]
    fn graphql_bad_method_and_pool_are_reported() {
        let yaml = "steps:\n  - use: std/graphql@v1\n    with:\n      url: http://x/graphql\n      query: \"{ a }\"\n      method: PUT\n      pool: fancy\n";
        let issues = lint(yaml, DocKind::Test);
        assert!(issues
            .iter()
            .any(|i| i.problem == "invalid method 'PUT'" && i.location == "/steps/0/with/method"));
        assert!(issues
            .iter()
            .any(|i| i.problem == "invalid pool 'fancy'" && i.location == "/steps/0/with/pool"));
    }

    #[test]
    fn graphql_unknown_with_field_gets_did_you_mean() {
        let yaml = "steps:\n  - use: std/graphql@v1\n    with:\n      url: http://x/graphql\n      qurey: \"{ a }\"\n";
        let issues = lint(yaml, DocKind::Test);
        let typo = issues
            .iter()
            .find(|i| i.problem.contains("unknown field 'qurey'"))
            .unwrap();
        assert_eq!(typo.suggestion.as_deref(), Some("did you mean 'query'?"));
    }

    #[tokio::test]
    async fn graphql_remote_unreachable_endpoint_is_a_note_not_an_issue() {
        let yaml = "steps:\n  - use: std/graphql@v1\n    with:\n      url: \"http://127.0.0.1:1/graphql\"\n      query: \"{ a }\"\n";
        let (issues, notes) = lint_graphql_remote(yaml, false).await;
        assert!(issues.is_empty(), "unreachable endpoint never fails lint");
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("could not introspect"));
    }

    #[tokio::test]
    async fn graphql_remote_introspection_false_skips_the_step() {
        let yaml = "steps:\n  - use: std/graphql@v1\n    with:\n      url: \"http://127.0.0.1:1/graphql\"\n      query: \"{ a }\"\n      introspection: false\n";
        let (issues, notes) = lint_graphql_remote(yaml, false).await;
        assert!(issues.is_empty() && notes.is_empty());
    }

    #[tokio::test]
    async fn graphql_remote_sdl_file_validates_offline() {
        let dir = tempfile::tempdir().unwrap();
        let sdl = dir.path().join("schema.graphql");
        std::fs::write(
            &sdl,
            "type Query { viewer: Viewer }\ntype Viewer { id: ID }",
        )
        .unwrap();
        let yaml = format!(
            "steps:\n  - use: std/graphql@v1\n    with:\n      url: \"http://x/graphql\"\n      query: \"{{ viewr {{ id }} }}\"\n      schema_file: {}\n",
            sdl.display()
        );
        // `offline: true` still validates against the SDL — no network needed.
        let (issues, _) = lint_graphql_remote(&yaml, true).await;
        assert_eq!(issues.len(), 1);
        assert!(issues[0].problem.contains("unknown field 'viewr'"));
        assert_eq!(issues[0].location, "/steps/0/with/query");
    }

    #[tokio::test]
    async fn graphql_remote_interpolated_values_skip_the_step() {
        let yaml = "steps:\n  - use: std/graphql@v1\n    with:\n      url: \"${{ vars.url }}\"\n      query: \"${{ vars.q }}\"\n";
        let (issues, notes) = lint_graphql_remote(yaml, false).await;
        assert!(issues.is_empty() && notes.is_empty());
    }

    #[test]
    fn typo_in_db_query_with_key_gets_did_you_mean() {
        let yaml =
            "steps:\n  - use: std/db-query@v1\n    with:\n      id: db-1\n      qurey: SELECT 1\n";
        let issues = lint(yaml, DocKind::Test);
        let typo = issues
            .iter()
            .find(|i| i.problem.contains("unknown field 'qurey'"))
            .unwrap();
        assert_eq!(typo.location, "/steps/0/with");
        assert_eq!(typo.suggestion.as_deref(), Some("did you mean 'query'?"));
        // …and the missing required field is still reported on its own.
        assert!(issues
            .iter()
            .any(|i| i.problem == "missing required field 'query'"));
    }

    // -----------------------------------------------------------------
    // Libraries: declarations and ${alias.fn(...)} tokens (RFC 005)
    // -----------------------------------------------------------------

    const LIB_TEST: &str = r#"
libraries:
  - use: '@std/random@v1'
    capabilities: []
steps:
  - use: std/http@v1
    with:
      url: https://x
      body: '{"id": "${random.uuid4()}", "n": "${random.int(1,100)}", "seq": "${seq}"}'
"#;

    #[test]
    fn clean_library_usage_lints_without_issues_or_warnings() {
        assert_eq!(lint(LIB_TEST, DocKind::Test), vec![]);
        assert!(lint_warnings(LIB_TEST, DocKind::Test).is_empty());
    }

    #[test]
    fn library_entry_without_capabilities_key_is_a_declaration_issue() {
        // Same message as config load and run, surfaced at /libraries.
        let yaml = r#"
libraries:
  - use: '@std/random@v1'
steps:
  - use: std/log@v1
    with: { message: hi }
"#;
        let issues = lint(yaml, DocKind::Test);
        let bad = issues
            .iter()
            .find(|i| i.location == "/libraries")
            .unwrap_or_else(|| panic!("no /libraries issue: {issues:?}"));
        assert!(
            bad.problem.contains(
                "missing `capabilities:` — declare `capabilities: []` explicitly if the library needs no grants (omitting the key is no longer allowed)"
            ),
            "{bad:?}"
        );
        // An explicit empty list lints clean.
        let ok = yaml.replace(
            "  - use: '@std/random@v1'\n",
            "  - use: '@std/random@v1'\n    capabilities: []\n",
        );
        assert_eq!(lint(&ok, DocKind::Test), vec![]);
    }

    #[test]
    fn unknown_alias_is_a_warning_not_an_issue() {
        let yaml = r#"
libraries:
  - use: '@std/random@v1'
    capabilities: []
steps:
  - use: std/http@v1
    with:
      url: https://x
      body: "${faker.email()}"
"#;
        // Backward compatibility: verbatim at runtime, so lint must not fail…
        assert_eq!(lint(yaml, DocKind::Test), vec![]);
        // …but the warning names the alias and the verbatim behavior.
        let warnings = lint_warnings(yaml, DocKind::Test);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("unknown library alias 'faker'"),
            "{warnings:?}"
        );
        assert!(
            warnings[0].contains("left verbatim at runtime"),
            "{warnings:?}"
        );
        assert!(warnings[0].contains("/steps/0/with"), "{warnings:?}");
    }

    #[test]
    fn known_alias_unknown_function_is_an_error_listing_functions() {
        let yaml = r#"
libraries:
  - use: '@std/random@v1'
    capabilities: []
steps:
  - use: std/http@v1
    with:
      url: https://x
      body: "${random.uuid9()}"
"#;
        let issues = lint(yaml, DocKind::Test);
        let bad = issues
            .iter()
            .find(|i| i.problem.contains("unknown function 'random.uuid9'"))
            .unwrap_or_else(|| panic!("no unknown-function issue: {issues:?}"));
        assert_eq!(bad.location, "/steps/0/with");
        assert_eq!(bad.suggestion.as_deref(), Some("did you mean 'uuid4'?"));

        // A function name with no near miss lists everything available.
        let yaml = yaml.replace("uuid9", "frobnicate");
        let issues = lint(&yaml, DocKind::Test);
        let bad = issues
            .iter()
            .find(|i| i.problem.contains("unknown function 'random.frobnicate'"))
            .unwrap();
        assert!(
            bad.suggestion
                .as_deref()
                .unwrap()
                .contains("available functions: "),
            "{bad:?}"
        );
    }

    #[test]
    fn malformed_library_call_is_an_issue() {
        let yaml = r#"
libraries:
  - use: '@std/random@v1'
    capabilities: []
steps:
  - use: std/http@v1
    with:
      url: https://x
      body: "${random.int(1,100}"
"#;
        // Unterminated `(`: the token scan closes at `}`, the call shape
        // fails (does not end with `)`).
        let issues = lint(yaml, DocKind::Test);
        assert!(
            issues
                .iter()
                .any(|i| i.problem.contains("invalid library call")),
            "{issues:?}"
        );
    }

    #[test]
    fn denied_function_in_a_token_is_an_issue() {
        let yaml = r#"
libraries:
  - use: '@std/random@v1'
    capabilities: []
    deny: [email]
steps:
  - use: std/http@v1
    with:
      url: https://x
      body: '{"id": "${random.uuid4()}", "e": "${random.email()}"}'
"#;
        let issues = lint(yaml, DocKind::Test);
        let bad = issues
            .iter()
            .find(|i| i.problem.contains("deny"))
            .unwrap_or_else(|| panic!("no deny issue: {issues:?}"));
        assert_eq!(bad.location, "/steps/0/with");
        assert!(bad.problem.contains("random.email"), "{bad:?}");
        // The whitelisted-by-default call stays clean.
        assert!(
            !issues.iter().any(|i| i.problem.contains("uuid4")),
            "{issues:?}"
        );
    }

    #[test]
    fn function_outside_the_allow_list_is_an_issue() {
        let yaml = r#"
libraries:
  - use: '@std/random@v1'
    capabilities: []
    allow: [uuid4]
steps:
  - use: std/http@v1
    with:
      url: https://x
      body: '{"id": "${random.uuid4()}", "n": "${random.int(1,100)}"}'
"#;
        let issues = lint(yaml, DocKind::Test);
        let bad = issues
            .iter()
            .find(|i| i.problem.contains("allow"))
            .unwrap_or_else(|| panic!("no allow issue: {issues:?}"));
        assert!(bad.problem.contains("random.int"), "{bad:?}");
        assert!(
            !issues.iter().any(|i| i.problem.contains("uuid4")),
            "{issues:?}"
        );
    }

    #[test]
    fn rule_names_unknown_to_the_library_are_declaration_issues() {
        // A typo'd rule name would silently never fire — validate_libraries
        // rejects it, and lint surfaces that same error at /libraries.
        for field in ["allow", "deny", "log"] {
            let yaml = format!(
                "libraries:\n  - use: '@std/random@v1'\n    capabilities: []\n    {field}: [nope]\nsteps:\n  - use: std/log@v1\n    with: {{ message: hi }}\n"
            );
            let issues = lint(&yaml, DocKind::Test);
            let bad = issues
                .iter()
                .find(|i| i.location == "/libraries")
                .unwrap_or_else(|| panic!("{field}: no /libraries issue: {issues:?}"));
            assert!(
                bad.problem
                    .contains(&format!("unknown function 'nope' in `{field}:`")),
                "{field} → {bad:?}"
            );
        }
    }

    #[test]
    fn invalid_library_declaration_is_surfaced_not_duplicated() {
        // An unresolved remote ref is a core validation error (it means the
        // caller skipped perfscale.lock resolution); lint reports the same
        // message at /libraries instead of reimplementing the check.
        let yaml = r#"
libraries:
  - use: 'https://x.test/fixer-ids.wasm'
    capabilities: []
    sha256: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'
steps:
  - use: std/log@v1
    with: { message: hi }
"#;
        let issues = lint(yaml, DocKind::Test);
        let bad = issues
            .iter()
            .find(|i| i.location == "/libraries")
            .unwrap_or_else(|| panic!("no /libraries issue: {issues:?}"));
        assert!(bad.problem.contains("perfscale.lock"), "{bad:?}");

        // Same for a config document.
        let yaml = "libraries:\n  - use: '@std/faker@v1'\n    capabilities: []\n";
        let issues = lint(yaml, DocKind::Config);
        assert!(
            issues
                .iter()
                .any(|i| i.location == "/libraries" && i.problem.contains("unknown library")),
            "{issues:?}"
        );
    }

    #[test]
    fn config_before_steps_are_checked_against_config_libraries() {
        let yaml = r#"
vus: 1
duration: 5s
libraries:
  - use: '@std/random@v1'
    capabilities: []
    as: ids
before:
  - use: std/log@v1
    with:
      message: "run ${ids.uuid4()} ${ids.nope()}"
"#;
        let issues = lint(yaml, DocKind::Config);
        let bad = issues
            .iter()
            .find(|i| i.problem.contains("unknown function 'ids.nope'"))
            .unwrap_or_else(|| panic!("no unknown-function issue: {issues:?}"));
        assert_eq!(bad.location, "/before/0/with");
        // The valid call produced nothing.
        assert!(
            !issues.iter().any(|i| i.problem.contains("uuid4")),
            "{issues:?}"
        );
    }

    #[test]
    fn tokens_are_not_checked_without_declared_libraries() {
        // No `libraries:` block → dotted tokens stay lint-invisible (they may
        // be pro-engine tokens or plain literal text).
        let yaml = "steps:\n  - use: std/log@v1\n    with:\n      message: \"${faker.email()}\"\n";
        assert_eq!(lint(yaml, DocKind::Test), vec![]);
        assert!(lint_warnings(yaml, DocKind::Test).is_empty());
    }

    // --- multi-document lint (RFC 009 shared library context) ---------------

    /// Libraries declared in the config validate tokens in the test (and vice
    /// versa): the runtime concatenates both documents' `libraries:`.
    #[test]
    fn lint_multi_shares_libraries_across_documents() {
        let config = "libraries:\n  - use: '@std/random@v1'\n    capabilities: []\n    as: ids\nvus: 1\nduration: 1s\n";
        let test = "steps:\n  - use: std/log@v1\n    with:\n      message: \"${ids.ulid()}\"\n";
        let results = lint_multi(&[
            (test.to_string(), DocKind::Test),
            (config.to_string(), DocKind::Config),
        ]);
        assert!(results[0].0.is_empty(), "{:?}", results[0]);
        assert!(
            results[0].1.is_empty(),
            "no false unknown-alias warning: {:?}",
            results[0].1
        );
        assert!(results[1].0.is_empty(), "{:?}", results[1]);

        // The reverse direction: declared in the test, used in the config's
        // `before:` block.
        let config2 = "before:\n  - use: std/log@v1\n    with:\n      message: \"${ids.ulid()}\"\nvus: 1\nduration: 1s\n";
        let test2 = "libraries:\n  - use: '@std/random@v1'\n    capabilities: []\n    as: ids\nsteps:\n  - use: std/log@v1\n    with:\n      message: ok\n";
        let results = lint_multi(&[
            (test2.to_string(), DocKind::Test),
            (config2.to_string(), DocKind::Config),
        ]);
        assert!(results[0].0.is_empty(), "{:?}", results[0]);
        assert!(results[1].0.is_empty(), "{:?}", results[1]);
        assert!(results[1].1.is_empty(), "{:?}", results[1].1);
    }

    /// A duplicate alias across documents is the run's hard validation error
    /// (declarations concatenate), reported at /libraries of both.
    #[test]
    fn lint_multi_flags_duplicate_aliases_across_documents() {
        let decl = "  - use: '@std/random@v1'\n    capabilities: []\n    as: ids\n";
        let config = format!("libraries:\n{decl}vus: 1\nduration: 1s\n");
        let test = format!(
            "libraries:\n{decl}steps:\n  - use: std/log@v1\n    with:\n      message: ok\n"
        );
        let results = lint_multi(&[(test, DocKind::Test), (config, DocKind::Config)]);
        for (i, (issues, _)) in results.iter().enumerate() {
            assert!(
                issues
                    .iter()
                    .any(|i| i.problem.contains("duplicate library alias 'ids'")),
                "doc {i}: {issues:?}"
            );
        }
    }

    /// An unknown alias still warns in the multi pass (the alias is declared
    /// in neither document).
    #[test]
    fn lint_multi_still_warns_on_unknown_aliases() {
        let config =
            "libraries:\n  - use: '@std/random@v1'\n    capabilities: []\nvus: 1\nduration: 1s\n";
        let test = "steps:\n  - use: std/log@v1\n    with:\n      message: \"${faker.email()}\"\n";
        let results = lint_multi(&[
            (test.to_string(), DocKind::Test),
            (config.to_string(), DocKind::Config),
        ]);
        assert!(
            results[0]
                .1
                .iter()
                .any(|w| w.contains("unknown library alias 'faker'")),
            "{:?}",
            results[0]
        );
    }

    /// Config-extension validation (issue #10) keeps working in the multi
    /// pass: an unclaimed top-level key is the typo guard's error.
    #[test]
    fn lint_multi_keeps_config_extension_checks() {
        let config = "frobnicate: 1\nvus: 1\nduration: 1s\n";
        let test = "steps:\n  - use: std/log@v1\n    with:\n      message: ok\n";
        let results = lint_multi(&[
            (test.to_string(), DocKind::Test),
            (config.to_string(), DocKind::Config),
        ]);
        assert!(
            results[1]
                .0
                .iter()
                .any(|i| i.problem.contains("unknown field 'frobnicate'")),
            "{:?}",
            results[1]
        );
    }

    /// The single-document entry point is unchanged: without the *document's
    /// own* libraries the token stays a doc-local unknown-alias warning.
    #[test]
    fn single_document_lint_behavior_is_unchanged() {
        let test = "libraries:\n  - use: '@std/random@v1'\n    capabilities: []\nsteps:\n  - use: std/log@v1\n    with:\n      message: \"${ids.ulid()}\"\n";
        assert!(lint(test, DocKind::Test).is_empty());
        let warnings = lint_warnings(test, DocKind::Test);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("unknown library alias 'ids'")),
            "{warnings:?}"
        );
    }

    #[test]
    fn double_brace_interpolation_is_not_token_scanned() {
        let yaml = r#"
libraries:
  - use: '@std/random@v1'
    capabilities: []
steps:
  - use: std/log@v1
    with:
      message: "${{ config.url }} ${random.uuid4()}"
"#;
        assert_eq!(lint(yaml, DocKind::Test), vec![]);
        assert!(lint_warnings(yaml, DocKind::Test).is_empty());
    }

    #[test]
    fn lint_config_reporters_block_is_validated_fail_fast() {
        // A well-formed block lints clean.
        let ok = r#"
report:
  labels: { testid: smoke }
  reporters:
    - use: std/report/json@v1
      with: { path: out.json }
    - use: std/report/junit@v1
      with: { url: http://collector:9000/reports, headers: { Authorization: "Bearer ${TOKEN}" }, max_samples: 1000 }
    - use: std/report/html@v1
      with: { path: out.html }
"#;
        assert_eq!(lint(ok, DocKind::Config), vec![]);

        // Unknown reporter id.
        let bad = r#"
report:
  reporters:
    - use: std/report/xml@v1
      with: { path: out.xml }
"#;
        let issues = lint(bad, DocKind::Config);
        assert!(
            issues
                .iter()
                .any(|i| i.problem.contains("unknown reporter 'std/report/xml@v1'")),
            "{issues:?}"
        );

        // Missing destination.
        let nodest = r#"
report:
  reporters:
    - use: std/report/json@v1
"#;
        let issues = lint(nodest, DocKind::Config);
        assert!(
            issues
                .iter()
                .any(|i| i.problem.contains("needs a destination")),
            "{issues:?}"
        );

        // Both destinations at once.
        let both = r#"
report:
  reporters:
    - use: std/report/json@v1
      with: { path: a.json, url: http://x }
"#;
        let issues = lint(both, DocKind::Config);
        assert!(
            issues.iter().any(|i| i.problem.contains("exactly one of")),
            "{issues:?}"
        );

        // Unknown `with` key.
        let typo = r#"
report:
  reporters:
    - use: std/report/json@v1
      with: { paths: a.json }
"#;
        let issues = lint(typo, DocKind::Config);
        assert!(
            issues
                .iter()
                .any(|i| i.location == "/report/reporters/0/with"),
            "{issues:?}"
        );
    }

    #[test]
    fn lint_streaming_reporters_and_engine_keys() {
        // Streaming reporters with engine keys lint clean.
        let ok = r#"
report:
  labels: { testid: "${{ inputs.testid }}" }
  reporters:
    - use: std/report/prometheus-rw@v1
      during_run: true
      interval_ms: 5000
      labels: { env: staging }
      max_series: 10000
      with:
        url: http://alloy:8429/api/v1/metrics/write
        histogram: native
        retry: { max_attempts: 5, backoff: 1s..30s }
        max_pending: 24
        final_timeout: 30s
    - use: std/report/otel@v1
      during_run: true
      with: { endpoint: http://otel-collector:4317 }
    - use: std/report/serve@v1
      during_run: true
      with: { url: http://localhost:7999 }
"#;
        assert_eq!(lint(ok, DocKind::Config), vec![]);

        // during_run on a final-only reporter is a lint error.
        let bad = r#"
report:
  reporters:
    - use: std/report/junit@v1
      during_run: true
      with: { path: out.xml }
"#;
        let issues = lint(bad, DocKind::Config);
        assert!(
            issues
                .iter()
                .any(|i| i.location == "/report/reporters/0/during_run"
                    && i.problem.contains("final-only")),
            "{issues:?}"
        );

        // Streaming reporters need their own destinations.
        let nodest = r#"
report:
  reporters:
    - use: std/report/otel@v1
      with: { url: http://x }
"#;
        let issues = lint(nodest, DocKind::Config);
        assert!(
            issues.iter().any(|i| i.problem.contains("endpoint")),
            "{issues:?}"
        );

        // Reserved engine labels can never be user-set, at any level.
        let reserved = r#"
report:
  labels: { run_id: mine }
  reporters:
    - use: std/report/serve@v1
      with: { url: http://x }
      labels: { worker: "0" }
"#;
        let issues = lint(reserved, DocKind::Config);
        assert!(
            issues
                .iter()
                .any(|i| i.location == "/report/labels/run_id" && i.problem.contains("reserved")),
            "{issues:?}"
        );
        assert!(
            issues
                .iter()
                .any(|i| i.location == "/report/reporters/0/labels/worker"),
            "{issues:?}"
        );

        // Bad delivery knobs.
        let knobs = r#"
report:
  reporters:
    - use: std/report/serve@v1
      with:
        url: http://x
        retry: { backoff: nonsense }
        final_timeout: whenever
"#;
        let issues = lint(knobs, DocKind::Config);
        assert!(
            issues
                .iter()
                .any(|i| i.location == "/report/reporters/0/with/retry/backoff"),
            "{issues:?}"
        );
        assert!(
            issues
                .iter()
                .any(|i| i.location == "/report/reporters/0/with/final_timeout"),
            "{issues:?}"
        );
    }

    #[test]
    fn lint_step_labels() {
        // Scalar step labels lint clean; reserved keys are rejected.
        let ok = r#"
steps:
  - use: std/http@v1
    with: { url: http://x }
    labels: { channel: book }
"#;
        assert_eq!(lint(ok, DocKind::Test), vec![]);
        let bad = r#"
steps:
  - use: std/http@v1
    with: { url: http://x }
    labels: { worker: "7" }
"#;
        let issues = lint(bad, DocKind::Test);
        assert!(
            issues
                .iter()
                .any(|i| i.location == "/steps/0/labels/worker" && i.problem.contains("reserved")),
            "{issues:?}"
        );
    }
}
