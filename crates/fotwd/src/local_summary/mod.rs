//! Private IPC and owned process lifetime for local summaries.
//!
//! This is not a connector to an arbitrary localhost daemon. The caller must
//! own the child; every connected socket is authenticated against its PID
//! before any request bytes are sent. No TCP/DNS connector is constructed.

#[cfg(target_os = "macos")]
mod adapter;
#[cfg(target_os = "macos")]
mod extraction_schema;
#[cfg(any(target_os = "macos", test))]
mod ipc;
#[cfg(target_os = "macos")]
mod ownership;
#[cfg(target_os = "macos")]
mod process;
#[cfg(target_os = "macos")]
mod staging;
#[cfg(target_os = "macos")]
mod watch;
#[cfg(target_os = "macos")]
mod worker;
#[cfg(target_os = "macos")]
pub use adapter::LocalAdapter;
#[cfg(target_os = "macos")]
pub(crate) use adapter::SharedAdapter;
#[cfg(target_os = "macos")]
pub use process::{Artifact, LoadCancellation, RuntimeConfig};
#[cfg(target_os = "macos")]
pub use worker::run_worker_if_requested;

pub mod probe;

#[cfg(target_os = "macos")]
mod package;

/// Pinned public model/runtime inventory for explicit provisioning.
pub mod catalog;

/// Explicit, resumable provisioning of pinned model/runtime packages.
pub mod provision;

/// Catalog-backed local recommendation and admission policy.
pub mod recommend;

#[cfg(target_os = "macos")]
pub(crate) mod selection;
