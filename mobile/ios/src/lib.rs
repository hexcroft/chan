//! iOS entry, native adapters and platform-generated ACL tests for chan-mobile.

#![cfg_attr(not(target_os = "ios"), allow(dead_code))]

#[cfg(target_os = "ios")]
pub mod ios;
#[cfg(all(not(target_os = "ios"), test))]
mod ios;
#[cfg(any(target_os = "ios", test))]
mod keyboard;
#[cfg(target_os = "ios")]
mod mobile_auth_ios;
#[cfg(target_os = "ios")]
mod pat_store;
#[cfg(target_os = "ios")]
mod platform;
#[cfg(test)]
mod runtime_capability;
#[cfg(target_os = "ios")]
mod share_sheet;
#[cfg(test)]
pub mod test_support;
#[cfg(target_os = "ios")]
mod tunnel_view;
#[cfg(target_os = "ios")]
mod webview_cache;
#[cfg(any(target_os = "ios", test))]
mod webview_proxy;

#[cfg(target_os = "ios")]
pub use ios::ios_entry;
