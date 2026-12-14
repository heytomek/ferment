//! ferment-core: everything behind the `fm` command line.

pub mod api;
pub mod config;
pub mod http;
pub mod index;
pub mod jws;
pub mod store;
pub mod ui;
pub mod version;

/// Build the multi-threaded runtime used by network commands. Read-only
/// commands never create it, which keeps their start-up time near zero.
pub fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    use anyhow::Context as _;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("start the async runtime")
}
pub mod advisories;
pub mod ca_bundle;
pub mod build;
pub mod cask;
pub mod cellar;
pub mod completions;
pub mod download;
pub mod install;
pub mod keg_store;
pub mod link;
pub mod outdated;
pub mod post_install;
mod post_install_actions;
pub mod query;
pub mod receipt;
pub mod relocate;
pub mod services;
pub mod source;
pub mod tap;
pub mod trust;
pub mod unpack;
