//! Unofficial safe Rust wrappers for Apple's RDMA over Thunderbolt verbs API
//! (`librdma.dylib`, macOS 26.2+). Not affiliated with Apple.
//!
//! Built on [`librdma_sys`] (re-exported as [`sys`]), which loads the library
//! at runtime. The crate is workload- and wire-format-agnostic: it provides
//! the primitives for zero-copy transports, not a transport.
//!
//! # Example
//!
//! ```no_run
//! use librdma_rs::{DeviceList, InitAttr, QpConfig};
//!
//! # fn main() -> librdma_rs::Result<()> {
//! let devices = DeviceList::new()?;
//! let ctx = devices.get(0).expect("no RDMA device").open()?;
//! let pd = ctx.alloc_pd()?;
//! let cq = ctx.create_cq(64)?;
//! let mut qp = pd.create_qp(&cq, &cq, &QpConfig::default())?;
//! qp.init(&InitAttr::default())?;
//! // Exchange `qp.qp_num()`, a PSN and a GID with the peer, then
//! // `qp.ready_to_receive(..)` and `qp.ready_to_send(..)`.
//!
//! let mut buf = pd.alloc_buf(4096)?;
//! buf[..5].copy_from_slice(b"hello");
//! qp.post_send(buf, 1)?;
//! cq.poll(16, |completion| {
//!     assert!(completion.status().is_success());
//!     let _buf = completion.into_buffers().into_one(); // reusable again
//! })?;
//! # Ok(())
//! # }
//! ```
//!
//! # Ownership model
//!
//! - **Parents outlive children.** [`Context`], [`ProtectionDomain`],
//!   [`MemoryRegion`] and [`CompletionQueue`] are reference-counted; every
//!   child holds its parents (MR → PD → context, QP → PD and CQs, CQ →
//!   context), so native objects are destroyed child-first regardless of
//!   drop order. If the library fails to destroy a child, its parents (and
//!   any memory it may still access) are leaked rather than freed under it.
//! - **Memory the NIC may access is owned, not borrowed.** A
//!   [`RegisteredBuf`] exclusively owns a byte range of registered memory
//!   and keeps its registrations and allocation alive. Posting to a
//!   [tracked](Tracked) queue pair moves it into the completion queue the
//!   request completes on; polling hands it back in the [`Completion`]. While
//!   posted it cannot be read, written, moved, reused or freed. When a QP is
//!   destroyed, its outstanding requests' buffers are released (the NIC no
//!   longer accesses them) and completions it queued earlier are skipped.
//!   Requests discarded by a QP reset are released when the CQ is
//!   destroyed. Whenever a destroy fails, the buffers are leaked instead.
//! - **Remote access is opt-in and `unsafe`.** Safe allocation registers
//!   local write access only. Granting remote access
//!   ([`RegisteredBuf::alloc_with_access`]) or registering external memory
//!   ([`RegisteredBuf::register_external`]) is `unsafe`, as Rust cannot see
//!   remote DMA.
//!
//! # Zero-copy primitives
//!
//! - **Owned ranges:** [`RegisteredBuf::split_at`] and
//!   [`unsplit`](RegisteredBuf::unsplit) carve a registration (e.g. a large
//!   arena) into independently posted, exclusive ranges.
//! - **External memory:** [`RegisteredBuf::register_external`] registers any
//!   allocation (mmap, huge pages, GPU-shared buffers) with an owner value
//!   that is dropped only after successful deregistration.
//! - **Several protection domains:** [`RegisteredBuf::alloc_in`] and
//!   `register_external` register one allocation with several PDs; a buffer
//!   posts on a queue pair in any of them ([`RegisteredBuf::region_for`]).
//! - **Shared sends:** [`RegisteredBuf::freeze`] makes a [`FrozenBuf`] that
//!   can be sent any number of times concurrently, and
//!   [`thawed`](FrozenBuf::try_thaw) once every send is polled.
//! - **Gather/scatter:** [`QueuePair::post_send_gather`] and
//!   [`QueuePair::post_recv_scatter`] post up to [`MAX_SGE`] buffers as one
//!   message, as far as the provider allows (Apple's allows one; see
//!   [provider observations](#provider-observations)).
//! - **Batching:** [`SendBatch`] / [`RecvBatch`] post many requests with one
//!   provider call.
//! - **Unmanaged queues:** [`UnmanagedQueuePair`] and
//!   [`UnmanagedCompletionQueue`] keep the safe object lifetimes but let the
//!   caller post native work requests with its own `wr_id`s and manage
//!   buffers itself (`unsafe`), with lock-free polling and observable
//!   teardown ([`QueuePair::try_destroy`]). Use [`MemoryRegion::register_external`]
//!   for registrations that grant no safe byte access.
//!
//! # Thread safety
//!
//! [`DeviceList`], [`Device`], [`Context`], [`ProtectionDomain`],
//! [`MemoryRegion`], [`RegisteredBuf`], [`FrozenBuf`], the parts and batch
//! types, both queue families, [`Completion`], the post errors (except
//! [`RawPostError`], which holds a raw pointer) and [`Error`] are
//! `Send + Sync`. This assumes, as libibverbs documents, that control-path
//! verbs (create/destroy/modify/query) are thread-safe; see
//! [provider observations](#provider-observations) for where Apple's
//! provider falls short. Data-path calls are serialised by the wrappers
//! instead of relying on the provider: posting takes `&mut`, a tracked CQ
//! polls under its internal lock (released before completion callbacks
//! run), and an unmanaged CQ polls through `&mut` on its single handle.
//! Posting to a QP while another thread polls its CQ works on hardware.
//!
//! # Thunderbolt limits
//!
//! Per Apple's TN3205: send/receive only (`IBV_WR_SEND`), at most 10 UC
//! queue pairs and 4095 outstanding work requests, messages of at most
//! 16,773,120 bytes, queues sized in 4 KiB frames, and every receive must
//! span the same number of frames as the send it matches. See [`QpConfig`]
//! and [`QueuePair::post_send`].
//!
//! # Provider observations
//!
//! Measured on macOS 27.2 between two Thunderbolt 5 Macs; not documented by
//! Apple, so they may change:
//!
//! - At most 3 queue pairs (`ENOMEM`) and 5 protection domains (`EBUSY`)
//!   alive per process. Devices without a link fail `alloc_pd` and
//!   `create_cq`.
//! - One scatter/gather entry per request: `create_qp` fails with
//!   `EOPNOTSUPP` for more.
//! - Once a protection domain has had a memory region deregistered and
//!   another registered (e.g. register, deregister, register),
//!   `ibv_modify_qp` to INIT can fail with `EFAULT` for every queue pair in
//!   it. Queue pairs already past INIT keep working, and other domains are
//!   unaffected. Bring queue pairs to INIT before freeing registrations, or
//!   use a fresh domain per connection.
//! - `ibv_reg_mr` can fail with `ENOMEM` when threads register and
//!   deregister in one shared protection domain while posting receives.
//! - Same-host loopback (a queue pair connected to another on the same
//!   device) produces no completions.
//!
//! # Not covered
//!
//! - RC/UD queue pairs, RDMA read/write and immediate data (unsupported on
//!   Thunderbolt anyway); inline data;
//! - selective signaling for tracked sends (unmanaged callers set native
//!   send flags themselves);
//! - completion channels (declared in [`sys`] as optional symbols);
//! - device/port attribute wrappers beyond the raw structs.

