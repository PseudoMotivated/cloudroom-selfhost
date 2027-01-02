use super::cron::next_cron_delay_secs;
use super::invalid;
use crate::primitives::StateError;
use crate::time::{days_from_civil, days_in_month};
use serde_json::Value;

pub fn parse_delay_secs(raw: &str) -> Result<u64, StateError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid("delay", "must not be empty"));
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let secs: u64 = trimmed
            .parse()
            .map_err(|_| invalid("delay", format!("invalid delay {raw:?}")))?;
        if secs == 0 {
            return Err(invalid("delay", "delay must be greater than 0"));
        }
        return Ok(secs);
    }
    let bytes = trimmed.as_bytes();
    let mut idx = 0usize;
    let mut total: u64 = 0;
    let mut seen = false;
    while idx < bytes.len() {
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() {
            break;
        }
        let start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        if start == idx {
            return Err(invalid("delay", format!("invalid delay {raw:?}")));
        }
        let amount: u64 = trimmed[start..idx]
            .parse()
            .map_err(|_| invalid("delay", format!("invalid delay {raw:?}")))?;
        if idx >= bytes.len() {
            return Err(invalid("delay", format!("invalid delay {raw:?}")));
        }
        let unit = (bytes[idx] as char).to_ascii_lowercase();
        idx += 1;
        let multiplier: u64 = match unit {
            's' => 1,
            'm' => 60,
            'h' => 3_600,
            'd' => 86_400,
            _ => return Err(invalid("delay", format!("invalid delay unit in {raw:?}"))),
        };
        let part = amount
            .checked_mul(multiplier)
            .ok_or_else(|| invalid("delay", format!("delay overflow in {raw:?}")))?;
        total = total
            .checked_add(part)
            .ok_or_else(|| invalid("delay", format!("delay overflow in {raw:?}")))?;
        seen = true;
    }
    if !seen || total == 0 {
        return Err(invalid("delay", "delay must be greater than 0"));
    }
    Ok(total)
}

fn parse_fixed_digits(raw: &str, start: usize, len: usize, field: &'static str) -> Result<i64, StateError> {
    let slice = raw
        .get(start..start + len)
        .ok_or_else(|| invalid(field, format!("invalid timestamp {raw:?}")))?;
    if !slice.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid(field, format!("invalid timestamp {raw:?}")));
    }
    slice
        .parse::<i64>()
        .map_err(|_| invalid(field, format!("invalid timestamp {raw:?}")))
}

pub fn parse_iso8601_unix_secs(raw: &str) -> Result<i64, StateError> {
    parse_iso8601_unix_secs_for(raw, "at")
}

fn parse_iso8601_unix_secs_for(raw: &str, field: &'static str) -> Result<i64, StateError> {
    let trimmed = raw.trim();
    if trimmed.len() < 19 {
        return Err(invalid(field, format!("invalid timestamp {raw:?}")));
    }
    let bytes = trimmed.as_bytes();
    if bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') {
        return Err(invalid(field, format!("invalid timestamp {raw:?}")));
    }
    let sep = bytes.get(10).copied().unwrap_or(b' ');
    if sep != b'T' && sep != b't' && sep != b' ' {
        return Err(invalid(field, format!("invalid timestamp {raw:?}")));
    }
    if bytes.get(13) != Some(&b':') || bytes.get(16) != Some(&b':') {
        return Err(invalid(field, format!("invalid timestamp {raw:?}")));
    }
    let year = parse_fixed_digits(trimmed, 0, 4, field)?;
    let month = parse_fixed_digits(trimmed, 5, 2, field)?;
    let day = parse_fixed_digits(trimmed, 8, 2, field)?;
    let hour = parse_fixed_digits(trimmed, 11, 2, field)?;
    let minute = parse_fixed_digits(trimmed, 14, 2, field)?;
    let second = parse_fixed_digits(trimmed, 17, 2, field)?;
    if !(1..=12).contains(&month) {
        return Err(invalid(field, format!("invalid month in timestamp {raw:?}")));
    }
    if day < 1 || day > days_in_month(year, month) {
        return Err(invalid(field, format!("invalid day in timestamp {raw:?}")));
    }
    if hour > 23 || minute > 59 || second > 59 {
        return Err(invalid(field, format!("invalid time in timestamp {raw:?}")));
    }
    let mut idx = 19usize;
    if bytes.get(idx) == Some(&b'.') {
        idx += 1;
        let frac_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx == frac_start {
            return Err(invalid(field, format!("invalid timestamp {raw:?}")));
        }
    }
    let rest = trimmed
        .get(idx..)
        .ok_or_else(|| invalid(field, format!("invalid timestamp {raw:?}")))?;
    let offset_secs: i64 = if rest == "Z" || rest == "z" || rest.is_empty() {
        0
    } else if rest.len() == 6 && (rest.starts_with('+') || rest.starts_with('-')) && rest.as_bytes()[3] == b':' {
        let sign: i64 = if rest.starts_with('-') { -1 } else { 1 };
        let oh = parse_fixed_digits(rest, 1, 2, field)?;
        let om = parse_fixed_digits(rest, 4, 2, field)?;
        if oh > 23 || om > 59 {
            return Err(invalid(field, format!("invalid offset in timestamp {raw:?}")));
        }
        sign * (oh * 3600 + om * 60)
    } else if rest.len() == 5 && (rest.starts_with('+') || rest.starts_with('-')) {
        let sign: i64 = if rest.starts_with('-') { -1 } else { 1 };
        let oh = parse_fixed_digits(rest, 1, 2, field)?;
        let om = parse_fixed_digits(rest, 3, 2, field)?;
        if oh > 23 || om > 59 {
            return Err(invalid(field, format!("invalid offset in timestamp {raw:?}")));
        }
        sign * (oh * 3600 + om * 60)
    } else {
        return Err(invalid(field, format!("invalid timestamp {raw:?}")));
    };
    let days = days_from_civil(year, month, day);
    Ok(days * 86_400 + hour * 3600 + minute * 60 + second - offset_secs)
}

