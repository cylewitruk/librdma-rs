//! Posting work requests: the tracked posting core, batches and errors.

use core::ffi::c_int;
use core::{fmt, mem, ptr, slice};
use std::error::Error as StdError;

use librdma_sys::{
    IBV_SEND_SIGNALED, IBV_WR_SEND, ibv_post_recv, ibv_post_send, ibv_qp, ibv_recv_wr, ibv_send_wr,
    ibv_sge,
};

use super::parts::{self, Held, MAX_SGE, RecvParts, SendParts};
use super::{CqInner, InFlight, WorkKind};
use crate::error::{Error, Result, check};
use crate::mr::AccessFlags;
use crate::pd::ProtectionDomain;

/// The send or receive side of a queue pair, as seen by the posting core.
pub trait Direction {
    type Wr: Copy + Default;
    const KIND: WorkKind;
    const VERB: &'static str;

    /// A work request over `num_sge` entries at `sg_list`.
    fn new(sg_list: *mut ibv_sge, num_sge: c_int) -> Self::Wr;
    fn set_wr_id(wr: &mut Self::Wr, wr_id: u64);
    fn wr_id(wr: &Self::Wr) -> u64;
    fn set_next(wr: &mut Self::Wr, next: *mut Self::Wr);

    /// # Safety
    ///
    /// As for [`ibv_post_send`]/[`ibv_post_recv`].
    unsafe fn post(qp: *mut ibv_qp, wr: *mut Self::Wr, bad: *mut *mut Self::Wr) -> c_int;
}

/// Signaled `IBV_WR_SEND`s.
pub enum SendSide {}

/// Receives.
pub enum RecvSide {}

impl Direction for SendSide {
    type Wr = ibv_send_wr;
    const KIND: WorkKind = WorkKind::Send;
    const VERB: &'static str = "ibv_post_send";

    fn new(sg_list: *mut ibv_sge, num_sge: c_int) -> ibv_send_wr {
        ibv_send_wr {
            sg_list,
            num_sge,
            opcode: IBV_WR_SEND,
            send_flags: IBV_SEND_SIGNALED,
            ..Default::default()
        }
    }

    fn set_wr_id(wr: &mut ibv_send_wr, wr_id: u64) {
        wr.wr_id = wr_id;
    }

    fn wr_id(wr: &ibv_send_wr) -> u64 {
        wr.wr_id
    }

    fn set_next(wr: &mut ibv_send_wr, next: *mut ibv_send_wr) {
        wr.next = next;
    }

    unsafe fn post(qp: *mut ibv_qp, wr: *mut ibv_send_wr, bad: *mut *mut ibv_send_wr) -> c_int {
        // SAFETY: forwarded caller contract.
        unsafe { ibv_post_send(qp, wr, bad) }
    }
}

impl Direction for RecvSide {
    type Wr = ibv_recv_wr;
    const KIND: WorkKind = WorkKind::Recv;
    const VERB: &'static str = "ibv_post_recv";

    fn new(sg_list: *mut ibv_sge, num_sge: c_int) -> ibv_recv_wr {
        ibv_recv_wr {
            sg_list,
            num_sge,
            ..Default::default()
        }
    }

    fn set_wr_id(wr: &mut ibv_recv_wr, wr_id: u64) {
        wr.wr_id = wr_id;
    }

    fn wr_id(wr: &ibv_recv_wr) -> u64 {
        wr.wr_id
    }

    fn set_next(wr: &mut ibv_recv_wr, next: *mut ibv_recv_wr) {
        wr.next = next;
    }

    unsafe fn post(qp: *mut ibv_qp, wr: *mut ibv_recv_wr, bad: *mut *mut ibv_recv_wr) -> c_int {
        // SAFETY: forwarded caller contract.
        unsafe { ibv_post_recv(qp, wr, bad) }
    }
}

