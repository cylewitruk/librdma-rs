use core::fmt;
use core::mem::ManuallyDrop;
use core::ptr::NonNull;
use std::sync::Arc;

use librdma_sys::ibv_pd;

use crate::context::Context;
use crate::error::{Result, check_ptr};
use crate::mr::RegisteredBuf;
use crate::queue::{
    CompletionQueue, QpConfig, QueuePair, UnmanagedCompletionQueue, UnmanagedQueuePair,
};
use crate::release_parents;

/// A protection domain (`ibv_pd`). Cloning shares it; it is deallocated
/// when the last clone and every resource created in it are dropped.
#[derive(Clone)]
pub struct ProtectionDomain {
    inner: Arc<PdInner>,
}

struct PdInner {
    ptr: NonNull<ibv_pd>,
    ctx: ManuallyDrop<Context>,
}

// SAFETY: a PD is only passed to control-path verbs, which are thread-safe
// (see `Context`).
unsafe impl Send for PdInner {}
// SAFETY: see `Send`.
unsafe impl Sync for PdInner {}

impl Drop for PdInner {
    fn drop(&mut self) {
        // SAFETY: every MR and QP in this PD holds a clone, so none is left.
        let ret = unsafe { (self.ctx.lib().ibv_dealloc_pd)(self.ptr.as_ptr()) };
        // SAFETY: called once, from `drop`.
        unsafe { release_parents(ret == 0, &mut self.ctx) };
    }
}

impl ProtectionDomain {
    /// Allocates a protection domain on `ctx` (`ibv_alloc_pd`).
    pub fn new(ctx: &Context) -> Result<Self> {
        // SAFETY: the context is live.
        let ptr = unsafe { (ctx.lib().ibv_alloc_pd)(ctx.as_ptr()) };
        let ptr = check_ptr("ibv_alloc_pd", ptr)?;
        Ok(Self {
            inner: Arc::new(PdInner {
                ptr,
                ctx: ManuallyDrop::new(ctx.clone()),
            }),
        })
    }

    /// The context this PD belongs to.
    pub fn context(&self) -> &Context {
        &self.inner.ctx
    }

    /// The raw PD pointer, valid while `self` is alive.
    pub fn as_ptr(&self) -> *mut ibv_pd {
        self.inner.ptr.as_ptr()
    }

    /// Allocates and registers a zeroed, page-aligned buffer of `len` bytes;
    /// see [`RegisteredBuf::alloc`].
    pub fn alloc_buf(&self, len: usize) -> Result<RegisteredBuf> {
        RegisteredBuf::alloc(self, len)
    }

    /// Creates a tracked UC queue pair; see [`QueuePair::new`].
    pub fn create_qp(
        &self,
        send_cq: &CompletionQueue,
        recv_cq: &CompletionQueue,
        config: &QpConfig,
    ) -> Result<QueuePair> {
        QueuePair::new(self, send_cq, recv_cq, config)
    }

    /// Creates an unmanaged UC queue pair; see [`QueuePair::new`].
    pub fn create_unmanaged_qp(
        &self,
        send_cq: &UnmanagedCompletionQueue,
        recv_cq: &UnmanagedCompletionQueue,
        config: &QpConfig,
    ) -> Result<UnmanagedQueuePair> {
        QueuePair::new(self, send_cq, recv_cq, config)
    }
}

impl PartialEq for ProtectionDomain {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for ProtectionDomain {}

impl fmt::Debug for ProtectionDomain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProtectionDomain")
            .field("ptr", &self.inner.ptr)
            .finish_non_exhaustive()
    }
}
