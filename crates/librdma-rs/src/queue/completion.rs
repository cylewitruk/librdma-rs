use core::fmt;

use librdma_sys::{
    IBV_WC_GENERAL_ERR, IBV_WC_LOC_ACCESS_ERR, IBV_WC_LOC_LEN_ERR, IBV_WC_LOC_PROT_ERR,
    IBV_WC_LOC_QP_OP_ERR, IBV_WC_REM_ACCESS_ERR, IBV_WC_REM_INV_REQ_ERR, IBV_WC_REM_OP_ERR,
    IBV_WC_RETRY_EXC_ERR, IBV_WC_SUCCESS, IBV_WC_WR_FLUSH_ERR, ibv_wc, ibv_wc_opcode,
    ibv_wc_status,
};

use super::WorkKind;
use super::parts::ReturnedBuffers;

/// A polled tracked work completion, owning the buffers of its request.
///
/// Per verbs, only the status, queue pair number and vendor error are
/// defined for a failed completion; the accessors below that read other
/// fields say so.
pub struct Completion {
    wc: ibv_wc,
    tag: u64,
    kind: WorkKind,
    buffers: ReturnedBuffers,
}

/// Builds a [`Completion`].
pub fn new(wc: ibv_wc, tag: u64, kind: WorkKind, buffers: ReturnedBuffers) -> Completion {
    Completion {
        wc,
        tag,
        kind,
        buffers,
    }
}

impl Completion {
    /// The tag passed when posting.
    pub fn tag(&self) -> u64 {
        self.tag
    }

    /// Completion status; check [`WcStatus::is_success`] before trusting
    /// received data.
    pub fn status(&self) -> WcStatus {
        WcStatus(self.wc.status)
    }

    /// Whether the request was a send or a receive (recorded when posting,
    /// so valid on failure too).
    pub fn kind(&self) -> WorkKind {
        self.kind
    }

    /// Whether this completes a receive.
    pub fn is_recv(&self) -> bool {
        self.kind == WorkKind::Recv
    }

    /// Raw opcode (`IBV_WC_*`). Only defined on success.
    pub fn opcode(&self) -> ibv_wc_opcode {
        self.wc.opcode
    }

    /// Bytes received, across all buffers. Only defined for successful
    /// receives.
    pub fn byte_len(&self) -> usize {
        self.wc.byte_len as usize
    }

    /// Number of the local queue pair the request was posted to.
    pub fn qp_num(&self) -> u32 {
        self.wc.qp_num
    }

    /// Vendor-specific error syndrome. Only meaningful on failure.
    pub fn vendor_err(&self) -> u32 {
        self.wc.vendor_err
    }

    /// The work completion, with fields verbs leaves undefined for this
    /// status and transport zeroed: on failure all but `wr_id`, `status`,
    /// `qp_num` and `vendor_err`; on success the UD/GSI-only fields, and
    /// `imm` unless `wc_flags` marks it valid.
    pub fn raw(&self) -> &ibv_wc {
        &self.wc
    }

    /// The request's owned buffers, in posting order (none for a shared
    /// send).
    pub fn buffers(&self) -> &ReturnedBuffers {
        &self.buffers
    }

    /// The received bytes, as one slice per buffer in order: the first
    /// [`byte_len`](Self::byte_len) bytes of a successful receive, else
    /// nothing.
    pub fn received(&self) -> impl Iterator<Item = &[u8]> {
        let mut remaining = if self.is_recv() && self.status().is_success() {
            self.byte_len()
        } else {
            0
        };
        self.buffers.iter().map_while(move |buf| {
            if remaining == 0 {
                return None;
            }
            let len = remaining.min(buf.len());
            remaining -= len;
            Some(&buf[..len])
        })
    }

    /// Returns the request's owned buffers, ready for reuse.
    pub fn into_buffers(self) -> ReturnedBuffers {
        self.buffers
    }
}

impl fmt::Debug for Completion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut f = f.debug_struct("Completion");
        f.field("tag", &self.tag)
            .field("kind", &self.kind)
            .field("status", &self.status())
            .field("qp_num", &self.wc.qp_num)
            .field("buffers", &self.buffers.len());
        if self.status().is_success() {
            f.field("opcode", &self.wc.opcode)
                .field("byte_len", &self.wc.byte_len);
        } else {
            f.field("vendor_err", &self.wc.vendor_err);
        }
        f.finish_non_exhaustive()
    }
}

/// Status of a work completion (`ibv_wc_status`).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct WcStatus(pub ibv_wc_status);

impl WcStatus {
    /// Whether the work request completed successfully.
    pub fn is_success(self) -> bool {
        self.0 == IBV_WC_SUCCESS
    }

    /// Whether the request was flushed because its queue pair entered the
    /// error state.
    pub fn is_flush(self) -> bool {
        self.0 == IBV_WC_WR_FLUSH_ERR
    }

    fn name(self) -> Option<&'static str> {
        Some(match self.0 {
            IBV_WC_SUCCESS => "success",
            IBV_WC_LOC_LEN_ERR => "local length error",
            IBV_WC_LOC_QP_OP_ERR => "local QP operation error",
            IBV_WC_LOC_PROT_ERR => "local protection error",
            IBV_WC_WR_FLUSH_ERR => "work request flushed",
            IBV_WC_LOC_ACCESS_ERR => "local access error",
            IBV_WC_REM_INV_REQ_ERR => "remote invalid request error",
            IBV_WC_REM_ACCESS_ERR => "remote access error",
            IBV_WC_REM_OP_ERR => "remote operation error",
            IBV_WC_RETRY_EXC_ERR => "transport retry counter exceeded",
            IBV_WC_GENERAL_ERR => "general error",
            _ => return None,
        })
    }
}

impl fmt::Debug for WcStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.name() {
            Some(name) => write!(f, "WcStatus({} {name:?})", self.0),
            None => write!(f, "WcStatus({})", self.0),
        }
    }
}

impl fmt::Display for WcStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.name() {
            Some(name) => f.write_str(name),
            None => write!(f, "status {}", self.0),
        }
    }
}
