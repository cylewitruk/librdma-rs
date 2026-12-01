use core::ffi::c_int;
use core::fmt;
use core::ptr::NonNull;
use std::error::Error as StdError;
use std::io;

use librdma_sys::LoadError;

/// Result alias for this crate.
pub type Result<T, E = Error> = core::result::Result<T, E>;

/// Errors returned by this crate.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// `librdma.dylib` (or a required symbol) is unavailable.
    Unavailable(&'static LoadError),
    /// A verb failed; `source` carries the errno it reported, when it
    /// reported one (see [`Error::raw_os_error`]).
    Verb {
        /// Name of the failing verb, e.g. `"ibv_create_qp"`.
        verb: &'static str,
        /// The OS error reported by the verb.
        source: io::Error,
    },
    /// An argument was rejected before reaching the library.
    InvalidArgument(&'static str),
}

impl Error {
    /// The errno reported by a failing verb, if any.
    pub fn raw_os_error(&self) -> Option<i32> {
        match self {
            Self::Verb { source, .. } => source.raw_os_error(),
            Self::Unavailable(_) | Self::InvalidArgument(_) => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(error) => write!(f, "RDMA unavailable: {error}"),
            Self::Verb { verb, source } => write!(f, "{verb} failed: {source}"),
            Self::InvalidArgument(reason) => write!(f, "invalid argument: {reason}"),
        }
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Unavailable(error) => Some(*error),
            Self::Verb { source, .. } => Some(source),
            Self::InvalidArgument(_) => None,
        }
    }
}

impl From<&'static LoadError> for Error {
    fn from(error: &'static LoadError) -> Self {
        Self::Unavailable(error)
    }
}

/// The current `errno`. Apple's provider sometimes stores it negated (e.g.
/// `-ENOMEM`), so negative values are flipped.
fn last_errno() -> io::Error {
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(code) if code < 0 => code
            .checked_neg()
            .map_or(error, io::Error::from_raw_os_error),
        _ => error,
    }
}

/// Maps a verb's integer return value to a result.
///
/// Verbs report failure inconsistently: an errno value directly (`> 0`),
/// `-1` with `errno` set, or a negated errno.
pub fn check(verb: &'static str, ret: c_int) -> Result<()> {
    let source = match ret {
        0 => return Ok(()),
        -1 => last_errno(),
        ret => io::Error::from_raw_os_error(ret.saturating_abs()),
    };
    Err(Error::Verb { verb, source })
}

/// Maps a verb's pointer return value to a result, reading `errno` on null.
pub fn check_ptr<T>(verb: &'static str, ptr: *mut T) -> Result<NonNull<T>> {
    NonNull::new(ptr).ok_or_else(|| Error::Verb {
        verb,
        source: last_errno(),
    })
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::*;

    #[test]
    fn check_maps_return_conventions() {
        assert_matches!(check("v", 0), Ok(()));
        assert_eq!(
            check("v", libc::EINVAL).unwrap_err().raw_os_error(),
            Some(libc::EINVAL)
        );
        assert_eq!(
            check("v", -libc::ENOMEM).unwrap_err().raw_os_error(),
            Some(libc::ENOMEM)
        );
        assert_matches!(check("v", -1), Err(Error::Verb { verb: "v", .. }));
    }

    #[test]
    fn check_ptr_maps_null() {
        let mut x = 0_u8;
        assert_matches!(check_ptr("v", &raw mut x), Ok(_));
        assert_matches!(
            check_ptr::<u8>("v", core::ptr::null_mut()),
            Err(Error::Verb { .. })
        );
    }

    #[test]
    fn display_names_the_verb() {
        let err = check("ibv_modify_qp", libc::EINVAL).unwrap_err();
        assert!(err.to_string().starts_with("ibv_modify_qp failed: "));
    }
}
