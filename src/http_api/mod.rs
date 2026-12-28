pub mod admin;
pub mod admin_audit;
pub mod admin_common;
pub mod admin_lifecycle;
pub mod admin_projects;
pub mod admin_proxy;
pub mod admin_rbac;
pub mod auth_token;
pub mod blobs;
pub mod catalog;
pub mod errors;
pub mod handlers;
pub mod health;
pub mod manifests;
pub mod policy;
pub mod referrers;
pub mod routing;
pub mod stream_guard;
pub mod tags;
pub mod uploads;
// Temporary compatibility shim (removed with the Phase 2 crate split, ADR-010):
// the module moved to `crate::upload_lifecycle::state`.
pub use crate::upload_lifecycle::state as upload_state;
