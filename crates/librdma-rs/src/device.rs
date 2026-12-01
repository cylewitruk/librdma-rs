use core::ffi::{CStr, c_int};
use core::fmt;
use core::marker::PhantomData;
use core::ptr::NonNull;
use core::slice;

use librdma_sys::{LibRdma, ibv_device};

use crate::context::Context;
use crate::error::{Result, check_ptr};

/// The RDMA devices present when the list was taken (`ibv_get_device_list`).
///
/// [`Device`]s borrow the list: per `verbs.h`, device pointers are only valid
/// until the list is freed, but a [`Context`] opened from one outlives it.
pub struct DeviceList {
    lib: &'static LibRdma,
    list: NonNull<*mut ibv_device>,
    len: usize,
}

// SAFETY: the list is an immutable array owned by this value; freeing it is
// not tied to the allocating thread.
unsafe impl Send for DeviceList {}
// SAFETY: shared access only reads device names (immutable after
// enumeration) and opens devices, which verbs allows concurrently.
unsafe impl Sync for DeviceList {}

impl DeviceList {
    /// Enumerates RDMA devices, loading `librdma.dylib` if needed.
    pub fn new() -> Result<Self> {
        let lib = LibRdma::get()?;
        let mut len: c_int = 0;
        // SAFETY: `len` is a valid out-pointer.
        let list = unsafe { (lib.ibv_get_device_list)(&raw mut len) };
        let list = check_ptr("ibv_get_device_list", list)?;
        Ok(Self {
            lib,
            list,
            len: usize::try_from(len).unwrap_or(0),
        })
    }

    /// Number of devices.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether no devices are present.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The device at `index`.
    pub fn get(&self, index: usize) -> Option<Device<'_>> {
        self.devices().get(index).map(|&ptr| self.device(ptr))
    }

    /// Iterates over the devices.
    pub fn iter(&self) -> Devices<'_> {
        Devices {
            list: self,
            inner: self.devices().iter(),
        }
    }

    /// The first device named `name`.
    pub fn find(&self, name: &str) -> Option<Device<'_>> {
        self.iter()
            .find(|device| device.name().to_bytes() == name.as_bytes())
    }

    fn devices(&self) -> &[*mut ibv_device] {
        // SAFETY: `ibv_get_device_list` returned an array of `len` non-null
        // device pointers (plus a null terminator), alive until freed in Drop.
        unsafe { slice::from_raw_parts(self.list.as_ptr(), self.len) }
    }

    fn device(&self, ptr: *mut ibv_device) -> Device<'_> {
        Device {
            lib: self.lib,
            // SAFETY: entries before the terminator are non-null.
            ptr: unsafe { NonNull::new_unchecked(ptr) },
            _list: PhantomData,
        }
    }
}

impl Drop for DeviceList {
    fn drop(&mut self) {
        // SAFETY: `list` came from `ibv_get_device_list` and is freed once.
        // Borrowing `Device`s are gone; opened contexts do not depend on it.
        unsafe { (self.lib.ibv_free_device_list)(self.list.as_ptr()) };
    }
}

impl fmt::Debug for DeviceList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<'a> IntoIterator for &'a DeviceList {
    type Item = Device<'a>;
    type IntoIter = Devices<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Iterator over a [`DeviceList`].
#[derive(Debug, Clone)]
pub struct Devices<'list> {
    list: &'list DeviceList,
    inner: slice::Iter<'list, *mut ibv_device>,
}

impl<'list> Iterator for Devices<'list> {
    type Item = Device<'list>;

    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next().map(|&ptr| self.list.device(ptr))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl ExactSizeIterator for Devices<'_> {}

/// A device in a [`DeviceList`].
#[derive(Clone, Copy)]
pub struct Device<'list> {
    lib: &'static LibRdma,
    ptr: NonNull<ibv_device>,
    _list: PhantomData<&'list DeviceList>,
}

// SAFETY: a `Device` only reads its (immutable) name and opens the device,
// which verbs allows from any thread, while the list is borrowed.
unsafe impl Send for Device<'_> {}
// SAFETY: see `Send`.
unsafe impl Sync for Device<'_> {}

impl Device<'_> {
    /// Kernel device name (`ibv_get_device_name`), e.g. `rdma_en3`.
    pub fn name(&self) -> &CStr {
        // SAFETY: the device is valid while the list is borrowed; the name
        // is a NUL-terminated string stored in the device.
        unsafe { CStr::from_ptr((self.lib.ibv_get_device_name)(self.ptr.as_ptr())) }
    }

    /// Opens the device; see [`Context::open`].
    pub fn open(&self) -> Result<Context> {
        Context::open(self)
    }

    /// The raw device pointer, valid while the list is alive.
    pub fn as_ptr(&self) -> *mut ibv_device {
        self.ptr.as_ptr()
    }
}

impl fmt::Debug for Device<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Device").field(&self.name()).finish()
    }
}
