//! One log line for each exchange with the guest's driver, in a fixed form a tester's log can be
//! searched by: `amd <kind> name=value ...`.
//!
//! The kinds are `escape`, `query`, `registry`, `submit`, `context`, `queue`, `video` and `session`.
//! All of the lines are at debug, so they are in the log only with `GUESTHOUSE_VERBOSE`, and nothing is
//! read for them without it. A line names only what the protocol modules read; the rest of a buffer
//! is in its `amd dump` line, whole up to 4 KiB. A submission has no dump, as a busy guest makes
//! thousands a second. A registry lookup left to the core has neither line: a guest makes them by
//! the hundred thousand as it starts, and the core logs each name it finds no value for. A value
//! this backend gives has a `registry` line with its name.
//!
//! Work for the video ring has its `submit` line like any other, then a dump of each command
//! buffer as the daemon copied it, a `video` line when it is sent or refused, and another when the
//! kernel is seen to have retired it, with how long that took. There are a few dozen of those a second at most, and the commands are what a person
//! needs when the card's video engine didn't take them. An escape of a video session has a
//! `session` line with what the books made of it, ahead of its `escape` line, which shows what was
//! sent.
//!
//! Nothing here writes to a buffer of the guest's or decides an answer: every function takes what
//! it logs by shared reference, after the answer is made or, for an escape, before and after.

use crate::protocol::command_data::Submission;
use crate::protocol::context::{self, Context};
use crate::protocol::escape::{self, Answered, Count, Framing};
use crate::protocol::hw_queue;
use crate::protocol::video_escape::{Asked, Change};
use crate::submit::Ib;
use crate::video::Outcome;
use crate::video_ib::Copied;
use crate::watch::{Hex, HexNumber, Kept, OrDash, PREFIX, Spaced, bit, dump, dwords, watching};
use guesthouse_backend::{RegistryName, RegistryValue, SpaceId, Status, VendorQuery, Work, WorkSource};
use guesthouse_messages::adapter::AdapterQuery;
use std::fmt;
use std::io;
use std::time::Duration;

/// How many bytes of an escape's payload a line shows.
const ESCAPE_BYTES_SHOWN: usize = 32;
/// How many bytes of the data that came with a query a line shows.
const QUERY_BYTES_SHOWN: usize = 32;
/// How many dwords a line shows of a submission that was refused: its header, and most of what its
/// first record can hold.
const REFUSED_DWORDS_SHOWN: usize = 16;

/// An escape as the guest sent it, kept from before its answer was written into the same buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EscapeAsked {
    length: usize,
    framing: Framing,
    payload: Kept<ESCAPE_BYTES_SHOWN>,
}

impl EscapeAsked {
    fn read(data: &[u8]) -> Self {
        Self { length: data.len(), framing: escape::framing(data), payload: Kept::of(escape::payload(data)) }
    }
}

/// Dumps an escape as it came, and keeps what its line will say of it. Called before the escape is
/// answered. With debug lines off it reads nothing and returns `None`.
pub fn escape_asked(process: u32, data: &[u8]) -> Option<EscapeAsked> {
    if !watching() {
        return None;
    }
    dump(format_args!("escape process={process:#x}"), data);
    Some(EscapeAsked::read(data))
}

/// Logs an escape's line, once it is answered.
pub fn escape_answered(
    process: u32,
    asked: Option<EscapeAsked>,
    answered: &Result<Answered, escape::Refused>,
) {
    if let Some(asked) = asked {
        log::debug!("{}", EscapeLine { process, asked, answered });
    }
}

/// An escape's line. `code` is the code as sent, and `service`, `subfunction` and `client` are the
/// parts of the one the kernel driver dispatches, which differ for the few codes it renames.
struct EscapeLine<'a> {
    process: u32,
    asked: EscapeAsked,
    answered: &'a Result<Answered, escape::Refused>,
}

impl fmt::Display for EscapeLine<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { process, asked, answered } = self;
        let code = answered.as_ref().ok().map(|answered| answered.code);
        write!(
            f,
            "{PREFIX} escape process={process:#x} length={} wrapped={} code={} service={} subfunction={} \
             client={} input_bytes={} output_bytes={} {} payload={}",
            asked.length,
            bit(asked.framing.wrapped),
            OrDash(asked.framing.code_sent.map(HexNumber)),
            OrDash(code.map(|code| code.service)),
            OrDash(code.map(|code| HexNumber(code.subfunction))),
            OrDash(code.map(|code| code.client)),
            CountText(asked.framing.input),
            CountText(asked.framing.output),
            EscapeAnswer(answered),
            asked.payload
        )
    }
}

