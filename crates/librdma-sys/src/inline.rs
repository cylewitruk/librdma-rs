// Hand-written Rust translation of `static inline` functions from rdma-core's
// libibverbs/verbs.h, used under the OpenIB.org BSD license option of that
// file. See the header of `types.rs` and the NOTICE file for the full notice.

//! Reimplementations of `verbs.h` `static inline` functions.
//!
//! These are not exported by `librdma.dylib`; in C they dispatch through
//! function pointers in [`ibv_context::ops`], and so do these.

use core::ffi::c_int;
use core::mem;
use core::ptr;

use crate::types::{
    VERBS_ABI_IS_EXTENDED, ibv_context, ibv_cq, ibv_qp, ibv_recv_wr, ibv_send_wr, ibv_wc,
    verbs_context,
};

/// Posts a linked list of send work requests to `qp`'s send queue.
///
/// Returns `0` on success. On failure returns an errno value and sets
/// `*bad_wr` to the first request that was not posted; requests before it
/// were posted. Returns `EOPNOTSUPP` (with `*bad_wr = wr`) if the provider
/// leaves the `post_send` operation unset.
///
/// # Safety
///
/// - `qp` must be a live queue pair, `bad_wr` valid for writes, and `wr` a
///   valid, null-terminated list whose scatter/gather arrays are readable.
///   The list and arrays only need to live for the duration of the call.
/// - For every posted request, until its completion has been polled or the
///   QP has been reset or destroyed, the memory its scatter/gather entries
///   reference must stay allocated and registered and must not be written:
///   no CPU writes and no live `&mut` references to it. Shared reads are
///   fine. (An unsignaled request is complete once a later signaled request
///   on the same send queue has completed.)
#[inline]
pub unsafe fn ibv_post_send(
    qp: *mut ibv_qp,
    wr: *mut ibv_send_wr,
    bad_wr: *mut *mut ibv_send_wr,
) -> c_int {
    // SAFETY: the caller guarantees `qp` is live, so `qp->context` is a live
    // context whose ops table is initialised by the provider.
    let op = unsafe { (*(*qp).context).ops.post_send };
    if let Some(post_send) = op {
        // SAFETY: forwarded caller contract.
        unsafe { post_send(qp, wr, bad_wr) }
    } else {
        // SAFETY: the caller guarantees `bad_wr` is writable.
        unsafe { bad_wr.write(wr) };
        libc::EOPNOTSUPP
    }
}

/// Posts a linked list of receive work requests to `qp`'s receive queue.
///
/// Returns `0` on success. On failure returns an errno value and sets
/// `*bad_wr` to the first request that was not posted; requests before it
/// were posted. Returns `EOPNOTSUPP` (with `*bad_wr = wr`) if the provider
/// leaves the `post_recv` operation unset.
///
/// # Safety
///
/// - `qp` must be a live queue pair, `bad_wr` valid for writes, and `wr` a
///   valid, null-terminated list whose scatter/gather arrays are readable.
///   The list and arrays only need to live for the duration of the call.
/// - For every posted request, until its completion has been polled or the
///   QP has been reset or destroyed, the memory its scatter/gather entries
///   reference must stay allocated and registered with local write access,
///   and the NIC must have exclusive access to it: no CPU reads or writes,
///   and no live Rust references (`&` or `&mut`) to it, even unused ones.
#[inline]
pub unsafe fn ibv_post_recv(
    qp: *mut ibv_qp,
    wr: *mut ibv_recv_wr,
    bad_wr: *mut *mut ibv_recv_wr,
) -> c_int {
    // SAFETY: see `ibv_post_send`.
    let op = unsafe { (*(*qp).context).ops.post_recv };
    if let Some(post_recv) = op {
        // SAFETY: forwarded caller contract.
        unsafe { post_recv(qp, wr, bad_wr) }
    } else {
        // SAFETY: the caller guarantees `bad_wr` is writable.
        unsafe { bad_wr.write(wr) };
        libc::EOPNOTSUPP
    }
}