/// Where tracked requests are posted, and the CQ they complete on.
pub struct Target<'a> {
    pub qp: *mut ibv_qp,
    pub qp_num: u32,
    /// The QP instance's identity.
    pub qp_id: u64,
    pub pd: &'a ProtectionDomain,
    pub cq: &'a CqInner,
    /// Scatter/gather entries the QP accepts per request on this side.
    pub max_sge: u32,
}

/// A request waiting to be posted.
pub struct Pending {
    pub held: Held,
    pub tag: u64,
}

impl Pending {
    pub fn new(held: Held, tag: u64) -> Self {
        Self { held, tag }
    }
}

/// Checks that every part of `held` can be posted on `pd`; returns the
/// number of scatter/gather entries it needs (empty parts need none).
fn validate<D: Direction>(held: &Held, target: &Target<'_>) -> Result<usize> {
    let pd = target.pd;
    let mut sges = 0;
    for part in held {
        let buf = part.buf();
        if buf.region_for(pd).is_none() {
            return Err(Error::InvalidArgument(
                "buffer is not registered with the queue pair's protection domain",
            ));
        }
        if u32::try_from(buf.len()).is_err() {
            return Err(Error::InvalidArgument("buffer longer than u32::MAX bytes"));
        }
        if buf.is_empty() {
            continue;
        }
        if D::KIND == WorkKind::Recv && !buf.access().contains(AccessFlags::LOCAL_WRITE) {
            return Err(Error::InvalidArgument(
                "receive buffer is not registered with local write",
            ));
        }
        sges += 1;
    }
    if sges > target.max_sge as usize {
        return Err(Error::InvalidArgument(
            "more scatter/gather entries than the queue pair accepts",
        ));
    }
    Ok(sges)
}

/// Validates, tracks and posts `pending` as one chain of work requests,
/// using `wrs` (one per request) and `sges` (at least one per part) as
/// scratch space.
///
/// Every request is validated before any is posted. On error, returns it
/// with the index of the first request not posted: from that index on,
/// `pending` slots hold their requests again; earlier ones were posted and
/// are tracked. If the provider reports a failure without identifying the
/// rejected request inside the chain, the index is `None` and every request
/// stays tracked, since any of them may have been posted.
pub fn submit<D: Direction>(
    target: &Target<'_>,
    pending: &mut [Option<Pending>],
    wrs: &mut [D::Wr],
    sges: &mut [ibv_sge],
) -> Result<(), (Error, Option<usize>)> {
    let n = pending.len();
    assert_eq!(wrs.len(), n, "one work request per pending request");
    if n == 0 {
        return Ok(());
    }

    let mut total = 0;
    for request in pending.iter().flatten() {
        total += validate::<D>(&request.held, target).map_err(|error| (error, Some(0)))?;
    }
    assert!(sges.len() >= total, "scratch space for every SGE");

    // Fill the SGEs before taking any raw pointer into `sges`.
    let mut cursor = 0;
    for request in pending.iter().flatten() {
        for part in &request.held {
            let buf = part.buf();
            if buf.is_empty() {
                continue;
            }
            sges[cursor] = ibv_sge {
                addr: buf.addr(),
                length: u32::try_from(buf.len()).unwrap_or(u32::MAX),
                lkey: buf.region_for(target.pd).expect("validated").lkey(),
            };
            cursor += 1;
        }
    }
    let sge_base = sges.as_mut_ptr();
    let mut cursor = 0;
    for (wr, request) in wrs.iter_mut().zip(pending.iter().flatten()) {
        let count = request
            .held
            .iter()
            .filter(|part| !part.buf().is_empty())
            .count();
        // SAFETY: `cursor + count <= total <= sges.len()`.
        let sg_list = unsafe { sge_base.add(cursor) };
        *wr = D::new(sg_list, c_int::try_from(count).unwrap_or(c_int::MAX));
        cursor += count;
    }

    // Track every request before the provider can complete any of them.
    {
        let mut in_flight = target.cq.lock();
        for (wr, slot) in wrs.iter_mut().zip(pending.iter_mut()) {
            let Pending { held, tag } = slot.take().expect("every slot is filled");
            let wr_id = in_flight.insert(InFlight {
                tag,
                kind: D::KIND,
                qp_num: target.qp_num,
                qp_id: target.qp_id,
                held,
            });
            D::set_wr_id(wr, wr_id);
        }
    }

    let wr_base = wrs.as_mut_ptr();
    for i in 1..n {
        // SAFETY: `i - 1` and `i` are in bounds of `wrs`.
        unsafe { D::set_next(&mut *wr_base.add(i - 1), wr_base.add(i)) };
    }
    let mut bad = ptr::null_mut();
    // SAFETY: the QP is live and posting is serialised by the caller; the
    // chain and its SGEs live in `wrs`/`sges` for the call; every buffer is
    // owned by the CQ's in-flight table until its completion is polled.
    let ret = unsafe { D::post(target.qp, wr_base, &raw mut bad) };
    let Err(error) = check(D::VERB, ret) else {
        return Ok(());
    };
    let first_unposted = if n == 1 {
        // A failed post of a single request did not post it.
        Some(0)
    } else {
        chain_index(wr_base, n, bad)
    };
    let Some(first_unposted) = first_unposted else {
        // Unknown how many were posted: keep every request tracked.
        return Err((error, None));
    };

    let mut in_flight = target.cq.lock();
    for (wr, slot) in wrs.iter().zip(pending.iter_mut()).skip(first_unposted) {
        let Some(InFlight { held, tag, .. }) = in_flight.remove(D::wr_id(wr)) else {
            unreachable!("an unposted request cannot have completed");
        };
        *slot = Some(Pending { held, tag });
    }
    Err((error, Some(first_unposted)))
}

