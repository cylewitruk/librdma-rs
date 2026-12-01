//! Completion queues and queue pairs, in two families:
//!
//! - **Tracked** ([`QueuePair`], [`CompletionQueue`]): posting moves buffers
//!   into the CQ, and polling hands them back. Safe.
//! - **Unmanaged** ([`UnmanagedQueuePair`], [`UnmanagedCompletionQueue`]):
//!   the caller posts native work requests with its own `wr_id`s and manages
//!   buffer lifetimes itself. Posting is `unsafe`.
//!
//! The two never share a CQ, so their `wr_id`s cannot collide.

mod completion;
#[cfg(test)]
mod model;
mod parts;
mod post;
mod qp;
#[cfg(test)]
mod tests;

use core::ffi::c_int;
use core::fmt;
use core::marker::PhantomData;
use core::mem::{self, ManuallyDrop, MaybeUninit};
use core::ptr::{self, NonNull};
use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use librdma_sys::{
    IBV_WC_RECV, IBV_WC_SUCCESS, IBV_WC_WITH_IMM, IBV_WC_WITH_INV, ibv_cq, ibv_poll_cq, ibv_wc,
    ibv_wc_imm,
};

pub use self::completion::{Completion, WcStatus};
use self::parts::Held;
pub use self::parts::{MAX_SGE, PartsIntoIter, RecvParts, ReturnedBuffers, SendPart, SendParts};
pub use self::post::{BatchPostError, PostError, RawPostError, RecvBatch, SendBatch};
pub use self::qp::{
    GlobalRoute, InitAttr, Mtu, QpConfig, QpState, QueuePair, RtrAttr, UnmanagedQueuePair,
};
use crate::context::Context;
use crate::error::{Error, Result, check_ptr};
use crate::release_parents;

/// Maximum completions fetched per `ibv_poll_cq` call.
const POLL_BATCH: usize = 16;

mod sealed {
    pub trait Sealed {}
}

/// How work requests on a queue are tracked: [`Tracked`] or [`Unmanaged`].
pub trait Mode: sealed::Sealed + Send + Sync + 'static {}

/// Buffers are moved into the completion queue when posted and handed back
/// by polling.
#[derive(Debug)]
pub enum Tracked {}

/// The caller posts native work requests and manages buffers itself.
#[derive(Debug)]
pub enum Unmanaged {}

impl sealed::Sealed for Tracked {}
impl sealed::Sealed for Unmanaged {}
impl Mode for Tracked {}
impl Mode for Unmanaged {}

/// A completion queue (`ibv_cq`).
///
/// **Tracked** (the default): cloning shares it. It owns the buffers of work
/// requests posted to queue pairs that complete on it, keyed by `wr_id`, and
/// hands them back in each [`Completion`].
///
/// **Unmanaged** ([`UnmanagedCompletionQueue`]): not `Clone`; this handle is
/// the CQ's only poller, so polling needs no lock.
///
/// Either way, it is destroyed when the handle and every queue pair using it
/// are dropped.
pub struct CompletionQueue<M: Mode = Tracked> {
    inner: Arc<CqInner>,
    _mode: PhantomData<M>,
}

/// A completion queue for [unmanaged](Unmanaged) queue pairs.
pub type UnmanagedCompletionQueue = CompletionQueue<Unmanaged>;

struct CqInner {
    ptr: NonNull<ibv_cq>,
    /// Tracked requests (unused for unmanaged CQs) and the context. Released
    /// only after a successful `ibv_destroy_cq`: until then the NIC may still
    /// access the requests' buffers.
    parents: ManuallyDrop<(Mutex<Tracker>, Context)>,
}

/// Tracked requests of one CQ, keyed by `wr_id`.
///
/// `wr_id`s are never reused during the CQ's lifetime, so a completion
/// queued before its QP was destroyed (whose request was then released)
/// matches no entry, however long it waits in the CQ.
#[derive(Default)]
struct Tracker {
    next_wr_id: u64,
    requests: HashMap<u64, InFlight>,
}

