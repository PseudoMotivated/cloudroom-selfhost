use cloudroom_selfhost_protocol::validate_non_empty;
use spacetimedb::Timestamp;

pub mod loops;
pub mod machines;
pub mod sandboxes;
pub mod settings;
pub mod threads;

pub use loops::{
    ack_loop_run, delete_loop, next_schedule_at, run_scheduled_loop, trigger_loop_now, upsert_loop,
};
pub use machines::{
    delete_sandbox_machine, set_sandbox_machine_grant, update_sandbox_machine_state,
    upsert_sandbox_machine,
};
pub use sandboxes::{
    ack_relay, append_diagnostic, delete_sandbox, enqueue_relay, put_history_chunk,
    update_sandbox_state, upsert_sandbox,
};
pub use settings::{delete_env_secret, delete_login, set_config, set_env_secret, set_login};
pub use threads::{
    append_thread_event, upsert_cloud_command, upsert_environment, upsert_interaction,
    upsert_project, upsert_queued_message, upsert_thread_row,
};

pub(crate) use settings::seed_config_if_missing;

pub fn timestamp_to_ms(ts: Timestamp) -> i64 {
    ts.to_micros_since_unix_epoch().div_euclid(1_000)
}

fn map_err(err: impl std::fmt::Display) -> String {
    err.to_string()
}