/// The index of the request `bad` points at in the chain of `n` requests at
/// `base`, or `None` if it points anywhere else (null, outside the chain, or
/// misaligned). Compares addresses only, so any pointer is allowed.
fn chain_index<W>(base: *const W, n: usize, bad: *const W) -> Option<usize> {
    let size = mem::size_of::<W>();
    assert!(size > 0, "work requests are not zero-sized");
    let offset = (bad as usize).wrapping_sub(base as usize);
    (offset.is_multiple_of(size) && offset / size < n).then_some(offset / size)
}

/// Posts one tracked request. On failure, `pending` holds it again.
pub fn submit_one<D: Direction>(target: &Target<'_>, pending: &mut Option<Pending>) -> Result<()> {
    let mut wrs = [D::Wr::default()];
    let mut sges = [ibv_sge::default(); MAX_SGE];
    submit::<D>(target, slice::from_mut(pending), &mut wrs, &mut sges).map_err(|(error, _)| error)
}

/// Reusable storage for posting many requests in one provider call.
struct Batch<D: Direction> {
    pending: Vec<Option<Pending>>,
    wrs: Vec<D::Wr>,
    sges: Vec<ibv_sge>,
}

impl<D: Direction> Batch<D> {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
            wrs: Vec::new(),
            sges: Vec::new(),
        }
    }

    fn with_capacity(requests: usize) -> Self {
        Self {
            pending: Vec::with_capacity(requests),
            wrs: Vec::with_capacity(requests),
            sges: Vec::with_capacity(requests),
        }
    }

    fn push(&mut self, held: Held, tag: u64) {
        self.pending.push(Some(Pending { held, tag }));
    }

    fn len(&self) -> usize {
        self.pending.len()
    }

    fn submit(&mut self, target: &Target<'_>) -> Result<(), BatchPostError> {
        let parts = self
            .pending
            .iter()
            .flatten()
            .map(|request| request.held.len())
            .sum();
        self.wrs.clear();
        self.wrs.resize(self.pending.len(), D::Wr::default());
        self.sges.clear();
        self.sges.resize(parts, ibv_sge::default());
        let result = submit::<D>(target, &mut self.pending, &mut self.wrs, &mut self.sges);
        match result {
            Ok(()) => {
                self.pending.clear();
                Ok(())
            }
            Err((error, posted)) => {
                match posted {
                    Some(posted) => drop(self.pending.drain(..posted)),
                    None => self.pending.clear(),
                }
                Err(BatchPostError { error, posted })
            }
        }
    }

    fn drain(&mut self) -> impl Iterator<Item = (Held, u64)> + '_ {
        self.pending
            .drain(..)
            .flatten()
            .map(|Pending { held, tag }| (held, tag))
    }
}

