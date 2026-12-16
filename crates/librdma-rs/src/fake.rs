//! A fake verbs provider for unit tests.
//!
//! Native objects are heap-allocated sys structs, posted work requests are
//! recorded, completions are injected by the test, and any verb can be made
//! to fail once. State is per thread, so tests are independent.

use core::ffi::{c_char, c_int, c_uint, c_void};
use core::{mem, ptr, slice};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};

use librdma_sys::{
    _compat_ibv_port_attr, IBV_QP_CAP, IBV_QP_STATE, IBV_QPS_RESET, IBV_WC_RECV, IBV_WC_SEND,
    LibRdma, ibv_comp_channel, ibv_context, ibv_cq, ibv_device, ibv_gid, ibv_mr, ibv_pd, ibv_qp,
    ibv_qp_attr, ibv_qp_cap, ibv_qp_init_attr, ibv_recv_wr, ibv_send_wr, ibv_sge, ibv_wc,
    ibv_wc_status, ibv_wr_opcode,
};

use crate::context::Context;
use crate::queue::{CompletionQueue, Mode, WorkKind};

/// A work request accepted by the fake provider.
#[derive(Clone, Debug)]
pub struct Posted {
    pub wr_id: u64,
    pub kind: WorkKind,
    pub qp_num: u32,
    /// The CQ the request completes on.
    pub cq: *mut ibv_cq,
    pub sges: Vec<ibv_sge>,
    /// Send opcode and flags (zero for receives).
    pub opcode: ibv_wr_opcode,
    pub send_flags: c_uint,
}

impl Posted {
    /// Total length of all SGEs.
    pub fn len(&self) -> u32 {
        self.sges.iter().map(|sge| sge.length).sum()
    }
}

/// An injected failure of `verb` at `index`. A failed post leaves
/// `bad_wr` null if `hide`.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Failure {
    verb: &'static str,
    index: usize,
    hide: bool,
}

#[derive(Default)]
struct Nic {
    posted: Vec<Posted>,
    completions: HashMap<usize, VecDeque<ibv_wc>>,
    /// Successful destroy/dealloc/dereg/close calls, in order.
    events: Vec<(&'static str, usize)>,
    /// Verbs whose next call fails, at the given work request of a posted
    /// chain (0 for other verbs).
    failures: Vec<Failure>,
    /// `qp_num` for the next created QP, simulating number reuse.
    next_qp_num: Option<u32>,
    /// Current capabilities, by QP.
    caps: HashMap<usize, ibv_qp_cap>,
    next_id: u32,
}

thread_local! {
    static NIC: RefCell<Nic> = RefCell::default();
}

fn with<R>(f: impl FnOnce(&mut Nic) -> R) -> R {
    NIC.with(|nic| f(&mut nic.borrow_mut()))
}

/// Makes the next call to `verb` fail.
pub fn fail_next(verb: &'static str) {
    fail_next_at(verb, 0);
}

/// For posts, makes the next post through `verb` reject the work request
/// at `index` of its chain, after accepting those before it. For other
/// verbs, lets `index` calls succeed and fails the next.
pub fn fail_next_at(verb: &'static str, index: usize) {
    with(|nic| {
        nic.failures.push(Failure {
            verb,
            index,
            hide: false,
        });
    });
}

/// As [`fail_next_at`] for posts, leaving `bad_wr` null (an unidentified
/// rejection).
pub fn fail_next_hidden_at(verb: &'static str, index: usize) {
    with(|nic| {
        nic.failures.push(Failure {
            verb,
            index,
            hide: true,
        });
    });
}

/// Gives the next created QP number `qp_num`, as a provider reusing the
/// number of a destroyed QP would.
pub fn reuse_qp_num(qp_num: u32) {
    with(|nic| nic.next_qp_num = Some(qp_num));
}

/// Forgets all recorded state (between property-test cases).
pub fn reset() {
    with(|nic| *nic = Nic::default());
}

/// Work requests accepted so far.
pub fn posted() -> Vec<Posted> {
    with(|nic| nic.posted.clone())
}

/// Completes and forgets the recorded posts, keeping capacity for the next round.
pub fn complete_posted(status: ibv_wc_status) {
    let mut posts = with(|nic| mem::take(&mut nic.posted));
    for post in posts.drain(..) {
        complete(&post, status);
    }
    with(|nic| nic.posted = posts);
}

/// Successful teardown calls so far, in order.
pub fn events() -> Vec<&'static str> {
    with(|nic| nic.events.iter().map(|&(verb, _)| verb).collect())
}

