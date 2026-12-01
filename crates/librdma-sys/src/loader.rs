//! Runtime loading of `librdma.dylib`.

use core::ffi::c_int;
use core::{fmt, mem};
use std::error::Error;
use std::sync::OnceLock;

use libloading::Library;

use crate::inline::verbs_get_ctx_field;
use crate::types::{
    _compat_ibv_port_attr, ibv_ack_cq_events_fn, ibv_alloc_pd_fn, ibv_close_device_fn, ibv_context,
    ibv_create_comp_channel_fn, ibv_create_cq_fn, ibv_create_qp_fn, ibv_dealloc_pd_fn,
    ibv_dereg_mr_fn, ibv_destroy_comp_channel_fn, ibv_destroy_cq_fn, ibv_destroy_qp_fn,
    ibv_free_device_list_fn, ibv_get_cq_event_fn, ibv_get_device_list_fn, ibv_get_device_name_fn,
    ibv_modify_qp_fn, ibv_open_device_fn, ibv_port_attr, ibv_query_gid_fn, ibv_query_port_fn,
    ibv_query_qp_fn, ibv_reg_mr_fn, verbs_context, verbs_query_port_fn,
};

/// Absolute install name of Apple's verbs library (in the dyld shared cache).
///
/// An absolute path keeps `dlopen` from searching `DYLD_*` fallback
/// directories for a library of the same leaf name.
pub const LIBRDMA_PATH: &str = "/usr/lib/librdma.dylib";

/// Function table for the verbs API.
///
/// Fields are the exported symbols of the same name. Required symbols are
/// plain function pointers; symbols whose support on Apple's implementation
/// is unverified are `Option`s.
///
/// [`LibRdma::get`] returns the table backed by `librdma.dylib`, loaded once
/// per process and never unloaded. A table can also be built by hand, e.g.
/// to interpose on or fake the library in tests; every call through it is
/// `unsafe` regardless.
#[derive(Clone, Copy)]
#[allow(
    missing_docs,
    reason = "fields are the exported symbols of the same name"
)]
pub struct LibRdma {
    pub ibv_get_device_list: ibv_get_device_list_fn,
    pub ibv_free_device_list: ibv_free_device_list_fn,
    pub ibv_get_device_name: ibv_get_device_name_fn,
    pub ibv_open_device: ibv_open_device_fn,
    pub ibv_close_device: ibv_close_device_fn,
    pub ibv_alloc_pd: ibv_alloc_pd_fn,
    pub ibv_dealloc_pd: ibv_dealloc_pd_fn,
    pub ibv_reg_mr: ibv_reg_mr_fn,
    pub ibv_dereg_mr: ibv_dereg_mr_fn,
    pub ibv_create_cq: ibv_create_cq_fn,
    pub ibv_destroy_cq: ibv_destroy_cq_fn,
    pub ibv_create_qp: ibv_create_qp_fn,
    pub ibv_destroy_qp: ibv_destroy_qp_fn,
    pub ibv_modify_qp: ibv_modify_qp_fn,
    pub ibv_query_qp: ibv_query_qp_fn,
    /// The exported legacy entry point. Prefer [`LibRdma::query_port`],
    /// which mirrors the `ibv_query_port` macro in `verbs.h`.
    pub ibv_query_port: ibv_query_port_fn,
    pub ibv_query_gid: ibv_query_gid_fn,
    pub ibv_create_comp_channel: Option<ibv_create_comp_channel_fn>,
    pub ibv_destroy_comp_channel: Option<ibv_destroy_comp_channel_fn>,
    pub ibv_get_cq_event: Option<ibv_get_cq_event_fn>,
    pub ibv_ack_cq_events: Option<ibv_ack_cq_events_fn>,
}

/// The loaded library, kept alongside the table that points into it.
struct Loaded {
    lib: LibRdma,
    _library: Library,
}

impl LibRdma {
    /// Returns the process-wide function table, loading `librdma.dylib` on
    /// first use.
    ///
    /// Fails (permanently, for this process) if the library or a required
    /// symbol is missing, e.g. before macOS 26.2.
    pub fn get() -> Result<&'static Self, &'static LoadError> {
        static LIBRDMA: OnceLock<Result<Loaded, LoadError>> = OnceLock::new();
        LIBRDMA
            .get_or_init(Self::load)
            .as_ref()
            .map(|loaded| &loaded.lib)
    }

