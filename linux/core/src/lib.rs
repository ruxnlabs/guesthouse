//! What the host keeps track of for one guest, and how it answers each message.
//!
//! Everything here is vendor-neutral. [`Session`] owns the tables, and turns a message into a reply
//! with help from a [`guesthouse_backend::Backend`]. It runs on a single thread: nothing is shared
//! and nothing is locked, and what has to wait for a fence sits in a list that
//! [`Session::poll`] works through.
//!
//! The thread must never wait, because one guest thread waiting for a reply is no reason to stop
//! the others. A message that can't be answered yet gets [`Answer::Held`]: its reply goes out later,
//! through [`Session::take_replies`], while other messages carry on.

// Linux only, as the backend trait it serves is. Other systems get an empty crate.
#![cfg(target_os = "linux")]

mod config;
mod deferred;
mod fault_rate;
mod fences;
mod frames;
mod gpu_addresses;
mod guest_ranges;
mod handles;
mod io_space;
mod lens_events;
mod pending;
mod session;
mod sync_table;
mod tables;
mod timing;
mod waiting_room;

pub use config::{Config, CopyOrder, MemoryLimits, video_budget, window_locks_within};
pub use fault_rate::{FAULT_WINDOW, MOST_FAULTS};
pub use fences::{FENCE_AREA, FENCE_PAGE};
pub use frames::{
    CursorShape, Delivery, Frame, FrameCounts, FrameLight, FrameRing, FrameSink, NotTheViewers, Picture,
    Slots, ViewerFacts,
};
pub use gpu_addresses::{ALLOCATION_ALIGN, AddressUse, GPU_RANGES, GpuAddresses, LARGE_ALIGN, Window};
pub use guest_ranges::{GUEST_RANGE_GRAIN, GuestRanges};
pub use handles::HandleCounter;
pub use lens_events::{LENS_EVENT_BUFFER_CAP, LensEvents, SessionEvent, StampedEvent, monotonic_ns};
pub use pending::Waiting;
pub use session::{
    Answer, HeldReply, OPEN_FLAG_WINDOW_MAPS, ReplyTicket, Session, TableSizes, VideoUse,
    WINDOW_RESTORED_EVENT, WindowEvent,
};
pub use timing::{HeldFor, Stage, Timings};
pub use waiting_room::Waited;