/// A payload's byte count: the count, `-` where the buffer ends before it, and a mark where the
/// buffer hasn't that many bytes after it.
struct CountText(Count);

impl fmt::Display for CountText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Count::Missing => f.write_str("-"),
            Count::Fits(count) => write!(f, "{count}"),
            Count::PastEnd(count) => write!(f, "{count}(past-end)"),
        }
    }
}

/// How an escape was answered, as `answer=`, with why for one that couldn't be read.
struct EscapeAnswer<'a>(&'a Result<Answered, escape::Refused>);

impl fmt::Display for EscapeAnswer<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Ok(answered) if answered.done => f.write_str("answer=done"),
            Ok(answered) if answered.code.needed_by_the_guest() => f.write_str("answer=needed-but-misshaped"),
            Ok(_) => f.write_str("answer=failed"),
            Err(refused) => write!(f, "answer=unreadable why=\"{}\"", refused.0),
        }
    }
}

/// Logs an adapter query this backend was offered, and what came of it: `answer` is the status it
/// answered with, or `None` for a query it left to the core. Then dumps the data that came with it.
pub fn query(query: &VendorQuery<'_>, answer: Option<Status>) {
    // The core reads a registry lookup itself and logs the name it finds no value for, and a guest
    // makes them by the hundred thousand as it starts, so one left to the core gets nothing here.
    if !watching() || (answer.is_none() && query.kind == AdapterQuery::REGISTRY) {
        return;
    }
    log::debug!("{}", QueryLine { query, answer });
    dump(format_args!("query kind={}", query.kind), query.data);
}

/// A query's line. The program is quoted, as a name can hold a space, and empty when the guest gave
/// none.
struct QueryLine<'a> {
    query: &'a VendorQuery<'a>,
    answer: Option<Status>,
}

impl fmt::Display for QueryLine<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { query, answer } = self;
        write!(
            f,
            "{PREFIX} query kind={} size={} wow64={} program=\"{}\" data_bytes={} ",
            query.kind,
            query.size,
            bit(query.process_is_32_bit),
            query.program,
            query.data.len()
        )?;
        match answer {
            Some(status) => write!(f, "answer=given status={:#x}", status.0)?,
            None => f.write_str("answer=left-to-the-core")?,
        }
        write!(f, " data={}", Hex { bytes: query.data, most: QUERY_BYTES_SHOWN })
    }
}

/// Logs a registry value this backend gives, which nothing else names: the lookup has no line as a
/// query, and the core logs only the names no value was found for. What the guest gets of the value
/// is the core's to say, as it refuses a lookup that asks for another type.
pub fn registry(name: &RegistryName, value: &RegistryValue) {
    log::debug!("{}", RegistryLine { name, value });
}

/// A registry value's line. A driver path has no name the guest spells, and no type to match.
struct RegistryLine<'a> {
    name: &'a RegistryName,
    value: &'a RegistryValue,
}

impl fmt::Display for RegistryLine<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self.name {
            RegistryName::DriverStorePath => "<driver store path>",
            RegistryName::DriverImagePath => "<driver image path>",
            RegistryName::Value(name) => name,
        };
        write!(
            f,
            "{PREFIX} registry name=\"{name}\" type={} bytes={}",
            OrDash(self.value.value_type),
            self.value.bytes.len()
        )
    }
}

/// Logs a submission whose private data was taken: what the check read from it, and the command
/// buffers it names. Whether it runs follows from the line and from any warning after it: one with
/// no buffers, or that may not run, or on a queue that failed, is finished without running. One for
/// a node the card hasn't got has only its warning, as there is no engine family to name.
pub fn submission(work: &Work<'_>, engine_family: u32, submission: &Submission, buffers: &[Ib]) {
    log::debug!("{}", SubmitLine { work, engine_family, submission, buffers });
}

/// Logs a submission whose private data was refused, with how it starts.
pub fn submission_refused(work: &Work<'_>, why: &str) {
    log::debug!("{}", RefusedSubmitLine { work, why });
}

/// How a check of private data came out, as `check=`, with why for data that was refused.
enum Check<'a> {
    Taken,
    /// Taken with nothing checked, as the data is too short to hold what a check reads.
    Unread,
    Refused(&'a str),
}

