use core::ffi::{c_int, c_uint};
use core::mem::ManuallyDrop;
use core::ops::{Deref, DerefMut};
use core::ptr::NonNull;
use core::{fmt, slice};
use std::alloc::{self, Layout};
use std::sync::{Arc, OnceLock};

use librdma_sys::{
    IBV_ACCESS_LOCAL_WRITE, IBV_ACCESS_MW_BIND, IBV_ACCESS_REMOTE_ATOMIC, IBV_ACCESS_REMOTE_READ,
    IBV_ACCESS_REMOTE_WRITE, IBV_ACCESS_ZERO_BASED, ibv_mr,
};

use crate::error::{Error, Result, check_ptr};
use crate::pd::ProtectionDomain;
use crate::release_parents;

bitflags::bitflags! {
    /// Access rights of a memory region or queue pair (`ibv_access_flags`).
    /// Unknown bits are kept as given.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
    pub struct AccessFlags: c_uint {
        /// The local NIC may write (required for receives).
        const LOCAL_WRITE = IBV_ACCESS_LOCAL_WRITE;
        /// Remote peers may write (RDMA write).
        const REMOTE_WRITE = IBV_ACCESS_REMOTE_WRITE;
        /// Remote peers may read (RDMA read).
        const REMOTE_READ = IBV_ACCESS_REMOTE_READ;
        /// Remote peers may perform atomic operations.
        const REMOTE_ATOMIC = IBV_ACCESS_REMOTE_ATOMIC;
        /// Memory windows may be bound to the region.
        const MW_BIND = IBV_ACCESS_MW_BIND;
        /// Zero-based addressing (rejected by this crate's registration).
        const ZERO_BASED = IBV_ACCESS_ZERO_BASED;

        const _ = !0;
    }
}

impl AccessFlags {
    /// Whether any remote access is granted: remote read, write or atomic
    /// access, or binding memory windows (which can grant it).
    pub const fn grants_remote_access(self) -> bool {
        self.intersects(
            Self::REMOTE_WRITE
                .union(Self::REMOTE_READ)
                .union(Self::REMOTE_ATOMIC)
                .union(Self::MW_BIND),
        )
    }
}

/// One native memory region (`ibv_mr`): a registration of some memory with
/// one protection domain.
///
/// A handle for metadata (keys, address, length); it grants no access to
/// the bytes. Cloning shares it. The MR is deregistered when the last handle
/// (including those held by [`RegisteredBuf`]s and in-flight work requests)
/// is dropped; only after that succeeds is its share of the memory's owner
/// released. If deregistration fails, the owner (and so the memory) and the
/// protection domain are leaked.
#[derive(Clone)]
pub struct MemoryRegion {
    inner: Arc<MrInner>,
}

struct MrInner {
    mr: NonNull<ibv_mr>,
    base: NonNull<u8>,
    len: usize,
    access: AccessFlags,
    /// Released only after a successful deregistration: the NIC may access
    /// the memory until then, and the PD must outlive the MR.
    parents: ManuallyDrop<(Arc<Owner>, ProtectionDomain)>,
}

// SAFETY: the handle gives no access to the memory; deregistration is a
// thread-safe control-path verb (see `Context`).
unsafe impl Send for MrInner {}
// SAFETY: shared access only reads immutable metadata.
unsafe impl Sync for MrInner {}

impl Drop for MrInner {
    fn drop(&mut self) {
        let lib = self.parents.1.context().lib();
        // SAFETY: no handle is left, so no work request posted through this
        // crate references the MR.
        let ret = unsafe { (lib.ibv_dereg_mr)(self.mr.as_ptr()) };
        // SAFETY: called once, from `drop`.
        unsafe { release_parents(ret == 0, &mut self.parents) };
    }
}

