use core::ffi::c_int;
use core::fmt;
use core::marker::PhantomData;
use core::mem::ManuallyDrop;
use core::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use librdma_sys::{
    IBV_MTU_256, IBV_MTU_512, IBV_MTU_1024, IBV_MTU_2048, IBV_MTU_4096, IBV_QP_ACCESS_FLAGS,
    IBV_QP_AV, IBV_QP_CAP, IBV_QP_DEST_QPN, IBV_QP_PATH_MTU, IBV_QP_PKEY_INDEX, IBV_QP_PORT,
    IBV_QP_RQ_PSN, IBV_QP_SQ_PSN, IBV_QP_STATE, IBV_QPS_ERR, IBV_QPS_INIT, IBV_QPS_RESET,
    IBV_QPS_RTR, IBV_QPS_RTS, IBV_QPS_SQD, IBV_QPS_SQE, IBV_QPT_UC, ibv_ah_attr, ibv_global_route,
    ibv_mtu, ibv_qp, ibv_qp_attr, ibv_qp_attr_mask, ibv_qp_cap, ibv_qp_init_attr, ibv_qp_state,
    ibv_recv_wr, ibv_send_wr,
};

use super::parts::{self, Held, RecvParts, SendParts};
use super::post::{
    self, BatchPostError, Direction, Pending, PostError, RawPostError, RecvBatch, RecvSide,
    SendBatch, SendSide, Target,
};
use super::{CompletionQueue, CqInner, Mode, Tracked, Unmanaged, WorkKind};
use crate::context::Gid;
use crate::error::{Error, Result, check, check_ptr};
use crate::mr::{AccessFlags, FrozenBuf, RegisteredBuf};
use crate::pd::ProtectionDomain;
use crate::release_parents;

/// Queue pair creation parameters. Inline data is not used.
///
/// On Thunderbolt (TN3205), queues are sized in 4 KiB frames rather than
/// requests: an 8 KiB send occupies two queue slots, like two 4 KiB sends,
/// and a queue of `n` slots carries messages of at most `n * 4096` bytes.
/// Apple documents at most 4095 outstanding work requests per queue.
/// [`QueuePair::capabilities`] reports what the provider granted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QpConfig {
    /// Send queue size (4 KiB frames on Thunderbolt).
    pub max_send_wr: u32,
    /// Receive queue size (4 KiB frames on Thunderbolt).
    pub max_recv_wr: u32,
    /// Scatter/gather entries per send (at most [`MAX_SGE`](crate::MAX_SGE) for tracked
    /// posting). Apple's provider accepts only one.
    pub max_send_sge: u32,
    /// Scatter/gather entries per receive (at most [`MAX_SGE`](crate::MAX_SGE) for tracked
    /// posting). Apple's provider accepts only one.
    pub max_recv_sge: u32,
}

impl Default for QpConfig {
    /// 32 send and 32 receive slots (128 KiB each on Thunderbolt), one
    /// scatter/gather entry each.
    fn default() -> Self {
        Self {
            max_send_wr: 32,
            max_recv_wr: 32,
            max_send_sge: 1,
            max_recv_sge: 1,
        }
    }
}

/// Attributes for the RESET → INIT transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitAttr {
    /// Physical port number (1-based).
    pub port_num: u8,
    /// Partition key index.
    pub pkey_index: u16,
    /// Remote operations the QP accepts. Memory is only reachable remotely
    /// if its region also grants access; Thunderbolt supports neither
    /// (TN3205: send/receive only).
    pub access: AccessFlags,
}

impl Default for InitAttr {
    /// Port 1 (Apple's Thunderbolt controllers have a single port),
    /// partition key index 0, and local write only, since Thunderbolt
    /// supports no remote operations (TN3205).
    fn default() -> Self {
        Self {
            port_num: 1,
            pkey_index: 0,
            access: AccessFlags::LOCAL_WRITE,
        }
    }
}

/// Path MTU.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mtu {
    /// 256 bytes.
    Bytes256,
    /// 512 bytes.
    Bytes512,
    /// 1024 bytes.
    Bytes1024,
    /// 2048 bytes.
    Bytes2048,
    /// 4096 bytes.
    Bytes4096,
}