/// Successful teardown calls so far, in order, with the address of the
/// object each released.
pub fn event_log() -> Vec<(&'static str, usize)> {
    with(|nic| nic.events.clone())
}

/// Queues a completion for `posted` on its CQ. Fields verbs leaves
/// undefined for the status (and for UC) hold garbage.
pub fn complete(posted: &Posted, status: ibv_wc_status) {
    let mut wc = ibv_wc {
        wr_id: posted.wr_id,
        status,
        qp_num: posted.qp_num,
        ..Default::default()
    };
    if status == librdma_sys::IBV_WC_SUCCESS {
        wc.opcode = match posted.kind {
            WorkKind::Send => IBV_WC_SEND,
            WorkKind::Recv => IBV_WC_RECV,
        };
        wc.byte_len = posted.len();
        // Undefined for UC: stale garbage the wrapper must not expose.
        wc.src_qp = 0xdead;
        wc.pkey_index = 0xbeef;
        wc.slid = 0xbeef;
        wc.imm = librdma_sys::ibv_wc_imm { imm_data: 0xdead };
    } else {
        // Undefined on failure: stale garbage the wrapper must not expose.
        wc.opcode = IBV_WC_RECV;
        wc.byte_len = 0xdead;
    }
    push(posted.cq, wc);
}

/// Delivers `payload` into a posted receive like the NIC would, writing it
/// through the recorded SGEs in order, and queues its successful completion.
///
/// # Panics
///
/// If the payload exceeds the receive's SGEs.
pub fn complete_with_payload(posted: &Posted, payload: &[u8]) {
    assert!(
        payload.len() <= posted.len() as usize,
        "payload exceeds the receive"
    );
    let mut rest = payload;
    for sge in &posted.sges {
        let n = rest.len().min(sge.length as usize);
        // SAFETY: the SGE describes registered memory owned by an in-flight
        // receive, which nothing else references until it completes.
        unsafe { ptr::copy_nonoverlapping(rest.as_ptr(), sge.addr as *mut u8, n) };
        rest = &rest[n..];
    }
    let wc = ibv_wc {
        wr_id: posted.wr_id,
        status: librdma_sys::IBV_WC_SUCCESS,
        opcode: IBV_WC_RECV,
        byte_len: u32::try_from(payload.len()).unwrap_or(u32::MAX),
        qp_num: posted.qp_num,
        ..Default::default()
    };
    push(posted.cq, wc);
}

/// Queues an arbitrary completion on `cq`.
pub fn push_completion<M: Mode>(cq: &CompletionQueue<M>, wc: ibv_wc) {
    push(cq.as_ptr(), wc);
}

fn push(cq: *mut ibv_cq, wc: ibv_wc) {
    with(|nic| {
        nic.completions
            .entry(cq as usize)
            .or_default()
            .push_back(wc);
    });
}

/// Whether this call to `verb` should fail: counts down the number of
/// calls to let through first.
fn take_failure(verb: &'static str) -> bool {
    with(|nic| {
        let Some(i) = nic.failures.iter().position(|failure| failure.verb == verb) else {
            return false;
        };
        if nic.failures[i].index == 0 {
            nic.failures.remove(i);
            true
        } else {
            nic.failures[i].index -= 1;
            false
        }
    })
}

/// Takes the failure injected for `verb` at `index`, if any; returns
/// whether it hides `bad_wr`.
fn take_failure_at(verb: &'static str, index: usize) -> Option<bool> {
    with(|nic| {
        let found = nic
            .failures
            .iter()
            .position(|failure| failure.verb == verb && failure.index == index)?;
        Some(nic.failures.remove(found).hide)
    })
}

fn next_id() -> u32 {
    with(|nic| {
        nic.next_id += 1;
        nic.next_id
    })
}