/// Polls up to `num_entries` completions from `cq` into `wc`.
///
/// Returns the number of completions written, or a negative value on error
/// (`-EOPNOTSUPP` if the provider leaves the `poll_cq` operation unset).
/// The negative value is not guaranteed to be an errno.
///
/// Only `wr_id`, `status`, `qp_num` and `vendor_err` are defined for a
/// completion whose status is not `IBV_WC_SUCCESS`.
///
/// # Safety
///
/// `cq` must be a live completion queue and `wc` must be valid for writes of
/// `num_entries` elements.
#[inline]
pub unsafe fn ibv_poll_cq(cq: *mut ibv_cq, num_entries: c_int, wc: *mut ibv_wc) -> c_int {
    // SAFETY: the caller guarantees `cq` is live, so its context is too.
    let op = unsafe { (*(*cq).context).ops.poll_cq };
    match op {
        // SAFETY: forwarded caller contract.
        Some(poll_cq) => unsafe { poll_cq(cq, num_entries, wc) },
        None => -libc::EOPNOTSUPP,
    }
}

/// Requests a completion event on `cq`'s completion channel for the next
/// (solicited, if `solicited_only != 0`) completion.
///
/// Returns `0` on success or an errno value (`EOPNOTSUPP` if the provider
/// leaves the `req_notify_cq` operation unset).
///
/// # Safety
///
/// `cq` must be a live completion queue.
#[inline]
pub unsafe fn ibv_req_notify_cq(cq: *mut ibv_cq, solicited_only: c_int) -> c_int {
    // SAFETY: the caller guarantees `cq` is live, so its context is too.
    let op = unsafe { (*(*cq).context).ops.req_notify_cq };
    match op {
        // SAFETY: forwarded caller contract.
        Some(req_notify_cq) => unsafe { req_notify_cq(cq, solicited_only) },
        None => libc::EOPNOTSUPP,
    }
}

/// Returns a pointer to the [`verbs_context`] field at byte offset
/// `field_offset` of the extended context embedding `ctx`, or null if `ctx`
/// is not extended or the provider's (possibly shorter) `verbs_context` does
/// not include that field.
///
/// This replaces `verbs_get_ctx`/`verbs_get_ctx_op`: a provider allocates
/// only the `sz` bytes ending at `ctx`'s end, so a pointer to the start of a
/// full-size `verbs_context` may lie outside the allocation, and Rust (unlike
/// C in practice) does not allow forming it. Only the returned field pointer
/// is in bounds. The caller still checks the field itself for null.
///
/// # Safety
///
/// `ctx` must be a live context, and `field_offset` the offset of a field of
/// [`verbs_context`] of type `T` that precedes `context`.
#[inline]
pub unsafe fn verbs_get_ctx_field<T>(ctx: *mut ibv_context, field_offset: usize) -> *mut T {
    // SAFETY: the caller guarantees `ctx` is live and readable.
    if unsafe { (*ctx).abi_compat } != VERBS_ABI_IS_EXTENDED {
        return ptr::null_mut();
    }
    // SAFETY: an extended context is the trailing `context` field of a
    // provider-allocated `verbs_context`, immediately preceded by `sz`.
    let sz = unsafe { ctx.cast::<usize>().sub(1).read() };
    // The provider's struct spans the last `sz` bytes of a full one.
    if sz < mem::size_of::<verbs_context>() - field_offset {
        return ptr::null_mut();
    }
    let distance = mem::offset_of!(verbs_context, context) - field_offset;
    // SAFETY: the check above places the field inside the provider's
    // allocation, `distance` bytes before `ctx`.
    unsafe { ctx.byte_sub(distance).cast::<T>() }
}

#[cfg(test)]
mod tests {
    use core::mem::MaybeUninit;

    use super::*;
    use crate::types::{ibv_compat_op, verbs_query_port_fn};

    type QueryPortSlot = Option<verbs_query_port_fn>;

    const QUERY_PORT: usize = mem::offset_of!(verbs_context, query_port);
    const MODIFY_CQ: usize = mem::offset_of!(verbs_context, modify_cq);

    /// A provider allocation holding only the tail of a `verbs_context`,
    /// from `modify_cq` onwards.
    #[repr(C)]
    struct ShortVerbsContext {
        tail: [MaybeUninit<u8>;
            mem::size_of::<verbs_context>() - MODIFY_CQ - mem::size_of::<ibv_context>()],
        context: ibv_context,
    }

