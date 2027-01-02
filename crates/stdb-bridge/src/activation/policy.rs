use cloudroom_selfhost_protocol::credentials::Access;
use serde_json::{Map, Value};

pub(crate) fn requested(body: &Map<String, Value>) -> Result<Access, String> {
    let keys = match body.get("secrets") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => match s.trim() {
            "none" | "" => Some(vec![]),
            "all" => None,
            text if text.starts_with('[') => {
                Some(serde_json::from_str(text).map_err(|_| "Invalid secret list")?)
            }
            text => Some(text.split(',').map(|s| s.trim().to_owned()).collect()),
        },
        Some(v) => Some(serde_json::from_value(v.clone()).map_err(|_| "Invalid secret list")?),
    };
    let mac = match body.get("allow_mac") {
        None | Some(Value::Null) => keys.is_none(),
        Some(v) => v.as_bool().ok_or("Invalid Mac grant")?,
    };
    let id = body
        .get("environment_id")
        .or_else(|| body.get("envId"))
        .filter(|v| !v.is_null())
        .map(|v| v.as_str().map(str::to_owned).ok_or("Invalid environment"))
        .transpose()?;
    Access::from_parts(id, keys, mac)
}
