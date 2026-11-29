pub mod audit;
pub mod config;
pub mod desktop;
pub mod disc;
pub mod files;
pub mod game_file;
mod game_layout;
pub mod history;
pub mod install;
pub mod lan;
pub(crate) mod native;
pub mod nx2apple;
pub mod play;
pub(crate) mod post_update;
#[cfg(windows)]
pub(crate) mod power;
#[cfg(windows)]
pub(crate) mod process_job;
pub mod protocol;
pub mod raw_card;
pub mod runtime;
pub mod save_data;
pub mod save_location;
pub mod self_update;
pub mod source_build;
pub mod sync_policy;
pub mod textures;
pub mod totk;
pub mod totk_save;
pub mod totk_update;
pub mod triforce;
pub mod triforce_save;
#[cfg(windows)]
pub mod ui;