impl Mtu {
    /// The raw `IBV_MTU_*` value.
    pub const fn to_raw(self) -> ibv_mtu {
        match self {
            Self::Bytes256 => IBV_MTU_256,
            Self::Bytes512 => IBV_MTU_512,
            Self::Bytes1024 => IBV_MTU_1024,
            Self::Bytes2048 => IBV_MTU_2048,
            Self::Bytes4096 => IBV_MTU_4096,
        }
    }

    /// Parses a raw `IBV_MTU_*` value.
    pub const fn from_raw(raw: ibv_mtu) -> Option<Self> {
        Some(match raw {
            IBV_MTU_256 => Self::Bytes256,
            IBV_MTU_512 => Self::Bytes512,
            IBV_MTU_1024 => Self::Bytes1024,
            IBV_MTU_2048 => Self::Bytes2048,
            IBV_MTU_4096 => Self::Bytes4096,
            _ => return None,
        })
    }
}

/// Global routing header fields of the remote address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlobalRoute {
    /// Remote GID.
    pub dgid: Gid,
    /// Index of the local GID to send from.
    pub sgid_index: u8,
    /// Hop limit.
    pub hop_limit: u8,
    /// Flow label.
    pub flow_label: u32,
    /// Traffic class.
    pub traffic_class: u8,
}

/// Attributes for the INIT → RTR transition: the remote queue pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RtrAttr {
    /// Path MTU.
    pub path_mtu: Mtu,
    /// Remote queue pair number.
    pub dest_qp_num: u32,
    /// Expected first packet sequence number from the remote (24 bits).
    pub rq_psn: u32,
    /// Remote LID.
    pub dlid: u16,
    /// Local port number (1-based).
    pub port_num: u8,
    /// Service level.
    pub service_level: u8,
    /// Global route, required when addressing by GID.
    pub global: Option<GlobalRoute>,
}

impl RtrAttr {
    /// Attributes for remote QP `dest_qp_num` starting at `rq_psn`, with a
    /// 1024-byte MTU on port 1 and no global route.
    pub const fn new(dest_qp_num: u32, rq_psn: u32) -> Self {
        Self {
            path_mtu: Mtu::Bytes1024,
            dest_qp_num,
            rq_psn,
            dlid: 0,
            port_num: 1,
            service_level: 0,
            global: None,
        }
    }

    fn ah_attr(&self) -> ibv_ah_attr {
        let mut ah = ibv_ah_attr {
            dlid: self.dlid,
            sl: self.service_level,
            port_num: self.port_num,
            ..Default::default()
        };
        if let Some(route) = self.global {
            ah.is_global = 1;
            ah.grh = ibv_global_route {
                dgid: route.dgid.into(),
                flow_label: route.flow_label,
                sgid_index: route.sgid_index,
                hop_limit: route.hop_limit,
                traffic_class: route.traffic_class,
            };
        }
        ah
    }
}

/// Queue pair state (`ibv_qp_state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QpState {
    /// Reset.
    Reset,
    /// Initialised.
    Init,
    /// Ready to receive.
    Rtr,
    /// Ready to send.
    Rts,
    /// Send queue drained.
    Sqd,
    /// Send queue error.
    Sqe,
    /// Error; outstanding requests complete as flushed.
    Error,
    /// A value this crate does not know.
    Other(ibv_qp_state),
}

impl QpState {
    fn from_raw(raw: ibv_qp_state) -> Self {
        match raw {
            IBV_QPS_RESET => Self::Reset,
            IBV_QPS_INIT => Self::Init,
            IBV_QPS_RTR => Self::Rtr,
            IBV_QPS_RTS => Self::Rts,
            IBV_QPS_SQD => Self::Sqd,
            IBV_QPS_SQE => Self::Sqe,
            IBV_QPS_ERR => Self::Error,
            other => Self::Other(other),
        }
    }
}

