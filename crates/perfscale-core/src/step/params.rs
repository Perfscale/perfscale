//! Parameter coercion and JSON matching shared by the action families
//! (ws, http, graphql, llm, shared variables, check). Target-independent —
//! kept out of `ws` so the wasm build, which has no ws family, still has them.

use serde_json::Value;

/// Accept `true` / `"true"` — interpolated `${{ … }}` values are always
/// strings, so bool params must take both forms.
pub(crate) fn bool_param(v: &Value) -> bool {
    v.as_bool()
        .or_else(|| v.as_str().map(|s| s.eq_ignore_ascii_case("true")))
        .unwrap_or(false)
}

/// Accept `10000` / `"10000"` (same rationale as [`bool_param`]).
pub(crate) fn u64_param(v: &Value, default: u64) -> u64 {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(default)
}

/// True when every field of `pattern` equals the corresponding field of
/// `actual` (recursively for nested objects); extra fields in `actual` are
/// ignored. Non-object patterns fall back to strict equality.
pub(crate) fn json_subset_match(pattern: &Value, actual: &Value) -> bool {
    match (pattern, actual) {
        (Value::Object(p), Value::Object(a)) => p
            .iter()
            .all(|(k, pv)| a.get(k).is_some_and(|av| json_subset_match(pv, av))),
        (p, a) => p == a,
    }
}
