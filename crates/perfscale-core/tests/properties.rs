use perfscale_core::step::{parse_duration_ms, parse_duration_ms_strict, RunConfig, Step};
use serde_json::{json, Value};

fn next_random(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

fn random_text(state: &mut u64, len: usize) -> String {
    const ALPHABET: &[u8] = b"abcXYZ019 $/{}:?-_%";
    (0..len)
        .map(|_| ALPHABET[(next_random(state) as usize) % ALPHABET.len()] as char)
        .collect()
}

#[test]
fn duration_parsers_hold_for_generated_valid_and_invalid_inputs() {
    let mut state = 0x5eed_u64;
    for _ in 0..2_000 {
        let value = next_random(&mut state) % 10_000_000 + 1;
        assert_eq!(parse_duration_ms(&format!("{value}ms")), value);
        assert_eq!(parse_duration_ms_strict(&format!("{value}ms")), Ok(value));
        assert_eq!(
            parse_duration_ms_strict(&format!("{value}s")),
            Ok(value * 1_000)
        );

        let malformed_len = (next_random(&mut state) % 24) as usize;
        let malformed = random_text(&mut state, malformed_len);
        if parse_duration_ms_strict(&malformed).is_err()
            && !malformed.chars().any(|c| c.is_ascii_digit())
        {
            assert_eq!(parse_duration_ms(&malformed), 1_000);
        }
    }
}

#[test]
fn run_config_json_contract_roundtrips_generated_valid_configs() {
    let mut state = 0xabc123_u64;
    for _ in 0..1_000 {
        let config: RunConfig = serde_json::from_value(json!({
            "vus": next_random(&mut state) % 1_024 + 1,
            "duration": format!("{}s", next_random(&mut state) % 3_600 + 1),
            "allow_file_actions": next_random(&mut state).is_multiple_of(2),
            "allow_process_actions": next_random(&mut state).is_multiple_of(2),
            "allow_library_capabilities": next_random(&mut state).is_multiple_of(2),
            "seed": next_random(&mut state),
            "max_response_body_bytes": next_random(&mut state) % 1_000_000 + 1,
        }))
        .unwrap();
        let encoded = serde_json::to_value(&config).unwrap();
        let decoded: RunConfig = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
    }
}

#[test]
fn run_config_defaults_and_reserved_fields_stay_backward_compatible() {
    let defaults: RunConfig = serde_json::from_value(json!({})).unwrap();
    assert_eq!(defaults.vus, 1);
    assert_eq!(defaults.duration, "1m");
    assert!(!defaults.allow_file_actions);
    assert!(!defaults.allow_process_actions);
    assert!(!defaults.allow_library_capabilities);
    assert_eq!(defaults.max_response_body_bytes, 16 * 1024 * 1024);

    let encoded = serde_json::to_value(RunConfig::default()).unwrap();
    for reserved in ["fs_root", "input_values", "config_extensions"] {
        assert!(!encoded.as_object().unwrap().contains_key(reserved));
        let injected = json!({ reserved: serde_json::Value::Null });
        let result = serde_json::from_value::<RunConfig>(injected);
        assert!(result.is_err(), "{reserved} must not become wire-settable");
    }
}

#[test]
fn step_wire_format_uses_use_and_rejects_unknown_fields() {
    let step: Step = serde_json::from_value(json!({
        "name": "probe",
        "use": "std/log@v1",
        "with": { "message": "hello" },
        "outputs": "result"
    }))
    .unwrap();
    let encoded = serde_json::to_value(&step).unwrap();
    assert_eq!(encoded["use"], "std/log@v1");
    assert!(encoded.get("action").is_none());

    let alias: Step = serde_json::from_value(json!({ "uses": "std/log@v1" })).unwrap();
    assert_eq!(alias.action, "std/log@v1");
    assert!(serde_json::from_value::<Step>(json!({
        "use": "std/log@v1",
        "output": "typo"
    }))
    .is_err());
}

#[test]
fn malformed_json_never_panics_during_model_deserialization() {
    let mut state = 0xdeadbeef_u64;
    let candidates = [
        Value::Null,
        Value::Bool(true),
        Value::String("steps".into()),
        json!([]),
        json!({}),
        json!({"steps": []}),
        json!({"steps": [{"use": "std/log@v1", "with": null}]}),
        json!({"use": "std/log@v1", "output": 1}),
        json!({"vus": "many", "duration": -1}),
        json!({"fs_root": "/tmp"}),
    ];
    for _ in 0..500 {
        let index = (next_random(&mut state) as usize) % candidates.len();
        let candidate = &candidates[index];
        let _ = serde_json::from_value::<RunConfig>(candidate.clone());
        let _ = serde_json::from_value::<Step>(candidate.clone());
        let _ = serde_yaml::from_str::<perfscale_core::step::TestDef>(
            &serde_json::to_string(candidate).unwrap(),
        );
    }
}