/// An unreliable-connected (UC) queue pair (`ibv_qp`).
///
/// **Tracked** (the default): posting moves buffers into the completion
/// queue the request completes on, and polling that queue hands them back.
/// Dropping the QP releases the buffers of requests still outstanding once
/// it is destroyed; if destroying fails, they are leaked with the QP.
///
/// **Unmanaged** ([`UnmanagedQueuePair`]): posting takes native work
/// requests with the caller's own `wr_id`s and is `unsafe`; the caller keeps
/// posted memory alive and untouched until its completion is polled or the
/// QP is destroyed ([`try_destroy`](QueuePair::try_destroy)).
///
/// Posting takes `&mut self`, so the send and receive queues are never
/// posted to concurrently. Apple documents at most 10 UC queue pairs
/// (TN3205); see the crate docs for the lower limit observed per process.
pub struct QueuePair<M: Mode = Tracked> {
    ptr: NonNull<ibv_qp>,
    qp_num: u32,
    /// Unique per instance in this process, unlike `qp_num`, which the
    /// provider may reuse once this QP is destroyed.
    id: u64,
    /// Scatter/gather entries accepted per send and receive: as granted at
    /// creation, and as granted (or, failing a query, requested) by `modify`
    /// with `IBV_QP_CAP`.
    max_sge: (u32, u32),
    /// Whether `max_sge` is the provider's grant rather than a lower bound.
    max_sge_exact: bool,
    /// Released only after a successful `ibv_destroy_qp`.
    parents: ManuallyDrop<Parents>,
    _mode: PhantomData<M>,
}

/// Source of [`QueuePair`] instance ids.
static NEXT_QP_ID: AtomicU64 = AtomicU64::new(0);

/// A queue pair for [unmanaged](Unmanaged) posting.
pub type UnmanagedQueuePair = QueuePair<Unmanaged>;

struct Parents {
    pd: ProtectionDomain,
    send_cq: Arc<CqInner>,
    recv_cq: Arc<CqInner>,
}

// SAFETY: posting requires `&mut self`; other verbs on a QP are thread-safe
// control-path calls (see `Context`).
unsafe impl<M: Mode> Send for QueuePair<M> {}
// SAFETY: `&self` methods only call thread-safe control-path verbs.
unsafe impl<M: Mode> Sync for QueuePair<M> {}

impl<M: Mode> Drop for QueuePair<M> {
    fn drop(&mut self) {
        let ret = self.destroy();
        if ret == 0 {
            self.release_requests();
        }
        // SAFETY: called once, from `drop`. On failure the CQs, and so any
        // buffers still in flight, are leaked.
        unsafe { release_parents(ret == 0, &mut self.parents) };
    }
}

impl<M: Mode> QueuePair<M> {
    /// Creates a UC queue pair in `pd` (`ibv_create_qp`). The CQs must
    /// belong to the PD's context; they may be the same CQ.
    pub fn new(
        pd: &ProtectionDomain,
        send_cq: &CompletionQueue<M>,
        recv_cq: &CompletionQueue<M>,
        config: &QpConfig,
    ) -> Result<Self> {
        let ctx = pd.context().as_ptr();
        if send_cq.context().as_ptr() != ctx || recv_cq.context().as_ptr() != ctx {
            return Err(Error::InvalidArgument(
                "completion queues must belong to the protection domain's context",
            ));
        }
        let mut init = ibv_qp_init_attr {
            send_cq: send_cq.as_ptr(),
            recv_cq: recv_cq.as_ptr(),
            cap: ibv_qp_cap {
                max_send_wr: config.max_send_wr,
                max_recv_wr: config.max_recv_wr,
                max_send_sge: config.max_send_sge,
                max_recv_sge: config.max_recv_sge,
                max_inline_data: 0,
            },
            qp_type: IBV_QPT_UC,
            ..Default::default()
        };
        // SAFETY: `pd` and both CQs are live; `init` is a valid attribute set.
        let ptr = unsafe { (pd.context().lib().ibv_create_qp)(pd.as_ptr(), &raw mut init) };
        let ptr = check_ptr("ibv_create_qp", ptr)?;
        Ok(Self {
            ptr,
            // SAFETY: the QP is live; `qp_num` is immutable.
            qp_num: unsafe { (*ptr.as_ptr()).qp_num },
            id: NEXT_QP_ID.fetch_add(1, Ordering::Relaxed),
            // `ibv_create_qp` writes back what it granted.
            max_sge: (init.cap.max_send_sge, init.cap.max_recv_sge),
            max_sge_exact: true,
            parents: ManuallyDrop::new(Parents {
                pd: pd.clone(),
                send_cq: Arc::clone(&send_cq.inner),
                recv_cq: Arc::clone(&recv_cq.inner),
            }),
            _mode: PhantomData,
        })
    }

