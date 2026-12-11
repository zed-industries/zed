// Reference client for the models-metadata contract (C1-C5), for a Rust consumer.
//
// Reads one listing item, takes the first `describedby` descriptor whose mediaType is
// application/json, decodes its inline `data`, verifies size and sha256 over the exact
// bytes, then reports the facts' limit.context / limit.output. Any failure is a warning
// string and an empty result: without the integration the client behaves exactly as
// before (C5). Dependencies: serde_json, base64, sha2 (all already in the goose/zed
// dependency trees this example is written for).
use serde_json::Value;
use sha2::{Digest, Sha256};

pub fn check_listing(listing: &Value, model_id: &str) -> (Vec<String>, Value) {
    let mut warnings = Vec::new();
    let empty = Value::Object(Default::default());
    let items = match listing.get("data").and_then(Value::as_array) {
        Some(a) => a,
        None => return (vec!["listing has no data array".into()], empty),
    };
    let item = match items.iter().find(|i| i.get("id").and_then(Value::as_str) == Some(model_id)) {
        Some(i) => i,
        None => return (vec![format!("model {model_id} not in listing")], empty),
    };
    let desc = item
        .get("describedby")
        .and_then(Value::as_array)
        .and_then(|ds| {
            ds.iter().find(|d| {
                d.get("mediaType")
                    .and_then(Value::as_str)
                    .is_some_and(|m| m.split(';').next() == Some("application/json"))
            })
        });
    let Some(desc) = desc else {
        return (vec!["no application/json describedby descriptor".into()], empty);
    };
    let Some(data) = desc.get("data").and_then(Value::as_str) else {
        return (vec!["descriptor is urls-only; fetch with a short timeout and verify the same way (C2)".into()], empty);
    };
    use base64::{engine::general_purpose::STANDARD, Engine};
    let raw = match STANDARD.decode(data) {
        Ok(r) => r,
        Err(e) => return (vec![format!("bad base64 in describedby.data: {e}")], empty),
    };
    if Some(raw.len()) != desc.get("size").and_then(Value::as_u64).map(|s| s as usize) {
        return (vec!["size mismatch".into()], empty);
    }
    let digest = format!("sha256:{:x}", Sha256::digest(&raw));
    if desc.get("digest").and_then(Value::as_str) != Some(digest.as_str()) {
        return (vec![format!("digest mismatch: descriptor hash differs from {digest}")], empty);
    }
    let facts: Value = match serde_json::from_slice(&raw) {
        Ok(f) => f,
        Err(e) => return (vec![format!("facts bytes are not JSON: {e}")], empty),
    };
    if !facts.is_object() {
        return (vec!["facts payload is not a JSON object".into()], empty);
    }
    if let Some(limit) = facts.get("limit") {
        if !limit.is_object() {
            warnings.push(format!("limit is not an object: {limit} (ignored)"));
        } else {
            for key in ["context", "output"] {
                match limit.get(key) {
                    Some(v) if v.as_u64().is_some() => {}
                    Some(v) => warnings.push(format!("limit.{key} is not a non-negative integer: {v} (ignored)")),
                    None => {}
                }
            }
        }
    }
    (warnings, facts)
}
