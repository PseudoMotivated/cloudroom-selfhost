use cloudroom_selfhost_protocol::{
    LoopMode, LoopRunState, compute_next_fire_secs, is_one_shot_loop, validate_json_object,
};
use spacetimedb::{ReducerContext, ScheduleAt, Table, TimeDuration, Timestamp};

use super::{map_err, timestamp_to_ms, validate_non_empty};
use crate::tables::{
    AutomationLoop, LoopRunOutbox, LoopSchedule, automation_loop, loop_run_outbox, loop_schedule,
};

const MAX_SCHEDULE_STEP_SECS: u64 = 7 * 86_400;

pub fn next_schedule_at(now: Timestamp, interval_secs: u64) -> Result<ScheduleAt, String> {
    if interval_secs == 0 {
        return Err("interval_secs must be greater than 0 to schedule a loop".into());
    }
    let step_secs = interval_secs.min(MAX_SCHEDULE_STEP_SECS);
    let micros = step_secs
        .checked_mul(1_000_000)
        .and_then(|m| i64::try_from(m).ok())
        .ok_or_else(|| format!("interval_secs overflow: {interval_secs}"))?;
    let duration = TimeDuration::from_micros(micros);
    let next_ts = now
        .checked_add(duration)
        .ok_or_else(|| "scheduled timestamp overflow".to_string())?;
    Ok(ScheduleAt::Time(next_ts))
}

fn insert_next_schedule(ctx: &ReducerContext, loop_id: String, next_secs: u64) {
    match next_schedule_at(ctx.timestamp, next_secs) {
        Ok(scheduled_at) => {
            ctx.db.loop_schedule().insert(LoopSchedule {
                scheduled_id: 0,
                scheduled_at,
                loop_id,
            });
        }
        Err(err) => {
            log::error!("failed to reschedule loop {loop_id}: {err}");
        }
    }
}

fn clear_loop_schedules(ctx: &ReducerContext, loop_id: &str) {
    let ids: Vec<u64> = ctx
        .db
        .loop_schedule()
        .loop_id()
        .filter(&loop_id.to_string())
        .map(|row| row.scheduled_id)
        .collect();
    for scheduled_id in ids {
        ctx.db.loop_schedule().scheduled_id().delete(scheduled_id);
    }
}

#[allow(clippy::too_many_arguments)]
#[spacetimedb::reducer]
pub fn upsert_loop(
    ctx: &ReducerContext,
    loop_id: String,
    project_id: String,
    name: String,
    schedule_json: String,
    payload_json: String,
    mode: LoopMode,
) -> Result<(), String> {
    validate_non_empty("loop_id", &loop_id).map_err(map_err)?;
    validate_non_empty("project_id", &project_id).map_err(map_err)?;
    validate_non_empty("name", &name).map_err(map_err)?;
    let now_ms = timestamp_to_ms(ctx.timestamp);
    compute_next_fire_secs(&schedule_json, now_ms.div_euclid(1_000)).map_err(map_err)?;
    validate_json_object("payload_json", &payload_json).map_err(map_err)?;
    let mode = mode.validate().map_err(map_err)?;

    let next_schedule = match mode.active_interval_secs() {
        Some(secs) => Some(next_schedule_at(ctx.timestamp, secs)?),
        None => None,
    };

    if let Some(existing) = ctx.db.automation_loop().loop_id().find(&loop_id) {
        ctx.db.automation_loop().loop_id().update(AutomationLoop {
            loop_id: loop_id.clone(),
            project_id,
            name,
            schedule_json,
            payload_json,
            mode,
            last_run_at_ms: existing.last_run_at_ms,
            created_at_ms: existing.created_at_ms,
            updated_at_ms: now_ms,
        });
    } else {
        ctx.db.automation_loop().insert(AutomationLoop {
            loop_id: loop_id.clone(),
            project_id,
            name,
            schedule_json,
            payload_json,
            mode,
            last_run_at_ms: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        });
    }

    clear_loop_schedules(ctx, &loop_id);
    if let Some(scheduled_at) = next_schedule {
        ctx.db.loop_schedule().insert(LoopSchedule {
            scheduled_id: 0,
            scheduled_at,
            loop_id,
        });
    }
    Ok(())
}

#[spacetimedb::reducer]
pub fn delete_loop(ctx: &ReducerContext, loop_id: String) -> Result<(), String> {
    validate_non_empty("loop_id", &loop_id).map_err(map_err)?;
    clear_loop_schedules(ctx, &loop_id);
    ctx.db.automation_loop().loop_id().delete(&loop_id);
    Ok(())
}

