//! Buffers making up a tracked work request, kept inline (no allocation).

use core::fmt;

use arrayvec::{ArrayVec, CapacityError};

use crate::mr::{FrozenBuf, RegisteredBuf};

/// Maximum number of buffers (scatter/gather entries) in one tracked work
/// request. The queue pair must also have been created with enough SGEs
/// ([`QpConfig`](crate::QpConfig)).
pub const MAX_SGE: usize = 4;

/// The buffers a posted request holds until it completes.
pub type Held = ArrayVec<SendPart, MAX_SGE>;

/// One buffer of a send: owned (returned on completion) or shared (released
/// on completion).
pub enum SendPart {
    /// An exclusively owned buffer.
    Owned(RegisteredBuf),
    /// A clone of a frozen buffer.
    Shared(FrozenBuf),
}

impl SendPart {
    /// The buffer this part sends from.
    pub fn buf(&self) -> &RegisteredBuf {
        match self {
            Self::Owned(buf) => buf,
            Self::Shared(buf) => buf.buf(),
        }
    }
}

impl From<RegisteredBuf> for SendPart {
    fn from(buf: RegisteredBuf) -> Self {
        Self::Owned(buf)
    }
}

impl From<FrozenBuf> for SendPart {
    fn from(buf: FrozenBuf) -> Self {
        Self::Shared(buf)
    }
}

impl fmt::Debug for SendPart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Owned(buf) => f.debug_tuple("Owned").field(buf).finish(),
            Self::Shared(buf) => f.debug_tuple("Shared").field(buf).finish(),
        }
    }
}

/// Owning iterator over inline parts or buffers.
pub struct PartsIntoIter<T>(arrayvec::IntoIter<T, MAX_SGE>);

impl<T> Iterator for PartsIntoIter<T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        self.0.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl<T> DoubleEndedIterator for PartsIntoIter<T> {
    fn next_back(&mut self) -> Option<T> {
        self.0.next_back()
    }
}

impl<T> ExactSizeIterator for PartsIntoIter<T> {}

impl<T: fmt::Debug> fmt::Debug for PartsIntoIter<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("PartsIntoIter")
            .field(&self.0.as_slice())
            .finish()
    }
}

/// Defines a public inline collection wrapping an `ArrayVec<$item, MAX_SGE>`.
macro_rules! inline_collection {
    ($(#[$meta:meta])* $name:ident, $field:ident: $item:ty) => {
        $(#[$meta])*
        #[derive(Default)]
        pub struct $name {
            $field: ArrayVec<$item, MAX_SGE>,
        }

        impl $name {
            /// An empty collection.
            pub const fn new() -> Self {
                Self {
                    $field: ArrayVec::new_const(),
                }
            }

            /// Number of buffers.
            pub fn len(&self) -> usize {
                self.$field.len()
            }

            /// Whether there are none.
            pub fn is_empty(&self) -> bool {
                self.$field.is_empty()
            }

            /// The buffers, in order.
            pub fn as_slice(&self) -> &[$item] {
                &self.$field
            }

            /// Iterates over the buffers, in order.
            pub fn iter(&self) -> core::slice::Iter<'_, $item> {
                self.$field.iter()
            }
        }

        impl<'a> IntoIterator for &'a $name {
            type Item = &'a $item;
            type IntoIter = core::slice::Iter<'a, $item>;

            fn into_iter(self) -> Self::IntoIter {
                self.iter()
            }
        }

        impl IntoIterator for $name {
            type Item = $item;
            type IntoIter = PartsIntoIter<$item>;

            fn into_iter(self) -> PartsIntoIter<$item> {
                PartsIntoIter(self.$field.into_iter())
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_list().entries(self.as_slice()).finish()
            }
        }
    };
}

inline_collection!(
    /// The buffers of one send, gathered in order into a single message.
    ///
    /// Holds up to [`MAX_SGE`] parts inline.
    SendParts,
    parts: SendPart
);

inline_collection!(
    /// The buffers of one receive, filled in order by a single message.
    ///
    /// Holds up to [`MAX_SGE`] buffers inline. Exclusive ownership keeps them
    /// disjoint.
    RecvParts,
    bufs: RegisteredBuf
);

inline_collection!(
    /// The owned buffers of a completed work request, in posting order: one
    /// for a single-buffer post, several for gather/scatter, none for a
    /// shared send.
    ReturnedBuffers,
    bufs: RegisteredBuf
);

impl SendParts {
    /// Appends a part, or returns it if [`MAX_SGE`] parts are already held.
    pub fn push(&mut self, part: impl Into<SendPart>) -> Result<(), SendPart> {
        self.parts
            .try_push(part.into())
            .map_err(CapacityError::element)
    }
}

impl RecvParts {
    /// Appends a buffer, or returns it if [`MAX_SGE`] are already held.
    pub fn push(&mut self, buf: RegisteredBuf) -> Result<(), RegisteredBuf> {
        self.bufs.try_push(buf).map_err(CapacityError::element)
    }
}

impl ReturnedBuffers {
    /// The buffer, if there is exactly one.
    #[allow(
        clippy::result_large_err,
        reason = "returns the buffers held inline, without allocating"
    )]
    pub fn into_one(mut self) -> Result<RegisteredBuf, Self> {
        if self.bufs.len() == 1
            && let Some(buf) = self.bufs.pop()
        {
            return Ok(buf);
        }
        Err(self)
    }
}

impl<T: Into<SendPart>> From<T> for SendParts {
    fn from(part: T) -> Self {
        let mut parts = ArrayVec::new();
        parts.push(part.into());
        Self { parts }
    }
}

impl From<RegisteredBuf> for RecvParts {
    fn from(buf: RegisteredBuf) -> Self {
        let mut bufs = ArrayVec::new();
        bufs.push(buf);
        Self { bufs }
    }
}

impl From<SendParts> for Held {
    fn from(parts: SendParts) -> Self {
        parts.parts
    }
}

impl From<RecvParts> for Held {
    fn from(parts: RecvParts) -> Self {
        parts.bufs.into_iter().map(SendPart::Owned).collect()
    }
}

/// The owned buffers of `held`, in order; shared clones are released.
fn owned(held: Held) -> impl Iterator<Item = RegisteredBuf> {
    held.into_iter().filter_map(|part| match part {
        SendPart::Owned(buf) => Some(buf),
        SendPart::Shared(_) => None,
    })
}

/// Collects owned buffers in posting order and defers dropping shared clones.
pub fn into_returned<const N: usize>(
    held: Held,
    shared: &mut ArrayVec<FrozenBuf, N>,
) -> ReturnedBuffers {
    let mut returned = ReturnedBuffers::new();
    for part in held {
        match part {
            SendPart::Owned(buf) => returned.bufs.push(buf),
            SendPart::Shared(buf) => shared.push(buf),
        }
    }
    returned
}

/// Restores the caller's [`SendParts`] after a failed post.
pub fn into_send_parts(held: Held) -> SendParts {
    SendParts { parts: held }
}

/// Restores the caller's [`RecvParts`] after a failed post (receive
/// requests only hold owned buffers).
pub fn into_recv_parts(held: Held) -> RecvParts {
    RecvParts {
        bufs: owned(held).collect(),
    }
}

/// Restores the caller's single buffer after a failed post, if `held` was
/// built from one.
pub fn into_single(held: Held) -> Option<RegisteredBuf> {
    owned(held).next()
}