    /// Queue pair number, exchanged with the peer.
    pub fn qp_num(&self) -> u32 {
        self.qp_num
    }

    /// The protection domain.
    pub fn pd(&self) -> &ProtectionDomain {
        &self.parents.pd
    }

    /// The raw QP pointer, valid while `self` is alive. For a tracked QP,
    /// work requests must not be posted through it: their completions would
    /// not be tracked.
    pub fn as_ptr(&self) -> *mut ibv_qp {
        self.ptr.as_ptr()
    }

    /// Queries the current state (`ibv_query_qp`).
    pub fn state(&self) -> Result<QpState> {
        Ok(QpState::from_raw(self.query(IBV_QP_STATE)?.qp_state))
    }

    /// Queries the current queue sizes (`ibv_query_qp` with `IBV_QP_CAP`),
    /// which may exceed those requested in [`QpConfig`].
    pub fn capabilities(&self) -> Result<ibv_qp_cap> {
        Ok(self.query(IBV_QP_CAP)?.cap)
    }

    /// Queries the attributes selected by `mask` (`ibv_query_qp`).
    fn query(&self, mask: ibv_qp_attr_mask) -> Result<ibv_qp_attr> {
        let mask = attr_mask(mask)?;
        let mut attr = ibv_qp_attr::default();
        let mut init = ibv_qp_init_attr::default();
        let lib = self.pd().context().lib();
        // SAFETY: the QP is live and both out-pointers are writable.
        let ret = unsafe { (lib.ibv_query_qp)(self.as_ptr(), &raw mut attr, mask, &raw mut init) };
        check("ibv_query_qp", ret)?;
        Ok(attr)
    }

    /// Modifies the attributes selected by `mask` (`ibv_modify_qp`).
    pub fn modify(&mut self, attr: &ibv_qp_attr, mask: ibv_qp_attr_mask) -> Result<()> {
        let mask = attr_mask(mask)?;
        let mut attr = *attr;
        let lib = self.pd().context().lib();
        // SAFETY: the QP is live; `attr` contains no pointers.
        let ret = unsafe { (lib.ibv_modify_qp)(self.as_ptr(), &raw mut attr, mask) };
        check("ibv_modify_qp", ret)?;
        if mask.cast_unsigned() & IBV_QP_CAP != 0 {
            // Use what the provider granted; if it cannot be queried, what was
            // requested is a lower bound that is still safe to enforce.
            let granted = self.query(IBV_QP_CAP);
            self.max_sge_exact = granted.is_ok();
            let cap = granted.map_or(attr.cap, |granted| granted.cap);
            self.max_sge = (cap.max_send_sge, cap.max_recv_sge);
        }
        Ok(())
    }

    /// Transitions RESET → INIT.
    pub fn init(&mut self, init: &InitAttr) -> Result<()> {
        let attr = ibv_qp_attr {
            qp_state: IBV_QPS_INIT,
            port_num: init.port_num,
            pkey_index: init.pkey_index,
            qp_access_flags: init.access.bits(),
            ..Default::default()
        };
        self.modify(
            &attr,
            IBV_QP_STATE | IBV_QP_PKEY_INDEX | IBV_QP_PORT | IBV_QP_ACCESS_FLAGS,
        )
    }

    /// Transitions INIT → RTR, connecting to the remote queue pair.
    pub fn ready_to_receive(&mut self, rtr: &RtrAttr) -> Result<()> {
        let attr = ibv_qp_attr {
            qp_state: IBV_QPS_RTR,
            path_mtu: rtr.path_mtu.to_raw(),
            rq_psn: rtr.rq_psn,
            dest_qp_num: rtr.dest_qp_num,
            ah_attr: rtr.ah_attr(),
            ..Default::default()
        };
        self.modify(
            &attr,
            IBV_QP_STATE | IBV_QP_AV | IBV_QP_PATH_MTU | IBV_QP_DEST_QPN | IBV_QP_RQ_PSN,
        )
    }

    /// Transitions RTR → RTS with first send packet sequence number `sq_psn`.
    pub fn ready_to_send(&mut self, sq_psn: u32) -> Result<()> {
        let attr = ibv_qp_attr {
            qp_state: IBV_QPS_RTS,
            sq_psn,
            ..Default::default()
        };
        self.modify(&attr, IBV_QP_STATE | IBV_QP_SQ_PSN)
    }