impl MemoryRegion {
    /// Registers externally allocated memory with `pd`, for use with
    /// [unmanaged queue pairs](crate::UnmanagedQueuePair). It never grants
    /// safe access to the bytes; use [`RegisteredBuf::register_external`] for
    /// that.
    ///
    /// `owner` stands for the memory and is dropped only after successful
    /// deregistration (immediately if registration fails).
    ///
    /// # Safety
    ///
    /// `base..base + len` must be valid for reads and writes until `owner`
    /// is dropped. Every access to it while the NIC may use it is governed
    /// by the raw posting contracts of [`librdma_sys::ibv_post_send`] and
    /// [`librdma_sys::ibv_post_recv`].
    pub unsafe fn register_external<O: Send + 'static>(
        pd: &ProtectionDomain,
        base: NonNull<u8>,
        len: usize,
        access: AccessFlags,
        owner: O,
    ) -> Result<Self> {
        check_registration(len, access)?;
        // SAFETY: forwarded caller contract.
        unsafe { Self::register(pd, base, len, access, &Arc::new(Owner::new(owner))) }
    }

    /// Registers `base..base + len` with `pd`, sharing `owner`.
    ///
    /// # Safety
    ///
    /// The range must be valid for reads and writes until `owner` is
    /// dropped; `len` and `access` must have passed [`check_registration`].
    unsafe fn register(
        pd: &ProtectionDomain,
        base: NonNull<u8>,
        len: usize,
        access: AccessFlags,
        owner: &Arc<Owner>,
    ) -> Result<Self> {
        #[allow(clippy::cast_possible_wrap, reason = "checked by `check_registration`")]
        let bits = access.bits() as c_int;
        // SAFETY: `pd` is live; the caller guarantees the range is valid.
        let mr = unsafe {
            (pd.context().lib().ibv_reg_mr)(pd.as_ptr(), base.as_ptr().cast(), len, bits)
        };
        let mr = check_ptr("ibv_reg_mr", mr)?;
        Ok(Self {
            inner: Arc::new(MrInner {
                mr,
                base,
                len,
                access,
                parents: ManuallyDrop::new((Arc::clone(owner), pd.clone())),
            }),
        })
    }

    /// The protection domain the region is registered with.
    pub fn pd(&self) -> &ProtectionDomain {
        &self.inner.parents.1
    }

    /// Local key, used in scatter/gather entries.
    pub fn lkey(&self) -> u32 {
        // SAFETY: the MR is live and `lkey` is immutable after registration.
        unsafe { (*self.inner.mr.as_ptr()).lkey }
    }

    /// Remote key, for peers' RDMA operations (needs remote access flags).
    pub fn rkey(&self) -> u32 {
        // SAFETY: as for `lkey`.
        unsafe { (*self.inner.mr.as_ptr()).rkey }
    }

    /// Start address of the region.
    pub fn addr(&self) -> u64 {
        self.inner.base.as_ptr() as u64
    }

    /// Length of the region in bytes.
    pub fn len(&self) -> usize {
        self.inner.len
    }

    /// Always `false`: zero-length regions are rejected.
    pub fn is_empty(&self) -> bool {
        self.inner.len == 0
    }

    /// Access rights the region was registered with.
    pub fn access(&self) -> AccessFlags {
        self.inner.access
    }

    /// The raw MR pointer, valid while `self` is alive.
    pub fn as_ptr(&self) -> *mut ibv_mr {
        self.inner.mr.as_ptr()
    }
}

impl PartialEq for MemoryRegion {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for MemoryRegion {}

impl fmt::Debug for MemoryRegion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemoryRegion")
            .field("addr", &format_args!("{:#x}", self.addr()))
            .field("len", &self.len())
            .field("lkey", &self.lkey())
            .field("access", &self.access())
            .finish()
    }
}

/// Rejects registrations the safe API cannot serve.
fn check_registration(len: usize, access: AccessFlags) -> Result<()> {
    if len == 0 {
        return Err(Error::InvalidArgument(
            "memory region length must be non-zero",
        ));
    }
    if access.contains(AccessFlags::ZERO_BASED) {
        // Work requests carry virtual addresses; zero-based regions would
        // need offsets instead.
        return Err(Error::InvalidArgument(
            "zero-based memory regions are not supported",
        ));
    }
    c_int::try_from(access.bits())
        .map(drop)
        .map_err(|_| Error::InvalidArgument("access flags out of range"))
}

/// One block of memory registered with one or more protection domains,
/// sharing a single owner.
struct Registration {
    base: NonNull<u8>,
    access: AccessFlags,
    /// One per distinct PD, in the order given.
    regions: Vec<MemoryRegion>,
}

// SAFETY: the memory is only reached through `RegisteredBuf`s, which own
// disjoint ranges; the rest is immutable metadata.
unsafe impl Send for Registration {}
// SAFETY: see `Send`.
unsafe impl Sync for Registration {}