impl Tracker {
    fn insert(&mut self, request: InFlight) -> u64 {
        let wr_id = self.next_wr_id;
        self.next_wr_id += 1;
        self.requests.insert(wr_id, request);
        wr_id
    }

    fn get(&self, wr_id: u64) -> Option<&InFlight> {
        self.requests.get(&wr_id)
    }

    fn remove(&mut self, wr_id: u64) -> Option<InFlight> {
        self.requests.remove(&wr_id)
    }

    fn len(&self) -> usize {
        self.requests.len()
    }

    /// Removes every request of the QP instance `qp_id`, returning their
    /// buffers.
    fn release_qp(&mut self, qp_id: u64) -> Vec<Held> {
        let mut released = Vec::new();
        self.requests.retain(|_, request| {
            let keep = request.qp_id != qp_id;
            if !keep {
                released.push(mem::take(&mut request.held));
            }
            keep
        });
        released
    }
}

/// A posted tracked work request.
struct InFlight {
    tag: u64,
    kind: WorkKind,
    qp_num: u32,
    /// The posting QP instance (`qp_num`s can be reused once it is
    /// destroyed).
    qp_id: u64,
    held: Held,
}

/// Direction of a work request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WorkKind {
    /// A send.
    Send,
    /// A receive.
    Recv,
}

// SAFETY: tracked polling is serialised by the in-flight lock, unmanaged
// polling by `&mut` on the single poller; destruction is a thread-safe
// control-path verb (see `Context`).
unsafe impl Send for CqInner {}
// SAFETY: see `Send`.
unsafe impl Sync for CqInner {}

impl Drop for CqInner {
    fn drop(&mut self) {
        // SAFETY: every QP using this CQ holds a reference, so all are
        // destroyed and no further completions or DMA can occur for them.
        let ret = unsafe { (self.parents.1.lib().ibv_destroy_cq)(self.ptr.as_ptr()) };
        // SAFETY: called once, from `drop`. On success this also releases
        // buffers of requests discarded by a QP reset, which the NIC no
        // longer accesses; on failure they are leaked.
        unsafe { release_parents(ret == 0, &mut self.parents) };
    }
}

impl CqInner {
    /// Untracks every request of the destroyed QP instance `qp_id`. The
    /// buffers are returned so the caller drops them after the lock is
    /// released.
    fn release_qp(&self, qp_id: u64) -> Vec<Held> {
        self.lock().release_qp(qp_id)
    }

    fn lock(&self) -> MutexGuard<'_, Tracker> {
        // The tracker is consistent between operations, so poisoning (a
        // panic while locked) is benign.
        self.parents
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Polls up to `out.len()` completions into `out`, keeping only the
    /// fields verbs defines (see [`read_defined`]).
    ///
    /// The provider writes into uninitialised scratch, so fields it leaves
    /// undefined are never read as Rust values. If a later chunk fails after
    /// earlier ones succeeded, the completions already polled are returned
    /// (the error recurs on the next poll).
    ///
    /// # Safety
    ///
    /// Polling must be serialised by the caller.
    unsafe fn poll_raw(&self, out: &mut [ibv_wc]) -> Result<usize> {
        let mut total = 0;
        while total < out.len() {
            let mut scratch = [const { MaybeUninit::<ibv_wc>::uninit() }; POLL_BATCH];
            let want = (out.len() - total).min(POLL_BATCH);
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_possible_wrap,
                reason = "at most POLL_BATCH"
            )]
            let n = want as c_int;
            // SAFETY: the CQ is live, `scratch` has room for `n` entries,
            // and the caller serialises polling.
            let ret = unsafe { ibv_poll_cq(self.ptr.as_ptr(), n, scratch.as_mut_ptr().cast()) };
            let Ok(polled) = usize::try_from(ret) else {
                if total > 0 {
                    break;
                }
                // A negative return is not guaranteed to be an errno.
                return Err(Error::Verb {
                    verb: "ibv_poll_cq",
                    source: io::Error::other(format!("returned {ret}")),
                });
            };
            for (dst, raw) in out[total..].iter_mut().zip(&scratch[..polled]) {
                // SAFETY: the provider wrote the first `polled` entries.
                *dst = unsafe { read_defined(raw.as_ptr()) };
            }
            total += polled;
            if polled < want {
                break;
            }
        }
        Ok(total)
    }
}