    /// After a successful destroy, releases the buffers of this QP's tracked
    /// requests: the NIC no longer accesses them.
    fn release_requests(&self) {
        let Parents {
            send_cq, recv_cq, ..
        } = &*self.parents;
        let mut released = send_cq.release_qp(self.id);
        if !Arc::ptr_eq(send_cq, recv_cq) {
            released.extend(recv_cq.release_qp(self.id));
        }
        // Dropped here, outside the CQ locks.
        drop(released);
    }

    /// Destroys the native QP; returns the verb's result.
    fn destroy(&mut self) -> c_int {
        let lib = self.parents.pd.context().lib();
        // SAFETY: the QP is live; callers destroy it once.
        unsafe { (lib.ibv_destroy_qp)(self.ptr.as_ptr()) }
    }
}

impl QueuePair<Tracked> {
    /// The completion queue for sends.
    pub fn send_cq(&self) -> CompletionQueue {
        CompletionQueue::from_inner(Arc::clone(&self.parents.send_cq))
    }

    /// The completion queue for receives.
    pub fn recv_cq(&self) -> CompletionQueue {
        CompletionQueue::from_inner(Arc::clone(&self.parents.recv_cq))
    }

    fn target<'a>(&'a self, cq: &'a Arc<CqInner>, max_sge: u32) -> Target<'a> {
        Target {
            qp: self.ptr.as_ptr(),
            qp_num: self.qp_num,
            qp_id: self.id,
            pd: &self.parents.pd,
            cq,
            max_sge,
        }
    }