/// Opens a fake device.
pub fn context() -> Context {
    // SAFETY: all-zero is valid for `ibv_context` (null pointers, zero
    // integers, `None` ops, and a pthread mutex that is never used).
    let mut ctx: ibv_context = unsafe { mem::zeroed() };
    ctx.ops.post_send = Some(post_send);
    ctx.ops.post_recv = Some(post_recv);
    ctx.ops.poll_cq = Some(poll_cq);
    let ptr = Box::into_raw(Box::new(ctx));
    // SAFETY: `ptr` is a live context served by `FAKE_LIB`, owned by the
    // returned `Context` and freed by `close_device`.
    unsafe { Context::from_raw(&FAKE_LIB, ptr::NonNull::new_unchecked(ptr)) }
}

static FAKE_LIB: LibRdma = LibRdma {
    ibv_get_device_list,
    ibv_free_device_list,
    ibv_get_device_name,
    ibv_open_device,
    ibv_close_device,
    ibv_alloc_pd,
    ibv_dealloc_pd,
    ibv_reg_mr,
    ibv_dereg_mr,
    ibv_create_cq,
    ibv_destroy_cq,
    ibv_create_qp,
    ibv_destroy_qp,
    ibv_modify_qp,
    ibv_query_qp,
    ibv_query_port,
    ibv_query_gid,
    ibv_create_comp_channel: None,
    ibv_destroy_comp_channel: None,
    ibv_get_cq_event: None,
    ibv_ack_cq_events: None,
};

/// Frees `ptr` and records `verb`, unless a failure was injected (then the
/// object stays allocated, like a native object the library failed to free).
///
/// # Safety
///
/// `ptr` must come from `Box::into_raw` and not be used again on success.
unsafe fn destroy<T>(verb: &'static str, ptr: *mut T) -> c_int {
    if take_failure(verb) {
        return libc::EBUSY;
    }
    // SAFETY: forwarded caller contract.
    drop(unsafe { Box::from_raw(ptr) });
    with(|nic| nic.events.push((verb, ptr as usize)));
    0
}

unsafe extern "C" fn ibv_get_device_list(_: *mut c_int) -> *mut *mut ibv_device {
    ptr::null_mut()
}

unsafe extern "C" fn ibv_free_device_list(_: *mut *mut ibv_device) {}

unsafe extern "C" fn ibv_get_device_name(_: *mut ibv_device) -> *const c_char {
    c"fake".as_ptr()
}

unsafe extern "C" fn ibv_open_device(_: *mut ibv_device) -> *mut ibv_context {
    ptr::null_mut()
}

unsafe extern "C" fn ibv_close_device(ctx: *mut ibv_context) -> c_int {
    // SAFETY: contexts come from `context()`.
    unsafe { destroy("ibv_close_device", ctx) }
}

unsafe extern "C" fn ibv_alloc_pd(context: *mut ibv_context) -> *mut ibv_pd {
    Box::into_raw(Box::new(ibv_pd { context, handle: 0 }))
}

unsafe extern "C" fn ibv_dealloc_pd(pd: *mut ibv_pd) -> c_int {
    // SAFETY: PDs come from `ibv_alloc_pd`.
    unsafe { destroy("ibv_dealloc_pd", pd) }
}

unsafe extern "C" fn ibv_reg_mr(
    pd: *mut ibv_pd,
    addr: *mut c_void,
    length: usize,
    _: c_int,
) -> *mut ibv_mr {
    if take_failure("ibv_reg_mr") {
        return ptr::null_mut();
    }
    let key = next_id();
    Box::into_raw(Box::new(ibv_mr {
        // SAFETY: `pd` is live.
        context: unsafe { (*pd).context },
        pd,
        addr,
        length,
        handle: 0,
        lkey: key,
        rkey: key,
    }))
}

unsafe extern "C" fn ibv_dereg_mr(mr: *mut ibv_mr) -> c_int {
    // SAFETY: MRs come from `ibv_reg_mr`.
    unsafe { destroy("ibv_dereg_mr", mr) }
}

unsafe extern "C" fn ibv_create_cq(
    context: *mut ibv_context,
    cqe: c_int,
    _: *mut c_void,
    _: *mut ibv_comp_channel,
    _: c_int,
) -> *mut ibv_cq {
    // SAFETY: all-zero is valid for `ibv_cq` (see `context`).
    let mut cq: ibv_cq = unsafe { mem::zeroed() };
    cq.context = context;
    cq.cqe = cqe;
    Box::into_raw(Box::new(cq))
}