impl<M: Mode> CompletionQueue<M> {
    /// Creates a completion queue on `ctx` with room for at least
    /// `min_entries` completions (`ibv_create_cq`, no completion channel).
    pub fn new(ctx: &Context, min_entries: u32) -> Result<Self> {
        let cqe = c_int::try_from(min_entries)
            .map_err(|_| Error::InvalidArgument("completion queue size out of range"))?;
        // SAFETY: the context is live; null context/channel are allowed.
        let ptr = unsafe {
            (ctx.lib().ibv_create_cq)(ctx.as_ptr(), cqe, ptr::null_mut(), ptr::null_mut(), 0)
        };
        let ptr = check_ptr("ibv_create_cq", ptr)?;
        Ok(Self::from_inner(Arc::new(CqInner {
            ptr,
            parents: ManuallyDrop::new((Mutex::new(Tracker::default()), ctx.clone())),
        })))
    }

    fn from_inner(inner: Arc<CqInner>) -> Self {
        Self {
            inner,
            _mode: PhantomData,
        }
    }

    /// The context this CQ belongs to.
    pub fn context(&self) -> &Context {
        &self.inner.parents.1
    }

    /// The raw CQ pointer, valid while `self` is alive.
    ///
    /// The CQ must not be polled through it, nor attached to queue pairs
    /// created outside this crate: for a tracked CQ, their completions would
    /// be matched against its tracked work requests, releasing buffers that
    /// are still in flight.
    pub fn as_ptr(&self) -> *mut ibv_cq {
        self.inner.ptr.as_ptr()
    }

    /// Actual capacity, which may exceed the requested minimum.
    pub fn capacity(&self) -> usize {
        // SAFETY: the CQ is live; `cqe` is only changed by `ibv_resize_cq`,
        // which this crate does not call.
        usize::try_from(unsafe { (*self.as_ptr()).cqe }).unwrap_or(0)
    }
}

impl Clone for CompletionQueue<Tracked> {
    fn clone(&self) -> Self {
        Self::from_inner(Arc::clone(&self.inner))
    }
}

impl CompletionQueue<Tracked> {
    /// Number of posted work requests whose completion has not been polled.
    pub fn in_flight(&self) -> usize {
        self.inner.lock().len()
    }

    /// Polls up to `max` completions, passing each to `on_completion`, and
    /// returns how many were polled. Does not block.
    ///
    /// The internal lock is released before `on_completion` runs, so it may
    /// post new work requests.
    ///
    /// Completions are fetched in batches of up to 16 before callbacks run.
    /// If `on_completion` panics, the rest of its batch is dropped: the
    /// buffers are freed (their DMA has finished) but their tags are never
    /// reported.
    ///
    /// Completions queued before their queue pair was destroyed are skipped:
    /// destroying it already released their buffers.
    ///
    /// # Panics
    ///
    /// If a completion carries a tracked request's `wr_id` but another queue
    /// pair's number, which requires misuse of a raw pointer (see
    /// [`as_ptr`](Self::as_ptr)). That request's buffers stay tracked.
    pub fn poll(&self, max: usize, mut on_completion: impl FnMut(Completion)) -> Result<usize> {
        let mut total = 0;
        while total < max {
            let want = (max - total).min(POLL_BATCH);
            let mut batch: [Option<Completion>; POLL_BATCH] = Default::default();
            let polled = self.poll_batch(&mut batch[..want])?;
            for completion in batch.iter_mut().take(polled).filter_map(Option::take) {
                total += 1;
                on_completion(completion);
            }
            if polled < want {
                break;
            }
        }
        Ok(total)
    }

