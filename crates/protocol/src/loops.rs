use crate::primitives::{
    StateError, extract_sats_field_bool, extract_sats_field_str, extract_sats_field_u64,
    validate_non_empty,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[cfg_attr(feature = "stdb", derive(spacetimedb::SpacetimeType))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoopMode {
    Active(u64),
    Paused(u64),
    ManualOnly,
}

impl LoopMode {
    pub fn from_parts(paused: bool, interval_secs: u64) -> Self {
        if interval_secs == 0 {
            Self::ManualOnly
        } else if paused {
            Self::Paused(interval_secs)
        } else {
            Self::Active(interval_secs)
        }
    }

    pub fn validate(self) -> Result<Self, StateError> {
        match self {
            Self::Active(0) | Self::Paused(0) => Err(StateError::InvalidValue {
                field: "interval_secs",
                reason: "scheduled loop requires interval_secs >= 1 (use ManualOnly otherwise)"
                    .to_owned(),
            }),
            valid => Ok(valid),
        }
    }

    #[must_use]
    pub const fn is_paused(self) -> bool {
        matches!(self, Self::Paused(_))
    }

    #[must_use]
    pub const fn active_interval_secs(self) -> Option<u64> {
        match self {
            Self::Active(secs) if secs > 0 => Some(secs),
            _ => None,
        }
    }

    #[must_use]
    pub const fn interval_secs(self) -> u64 {
        match self {
            Self::Active(secs) | Self::Paused(secs) => secs,
            Self::ManualOnly => 0,
        }
    }

    pub fn to_sats_json(self) -> Value {
        match self {
            Self::Active(secs) => json!({ "active": secs }),
            Self::Paused(secs) => json!({ "paused": secs }),
            Self::ManualOnly => json!({ "manualOnly": [] }),
        }
    }

    pub fn from_sats_json(v: &Value) -> Result<Self, StateError> {
        if let Some(obj) = v.as_object() {
            if obj.contains_key("manualOnly") || obj.contains_key("ManualOnly") {
                return Ok(Self::ManualOnly);
            }
            if let Some(inner) = obj.get("active").or_else(|| obj.get("Active")) {
                let n = extract_sats_field_u64(inner, "interval_secs").unwrap_or(0);
                return Self::Active(n).validate();
            }
            if let Some(inner) = obj.get("paused").or_else(|| obj.get("Paused")) {
                let n = extract_sats_field_u64(inner, "interval_secs").unwrap_or(0);
                return Self::Paused(n).validate();
            }
        }
        Err(StateError::Decode {
            ty: "LoopMode",
            reason: format!("unexpected encoding {v}"),
        })
    }
}

#[cfg_attr(feature = "stdb", derive(spacetimedb::SpacetimeType))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchedLoopRun {
    pub request_id: String,
    pub woke_sandbox: bool,
}

#[cfg_attr(feature = "stdb", derive(spacetimedb::SpacetimeType))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoopRunState {
    Pending,
    Dispatched(DispatchedLoopRun),
    Done(String),
    Skipped(String),
    Failed(String),
}

impl LoopRunState {
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Dispatched(_) => "dispatched",
            Self::Done(_) => "done",
            Self::Skipped(_) => "skipped",
            Self::Failed(_) => "failed",
        }
    }

    #[must_use]
    pub const fn is_pending(&self) -> bool {
        matches!(self, Self::Pending)
    }

    pub fn transition(self, next: Self) -> Result<Self, StateError> {
        match (&self, &next) {
            (Self::Pending, Self::Dispatched(info)) => {
                validate_non_empty("request_id", &info.request_id)?;
                Ok(next)
            }
            (Self::Pending, Self::Skipped(reason)) => {
                validate_non_empty("reason", reason)?;
                Ok(next)
            }
            (Self::Pending, Self::Failed(error)) | (Self::Dispatched(_), Self::Failed(error)) => {
                validate_non_empty("error", error)?;
                Ok(next)
            }
            (Self::Dispatched(_), Self::Done(_)) => Ok(next),
            _ => Err(StateError::IllegalTransition {
                from: self.label(),
                to: next.label(),
            }),
        }
    }

    pub fn to_sats_json(&self) -> Value {
        match self {
            Self::Pending => json!({ "pending": [] }),
            Self::Dispatched(info) => json!({
                "dispatched": {
                    "request_id": info.request_id,
                    "woke_sandbox": info.woke_sandbox
                }
            }),
            Self::Done(result_json) => json!({ "done": result_json }),
            Self::Skipped(reason) => json!({ "skipped": reason }),
            Self::Failed(error) => json!({ "failed": error }),
        }
    }

    pub fn from_sats_json(v: &Value) -> Result<Self, StateError> {
        if let Some(obj) = v.as_object() {
            if obj.contains_key("pending") || obj.contains_key("Pending") {
                return Ok(Self::Pending);
            }
            if let Some(inner) = obj.get("dispatched").or_else(|| obj.get("Dispatched")) {
                return Ok(Self::Dispatched(DispatchedLoopRun {
                    request_id: extract_sats_field_str(inner, "request_id").unwrap_or_default(),
                    woke_sandbox: extract_sats_field_bool(inner, "woke_sandbox").unwrap_or(false),
                }));
            }
            if let Some(inner) = obj.get("done").or_else(|| obj.get("Done")) {
                return Ok(Self::Done(
                    extract_sats_field_str(inner, "result_json").unwrap_or_default(),
                ));
            }
            if let Some(inner) = obj.get("skipped").or_else(|| obj.get("Skipped")) {
                return Ok(Self::Skipped(
                    extract_sats_field_str(inner, "reason").unwrap_or_default(),
                ));
            }
            if let Some(inner) = obj.get("failed").or_else(|| obj.get("Failed")) {
                return Ok(Self::Failed(
                    extract_sats_field_str(inner, "error").unwrap_or_default(),
                ));
            }
        }
        Err(StateError::Decode {
            ty: "LoopRunState",
            reason: format!("unexpected encoding {v}"),
        })
    }
}