unsafe extern "C" fn ibv_destroy_cq(cq: *mut ibv_cq) -> c_int {
    with(|nic| nic.completions.remove(&(cq as usize)));
    // SAFETY: CQs come from `ibv_create_cq`.
    unsafe { destroy("ibv_destroy_cq", cq) }
}

unsafe extern "C" fn ibv_create_qp(pd: *mut ibv_pd, attr: *mut ibv_qp_init_attr) -> *mut ibv_qp {
    // SAFETY: the caller passes a live PD and a valid attribute set.
    let attr = unsafe { &mut *attr };
    // Grant more than requested, as real providers may.
    attr.cap.max_send_wr = attr.cap.max_send_wr.next_power_of_two();
    attr.cap.max_recv_wr = attr.cap.max_recv_wr.next_power_of_two();
    // SAFETY: all-zero is valid for `ibv_qp` (see `context`).
    let mut qp: ibv_qp = unsafe { mem::zeroed() };
    // SAFETY: `pd` is live.
    qp.context = unsafe { (*pd).context };
    qp.pd = pd;
    qp.send_cq = attr.send_cq;
    qp.recv_cq = attr.recv_cq;
    qp.qp_num = with(|nic| nic.next_qp_num.take()).unwrap_or_else(next_id);
    qp.qp_type = attr.qp_type;
    qp.state = IBV_QPS_RESET;
    let qp = Box::into_raw(Box::new(qp));
    with(|nic| nic.caps.insert(qp as usize, attr.cap));
    qp
}

unsafe extern "C" fn ibv_destroy_qp(qp: *mut ibv_qp) -> c_int {
    // SAFETY: QPs come from `ibv_create_qp`.
    unsafe { destroy("ibv_destroy_qp", qp) }
}

unsafe extern "C" fn ibv_modify_qp(qp: *mut ibv_qp, attr: *mut ibv_qp_attr, mask: c_int) -> c_int {
    if take_failure("ibv_modify_qp") {
        return libc::EINVAL;
    }
    // SAFETY: the caller passes a live QP and a valid attribute set.
    let attr = unsafe { &*attr };
    if mask.cast_unsigned() & IBV_QP_STATE != 0 {
        // SAFETY: as above.
        unsafe { (*qp).state = attr.qp_state };
    }
    if mask.cast_unsigned() & IBV_QP_CAP != 0 {
        // Grant more SGEs than requested, as real providers may.
        let mut cap = attr.cap;
        cap.max_send_sge = cap.max_send_sge.next_power_of_two().max(4);
        with(|nic| nic.caps.insert(qp as usize, cap));
    }
    0
}

unsafe extern "C" fn ibv_query_qp(
    qp: *mut ibv_qp,
    attr: *mut ibv_qp_attr,
    _: c_int,
    _: *mut ibv_qp_init_attr,
) -> c_int {
    if take_failure("ibv_query_qp") {
        return libc::EIO;
    }
    let cap = with(|nic| nic.caps.get(&(qp as usize)).copied());
    // SAFETY: the caller passes a live QP and a writable attribute set.
    unsafe {
        (*attr).qp_state = (*qp).state;
        (*attr).cap = cap.unwrap_or_default();
    }
    0
}

unsafe extern "C" fn ibv_query_port(
    _: *mut ibv_context,
    _: u8,
    _: *mut _compat_ibv_port_attr,
) -> c_int {
    libc::EOPNOTSUPP
}

unsafe extern "C" fn ibv_query_gid(_: *mut ibv_context, _: u8, _: c_int, _: *mut ibv_gid) -> c_int {
    libc::EOPNOTSUPP
}

/// The parts of a posted work request the fake records.
#[derive(Clone, Copy)]
struct Request {
    kind: WorkKind,
    wr_id: u64,
    sg_list: *mut ibv_sge,
    num_sge: c_int,
    opcode: ibv_wr_opcode,
    send_flags: c_uint,
}

/// Records one work request posted to `qp`.
///
/// # Safety
///
/// `qp` must be live and `request.sg_list` valid for `request.num_sge`
/// entries.
unsafe fn record(qp: *mut ibv_qp, request: Request) {
    let Request {
        kind,
        wr_id,
        sg_list,
        num_sge,
        opcode,
        send_flags,
    } = request;
    let count = usize::try_from(num_sge).unwrap_or(0);
    // SAFETY: forwarded caller contract.
    let (qp, sges) = unsafe {
        let sges = if count == 0 {
            &[][..]
        } else {
            slice::from_raw_parts(sg_list, count)
        };
        (&*qp, sges.to_vec())
    };
    let cq = match kind {
        WorkKind::Send => qp.send_cq,
        WorkKind::Recv => qp.recv_cq,
    };
    with(|nic| {
        nic.posted.push(Posted {
            wr_id,
            kind,
            qp_num: qp.qp_num,
            cq,
            sges,
            opcode,
            send_flags,
        });
    });
}