/// Exclusive ownership of a byte range of registered memory.
///
/// This is the unit of posting for [tracked queue pairs](crate::QueuePair):
/// posting takes the buffer by value and the matching [`Completion`] hands it
/// back, so it cannot be read, written, moved or freed while the NIC may
/// access it. Ranges never overlap, which is what makes [`Deref`]/[`DerefMut`]
/// to `[u8]` sound; [`split_at`] and [`unsplit`] preserve that.
///
/// The memory may be registered with several protection domains at once
/// ([`alloc_in`](Self::alloc_in)), so one buffer can be posted to queue pairs
/// in any of them; [`region_for`](Self::region_for) resolves the MR per PD.
/// For sending the same bytes several times concurrently, [`freeze`] it.
///
/// [`Completion`]: crate::Completion
/// [`split_at`]: Self::split_at
/// [`unsplit`]: Self::unsplit
/// [`freeze`]: Self::freeze
pub struct RegisteredBuf {
    set: Arc<Registration>,
    offset: usize,
    len: usize,
}

impl RegisteredBuf {
    /// Allocates a zeroed, page-aligned buffer of `len` bytes and registers
    /// it with `pd` for local access only ([`AccessFlags::LOCAL_WRITE`]).
    pub fn alloc(pd: &ProtectionDomain, len: usize) -> Result<Self> {
        Self::alloc_in([pd], len)
    }

    /// As [`alloc`](Self::alloc), registering the memory with every distinct
    /// PD in `pds`. If any registration fails, those already made are
    /// undone.
    pub fn alloc_in<'pd>(
        pds: impl IntoIterator<Item = &'pd ProtectionDomain>,
        len: usize,
    ) -> Result<Self> {
        // SAFETY: local-only access; no peer can reach the memory.
        unsafe { Self::alloc_with_access(pds, len, AccessFlags::LOCAL_WRITE) }
    }

    /// As [`alloc_in`](Self::alloc_in), with explicit access rights.
    ///
    /// Without [`AccessFlags::LOCAL_WRITE`] a buffer can be sent but not
    /// received into. `IBV_ACCESS_ZERO_BASED` is rejected. Thunderbolt
    /// supports no remote operations, and Apple advises registering local
    /// write access only (TN3205).
    ///
    /// # Safety
    ///
    /// If `access` grants remote access, the caller must ensure no peer
    /// reads or writes the buffer (via an [`rkey`](MemoryRegion::rkey))
    /// while this process holds a reference to its contents; Rust's aliasing
    /// rules cannot account for remote DMA.
    pub unsafe fn alloc_with_access<'pd>(
        pds: impl IntoIterator<Item = &'pd ProtectionDomain>,
        len: usize,
        access: AccessFlags,
    ) -> Result<Self> {
        check_registration(len, access)?;
        let alloc = PageAlloc::zeroed(len)?;
        let base = alloc.ptr;
        // SAFETY: the allocation is valid for `len` bytes and owned by the
        // registration; the caller upholds the remote-access contract.
        unsafe { Self::register_in(pds, base, len, access, Owner::new(alloc)) }
    }

    /// Registers externally allocated memory with every distinct PD in
    /// `pds`.
    ///
    /// `owner` stands for the memory: it is dropped only after every region
    /// has been successfully deregistered, and leaked if any deregistration
    /// fails, so freeing the memory in its `Drop` is safe. If registration
    /// fails, `owner` is dropped (after undoing partial registrations) before
    /// this returns. Pass `()` if the memory outlives the process.
    ///
    /// # Safety
    ///
    /// - `base..base + len` must be initialised and valid for reads and
    ///   writes until `owner` is dropped.
    /// - Until then, it must not be accessed except through the returned
    ///   buffer and buffers derived from it.
    /// - The remote-access contract of
    ///   [`alloc_with_access`](Self::alloc_with_access) applies.
    pub unsafe fn register_external<'pd, O: Send + 'static>(
        pds: impl IntoIterator<Item = &'pd ProtectionDomain>,
        base: NonNull<u8>,
        len: usize,
        access: AccessFlags,
        owner: O,
    ) -> Result<Self> {
        check_registration(len, access)?;
        // SAFETY: forwarded caller contract.
        unsafe { Self::register_in(pds, base, len, access, Owner::new(owner)) }
    }

    /// # Safety
    ///
    /// As for [`register_external`](Self::register_external), with `len` and
    /// `access` already checked.
    unsafe fn register_in<'pd>(
        pds: impl IntoIterator<Item = &'pd ProtectionDomain>,
        base: NonNull<u8>,
        len: usize,
        access: AccessFlags,
        owner: Owner,
    ) -> Result<Self> {
        let owner = Arc::new(owner);
        let mut regions: Vec<MemoryRegion> = Vec::new();
        for pd in pds {
            if regions.iter().any(|region| region.pd() == pd) {
                continue;
            }
            // SAFETY: forwarded caller contract. On failure, `regions` and
            // then `owner` are dropped, undoing earlier registrations.
            regions.push(unsafe { MemoryRegion::register(pd, base, len, access, &owner)? });
        }
        if regions.is_empty() {
            return Err(Error::InvalidArgument("no protection domain given"));
        }
        Ok(Self {
            set: Arc::new(Registration {
                base,
                access,
                regions,
            }),
            offset: 0,
            len,
        })
    }

    /// The memory region registering this buffer with `pd`, if any.
    pub fn region_for(&self, pd: &ProtectionDomain) -> Option<&MemoryRegion> {
        self.set.regions.iter().find(|region| region.pd() == pd)
    }

    /// Every memory region registering this buffer, one per PD.
    pub fn regions(&self) -> &[MemoryRegion] {
        &self.set.regions
    }

    /// Access rights the memory was registered with.
    pub fn access(&self) -> AccessFlags {
        self.set.access
    }

    /// Start address of this buffer.
    pub fn addr(&self) -> u64 {
        self.as_ptr() as u64
    }

    /// Splits into `[0, mid)` and `[mid, len)`.
    ///
    /// # Panics
    ///
    /// If `mid > self.len()`.
    pub fn split_at(self, mid: usize) -> (Self, Self) {
        assert!(
            mid <= self.len,
            "split index {mid} out of range for length {}",
            self.len
        );
        let tail = Self {
            set: Arc::clone(&self.set),
            offset: self.offset + mid,
            len: self.len - mid,
        };
        let head = Self { len: mid, ..self };
        (head, tail)
    }

    /// Rejoins `self` with the buffer immediately following it in the same
    /// registration; returns both unchanged otherwise.
    pub fn unsplit(self, next: Self) -> Result<Self, (Self, Self)> {
        if Arc::ptr_eq(&self.set, &next.set) && self.offset + self.len == next.offset {
            Ok(Self {
                len: self.len + next.len,
                ..self
            })
        } else {
            Err((self, next))
        }
    }

    /// Makes the buffer read-only and shareable, so it can be posted to
    /// several sends at once.
    pub fn freeze(self) -> FrozenBuf {
        FrozenBuf {
            buf: Arc::new(self),
        }
    }

    fn as_ptr(&self) -> *mut u8 {
        // SAFETY: `offset` is within the registered length (`split_at`
        // checks), so this stays in the allocation.
        unsafe { self.set.base.as_ptr().add(self.offset) }
    }
}