fn invalid(field: &'static str, reason: impl Into<String>) -> StateError {
    StateError::InvalidValue {
        field,
        reason: reason.into(),
    }
}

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

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days_since_epoch: i64) -> (i64, i64, i64) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    (year, month, day)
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
    let trimmed = raw.trim();
    let field = "at";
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

struct CronField {
    values: Vec<bool>,
    wildcard: bool,
}

fn parse_cron_field(raw: &str, min: i64, max: i64, field: &'static str) -> Result<CronField, StateError> {
    let mut values = vec![false; (max - min + 1) as usize];
    let mut wildcard = false;
    if raw.is_empty() {
        return Err(invalid(field, "empty cron field"));
    }
    for part in raw.split(',') {
        if part.is_empty() {
            return Err(invalid(field, format!("invalid cron field {raw:?}")));
        }
        let (range_part, step) = match part.split_once('/') {
            Some((base, step_raw)) => {
                let step: i64 = step_raw
                    .parse()
                    .map_err(|_| invalid(field, format!("invalid cron step in {raw:?}")))?;
                if step < 1 {
                    return Err(invalid(field, format!("invalid cron step in {raw:?}")));
                }
                (base, step)
            }
            None => (part, 1i64),
        };
        let (lo, hi, is_wild) = if range_part == "*" {
            (min, max, true)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let lo: i64 = a
                .parse()
                .map_err(|_| invalid(field, format!("invalid cron field {raw:?}")))?;
            let hi: i64 = b
                .parse()
                .map_err(|_| invalid(field, format!("invalid cron field {raw:?}")))?;
            (lo, hi, false)
        } else {
            let v: i64 = range_part
                .parse()
                .map_err(|_| invalid(field, format!("invalid cron field {raw:?}")))?;
            if part.contains('/') {
                (v, max, false)
            } else {
                (v, v, false)
            }
        };
        if lo < min || hi > max || lo > hi {
            return Err(invalid(field, format!("cron value out of range in {raw:?}")));
        }
        if is_wild && part == "*" {
            wildcard = true;
        }
        let mut v = lo;
        while v <= hi {
            values[(v - min) as usize] = true;
            v += step;
        }
    }
    if raw == "*" {
        wildcard = true;
    }
    Ok(CronField { values, wildcard })
}

fn cron_field_contains(field: &CronField, min: i64, value: i64) -> bool {
    let idx = value - min;
    if idx < 0 {
        return false;
    }
    field.values.get(idx as usize).copied().unwrap_or(false)
}

pub fn next_cron_delay_secs(cron_expr: &str, now_unix_secs: i64) -> Result<u64, StateError> {
    let field = "cron";
    let parts: Vec<&str> = cron_expr.split_whitespace().collect();
    if parts.len() != 5 {
        return Err(invalid(field, format!("cron must have 5 fields: {cron_expr:?}")));
    }
    let minute_f = parse_cron_field(parts[0], 0, 59, field)?;
    let hour_f = parse_cron_field(parts[1], 0, 23, field)?;
    let dom_f = parse_cron_field(parts[2], 1, 31, field)?;
    let month_f = parse_cron_field(parts[3], 1, 12, field)?;
    let dow_raw = parse_cron_field(parts[4], 0, 7, field)?;
    let mut dow_values = vec![false; 7];
    for (idx, set) in dow_raw.values.iter().enumerate() {
        if *set {
            dow_values[idx % 7] = true;
        }
    }
    let dow_f = CronField {
        values: dow_values,
        wildcard: dow_raw.wildcard,
    };
    let start_minute = now_unix_secs.div_euclid(60) + 1;
    let max_minutes: i64 = 4 * 366 * 24 * 60;
    for offset in 0..max_minutes {
        let cand_minute = start_minute + offset;
        let cand_secs = cand_minute * 60;
        let days = cand_secs.div_euclid(86_400);
        let sod = cand_secs.rem_euclid(86_400);
        let hour = sod / 3600;
        let minute = (sod % 3600) / 60;
        let (_year, month, day) = civil_from_days(days);
        if !cron_field_contains(&minute_f, 0, minute) {
            continue;
        }
        if !cron_field_contains(&hour_f, 0, hour) {
            continue;
        }
        if !cron_field_contains(&month_f, 1, month) {
            continue;
        }
        let dow = (days + 4).rem_euclid(7);
        let dom_match = cron_field_contains(&dom_f, 1, day);
        let dow_match = dow_f.values.get(dow as usize).copied().unwrap_or(false);
        let day_match = if dom_f.wildcard && dow_f.wildcard {
            true
        } else if dom_f.wildcard {
            dow_match
        } else if dow_f.wildcard {
            dom_match
        } else {
            dom_match || dow_match
        };
        if !day_match {
            continue;
        }
        let delay = cand_secs - now_unix_secs;
        if delay < 1 {
            continue;
        }
        return Ok(delay as u64);
    }
    Err(invalid(field, format!("no future cron match within 4 years: {cron_expr:?}")))
}

