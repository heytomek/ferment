//! ferment-core: everything behind the `fm` command line.

pub mod api;
pub mod config;
pub mod http;
pub mod index;
pub mod jws;
pub mod ui;
pub mod store;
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
pub mod cellar;
pub mod outdated;
pub mod query;
pub mod download;
pub mod unpack;
pub mod link;
pub mod install;
pub mod post_install;
pub mod receipt;
pub mod relocate;
pub mod cask;