impl Deref for RegisteredBuf {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: the range is in bounds, initialised (zeroed or caller
        // provided), owned exclusively by `self`, and not in flight while
        // `self` is reachable.
        unsafe { slice::from_raw_parts(self.as_ptr(), self.len) }
    }
}

impl DerefMut for RegisteredBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as for `deref`, with `&mut self` guaranteeing uniqueness.
        unsafe { slice::from_raw_parts_mut(self.as_ptr(), self.len) }
    }
}

impl fmt::Debug for RegisteredBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisteredBuf")
            .field("addr", &format_args!("{:#x}", self.addr()))
            .field("len", &self.len)
            .field("regions", &self.set.regions.len())
            .finish_non_exhaustive()
    }
}

/// A read-only, shareable [`RegisteredBuf`], for sending the same bytes
/// several times concurrently (e.g. to several peers).
///
/// Cloning is cheap. Each send posted with
/// [`QueuePair::post_send_shared`](crate::QueuePair::post_send_shared) holds
/// a clone until its completion is polled. The CPU may read the bytes at any
/// time, since sends only read them.
#[derive(Clone)]
pub struct FrozenBuf {
    buf: Arc<RegisteredBuf>,
}

impl FrozenBuf {
    /// Returns the writable buffer if this is the last handle, i.e. no other
    /// clone exists and every send of it has been polled.
    pub fn try_thaw(self) -> Result<RegisteredBuf, Self> {
        Arc::try_unwrap(self.buf).map_err(|buf| Self { buf })
    }

