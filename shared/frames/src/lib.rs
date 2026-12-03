//! The messages a frame's producer and its viewer pass, as bytes: what the viewer can show
//! ([`Hello`]), a ring of buffers ([`Ring`]), each finished picture ([`Frame`]), its [`Release`], an
//! HDR picture's [`Light`] and the cursor ([`CursorShape`], [`CursorMove`]). How they travel, and how a
//! buffer is handed over, is the transport's: `guesthouse-frame-socket` on a Linux host sends each
//! as one SEQPACKET packet with file descriptors alongside.

mod message;

pub use message::{
    Colour, CursorMove, CursorShape, DecodeError, Descriptor, Format, Frame, Hello, Light, MOST_FORMATS,
    MOST_SLOTS, Mastering, Message, Release, Ring, VERSION,
};