fn schedule_interval_secs(obj: &serde_json::Map<String, Value>) -> Option<u64> {
    match obj.get("interval_secs") {
        Some(Value::Number(n)) => n.as_u64().filter(|v| *v > 0),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok().filter(|v| *v > 0),
        _ => None,
    }
}

fn has_positive_interval(obj: &serde_json::Map<String, Value>) -> bool {
    schedule_interval_secs(obj).is_some()
}

fn has_nonempty_key(obj: &serde_json::Map<String, Value>, key: &str) -> bool {
    match obj.get(key) {
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Number(_)) => true,
        _ => false,
    }
}

fn parse_at_value(value: &Value, now_unix_secs: i64) -> Result<u64, StateError> {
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
                return Err(invalid("at", "invalid at value"));
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(invalid("at", "must not be empty"));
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
                    .map_err(|_| invalid("at", format!("invalid at value {s:?}")))?;
                if v.unsigned_abs() > 10_000_000_000 {
                    v.div_euclid(1000)
                } else {
                    v
                }
            } else {
                parse_iso8601_unix_secs(trimmed)?
            }
        }
        _ => return Err(invalid("at", "invalid at value")),
    };
    Ok((target_secs - now_unix_secs).max(1) as u64)
}

pub fn compute_next_fire_secs(schedule_json: &str, now_unix_secs: i64) -> Result<Option<u64>, StateError> {
    let parsed: Value = serde_json::from_str(schedule_json)
        .map_err(|e| invalid("schedule_json", format!("invalid schedule_json: {e}")))?;
    let Some(obj) = parsed.as_object() else {
        return Err(invalid("schedule_json", "schedule_json must be a JSON object"));
    };
    if let Some(secs) = schedule_interval_secs(obj) {
        return Ok(Some(secs));
    }
    if let Some(delay_val) = obj.get("delay") {
        match delay_val {
            Value::String(s) => return Ok(Some(parse_delay_secs(s)?)),
            Value::Number(n) => {
                if let Some(v) = n.as_u64() {
                    if v == 0 {
                        return Err(invalid("delay", "delay must be greater than 0"));
                    }
                    return Ok(Some(v));
                }
                return Err(invalid("delay", "invalid delay value"));
            }
            _ => return Err(invalid("delay", "invalid delay value")),
        }
    }
    if let Some(at_val) = obj.get("at").filter(|v| !v.is_null()) {
        return Ok(Some(parse_at_value(at_val, now_unix_secs)?));
    }
    if let Some(at_val) = obj.get("run_at").filter(|v| !v.is_null()) {
        return Ok(Some(parse_at_value(at_val, now_unix_secs)?));
    }
    if let Some(cron_val) = obj.get("cron") {
        match cron_val {
            Value::String(s) if !s.trim().is_empty() => {
                return Ok(Some(next_cron_delay_secs(s, now_unix_secs)?));
            }
            Value::String(_) => return Err(invalid("cron", "must not be empty")),
            _ => return Err(invalid("cron", "invalid cron value")),
        }
    }
    Ok(None)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoopKind {
    Loop,
    Wake,
}

impl LoopKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Loop => "loop",
            Self::Wake => "wake",
        }
    }

    #[must_use]
    pub fn from_opt_str(raw: Option<&str>) -> Self {
        if raw == Some("wake") {
            Self::Wake
        } else {
            Self::Loop
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoopOrigin {
    App,
    Agent,
}

impl LoopOrigin {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Agent => "agent",
        }
    }

    #[must_use]
    pub fn from_opt_str(raw: Option<&str>) -> Self {
        if raw == Some("agent") {
            Self::Agent
        } else {
            Self::App
        }
    }
}