    /// The underlying buffer, read-only.
    pub fn buf(&self) -> &RegisteredBuf {
        &self.buf
    }
}

impl Deref for FrozenBuf {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.buf
    }
}

impl fmt::Debug for FrozenBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("FrozenBuf").field(&*self.buf).finish()
    }
}

/// Type-erased owner of a region's memory (a boxed value plus its drop
/// function), so regions need no type parameter for it.
struct Owner {
    ptr: NonNull<()>,
    drop: unsafe fn(NonNull<()>),
}

// SAFETY: `Owner::new` only accepts `Send` values, and the value is never
// accessed, only dropped.
unsafe impl Send for Owner {}
// SAFETY: `&Owner` gives no access to the value.
unsafe impl Sync for Owner {}

impl Owner {
    fn new<O: Send + 'static>(owner: O) -> Self {
        /// # Safety
        ///
        /// `ptr` must come from `Box::<O>::into_raw` and not be used again.
        unsafe fn drop_box<O>(ptr: NonNull<()>) {
            // SAFETY: forwarded caller contract.
            drop(unsafe { Box::from_raw(ptr.cast::<O>().as_ptr()) });
        }
        Self {
            ptr: NonNull::from(Box::leak(Box::new(owner))).cast(),
            drop: drop_box::<O>,
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        // SAFETY: `ptr` and `drop` were created together in `new`; this runs
        // once.
        unsafe { (self.drop)(self.ptr) };
    }
}

/// A zeroed, page-aligned heap allocation, rounded up to whole pages.
struct PageAlloc {
    ptr: NonNull<u8>,
    layout: Layout,
}

// SAFETY: a uniquely owned heap allocation, like `Box<[u8]>`.
unsafe impl Send for PageAlloc {}

impl PageAlloc {
    fn zeroed(len: usize) -> Result<Self> {
        let page = page_size();
        let size = len
            .checked_next_multiple_of(page)
            .ok_or(Error::InvalidArgument("buffer length overflows"))?;
        let layout = Layout::from_size_align(size, page)
            .map_err(|_| Error::InvalidArgument("buffer length overflows"))?;
        // SAFETY: `layout` has non-zero size (`len > 0` is checked by callers
        // and rounding up keeps it non-zero).
        let ptr = unsafe { alloc::alloc_zeroed(layout) };
        let ptr = NonNull::new(ptr).unwrap_or_else(|| alloc::handle_alloc_error(layout));
        Ok(Self { ptr, layout })
    }
}

impl Drop for PageAlloc {
    fn drop(&mut self) {
        // SAFETY: allocated in `zeroed` with this layout.
        unsafe { alloc::dealloc(self.ptr.as_ptr(), self.layout) };
    }
}

