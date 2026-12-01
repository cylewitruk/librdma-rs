use core::ffi::{CStr, c_int};
use core::fmt;
use core::ptr::NonNull;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use librdma_sys::{LibRdma, ibv_context, ibv_gid, ibv_port_attr};

use crate::device::Device;
use crate::error::{Error, Result, check, check_ptr};
use crate::pd::ProtectionDomain;
use crate::queue::{CompletionQueue, UnmanagedCompletionQueue};

/// An open device (`ibv_context`). Cloning shares it; the device is closed
/// when the last clone and every resource created from it are dropped.
#[derive(Clone)]
pub struct Context {
    inner: Arc<ContextInner>,
}

struct ContextInner {
    lib: &'static LibRdma,
    ptr: NonNull<ibv_context>,
}

// SAFETY: verbs contexts are not tied to the opening thread, and control-path
// verbs on a context are thread-safe (libibverbs contract; assumed for
// Apple's implementation). Data-path calls are serialised per object by the
// wrappers that issue them.
unsafe impl Send for ContextInner {}
// SAFETY: see `Send`.
unsafe impl Sync for ContextInner {}

impl Drop for ContextInner {
    fn drop(&mut self) {
        // SAFETY: every child resource holds a `Context` clone, so none is
        // left. A failure cannot be acted on, so it is ignored.
        unsafe { (self.lib.ibv_close_device)(self.ptr.as_ptr()) };
    }
}

impl Context {
    /// Opens `device` (`ibv_open_device`).
    pub fn open(device: &Device<'_>) -> Result<Self> {
        let lib = LibRdma::get()?;
        // SAFETY: the device is valid while its list is borrowed.
        let ptr = unsafe { (lib.ibv_open_device)(device.as_ptr()) };
        let ptr = check_ptr("ibv_open_device", ptr)?;
        Ok(Self {
            inner: Arc::new(ContextInner { lib, ptr }),
        })
    }

    /// Wraps a context served by a fake provider (unit tests only).
    ///
    /// # Safety
    ///
    /// `ptr` must be a live context whose verbs are served by `lib`;
    /// ownership moves to the returned value.
    #[cfg(test)]
    pub unsafe fn from_raw(lib: &'static LibRdma, ptr: NonNull<ibv_context>) -> Self {
        Self {
            inner: Arc::new(ContextInner { lib, ptr }),
        }
    }

    /// The function table this context was opened through.
    pub fn lib(&self) -> &'static LibRdma {
        self.inner.lib
    }

    /// The raw context pointer, valid while `self` is alive.
    pub fn as_ptr(&self) -> *mut ibv_context {
        self.inner.ptr.as_ptr()
    }

    /// Name of the opened device.
    pub fn device_name(&self) -> &CStr {
        // SAFETY: the context is live, so `device` is too (opened devices
        // outlive the device list); the name is NUL-terminated.
        unsafe {
            let device = (*self.as_ptr()).device;
            CStr::from_ptr((self.lib().ibv_get_device_name)(device))
        }
    }

    /// Queries attributes of port `port_num` (1-based).
    pub fn query_port(&self, port_num: u8) -> Result<ibv_port_attr> {
        let mut attr = ibv_port_attr::default();
        // SAFETY: the context is live and `attr` is writable.
        let ret = unsafe {
            self.lib()
                .query_port(self.as_ptr(), port_num, &raw mut attr)
        };
        check("ibv_query_port", ret)?;
        Ok(attr)
    }

    /// Queries entry `index` of port `port_num`'s GID table.
    pub fn query_gid(&self, port_num: u8, index: u32) -> Result<Gid> {
        let index = c_int::try_from(index).map_err(|_| Error::InvalidArgument("GID index"))?;
        let mut gid = ibv_gid::default();
        // SAFETY: the context is live and `gid` is writable.
        let ret =
            unsafe { (self.lib().ibv_query_gid)(self.as_ptr(), port_num, index, &raw mut gid) };
        check("ibv_query_gid", ret)?;
        Ok(gid.into())
    }

    /// Returns the populated (queryable, non-zero) entries of port
    /// `port_num`'s GID table as `(index, gid)`.
    ///
    /// Thunderbolt ports publish an IPv4-mapped GID only once the interface
    /// has an IPv4 address; see [`Gid::to_ipv4_mapped`].
    pub fn query_gids(&self, port_num: u8) -> Result<Vec<(u32, Gid)>> {
        let len = self.query_port(port_num)?.gid_tbl_len;
        let len = u32::try_from(len).unwrap_or(0);
        Ok((0..len)
            .filter_map(|index| Some((index, self.query_gid(port_num, index).ok()?)))
            .filter(|(_, gid)| !gid.is_zero())
            .collect())
    }

    /// Allocates a protection domain.
    pub fn alloc_pd(&self) -> Result<ProtectionDomain> {
        ProtectionDomain::new(self)
    }

    /// Creates a tracked completion queue with room for at least
    /// `min_entries` completions; see [`CompletionQueue::new`].
    pub fn create_cq(&self, min_entries: u32) -> Result<CompletionQueue> {
        CompletionQueue::new(self, min_entries)
    }

    /// Creates a completion queue for unmanaged queue pairs; see
    /// [`CompletionQueue::new`].
    pub fn create_unmanaged_cq(&self, min_entries: u32) -> Result<UnmanagedCompletionQueue> {
        CompletionQueue::new(self, min_entries)
    }
}