mod context;
mod device;
mod error;
#[cfg(test)]
mod fake;
mod mr;
mod pd;
mod queue;

use core::mem::ManuallyDrop;

pub use librdma_sys as sys;

pub use crate::context::{Context, Gid};
pub use crate::device::{Device, DeviceList, Devices};
pub use crate::error::{Error, Result};
pub use crate::mr::{AccessFlags, FrozenBuf, MemoryRegion, RegisteredBuf};
pub use crate::pd::ProtectionDomain;
pub use crate::queue::{
    BatchPostError, Completion, CompletionQueue, GlobalRoute, InitAttr, MAX_SGE, Mode, Mtu,
    PartsIntoIter, PostError, QpConfig, QpState, QueuePair, RawPostError, RecvBatch, RecvParts,
    ReturnedBuffers, RtrAttr, SendBatch, SendPart, SendParts, Tracked, Unmanaged,
    UnmanagedCompletionQueue, UnmanagedQueuePair, WcStatus, WorkKind,
};

/// Drops the handles a native object depends on, but only if the object was
/// `destroyed`: otherwise they are leaked so the library's object never
/// outlives what it references.
///
/// # Safety
///
/// Must be called at most once per `parents`, from its owner's `Drop`, with
/// `parents` unused afterwards.
unsafe fn release_parents<T>(destroyed: bool, parents: &mut ManuallyDrop<T>) {
    if destroyed {
        // SAFETY: forwarded caller contract.
        unsafe { ManuallyDrop::drop(parents) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn public_handles_are_send_and_sync() {
        const {
            assert_send_sync::<DeviceList>();
            assert_send_sync::<Device<'_>>();
            assert_send_sync::<Context>();
            assert_send_sync::<ProtectionDomain>();
            assert_send_sync::<MemoryRegion>();
            assert_send_sync::<RegisteredBuf>();
            assert_send_sync::<CompletionQueue>();
            assert_send_sync::<QueuePair>();
            assert_send_sync::<Completion>();
            assert_send_sync::<PostError<RegisteredBuf>>();
            assert_send_sync::<PostError<SendParts>>();
            assert_send_sync::<BatchPostError>();
            assert_send_sync::<FrozenBuf>();
            assert_send_sync::<SendParts>();
            assert_send_sync::<RecvParts>();
            assert_send_sync::<ReturnedBuffers>();
            assert_send_sync::<SendBatch>();
            assert_send_sync::<RecvBatch>();
            assert_send_sync::<UnmanagedQueuePair>();
            assert_send_sync::<UnmanagedCompletionQueue>();
            assert_send_sync::<Error>();
        }
    }
}