    fn poll_batch(&self, out: &mut [Option<Completion>]) -> Result<usize> {
        let mut wcs = [ibv_wc::default(); POLL_BATCH];
        // Declared before the lock guard, so on unwind its contents drop
        // after the lock is released.
        let mut completed: [Option<InFlight>; POLL_BATCH] = Default::default();
        let polled = {
            let mut in_flight = self.inner.lock();
            // SAFETY: polling is serialised by the in-flight lock.
            let polled = unsafe { self.inner.poll_raw(&mut wcs[..out.len()]) }?;
            for (slot, wc) in completed.iter_mut().zip(&wcs[..polled]) {
                // An unknown `wr_id` was queued before its QP was destroyed
                // (its request is already released): nothing to report.
                let Some(tracked) = in_flight.get(wc.wr_id).map(|entry| entry.qp_num) else {
                    continue;
                };
                assert!(
                    tracked == wc.qp_num,
                    "completion (wr_id {}, qp {}) for a request tracked on qp {tracked}",
                    wc.wr_id,
                    wc.qp_num,
                );
                *slot = in_flight.remove(wc.wr_id);
            }
            polled
        };
        // Outside the lock: releasing shared parts may deregister memory and
        // run an external owner's `Drop`.
        for ((slot, &wc), entry) in out.iter_mut().zip(&wcs[..polled]).zip(&mut completed) {
            let Some(InFlight {
                tag, kind, held, ..
            }) = entry.take()
            else {
                continue;
            };
            *slot = Some(completion::new(wc, tag, kind, parts::into_returned(held)));
        }
        Ok(polled)
    }
}

impl CompletionQueue<Unmanaged> {
    /// Polls up to `out.len()` completions into `out` and returns how many
    /// were written. Does not block.
    ///
    /// Each carries the caller's `wr_id`. Fields verbs leaves undefined for
    /// the completion's status (and for UC) are zeroed: on failure, all but
    /// `wr_id`, `status`, `qp_num` and `vendor_err`, so the direction of a
    /// failed request must come from the caller's own bookkeeping.
    pub fn poll(&mut self, out: &mut [ibv_wc]) -> Result<usize> {
        // SAFETY: `&mut self` on the CQ's only poller serialises polling.
        unsafe { self.inner.poll_raw(out) }
    }
}

impl<M: Mode> PartialEq for CompletionQueue<M> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl<M: Mode> Eq for CompletionQueue<M> {}

impl<M: Mode> fmt::Debug for CompletionQueue<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompletionQueue")
            .field("mode", &core::any::type_name::<M>())
            .field("capacity", &self.capacity())
            .finish_non_exhaustive()
    }
}

/// Reads the fields of a polled UC completion that verbs defines for it,
/// zeroing the rest. Always: `wr_id`, `status`, `qp_num`. On failure:
/// `vendor_err`. On success: `opcode` and `wc_flags`, `byte_len` only for
/// receives, and `imm` only when `wc_flags` marks it valid. The UD/GSI-only
/// fields are always zero. Other fields are never read, so they may be
/// uninitialised.
///
/// # Safety
///
/// `wc` must point to a completion written by `ibv_poll_cq`: at least the
/// fields above that verbs defines for its status, opcode and flags are
/// initialised.
unsafe fn read_defined(wc: *const ibv_wc) -> ibv_wc {
    macro_rules! field {
        ($name:ident) => {
            // SAFETY: the caller guarantees this field is initialised.
            unsafe { (&raw const (*wc).$name).read() }
        };
    }
    let always = ibv_wc {
        wr_id: field!(wr_id),
        status: field!(status),
        qp_num: field!(qp_num),
        ..Default::default()
    };
    if always.status != IBV_WC_SUCCESS {
        return ibv_wc {
            vendor_err: field!(vendor_err),
            ..always
        };
    }
    let opcode = field!(opcode);
    let wc_flags = field!(wc_flags);
    let imm_valid = wc_flags & (IBV_WC_WITH_IMM | IBV_WC_WITH_INV) != 0;
    ibv_wc {
        opcode,
        wc_flags,
        byte_len: if opcode & IBV_WC_RECV != 0 {
            field!(byte_len)
        } else {
            0
        },
        imm: if imm_valid {
            field!(imm)
        } else {
            ibv_wc_imm { imm_data: 0 }
        },
        ..always
    }
}
