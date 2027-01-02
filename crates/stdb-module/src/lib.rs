pub mod reducers;
pub mod tables;

use spacetimedb::ReducerContext;

pub use reducers::*;
pub use tables::*;

#[spacetimedb::reducer(init)]
pub fn init(_ctx: &ReducerContext) {
    log::info!("cloudroom-stdb-module initialized");
}
