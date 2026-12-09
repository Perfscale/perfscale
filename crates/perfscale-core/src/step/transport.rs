//! Compatibility layer for protocol-neutral transport primitives.

pub(crate) use perfscale_transport::TransportProtocol;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use perfscale_transport::{resolve_address, TransportTarget};

#[cfg(not(target_arch = "wasm32"))]
use serde_json::Value;

#[cfg(not(target_arch = "wasm32"))]
use super::actions::{err, ActionOutput};
#[cfg(not(target_arch = "wasm32"))]
use super::context::Context;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn resolve_payload(
    params: &Value,
    step_name: &str,
    ctx: &Context,
) -> Result<Option<Vec<u8>>, ActionOutput> {
    let text = params["send"].as_str();
    let b64 = params["send_base64"].as_str();
    match (text, b64) {
        (Some(_), Some(_)) => Err(err(
            step_name,
            "'send' and 'send_base64' are mutually exclusive",
        )),
        (Some(s), None) => match ctx.token_expander().expand(s) {
            Ok(expanded) => Ok(Some(expanded.into_bytes())),
            Err(msg) => Err(err(step_name, &msg)),
        },
        (None, Some(b)) => {
            use base64::Engine as _;
            match base64::engine::general_purpose::STANDARD.decode(b) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(e) => Err(err(
                    step_name,
                    &format!("invalid base64 in 'send_base64': {e}"),
                )),
            }
        }
        (None, None) => Ok(None),
    }
}
