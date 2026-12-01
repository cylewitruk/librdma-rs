//! Unofficial raw bindings to Apple's RDMA over Thunderbolt verbs API
//! (`librdma.dylib`, macOS 26.2+). Not affiliated with Apple.
//!
//! This crate only declares the C API; see `librdma-rs` for safe wrappers.
//!
//! # Loading
//!
//! `librdma.dylib` only exists in the dyld shared cache of macOS 26.2 and
//! later, so it is opened at runtime with `dlopen` rather than linked:
//! [`LibRdma::get`] loads it once per process and returns a table of function
//! pointers, or a [`LoadError`] where it is unavailable. Consequently there is
//! no build script, no `links` key (nothing is linked, so there is no native
//! library for Cargo to deduplicate) and no C toolchain needed at build time,
//! and binaries using this crate still start on older macOS.
//!
//! # Scope
//!
//! The declarations cover the verbs an unreliable-connected (UC)
//! send/receive transport needs, which is what Thunderbolt supports:
//! devices, contexts, protection domains, memory regions, completion queues,
//! queue pairs, port and GID queries, and (as optional symbols) completion
//! channels. `ibv_post_send`, `ibv_post_recv`,
//! `ibv_poll_cq` and `ibv_req_notify_cq` are `static inline` in `verbs.h` and
//! are reimplemented in [`inline`] against the provider ops table.
//!
//! Only the verbs API (Apple TN3205) is a supported boundary; layouts are
//! verified against the SDK's `infiniband/verbs.h` by this crate's layout
//! test.
//!
//! # Licensing
//!
//! The declarations are hand-written from upstream rdma-core's
//! `libibverbs/verbs.h` under its OpenIB.org BSD license option; see the
//! `NOTICE` file. Nothing is copied or generated from Apple's header.

pub mod inline;
mod loader;
pub mod types;

pub use inline::{ibv_poll_cq, ibv_post_recv, ibv_post_send, ibv_req_notify_cq};
pub use loader::{LIBRDMA_PATH, LibRdma, LoadError};
pub use types::*;