#[spacetimedb::reducer]
pub fn run_scheduled_loop(ctx: &ReducerContext, arg: LoopSchedule) {
    let Some(loop_row) = ctx.db.automation_loop().loop_id().find(&arg.loop_id) else {
        return;
    };
    if matches!(loop_row.mode, LoopMode::Paused(_)) {
        return;
    }

    let now_ms = timestamp_to_ms(ctx.timestamp);
    if let Some(remaining_secs) = loop_row.mode.active_interval_secs()
        && remaining_secs > MAX_SCHEDULE_STEP_SECS
    {
        let elapsed_secs = now_ms
            .div_euclid(1_000)
            .saturating_sub(loop_row.updated_at_ms.div_euclid(1_000))
            .max(0) as u64;
        let next_remaining = remaining_secs.saturating_sub(elapsed_secs);
        if next_remaining > 0 {
            ctx.db.automation_loop().loop_id().update(AutomationLoop {
                updated_at_ms: now_ms,
                mode: LoopMode::Active(next_remaining),
                ..loop_row
            });
            insert_next_schedule(ctx, arg.loop_id, next_remaining);
            return;
        }
    }

    ctx.db.loop_run_outbox().insert(LoopRunOutbox {
        id: 0,
        loop_id: arg.loop_id.clone(),
        fired_at_ms: now_ms,
        state: LoopRunState::Pending,
    });

    if is_one_shot_loop(&loop_row.schedule_json, &loop_row.payload_json) {
        ctx.db.automation_loop().loop_id().update(AutomationLoop {
            last_run_at_ms: Some(now_ms),
            updated_at_ms: now_ms,
            mode: LoopMode::ManualOnly,
            ..loop_row
        });
        return;
    }

    match compute_next_fire_secs(&loop_row.schedule_json, now_ms.div_euclid(1_000)) {
        Ok(Some(next_secs)) => {
            ctx.db.automation_loop().loop_id().update(AutomationLoop {
                last_run_at_ms: Some(now_ms),
                updated_at_ms: now_ms,
                mode: LoopMode::Active(next_secs),
                ..loop_row
            });
            insert_next_schedule(ctx, arg.loop_id, next_secs);
        }
        Ok(None) => {
            ctx.db.automation_loop().loop_id().update(AutomationLoop {
                last_run_at_ms: Some(now_ms),
                updated_at_ms: now_ms,
                mode: LoopMode::ManualOnly,
                ..loop_row
            });
        }
        Err(err) => {
            log::error!("failed to compute next fire for loop {}: {err}", arg.loop_id);
            ctx.db.automation_loop().loop_id().update(AutomationLoop {
                last_run_at_ms: Some(now_ms),
                updated_at_ms: now_ms,
                mode: LoopMode::ManualOnly,
                ..loop_row
            });
        }
    }
}

#[spacetimedb::reducer]
pub fn trigger_loop_now(ctx: &ReducerContext, loop_id: String) -> Result<(), String> {
    validate_non_empty("loop_id", &loop_id).map_err(map_err)?;
    let Some(loop_row) = ctx.db.automation_loop().loop_id().find(&loop_id) else {
        return Err("loop_not_found".to_string());
    };
    let now_ms = timestamp_to_ms(ctx.timestamp);
    ctx.db.loop_run_outbox().insert(LoopRunOutbox {
        id: 0,
        loop_id: loop_id.clone(),
        fired_at_ms: now_ms,
        state: LoopRunState::Pending,
    });
    ctx.db.automation_loop().loop_id().update(AutomationLoop {
        last_run_at_ms: Some(now_ms),
        updated_at_ms: now_ms,
        ..loop_row
    });
    Ok(())
}

#[spacetimedb::reducer]
pub fn ack_loop_run(
    ctx: &ReducerContext,
    id: u64,
    next_state: LoopRunState,
) -> Result<(), String> {
    let existing = ctx
        .db
        .loop_run_outbox()
        .id()
        .find(id)
        .ok_or_else(|| "loop_run_not_found".to_string())?;
    let transitioned = existing.state.transition(next_state).map_err(map_err)?;
    ctx.db.loop_run_outbox().id().update(LoopRunOutbox {
        state: transitioned,
        ..existing
    });
    Ok(())
}