    fn zeroed_context() -> ibv_context {
        // SAFETY: all-zero is valid for `ibv_context` (pointers, integers,
        // `Option` function pointers, and a pthread mutex we never use).
        unsafe { mem::zeroed() }
    }

    #[test]
    fn non_extended_context_has_no_fields() {
        let mut ctx = zeroed_context();
        // SAFETY: `ctx` is live.
        let field = unsafe { verbs_get_ctx_field::<QueryPortSlot>(&raw mut ctx, QUERY_PORT) };
        assert!(field.is_null());
    }

    #[test]
    fn full_extended_context_resolves_field() {
        // SAFETY: as for `zeroed_context`.
        let mut vctx: Box<verbs_context> = Box::new(unsafe { mem::zeroed() });
        vctx.sz = mem::size_of::<verbs_context>();
        vctx.context.abi_compat = VERBS_ABI_IS_EXTENDED;
        let expected = &raw mut vctx.query_port;
        // SAFETY: `vctx.context` is a live extended context.
        let field =
            unsafe { verbs_get_ctx_field::<QueryPortSlot>(&raw mut vctx.context, QUERY_PORT) };
        assert_eq!(field, expected);
    }

    #[test]
    fn short_extended_context_rejects_missing_field() {
        let mut short = Box::new(ShortVerbsContext {
            tail: [MaybeUninit::zeroed(); _],
            context: zeroed_context(),
        });
        short.context.abi_compat = VERBS_ABI_IS_EXTENDED;
        let sz = mem::size_of::<verbs_context>() - MODIFY_CQ;
        // `sz` is the last word of `tail`, immediately before `context`.
        // SAFETY: in bounds of `short` and suitably aligned.
        unsafe { (&raw mut short.context).cast::<usize>().sub(1).write(sz) };
        let ctx = &raw mut short.context;
        // SAFETY: `ctx` is a live extended context.
        unsafe {
            assert!(verbs_get_ctx_field::<QueryPortSlot>(ctx, QUERY_PORT).is_null());
            assert_eq!(
                verbs_get_ctx_field::<ibv_compat_op>(ctx, MODIFY_CQ).cast::<u8>(),
                short.tail.as_mut_ptr().cast::<u8>()
            );
        }
    }

    const FULL: usize = mem::size_of::<verbs_context>();
    const CONTEXT: usize = mem::offset_of!(verbs_context, context);
    const WORD: usize = mem::size_of::<u64>();

    /// For every provider allocation holding only the last `sz` bytes of a
    /// `verbs_context`, and every field, the lookup returns exactly the
    /// in-bounds field, or null when the field lies outside the allocation.
    #[test]
    fn field_lookup_matches_provider_size_exhaustively() {
        for skipped in 0..CONTEXT / WORD {
            let sz = FULL - skipped * WORD;
            let mut words = vec![0_u64; sz / WORD];
            let ctx_word = (CONTEXT - skipped * WORD) / WORD;
            // `sz` immediately precedes the context.
            words[ctx_word - 1] = sz as u64;
            let base = words.as_mut_ptr();
            // SAFETY: `ctx_word` is in bounds and the tail is large enough for
            // an `ibv_context` (the allocation ends where it does).
            let ctx = unsafe { base.add(ctx_word).cast::<ibv_context>() };
            // SAFETY: `ctx` points into `words`, which is zeroed.
            unsafe { (&raw mut (*ctx).abi_compat).write(VERBS_ABI_IS_EXTENDED) };

            for field in 0..CONTEXT / WORD {
                let offset = field * WORD;
                // SAFETY: `ctx` is a live extended context; every field
                // before `context` is a word, read here as `u64`.
                let found = unsafe { verbs_get_ctx_field::<u64>(ctx, offset) };
                if sz >= FULL - offset {
                    // SAFETY: the expected field is inside `words`.
                    let expected = unsafe { base.add(field - skipped) };
                    assert_eq!(found, expected, "sz {sz}, field offset {offset}");
                } else {
                    assert!(found.is_null(), "sz {sz}, field offset {offset}");
                }
            }
        }
    }
}