    fn send_target(&self) -> Target<'_> {
        self.target(&self.parents.send_cq, self.max_sge.0)
    }

    fn recv_target(&self) -> Target<'_> {
        self.target(&self.parents.recv_cq, self.max_sge.1)
    }

    /// If the SGE limits are only a lower bound (a capability query failed
    /// after a resize), tries again to learn the provider's grant.
    fn refresh_sge_limits(&mut self) {
        if self.max_sge_exact {
            return;
        }
        if let Ok(attr) = self.query(IBV_QP_CAP) {
            self.max_sge = (attr.cap.max_send_sge, attr.cap.max_recv_sge);
            self.max_sge_exact = true;
        }
    }

    /// Posts one request on the `D` side; on failure returns the error with
    /// its buffers, converted back by `restore`.
    fn post_one<D: Direction, T>(
        &mut self,
        held: Held,
        tag: u64,
        restore: impl FnOnce(Held) -> T,
    ) -> Result<(), PostError<T>> {
        self.refresh_sge_limits();
        let target = match D::KIND {
            WorkKind::Send => self.send_target(),
            WorkKind::Recv => self.recv_target(),
        };
        let mut pending = Some(Pending::new(held, tag));
        post::submit_one::<D>(&target, &mut pending).map_err(|error| {
            let held = pending.map_or_else(Held::new, |pending| pending.held);
            post::post_error(error, restore(held))
        })
    }

    /// Posts a signaled `IBV_WR_SEND` of all of `buf`. The buffer is returned
    /// by the [`Completion`](super::Completion) polled from
    /// [`send_cq`](Self::send_cq), carrying `tag`.
    ///
    /// The buffer must be registered with this QP's protection domain. On
    /// Thunderbolt (TN3205) the peer must post a receive of the same number
    /// of 4 KiB frames: a 16 KiB send fails into a 4 KiB or a 32 KiB
    /// receive. Sends wait for the peer's receives (credit-based flow
    /// control), and a successful completion means the data left this host,
    /// not that the peer received it intact. Messages are limited to
    /// 16,773,120 bytes.
    pub fn post_send(
        &mut self,
        buf: RegisteredBuf,
        tag: u64,
    ) -> Result<(), PostError<RegisteredBuf>> {
        self.post_one::<SendSide, _>(SendParts::from(buf).into(), tag, restore_single)
    }

    /// Posts a send of a [frozen](FrozenBuf) buffer, which may be posted any
    /// number of times concurrently, on any queue pairs. Each accepted post
    /// holds a clone until its completion (which returns no buffers) is
    /// polled. Otherwise as [`post_send`](Self::post_send).
    pub fn post_send_shared(&mut self, buf: &FrozenBuf, tag: u64) -> Result<()> {
        self.post_one::<SendSide, _>(SendParts::from(buf.clone()).into(), tag, drop)
            .map_err(Error::from)
    }

    /// Posts one send gathering `parts` in order into a single message. The
    /// completion returns the owned parts in order and releases shared
    /// parts. Every part must be registered with the QP's protection domain.
    /// Only nonempty parts count toward [`max_send_sge`](QpConfig::max_send_sge).
    /// Otherwise as [`post_send`](Self::post_send).
    #[allow(
        clippy::result_large_err,
        reason = "returns the parts, held inline to avoid allocating"
    )]
    pub fn post_send_gather(
        &mut self,
        parts: SendParts,
        tag: u64,
    ) -> Result<(), PostError<SendParts>> {
        self.post_one::<SendSide, _>(parts.into(), tag, parts::into_send_parts)
    }

    /// Posts sends for every request in `batch`, in order, with one provider
    /// call. On success the batch is empty; on failure the requests not
    /// posted remain in it, in order. Otherwise as
    /// [`post_send_gather`](Self::post_send_gather).
    pub fn post_send_batch(&mut self, batch: &mut SendBatch) -> Result<(), BatchPostError> {
        self.refresh_sge_limits();
        post::submit_send_batch(&self.send_target(), batch)
    }

    /// Posts a receive into all of `buf`. The buffer is returned by the
    /// [`Completion`](super::Completion) polled from
    /// [`recv_cq`](Self::recv_cq), carrying `tag`.
    ///
    /// The buffer must be registered with this QP's protection domain and,
    /// unless empty, with [`AccessFlags::LOCAL_WRITE`]. On Thunderbolt
    /// (TN3205) it must span the same number of 4 KiB frames as the matching
    /// send; see [`post_send`](Self::post_send).
    pub fn post_recv(
        &mut self,
        buf: RegisteredBuf,
        tag: u64,
    ) -> Result<(), PostError<RegisteredBuf>> {
        self.post_one::<RecvSide, _>(RecvParts::from(buf).into(), tag, restore_single)
    }

    /// Posts one receive scattering a single message over `parts`, in order.
    /// The completion returns them in order. Every part must be registered
    /// with the QP's protection domain. Only nonempty parts need local write
    /// access and count toward [`max_recv_sge`](QpConfig::max_recv_sge).
    /// Otherwise as [`post_recv`](Self::post_recv).
    #[allow(
        clippy::result_large_err,
        reason = "returns the parts, held inline to avoid allocating"
    )]
    pub fn post_recv_scatter(
        &mut self,
        parts: RecvParts,
        tag: u64,
    ) -> Result<(), PostError<RecvParts>> {
        self.post_one::<RecvSide, _>(parts.into(), tag, parts::into_recv_parts)
    }

    /// Posts receives for every request in `batch`, in order, with one
    /// provider call. On success the batch is empty; on failure the requests
    /// not posted remain in it, in order. Otherwise as
    /// [`post_recv_scatter`](Self::post_recv_scatter).
    pub fn post_recv_batch(&mut self, batch: &mut RecvBatch) -> Result<(), BatchPostError> {
        self.refresh_sge_limits();
        post::submit_recv_batch(&self.recv_target(), batch)
    }
}

impl QueuePair<Unmanaged> {
    /// Posts a null-terminated list of send work requests
    /// (`ibv_post_send`), with the caller's `wr_id`s, opcodes and flags.
    ///
    /// On failure, returns the error and the first request not posted;
    /// requests before it were posted.
    ///
    /// # Safety
    ///
    /// The contract of [`librdma_sys::ibv_post_send`]: the list and its SGE
    /// arrays must be valid for the call, and every posted request's memory
    /// must stay allocated and registered with this QP's protection domain,
    /// and must not be written (nor `&mut`-borrowed), until its completion
    /// has been polled or the QP has been destroyed. A poll error, timeout
    /// or failed [`try_destroy`](Self::try_destroy) does not end that
    /// obligation.
    pub unsafe fn post_send(
        &mut self,
        first: &mut ibv_send_wr,
    ) -> Result<(), RawPostError<ibv_send_wr>> {
        // SAFETY: forwarded caller contract; posting is serialised by
        // `&mut self`.
        unsafe { post_raw::<SendSide>(self.ptr.as_ptr(), first) }
    }