impl fmt::Display for Check<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Taken => f.write_str("check=taken"),
            Self::Unread => f.write_str("check=unread"),
            Self::Refused(why) => write!(f, "check=refused why=\"{why}\""),
        }
    }
}

/// What the core says of a submission, which both of its lines start with.
struct WorkText<'a>(&'a Work<'a>);

impl fmt::Display for WorkText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let work = self.0;
        let source = match work.source {
            WorkSource::HardwareQueue => "hardware-queue",
            WorkSource::Context => "context",
        };
        write!(
            f,
            "{PREFIX} submit source={source} queue={:#x} node={} hint={:#x} fence_value={} length={}",
            work.queue,
            work.node,
            work.client_hint,
            work.fence_value,
            work.private.len()
        )
    }
}

struct SubmitLine<'a> {
    work: &'a Work<'a>,
    /// amdgpu's `HW_IP_*` behind the node.
    engine_family: u32,
    submission: &'a Submission,
    buffers: &'a [Ib],
}

impl fmt::Display for SubmitLine<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { work, engine_family, submission, buffers } = self;
        write!(
            f,
            "{} {} client={} opcodes=[{}] engine_family={engine_family} space={} buffers=[{}] may_run={} \
             queue_failed={}",
            WorkText(work),
            Check::Taken,
            submission.client,
            Spaced(submission.opcodes.iter()),
            work.space.0,
            Spaced(buffers.iter().map(BufferText)),
            bit(work.may_run),
            bit(work.queue_failed)
        )
    }
}

/// A command buffer, as `address:bytes`.
struct BufferText<'a>(&'a Ib);

impl fmt::Display for BufferText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#x}:{:#x}", self.0.address, self.0.bytes)
    }
}

struct RefusedSubmitLine<'a> {
    work: &'a Work<'a>,
    why: &'a str,
}

impl fmt::Display for RefusedSubmitLine<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { work, why } = self;
        let first = dwords(work.private, REFUSED_DWORDS_SHOWN);
        write!(f, "{} {} first=[{first}]", WorkText(work), Check::Refused(why))
    }
}

/// Logs a new context's private data and what the check made of it, and dumps the data.
pub fn context(process: u32, node: u32, private: &[u8], checked: &Result<Option<Context>, context::Refused>) {
    if !watching() {
        return;
    }
    log::debug!("{}", ContextLine { process, node, private, checked });
    dump(format_args!("context process={process:#x} node={node}"), private);
}

/// A context's line. The two flag dwords are as they came, so a refused context shows them too. The
/// client id and the extension are what the check read, and `-` where it took or read nothing.
struct ContextLine<'a> {
    process: u32,
    node: u32,
    private: &'a [u8],
    checked: &'a Result<Option<Context>, context::Refused>,
}

impl fmt::Display for ContextLine<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { process, node, private, checked } = self;
        let check = match checked {
            Ok(Some(_)) => Check::Taken,
            Ok(None) => Check::Unread,
            Err(refused) => Check::Refused(refused.0),
        };
        let taken = checked.as_ref().ok().copied().flatten();
        let words = context::flag_words(private);
        write!(
            f,
            "{PREFIX} context process={process:#x} node={node} length={} {check} flags={} session_flags={} \
             client_id={} extension={}",
            private.len(),
            OrDash(words.map(|words| HexNumber(words.flags))),
            OrDash(words.map(|words| HexNumber(words.session_flags))),
            OrDash(taken.and_then(|context| context.client_id)),
            OrDash(taken.map(|context| bit(context.has_extension)))
        )
    }
}

/// Dumps the command buffers of work for the video ring, as they were copied out of the guest's
/// pages. Called before the copy is run, so the log has them if the run never comes back.
pub fn video_commands(work: &Work<'_>, copied: &Copied) {
    if !watching() {
        return;
    }
    for (index, buffer) in copied.buffers().enumerate() {
        let bytes: Vec<u8> = buffer.iter().flat_map(|dword| dword.to_le_bytes()).collect();
        let (queue, fence_value) = (work.queue, work.fence_value);
        dump(format_args!("video queue={queue:#x} fence_value={fence_value} buffer={index}"), &bytes);
    }
    // The dump has the guest's message address; the run reads the copy, in the same place as the
    // commands at this offset from the place's start.
    for (guest, offset) in copied.messages() {
        log::debug!(
            "{PREFIX} video queue={:#x} fence_value={} message={guest:#x} copied_to=place+{offset:#x}",
            work.queue,
            work.fence_value
        );
    }
}

