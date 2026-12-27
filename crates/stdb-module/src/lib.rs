pub mod reducers;
pub mod tables;

use spacetimedb::ReducerContext;

pub use reducers::*;
pub use tables::*;

#[spacetimedb::reducer(init)]
pub fn init(ctx: &ReducerContext) {
    let now_ms = reducers::timestamp_to_ms(ctx.timestamp);
    reducers::seed_config_if_missing(ctx, "thread_access", r#"{"mode":"owner"}"#, now_ms);
    reducers::seed_config_if_missing(
        ctx,
        "auto_delete",
        r#"{"enabled":false,"afterDays":30}"#,
        now_ms,
    );
    log::info!("cloudroom-stdb-module initialized");
}