/// Send requests to post together with
/// [`QueuePair::post_send_batch`](crate::QueuePair::post_send_batch), in one
/// provider call. Reusable: its storage is kept between posts.
pub struct SendBatch {
    batch: Batch<SendSide>,
}

/// Receive requests to post together with
/// [`QueuePair::post_recv_batch`](crate::QueuePair::post_recv_batch), in one
/// provider call. Reusable: its storage is kept between posts.
pub struct RecvBatch {
    batch: Batch<RecvSide>,
}

// SAFETY: between posts, the scratch work requests' raw pointers are dead
// values; the requests' buffers are `Send + Sync`.
unsafe impl Send for SendBatch {}
// SAFETY: see `Send`; `&SendBatch` only reads lengths.
unsafe impl Sync for SendBatch {}
// SAFETY: as for `SendBatch`.
unsafe impl Send for RecvBatch {}
// SAFETY: as for `SendBatch`.
unsafe impl Sync for RecvBatch {}

macro_rules! batch_common {
    ($batch:ident, $parts:ident, $into_parts:path) => {
        impl $batch {
            /// An empty batch.
            pub fn new() -> Self {
                Self {
                    batch: Batch::new(),
                }
            }

            /// An empty batch with room for `requests` requests.
            pub fn with_capacity(requests: usize) -> Self {
                Self {
                    batch: Batch::with_capacity(requests),
                }
            }

            /// Appends a request.
            pub fn push(&mut self, parts: impl Into<$parts>, tag: u64) {
                self.batch.push(Held::from(parts.into()), tag);
            }

            /// Number of requests not yet posted.
            pub fn len(&self) -> usize {
                self.batch.len()
            }

            /// Whether every request has been posted.
            pub fn is_empty(&self) -> bool {
                self.batch.len() == 0
            }

            /// Removes the requests not yet posted, in order.
            pub fn drain(&mut self) -> impl Iterator<Item = ($parts, u64)> + '_ {
                self.batch
                    .drain()
                    .map(|(held, tag)| ($into_parts(held), tag))
            }

            fn submit(&mut self, target: &Target<'_>) -> Result<(), BatchPostError> {
                self.batch.submit(target)
            }
        }

        impl Default for $batch {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Debug for $batch {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($batch))
                    .field("len", &self.len())
                    .finish_non_exhaustive()
            }
        }
    };
}

batch_common!(SendBatch, SendParts, parts::into_send_parts);
batch_common!(RecvBatch, RecvParts, parts::into_recv_parts);

/// Posts a batch (the posting entry points live on `QueuePair`).
pub fn submit_send_batch(target: &Target<'_>, batch: &mut SendBatch) -> Result<(), BatchPostError> {
    batch.submit(target)
}

/// Posts a batch (the posting entry points live on `QueuePair`).
pub fn submit_recv_batch(target: &Target<'_>, batch: &mut RecvBatch) -> Result<(), BatchPostError> {
    batch.submit(target)
}

/// A failed tracked post, returning what was posted.
#[derive(Debug)]
pub struct PostError<T> {
    error: Error,
    value: T,
}

/// Builds a [`PostError`].
pub fn post_error<T>(error: Error, value: T) -> PostError<T> {
    PostError { error, value }
}