/// What a video run's lines name it by: its queue, the fence value the host writes when it has
/// retired, or none for the daemon's own closing, and its space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoRun {
    pub queue: u32,
    pub fence_value: Option<u64>,
    pub space: SpaceId,
}

/// Logs a video run that was sent, or why it wasn't. The buffers are where the daemon's copies
/// are run from.
pub fn video_sent(run: VideoRun, buffers: &[Ib], sent: &io::Result<()>) {
    log::debug!("{}", VideoLine { run, buffers, sent });
}

/// Logs a video run the kernel was seen to have retired, `took` after it was sent.
pub fn video_retired(queue: u32, fence_value: Option<u64>, took: Duration) {
    log::debug!(
        "{PREFIX} video queue={queue:#x} fence_value={} ran=retired took_us={}",
        OrDash(fence_value),
        took.as_micros()
    );
}

/// A video run's line when it is sent.
struct VideoLine<'a> {
    run: VideoRun,
    buffers: &'a [Ib],
    sent: &'a io::Result<()>,
}

impl fmt::Display for VideoLine<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { run, buffers, sent } = self;
        write!(
            f,
            "{PREFIX} video queue={:#x} fence_value={} space={} buffers=[{}] ",
            run.queue,
            OrDash(run.fence_value),
            run.space.0,
            Spaced(buffers.iter().map(BufferText)),
        )?;
        match sent {
            Ok(()) => f.write_str("ran=sent"),
            Err(error) => write!(f, "ran=not-run why=\"{error}\""),
        }
    }
}

/// Logs what the books made of one of a video session's escapes: what was asked, what the guest
/// reads back, and how many sessions are open after it.
pub fn session(process: u32, asked: Asked, outcome: Outcome, open: usize) {
    log::debug!("{}", SessionLine { process, asked, outcome, open });
}

struct SessionLine {
    process: u32,
    asked: Asked,
    outcome: Outcome,
    open: usize,
}

impl fmt::Display for SessionLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { process, asked, outcome, open } = self;
        write!(f, "{PREFIX} session process={process:#x} ")?;
        match asked {
            Asked::Start => f.write_str("asked=start")?,
            Asked::End { session } => write!(f, "asked=end session={session}")?,
            Asked::Throughput { session, engine, change } => {
                let what = match change {
                    Change::Book(_) => "book",
                    Change::Release => "release",
                    Change::Ask => "ask",
                };
                write!(f, "asked={what} session={session} engine={engine}")?;
                if let Change::Book(demand) = change {
                    write!(f, " demand={demand}")?;
                }
            }
        }
        match outcome {
            Outcome::Started { session } => write!(f, " answer=done gave={session}")?,
            Outcome::Full => f.write_str(" answer=failed why=\"no more sessions may be open\"")?,
            Outcome::Ended => f.write_str(" answer=done")?,
            Outcome::NoSuchSession => f.write_str(" answer=failed why=\"no such session is open\"")?,
            Outcome::Throughput { booked, most } => write!(f, " answer=done booked={booked} most={most}")?,
        }
        write!(f, " open={open}")
    }
}

/// Logs a new hardware queue's private data and what the check made of it, and dumps the data.
/// `private` is the guest's data and the padding after it, as the core passes it on.
pub fn queue(queue: u32, serial: u32, private: &[u8], checked: Result<(), hw_queue::Refused>) {
    if !watching() {
        return;
    }
    log::debug!("{}", QueueLine { queue, serial, bytes_with_padding: private.len(), checked });
    dump(format_args!("queue id={queue:#x}"), private);
}

struct QueueLine {
    queue: u32,
    serial: u32,
    bytes_with_padding: usize,
    checked: Result<(), hw_queue::Refused>,
}

impl fmt::Display for QueueLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { queue, serial, bytes_with_padding, checked } = self;
        let check = match checked {
            Ok(()) => Check::Taken,
            Err(refused) => Check::Refused(refused.0),
        };
        write!(
            f,
            "{PREFIX} queue id={queue:#x} serial={serial} bytes_with_padding={bytes_with_padding} {check}"
        )
    }
}

#[cfg(test)]
mod tests;