fn page_size() -> usize {
    static PAGE_SIZE: OnceLock<usize> = OnceLock::new();
    *PAGE_SIZE.get_or_init(|| {
        // SAFETY: `sysconf` has no preconditions.
        let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        usize::try_from(size).unwrap_or(4096)
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn access_flags_compose() {
        let flags = AccessFlags::LOCAL_WRITE | AccessFlags::REMOTE_WRITE;
        assert!(flags.contains(AccessFlags::LOCAL_WRITE));
        assert!(!flags.contains(AccessFlags::REMOTE_READ));
        assert!(flags.grants_remote_access());
        assert!(!AccessFlags::LOCAL_WRITE.grants_remote_access());
        let on_demand = AccessFlags::from_bits_retain(librdma_sys::IBV_ACCESS_ON_DEMAND);
        assert!(!on_demand.grants_remote_access());
        assert_eq!(
            format!("{flags:?}"),
            "AccessFlags(LOCAL_WRITE | REMOTE_WRITE)"
        );
    }

    #[test]
    fn owner_drops_its_value_once() {
        let value = std::sync::Arc::new(());
        let owner = Owner::new(std::sync::Arc::clone(&value));
        assert_eq!(std::sync::Arc::strong_count(&value), 2);
        drop(owner);
        assert_eq!(std::sync::Arc::strong_count(&value), 1);
        drop(Owner::new(()));
    }

    #[test]
    fn page_alloc_is_zeroed_aligned_and_rounded() {
        let page = page_size();
        let alloc = PageAlloc::zeroed(page + 1).unwrap();
        assert_eq!(alloc.ptr.as_ptr() as usize % page, 0);
        assert_eq!(alloc.layout.size(), 2 * page);
        // SAFETY: the allocation is `2 * page` initialised bytes.
        let bytes = unsafe { slice::from_raw_parts(alloc.ptr.as_ptr(), alloc.layout.size()) };
        assert!(bytes.iter().all(|&b| b == 0));
    }

    #[derive(Clone, Debug)]
    enum Op {
        Split { piece: usize, at: usize },
        Unsplit { first: usize, second: usize },
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            (any::<usize>(), any::<usize>()).prop_map(|(piece, at)| Op::Split { piece, at }),
            (any::<usize>(), any::<usize>())
                .prop_map(|(first, second)| Op::Unsplit { first, second }),
        ]
    }

    /// A piece of one of the two root registrations, and its expected range.
    struct Piece {
        buf: RegisteredBuf,
        root: usize,
        offset: usize,
    }

    proptest! {
        /// Any sequence of splits and rejoins keeps the pieces disjoint,
        /// covering each registration exactly; rejoins succeed only for
        /// adjacent pieces of the same registration.
        #[test]
        fn split_and_unsplit_keep_ranges_disjoint(
            lens in (1..600_usize, 1..600_usize),
            ops in proptest::collection::vec(op(), 0..40),
        ) {
            crate::fake::reset();
            let pd = crate::fake::context().alloc_pd().unwrap();
            let roots = [lens.0, lens.1];
            let mut pieces: Vec<Piece> = roots
                .iter()
                .enumerate()
                .map(|(root, &len)| Piece { buf: pd.alloc_buf(len).unwrap(), root, offset: 0 })
                .collect();
            let bases: Vec<u64> = pieces.iter().map(|piece| piece.buf.addr()).collect();

            for op in ops {
                match op {
                    Op::Split { piece, at } => {
                        let Piece { buf, root, offset } = pieces.swap_remove(piece % pieces.len());
                        let mid = at % (buf.len() + 1);
                        let (head, tail) = buf.split_at(mid);
                        pieces.push(Piece { buf: head, root, offset });
                        pieces.push(Piece { buf: tail, root, offset: offset + mid });
                    }
                    Op::Unsplit { first, second } => {
                        let n = pieces.len();
                        let (i, j) = (first % n, second % n);
                        if i == j {
                            continue;
                        }
                        let (a, b) = if i > j {
                            let a = pieces.swap_remove(i);
                            (a, pieces.swap_remove(j))
                        } else {
                            let b = pieces.swap_remove(j);
                            (pieces.swap_remove(i), b)
                        };
                        let adjacent = a.root == b.root && a.offset + a.buf.len() == b.offset;
                        match a.buf.unsplit(b.buf) {
                            Ok(buf) => {
                                prop_assert!(adjacent);
                                pieces.push(Piece { buf, root: a.root, offset: a.offset });
                            }
                            Err((first, second)) => {
                                prop_assert!(!adjacent);
                                pieces.push(Piece { buf: first, ..a });
                                pieces.push(Piece { buf: second, ..b });
                            }
                        }
                    }
                }

                for (root, &len) in roots.iter().enumerate() {
                    // Empty pieces own no bytes; they may sit anywhere in the
                    // registration, even inside a range rejoined around them.
                    let mut ranges: Vec<_> = pieces
                        .iter()
                        .filter(|piece| piece.root == root)
                        .inspect(|piece| assert!(piece.offset <= len))
                        .filter(|piece| !piece.buf.is_empty())
                        .map(|piece| (piece.offset, piece.buf.len()))
                        .collect();
                    ranges.sort_unstable();
                    let mut next = 0;
                    for (offset, piece_len) in ranges {
                        prop_assert_eq!(offset, next, "pieces tile the registration");
                        next += piece_len;
                    }
                    prop_assert_eq!(next, len);
                }
                for piece in &pieces {
                    prop_assert_eq!(piece.buf.addr(), bases[piece.root] + piece.offset as u64);
                }
                // Disjointness of the actual memory: tag every piece, then
                // check no tag was overwritten.
                for (tag, piece) in (0..=u8::MAX).cycle().zip(&mut pieces) {
                    piece.buf.fill(tag);
                }
                for (tag, piece) in (0..=u8::MAX).cycle().zip(&pieces) {
                    prop_assert!(piece.buf.iter().all(|&byte| byte == tag));
                }
            }
        }
    }
}