    /// Posts a null-terminated list of receive work requests
    /// (`ibv_post_recv`), with the caller's `wr_id`s.
    ///
    /// On failure, returns the error and the first request not posted;
    /// requests before it were posted.
    ///
    /// # Safety
    ///
    /// The contract of [`librdma_sys::ibv_post_recv`]: as for
    /// [`post_send`](Self::post_send), except the memory must be registered
    /// with local write access and must not be read or written, nor
    /// borrowed at all, until the receive's completion has been polled or
    /// the QP has been destroyed.
    pub unsafe fn post_recv(
        &mut self,
        first: &mut ibv_recv_wr,
    ) -> Result<(), RawPostError<ibv_recv_wr>> {
        // SAFETY: forwarded caller contract; posting is serialised by
        // `&mut self`.
        unsafe { post_raw::<RecvSide>(self.ptr.as_ptr(), first) }
    }

    /// Destroys the queue pair. Success means the NIC no longer accesses
    /// any memory of requests posted to it, so the caller may reuse it.
    ///
    /// On failure, returns the error and the still-live queue pair; its
    /// posted memory must stay untouched.
    pub fn try_destroy(self) -> Result<(), (Error, Self)> {
        let mut this = ManuallyDrop::new(self);
        let ret = this.destroy();
        match check("ibv_destroy_qp", ret) {
            Ok(()) => {
                this.release_requests();
                // SAFETY: the QP is destroyed and `this` is never dropped, so
                // the parents are released exactly once.
                unsafe { ManuallyDrop::drop(&mut this.parents) };
                Ok(())
            }
            Err(error) => Err((error, ManuallyDrop::into_inner(this))),
        }
    }
}

/// Restores a single owned buffer after a failed post.
fn restore_single(held: Held) -> RegisteredBuf {
    parts::into_single(held).expect("posted from one owned buffer")
}

/// Posts a caller-built list of work requests.
///
/// # Safety
///
/// As for [`Direction::post`]; `qp` must be live.
unsafe fn post_raw<D: Direction>(
    qp: *mut ibv_qp,
    first: &mut D::Wr,
) -> Result<(), RawPostError<D::Wr>> {
    let mut bad = ptr::null_mut();
    // SAFETY: forwarded caller contract.
    let ret = unsafe { D::post(qp, first, &raw mut bad) };
    check(D::VERB, ret).map_err(|error| post::raw_post_error(error, bad))
}

/// Converts an attribute mask to the `int` the verbs take.
fn attr_mask(mask: ibv_qp_attr_mask) -> Result<c_int> {
    c_int::try_from(mask).map_err(|_| Error::InvalidArgument("attribute mask out of range"))
}

impl<M: Mode> fmt::Debug for QueuePair<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QueuePair")
            .field("mode", &core::any::type_name::<M>())
            .field("qp_num", &self.qp_num)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mtu_roundtrips() {
        for mtu in [
            Mtu::Bytes256,
            Mtu::Bytes512,
            Mtu::Bytes1024,
            Mtu::Bytes2048,
            Mtu::Bytes4096,
        ] {
            assert_eq!(Mtu::from_raw(mtu.to_raw()), Some(mtu));
        }
        assert_eq!(Mtu::from_raw(0), None);
    }

    #[test]
    fn rtr_global_route_sets_ah() {
        let gid = Gid::from_bytes([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 10, 0, 0, 1]);
        let mut rtr = RtrAttr::new(7, 9);
        rtr.global = Some(GlobalRoute {
            dgid: gid,
            sgid_index: 1,
            hop_limit: 1,
            flow_label: 0,
            traffic_class: 0,
        });
        let ah = rtr.ah_attr();
        assert_eq!(ah.is_global, 1);
        assert_eq!(ah.port_num, 1);
        assert_eq!(Gid::from(ah.grh.dgid), gid);
        assert_eq!(RtrAttr::new(7, 9).ah_attr().is_global, 0);
    }

    #[test]
    fn qp_state_from_raw() {
        assert_eq!(QpState::from_raw(IBV_QPS_RTS), QpState::Rts);
        assert_eq!(QpState::from_raw(IBV_QPS_ERR), QpState::Error);
        assert_eq!(QpState::from_raw(42), QpState::Other(42));
    }
}
