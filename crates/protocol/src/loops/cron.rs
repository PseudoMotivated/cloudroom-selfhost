use super::invalid;
use crate::primitives::StateError;
use crate::time::civil_from_days;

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
            let Some(next) = v.checked_add(step) else {
                break;
            };
            v = next;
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
        let Some(cand_minute) = start_minute.checked_add(offset) else {
            break;
        };
        let Some(cand_secs) = cand_minute.checked_mul(60) else {
            break;
        };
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
