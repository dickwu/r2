//! Move transfer module with background worker and commands

pub mod commands;
pub(crate) mod config;
mod finishing;
pub(crate) mod planner;
pub(crate) mod server_copy;
mod state;
pub(crate) mod stream;
#[cfg(test)]
pub(crate) mod test_store;
mod types;
#[cfg(test)]
mod whole_move_tests;
mod worker;
