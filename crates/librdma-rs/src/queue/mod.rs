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

#[cfg(all(target_arch = "aarch64", target_os = "macos", not(miri)))]
use core::arch::asm;
use core::ffi::c_int;
use core::fmt;
use core::marker::PhantomData;
use core::mem::{self, ManuallyDrop, MaybeUninit};
use core::ptr::{self, NonNull};
use std::collections::hash_map::Entry;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use arrayvec::ArrayVec;
use librdma_sys::{
    IBV_WC_RECV, IBV_WC_SUCCESS, IBV_WC_WITH_IMM, IBV_WC_WITH_INV, ibv_cq, ibv_poll_cq, ibv_wc,
    ibv_wc_imm,
};
use rustc_hash::FxHashMap;

pub use self::completion::{Completion, WcStatus};
use self::parts::Held;
pub use self::parts::{MAX_SGE, PartsIntoIter, RecvParts, ReturnedBuffers, SendPart, SendParts};
pub use self::post::{BatchPostError, PostError, RawPostError, RecvBatch, SendBatch};
pub use self::qp::{
    GlobalRoute, InitAttr, Mtu, QpConfig, QpState, QueuePair, RtrAttr, UnmanagedQueuePair,
};
use crate::context::Context;
use crate::error::{Error, Result, check_ptr};
use crate::mr::FrozenBuf;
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
    // Only the tracker generates keys, always sequential u64s.
    requests: FxHashMap<u64, InFlight>,
}

impl Tracker {
    fn insert(&mut self, request: InFlight) -> u64 {
        let wr_id = self.next_wr_id;
        self.next_wr_id += 1;
        self.requests.insert(wr_id, request);
        wr_id
    }

    /// Retires a live request, leaving a mismatched request tracked on panic.
    fn complete(&mut self, wc: &ibv_wc) -> Option<InFlight> {
        let Entry::Occupied(entry) = self.requests.entry(wc.wr_id) else {
            // Destroying the QP already released this request.
            return None;
        };
        let tracked = entry.get().qp_num;
        assert!(
            tracked == wc.qp_num,
            "completion (wr_id {}, qp {}) for a request tracked on qp {tracked}",
            wc.wr_id,
            wc.qp_num,
        );
        Some(entry.remove())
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

    /// Visits one provider batch of up to `max` completions, keeping only the
    /// fields verbs defines (see [`read_defined`]).
    ///
    /// The provider writes into uninitialised scratch, so fields it leaves
    /// undefined are never read as Rust values.
    ///
    /// # Safety
    ///
    /// Polling must be serialised by the caller.
    unsafe fn poll_raw(&self, max: usize, mut visit: impl FnMut(usize, ibv_wc)) -> Result<usize> {
        let mut scratch = [const { MaybeUninit::<ibv_wc>::uninit() }; POLL_BATCH];
        let want = max.min(POLL_BATCH);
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
            // A negative return is not guaranteed to be an errno.
            return Err(Error::Verb {
                verb: "ibv_poll_cq",
                source: io::Error::other(format!("returned {ret}")),
            });
        };
        for (i, raw) in scratch[..polled].iter().enumerate() {
            // SAFETY: the provider wrote the first `polled` entries.
            let wc = unsafe { read_defined(raw.as_ptr()) };
            visit(i, wc);
        }
        Ok(polled)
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

/// Overlap receive cache misses with the handoff to the completion callback.
#[cfg(all(target_arch = "aarch64", target_os = "macos", not(miri)))]
#[inline]
fn prefetch_receive(completion: &Completion) {
    // Limit speculative traffic when the caller reposts without reading.
    const LINE_BYTES: usize = 128;
    const MAX_LINES: usize = 24;

    let Some(bytes) = completion.received().find(|bytes| !bytes.is_empty()) else {
        return;
    };
    for line in bytes.chunks(LINE_BYTES).take(MAX_LINES) {
        // SAFETY: Each address is inside a nonempty slice of a completed receive.
        // PRFM only hints at a read and preserves registers and flags.
        unsafe {
            asm!(
                "prfm pldl2keep, [{ptr}]",
                ptr = in(reg) line.as_ptr(),
                options(nostack, readonly, preserves_flags),
            );
        }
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
    /// On Apple silicon, polling may prefetch part of a successful
    /// receive before handing it to the caller.
    ///
    /// The internal lock is released before `on_completion` runs, so it may
    /// post new work requests. If polling a later batch fails, this method
    /// returns the error even if earlier callbacks have run.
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
    /// [`as_ptr`](Self::as_ptr)). The provider has already dequeued the
    /// entire batch. Earlier completions are dropped without reporting
    /// their tags. The mismatched request stays tracked. Later live requests
    /// in the batch lose their completions and remain tracked until their
    /// queue pairs are destroyed.
    ///
    /// Releasing a shared buffer can run its owner's destructor after
    /// unlocking. A destructor that panics during unwinding aborts the process.
    pub fn poll(&self, max: usize, mut on_completion: impl FnMut(Completion)) -> Result<usize> {
        let mut total = 0;
        let mut batch = ArrayVec::new();
        while total < max {
            let want = (max - total).min(POLL_BATCH);
            let polled = self.poll_batch(want, &mut batch)?;
            if polled == 0 {
                break;
            }
            total += batch.len();
            for completion in batch.drain(..) {
                #[cfg(all(target_arch = "aarch64", target_os = "macos", not(miri)))]
                prefetch_receive(&completion);
                on_completion(completion);
            }
            // Stale entries count toward a full provider batch, but not `max`.
            if polled < want {
                break;
            }
        }
        Ok(total)
    }

    /// Returns the provider count, appending only live completions to `out`.
    fn poll_batch(&self, want: usize, out: &mut ArrayVec<Completion, POLL_BATCH>) -> Result<usize> {
        // A last shared clone may run an external owner's Drop. Declare it
        // before the guard so it drops after unlocking, even on unwind.
        let mut shared = ArrayVec::<FrozenBuf, { POLL_BATCH * MAX_SGE }>::new();
        let mut in_flight = self.inner.lock();
        let retire = |_, wc| {
            if let Some(request) = in_flight.complete(&wc) {
                let buffers = parts::into_returned(request.held, &mut shared);
                out.push(completion::new(wc, request.tag, request.kind, buffers));
            }
        };
        // SAFETY: polling is serialised by the in-flight lock.
        unsafe { self.inner.poll_raw(want, retire) }
    }
}

impl CompletionQueue<Unmanaged> {
    /// Polls up to `out.len()` completions into `out` and returns how many
    /// were written. Does not block. If a later batch fails, returns the
    /// number of completions already written.
    ///
    /// Each carries the caller's `wr_id`. Fields verbs leaves undefined for
    /// the completion's status (and for UC) are zeroed: on failure, all but
    /// `wr_id`, `status`, `qp_num` and `vendor_err`, so the direction of a
    /// failed request must come from the caller's own bookkeeping.
    pub fn poll(&mut self, out: &mut [ibv_wc]) -> Result<usize> {
        let mut total = 0;
        for chunk in out.chunks_mut(POLL_BATCH) {
            // SAFETY: `&mut self` on the CQ's only poller serialises polling.
            let result = unsafe { self.inner.poll_raw(chunk.len(), |i, wc| chunk[i] = wc) };
            let n = match result {
                Ok(n) => n,
                // Preserve completions already returned by the provider.
                Err(_) if total > 0 => break,
                Err(error) => return Err(error),
            };
            total += n;
            if n < chunk.len() {
                break;
            }
        }
        Ok(total)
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