impl<T> PostError<T> {
    /// The underlying error.
    pub fn error(&self) -> &Error {
        &self.error
    }

    /// Returns what was not posted.
    pub fn into_inner(self) -> T {
        self.value
    }

    /// Splits into the error and what was not posted.
    pub fn into_parts(self) -> (Error, T) {
        (self.error, self.value)
    }
}

impl<T> fmt::Display for PostError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.error, f)
    }
}

impl<T: fmt::Debug> StdError for PostError<T> {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.error.source()
    }
}

impl<T> From<PostError<T>> for Error {
    fn from(error: PostError<T>) -> Self {
        error.error
    }
}

/// A batch post that stopped early. If [`posted`](Self::posted) is
/// `Some(n)`, the first `n` requests were posted and are tracked, and the
/// rest remain in the batch, in order. If it is `None`, the provider did not
/// say which request it rejected: every request stays tracked (its buffers
/// return only if it completes, or when the CQ is destroyed) and the batch
/// is empty.
#[derive(Debug)]
pub struct BatchPostError {
    error: Error,
    posted: Option<usize>,
}

impl BatchPostError {
    /// The underlying error.
    pub fn error(&self) -> &Error {
        &self.error
    }

    /// How many requests, from the front of the batch, were posted, if
    /// known.
    pub fn posted(&self) -> Option<usize> {
        self.posted
    }
}

impl fmt::Display for BatchPostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.posted {
            Some(posted) => write!(f, "{} (after posting {posted} requests)", self.error),
            None => write!(f, "{} (unknown how many requests were posted)", self.error),
        }
    }
}

impl StdError for BatchPostError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&self.error)
    }
}

impl From<BatchPostError> for Error {
    fn from(error: BatchPostError) -> Self {
        error.error
    }
}

/// A failed unmanaged post: the error and the first rejected work request
/// in the caller's list. Requests before it were posted.
pub struct RawPostError<W> {
    error: Error,
    bad_wr: *mut W,
}

/// Builds a [`RawPostError`].
pub fn raw_post_error<W>(error: Error, bad_wr: *mut W) -> RawPostError<W> {
    RawPostError { error, bad_wr }
}

impl<W> RawPostError<W> {
    /// The underlying error.
    pub fn error(&self) -> &Error {
        &self.error
    }

    /// The first work request that was not posted.
    pub fn bad_wr(&self) -> *mut W {
        self.bad_wr
    }
}

impl<W> fmt::Display for RawPostError<W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.error, f)
    }
}

impl<W> fmt::Debug for RawPostError<W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RawPostError")
            .field("error", &self.error)
            .field("bad_wr", &self.bad_wr)
            .finish()
    }
}

impl<W> StdError for RawPostError<W> {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.error.source()
    }
}

impl<W> From<RawPostError<W>> for Error {
    fn from(error: RawPostError<W>) -> Self {
        error.error
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chain_index_identifies_only_requests_in_the_chain() {
        let chain = [ibv_send_wr::default(); 4];
        let base = chain.as_ptr();
        for i in 0..chain.len() {
            assert_eq!(
                chain_index(base, chain.len(), base.wrapping_add(i)),
                Some(i)
            );
        }
        assert_eq!(chain_index(base, chain.len(), ptr::null()), None);
        assert_eq!(
            chain_index(base, chain.len(), base.wrapping_add(4)),
            None,
            "one past the end"
        );
        assert_eq!(
            chain_index(base, chain.len(), base.wrapping_sub(1)),
            None,
            "before the chain"
        );
        let misaligned = base.wrapping_byte_add(1);
        assert_eq!(chain_index(base, chain.len(), misaligned), None);
        assert_eq!(
            chain_index(base, 2, base.wrapping_add(3)),
            None,
            "beyond the posted length"
        );
        assert_eq!(chain_index(base, 0, base), None, "empty chain");
    }
}