    fn load() -> Result<Loaded, LoadError> {
        // SAFETY: librdma.dylib is a system library without initialisers that
        // place requirements on the loading thread.
        let library = unsafe { Library::new(LIBRDMA_PATH) }.map_err(|source| LoadError {
            symbol: None,
            source,
        })?;

        macro_rules! required {
            ($name:ident) => {{
                let name = concat!(stringify!($name), "\0");
                // SAFETY: the field's type is the declared signature of the
                // symbol of the same name.
                unsafe { library.get(name) }
                    .map(|symbol| *symbol)
                    .map_err(|source| LoadError {
                        symbol: Some(stringify!($name)),
                        source,
                    })?
            }};
        }
        macro_rules! optional {
            ($name:ident) => {{
                let name = concat!(stringify!($name), "\0");
                // SAFETY: as for `required!`.
                unsafe { library.get(name) }.map(|symbol| *symbol).ok()
            }};
        }

        let lib = Self {
            ibv_get_device_list: required!(ibv_get_device_list),
            ibv_free_device_list: required!(ibv_free_device_list),
            ibv_get_device_name: required!(ibv_get_device_name),
            ibv_open_device: required!(ibv_open_device),
            ibv_close_device: required!(ibv_close_device),
            ibv_alloc_pd: required!(ibv_alloc_pd),
            ibv_dealloc_pd: required!(ibv_dealloc_pd),
            ibv_reg_mr: required!(ibv_reg_mr),
            ibv_dereg_mr: required!(ibv_dereg_mr),
            ibv_create_cq: required!(ibv_create_cq),
            ibv_destroy_cq: required!(ibv_destroy_cq),
            ibv_create_qp: required!(ibv_create_qp),
            ibv_destroy_qp: required!(ibv_destroy_qp),
            ibv_modify_qp: required!(ibv_modify_qp),
            ibv_query_qp: required!(ibv_query_qp),
            ibv_query_port: required!(ibv_query_port),
            ibv_query_gid: required!(ibv_query_gid),
            ibv_create_comp_channel: optional!(ibv_create_comp_channel),
            ibv_destroy_comp_channel: optional!(ibv_destroy_comp_channel),
            ibv_get_cq_event: optional!(ibv_get_cq_event),
            ibv_ack_cq_events: optional!(ibv_ack_cq_events),
        };
        Ok(Loaded {
            lib,
            _library: library,
        })
    }

    /// Queries port attributes, as the `ibv_query_port` macro in `verbs.h`
    /// does: through the extended context's `query_port` if the provider
    /// has one, else via the exported symbol on a zeroed struct.
    ///
    /// Returns `0` on success or an errno value.
    ///
    /// # Safety
    ///
    /// `context` must be a live context and `port_attr` valid for writes.
    pub unsafe fn query_port(
        &self,
        context: *mut ibv_context,
        port_num: u8,
        port_attr: *mut ibv_port_attr,
    ) -> c_int {
        let offset = mem::offset_of!(verbs_context, query_port);
        // SAFETY: the caller guarantees `context` is live; `query_port`
        // precedes `context`.
        let slot = unsafe { verbs_get_ctx_field::<Option<verbs_query_port_fn>>(context, offset) };
        // SAFETY: a non-null slot is the provider's initialised `query_port`.
        let op = unsafe { slot.as_ref() }.copied().flatten();
        if let Some(query_port) = op {
            // SAFETY: forwarded caller contract; the size argument is the
            // size of the struct `port_attr` points to.
            unsafe {
                query_port(
                    context,
                    port_num,
                    port_attr,
                    mem::size_of::<ibv_port_attr>(),
                )
            }
        } else {
            // SAFETY: the caller guarantees `port_attr` is writable; all-zero
            // is a valid `ibv_port_attr`. The legacy entry point fills a
            // prefix of the same layout.
            unsafe {
                port_attr.write_bytes(0, 1);
                (self.ibv_query_port)(context, port_num, port_attr.cast::<_compat_ibv_port_attr>())
            }
        }
    }
}

impl fmt::Debug for LibRdma {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LibRdma")
            .field(
                "completion_channels",
                &self.ibv_create_comp_channel.is_some(),
            )
            .finish_non_exhaustive()
    }
}

/// Failure to load `librdma.dylib` or one of its required symbols.
#[derive(Debug)]
pub struct LoadError {
    symbol: Option<&'static str>,
    source: libloading::Error,
}

impl LoadError {
    /// The missing required symbol, or `None` if the library itself failed
    /// to load.
    pub fn symbol(&self) -> Option<&'static str> {
        self.symbol
    }
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.symbol {
            None => write!(
                f,
                "failed to load {LIBRDMA_PATH} (requires macOS 26.2 or later)"
            ),
            Some(symbol) => write!(f, "{LIBRDMA_PATH} does not export `{symbol}`"),
        }
    }
}

impl Error for LoadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.source)
    }
}