impl fmt::Debug for Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Context")
            .field("device", &self.device_name())
            .finish_non_exhaustive()
    }
}

/// A 128-bit global identifier, as stored in the GID table.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Gid([u8; 16]);

impl Gid {
    /// Wraps raw GID bytes (network order).
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// The raw bytes (network order).
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// Whether all bytes are zero (an unpopulated table entry).
    pub fn is_zero(&self) -> bool {
        self.0 == [0; 16]
    }

    /// The GID as an IPv6 address.
    pub const fn to_ipv6(&self) -> Ipv6Addr {
        Ipv6Addr::from_octets(self.0)
    }

    /// The IPv4 address if this is an IPv4-mapped GID (`::ffff:a.b.c.d`).
    pub const fn to_ipv4_mapped(&self) -> Option<Ipv4Addr> {
        self.to_ipv6().to_ipv4_mapped()
    }
}

impl From<ibv_gid> for Gid {
    fn from(gid: ibv_gid) -> Self {
        // SAFETY: both union variants span all 16 bytes without padding.
        Self(unsafe { gid.raw })
    }
}

impl From<Gid> for ibv_gid {
    fn from(gid: Gid) -> Self {
        ibv_gid { raw: gid.0 }
    }
}

impl fmt::Debug for Gid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Gid({})", self.to_ipv6())
    }
}

impl fmt::Display for Gid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.to_ipv6(), f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv4_mapped_gid() {
        let gid = Gid::from_bytes([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 169, 254, 0, 1]);
        assert_eq!(gid.to_ipv4_mapped(), Some(Ipv4Addr::new(169, 254, 0, 1)));
        assert_eq!(gid.to_string(), "::ffff:169.254.0.1");
        assert!(!gid.is_zero());
    }

    #[test]
    fn link_local_gid_is_not_ipv4_mapped() {
        let mut bytes = [0; 16];
        bytes[..2].copy_from_slice(&[0xfe, 0x80]);
        bytes[15] = 1;
        assert_eq!(Gid::from_bytes(bytes).to_ipv4_mapped(), None);
        assert!(Gid::default().is_zero());
    }

    #[test]
    fn roundtrips_through_ibv_gid() {
        let gid = Gid::from_bytes(core::array::from_fn(|i| u8::try_from(i).unwrap()));
        assert_eq!(Gid::from(ibv_gid::from(gid)), gid);
    }
}