fn parse_interval_value(value: &Value) -> Result<u64, StateError> {
    let raw = match value {
        Value::Number(n) => n
            .as_u64()
            .ok_or_else(|| invalid("interval_secs", "invalid interval_secs value"))?,
        Value::String(s) => s
            .trim()
            .parse::<u64>()
            .map_err(|_| invalid("interval_secs", format!("invalid interval_secs {s:?}")))?,
        _ => return Err(invalid("interval_secs", "invalid interval_secs value")),
    };
    if raw == 0 {
        return Err(invalid("interval_secs", "interval_secs must be greater than 0"));
    }
    Ok(raw)
}

fn parse_delay_value(value: &Value) -> Result<u64, StateError> {
    match value {
        Value::String(s) => parse_delay_secs(s),
        Value::Number(n) => {
            let Some(v) = n.as_u64() else {
                return Err(invalid("delay", "invalid delay value"));
            };
            if v == 0 {
                return Err(invalid("delay", "delay must be greater than 0"));
            }
            Ok(v)
        }
        _ => Err(invalid("delay", "invalid delay value")),
    }
}

fn parse_cron_value(value: &Value, now_unix_secs: i64) -> Result<u64, StateError> {
    match value {
        Value::String(s) if !s.trim().is_empty() => next_cron_delay_secs(s, now_unix_secs),
        Value::String(_) => Err(invalid("cron", "must not be empty")),
        _ => Err(invalid("cron", "invalid cron value")),
    }
}

fn has_positive_interval(obj: &serde_json::Map<String, Value>) -> bool {
    obj.get("interval_secs")
        .is_some_and(|v| parse_interval_value(v).is_ok())
}

fn has_nonempty_key(obj: &serde_json::Map<String, Value>, key: &str) -> bool {
    match obj.get(key) {
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Number(_)) => true,
        _ => false,
    }
}

fn parse_at_value(value: &Value, now_unix_secs: i64, field: &'static str) -> Result<u64, StateError> {
    let target_secs: i64 = match value {
        Value::Number(n) => {
            if let Some(v) = n.as_i64() {
                if v.unsigned_abs() > 10_000_000_000 {
                    v.div_euclid(1000)
                } else {
                    v
                }
            } else if let Some(f) = n.as_f64() {
                if f.abs() > 10_000_000_000.0 {
                    (f / 1000.0) as i64
                } else {
                    f as i64
                }
            } else {
                return Err(invalid(field, format!("invalid {field} value")));
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(invalid(field, "must not be empty"));
            }
            let is_int = trimmed
                .strip_prefix('-')
                .unwrap_or(trimmed)
                .bytes()
                .all(|b| b.is_ascii_digit())
                && !trimmed.strip_prefix('-').unwrap_or(trimmed).is_empty();
            if is_int {
                let v: i64 = trimmed
                    .parse()
                    .map_err(|_| invalid(field, format!("invalid {field} value {s:?}")))?;
                if v.unsigned_abs() > 10_000_000_000 {
                    v.div_euclid(1000)
                } else {
                    v
                }
            } else {
                parse_iso8601_unix_secs_for(trimmed, field)?
            }
        }
        _ => return Err(invalid(field, format!("invalid {field} value"))),
    };
    Ok(target_secs.saturating_sub(now_unix_secs).max(1) as u64)
}

pub fn compute_next_fire_secs(schedule_json: &str, now_unix_secs: i64) -> Result<Option<u64>, StateError> {
    let parsed: Value = serde_json::from_str(schedule_json)
        .map_err(|e| invalid("schedule_json", format!("invalid schedule_json: {e}")))?;
    let Some(obj) = parsed.as_object() else {
        return Err(invalid("schedule_json", "schedule_json must be a JSON object"));
    };
    let interval = obj
        .get("interval_secs")
        .filter(|v| !v.is_null())
        .map(parse_interval_value)
        .transpose()?;
    let delay = obj
        .get("delay")
        .filter(|v| !v.is_null())
        .map(parse_delay_value)
        .transpose()?;
    let at = obj
        .get("at")
        .filter(|v| !v.is_null())
        .map(|v| parse_at_value(v, now_unix_secs, "at"))
        .transpose()?;
    let run_at = obj
        .get("run_at")
        .filter(|v| !v.is_null())
        .map(|v| parse_at_value(v, now_unix_secs, "run_at"))
        .transpose()?;
    let cron = obj
        .get("cron")
        .filter(|v| !v.is_null())
        .map(|v| parse_cron_value(v, now_unix_secs))
        .transpose()?;
    Ok(interval.or(delay).or(at).or(run_at).or(cron))
}

pub fn is_one_shot_loop(schedule_json: &str, payload_json: &str) -> bool {
    if let Ok(payload) = serde_json::from_str::<Value>(payload_json)
        && payload.get("kind").and_then(Value::as_str) == Some("wake")
    {
        return true;
    }
    let Ok(schedule) = serde_json::from_str::<Value>(schedule_json) else {
        return false;
    };
    let Some(obj) = schedule.as_object() else {
        return false;
    };
    let has_trigger = has_nonempty_key(obj, "delay")
        || has_nonempty_key(obj, "at")
        || has_nonempty_key(obj, "run_at");
    if !has_trigger {
        return false;
    }
    if has_nonempty_key(obj, "cron") {
        return false;
    }
    if has_positive_interval(obj) {
        return false;
    }
    true
}