unsafe extern "C" fn post_send(
    qp: *mut ibv_qp,
    wr: *mut ibv_send_wr,
    bad_wr: *mut *mut ibv_send_wr,
) -> c_int {
    let mut next = wr;
    let mut index = 0;
    while !next.is_null() {
        if let Some(hide) = take_failure_at("ibv_post_send", index) {
            let bad = if hide { ptr::null_mut() } else { next };
            // SAFETY: `bad_wr` is writable.
            unsafe { bad_wr.write(bad) };
            return libc::EINVAL;
        }
        index += 1;
        // SAFETY: `wr` is a valid list on a live QP.
        unsafe {
            let wr = &*next;
            let request = Request {
                kind: WorkKind::Send,
                wr_id: wr.wr_id,
                sg_list: wr.sg_list,
                num_sge: wr.num_sge,
                opcode: wr.opcode,
                send_flags: wr.send_flags,
            };
            record(qp, request);
            next = wr.next;
        }
    }
    0
}

unsafe extern "C" fn post_recv(
    qp: *mut ibv_qp,
    wr: *mut ibv_recv_wr,
    bad_wr: *mut *mut ibv_recv_wr,
) -> c_int {
    let mut next = wr;
    let mut index = 0;
    while !next.is_null() {
        if let Some(hide) = take_failure_at("ibv_post_recv", index) {
            let bad = if hide { ptr::null_mut() } else { next };
            // SAFETY: `bad_wr` is writable.
            unsafe { bad_wr.write(bad) };
            return libc::EINVAL;
        }
        index += 1;
        // SAFETY: `wr` is a valid list on a live QP.
        unsafe {
            let wr = &*next;
            let request = Request {
                kind: WorkKind::Recv,
                wr_id: wr.wr_id,
                sg_list: wr.sg_list,
                num_sge: wr.num_sge,
                opcode: 0,
                send_flags: 0,
            };
            record(qp, request);
            next = wr.next;
        }
    }
    0
}

/// Writes only the fields verbs defines for `wc`'s status, opcode and flags,
/// like a provider that leaves the rest untouched: if the destination is
/// uninitialised, so are they, and Miri flags any read of them.
///
/// # Safety
///
/// `dst` must be valid for writes.
unsafe fn write_defined(dst: *mut ibv_wc, wc: &ibv_wc) {
    macro_rules! write {
        ($name:ident) => {
            // SAFETY: `dst` is valid for writes.
            unsafe { (&raw mut (*dst).$name).write(wc.$name) }
        };
    }
    write!(wr_id);
    write!(status);
    write!(qp_num);
    if wc.status != librdma_sys::IBV_WC_SUCCESS {
        write!(vendor_err);
        return;
    }
    write!(opcode);
    write!(wc_flags);
    if wc.opcode & IBV_WC_RECV != 0 {
        write!(byte_len);
    }
    if wc.wc_flags & (librdma_sys::IBV_WC_WITH_IMM | librdma_sys::IBV_WC_WITH_INV) != 0 {
        write!(imm);
    }
}

unsafe extern "C" fn poll_cq(cq: *mut ibv_cq, num_entries: c_int, wc: *mut ibv_wc) -> c_int {
    if take_failure("ibv_poll_cq") {
        return -1;
    }
    let max = usize::try_from(num_entries).unwrap_or(0);
    let polled: Vec<ibv_wc> = with(|nic| {
        let queue = nic.completions.entry(cq as usize).or_default();
        let n = queue.len().min(max);
        queue.drain(..n).collect()
    });
    for (i, completion) in polled.iter().enumerate() {
        // SAFETY: `wc` has room for `num_entries >= polled.len()` entries.
        unsafe { write_defined(wc.add(i), completion) };
    }
    c_int::try_from(polled.len()).unwrap_or(c_int::MAX)
}
