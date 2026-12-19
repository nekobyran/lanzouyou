mod account_settings;
mod acw;
mod cloud_driver;
mod compat;
mod directory_upload;
mod dispatch;
mod error;
mod feedback;
mod ffi;
mod fragment;
mod fragment_management;
mod github_account;
#[cfg(test)]
mod github_account_tests;
mod github_market_projects;
#[cfg(test)]
mod github_market_projects_tests;
mod github_public_transport;
mod http_client;
mod icon;
mod library;
mod lzpmarket;
mod lzpmarket_catalog;
mod lzpmarket_github;
mod lzpmarket_package;
mod lzpmarket_projects;
mod lzpmarket_protocol;
mod model;
mod operation;
mod parallelism;
mod parser;
#[cfg(test)]
mod plus_feedback_tests;
#[cfg(test)]
mod plus_web_tests;
mod premium;
mod replace;
mod session;
mod transfer;
mod update;
mod validation;

pub use dispatch::{dispatch_json, management_dispatch_json, parser_dispatch_json};
pub use ffi::{
    lanzouyou_dispatch, lanzouyou_free, lanzouyou_management_dispatch, lanzouyou_parser_dispatch,
};

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
