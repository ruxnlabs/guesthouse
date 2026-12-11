//! Hardware video for a Windows guest, on unless the daemon is started with `GUESTHOUSE_AMD_VIDEO=0`.
//! With it off nothing here is used, and the guest's driver decodes and encodes on the CPU.
//!
//! With it on the guest is told three things more, and its driver then offers its hardware decoders
//! and its encoder:
//!
//! - a node after the card's others with AMD's number for its first video codec engine, which has
//!   amdgpu's video ring behind it: see [`crate::nodes`];
//! - two dwords in the adapter block: see [`crate::protocol::adapter_info`];
//! - answers to the three escapes of a video session, from the books kept here, as AMD's kernel
//!   driver answers them from its own: see [`crate::protocol::video_escape`].
//!
//! The guest's driver writes its video commands in the form the card's firmware takes, and the
//! daemon runs them as they are, from a copy: see [`crate::video_ib`]. Nothing here reads them.
//!
//! A mistake here costs more than the guest: video work the firmware doesn't take can hang the video
//! ring, amdgpu then resets it, and that reaches every program on the host using the card's video
//! engine. So a person can turn it off for a host where that isn't acceptable.
//!
//! A run isn't waited for. Its doorbell sends it, and the host writes the queue's fence when the
//! kernel says it has retired, as the video ring writes none of its own: see [`crate::video_runs`].
//! So the daemon's message thread goes on serving the guest's graphics and everything else while
//! video work is on the card.
//!
//! The books are a list of the sessions that are open, each with what it has booked on an engine.
//! The guest's driver is told the sum booked on an engine and the most the chip takes, and decides
//! by itself what to make of them: nothing here refuses a session for want of room. The sum is of
//! this guest's sessions alone. What the host's own programs or another machine are decoding isn't
//! in it. A process that ends without ending its sessions has them ended here, so what it booked
//! doesn't stay in the sum.
//!
//! The most a chip takes is fixed by its family, and it is known for those AMD's kernel driver
//! knows, from RDNA1 cards to RDNA4 cards and their APUs. On any other card the
//! switch is refused with a warning, as a made-up number would have the guest's driver plan by it.
//! It is refused too on a card with more than one video instance before VCN 4, as nothing here has
//! looked at what amdgpu reads of work there: see [`most_throughput`].

use crate::info::DeviceInfo;
use crate::protocol::escape::EscapeCode;
use crate::protocol::video_escape::{self, Asked, Change};
use crate::traffic;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt;

/// The daemon's switch for video itself, which is on unless it is [`OFF_VALUE`].
pub const VARIABLE: &str = "GUESTHOUSE_AMD_VIDEO";
/// The value of [`VARIABLE`] that turns video off.
const OFF_VALUE: &str = "0";
/// The one value that turns a video switch on.
const ON: &str = "1";
/// The values that leave it off without a word, as leaving the variable out does.
const OFF: [&str; 2] = ["0", ""];

/// Whether the switch `name` is on, by its value in the daemon's environment. Only [`ON`] turns
/// one on: a switch that can cost the host a reset of its video engine mustn't come on because a
/// variable is there with a value that reads as no. A value that is neither is said in a warning.
pub fn switch_is_on(name: &str, value: Option<&OsStr>) -> bool {
    let Some(value) = value else { return false };
    if value != ON && !OFF.iter().any(|off| value == *off) {
        log::warn!("{name} is {}, which isn't {ON}, so it is left off", value.display());
    }
    value == ON
}

/// Whether video is offered, by [`VARIABLE`]'s value in the daemon's environment: always, unless it
/// is [`OFF_VALUE`]. A value that is neither that nor [`ON`] is said in a warning, and video stays on.
pub fn video_is_on(value: Option<&OsStr>) -> bool {
    let Some(value) = value else { return true };
    if value != ON && value != OFF_VALUE && !value.is_empty() {
        log::warn!("{VARIABLE} is {}, which isn't {OFF_VALUE}, so video stays on", value.display());
    }
    value != OFF_VALUE
}

/// amdgpu's family numbers for the chips whose most throughput AMD's kernel driver knows, which
/// are its own numbers for them too: NV (RDNA1 and RDNA2 cards), GC 11.0.0 (RDNA3 cards), YC
/// (Rembrandt), GC 11.0.1 (Phoenix), GC 10.3.6 (Raphael), GC 11.5.0 (Strix), GC 12.0.0 (RDNA4
/// cards), and the two after it. Van Gogh (144) and Mendocino (151) aren't among them, and AMD's
/// driver answers zero for those, which its encoder reads as having no room.
const KNOWN_FAMILIES: [u32; 9] = [143, 145, 146, 148, 149, 150, 152, 153, 154];
/// The most video work those chips take at once, in macroblocks a second: 1920x1088 at 360 frames
/// a second. AMD's driver gives the same figure for each, not scaled by clocks or instances.
const MOST_THROUGHPUT: u32 = 2_937_600;

/// The first VCN major version whose cards are offered video with more than one instance.
const FIRST_MANY_INSTANCES: u32 = 4;

/// The first session's ID. Zero is never one.
const FIRST_SESSION: u32 = 1;
/// How many sessions a guest may have open. Far more than its programs open, and few enough that a
/// program that starts sessions without end can't have the daemon keep books for them all.
pub const MOST_SESSIONS: usize = 4096;

/// Why a card's video engine isn't offered, in words that follow "but".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotOffered {
    /// amdgpu has no ring for it, as on a card whose video engine is off or has none.
    NoRing,
    /// amdgpu says the card has this many video instances, more than one on a video engine older
    /// than VCN 4 or of a version it wouldn't say, or 0 if it wouldn't say how many.
    Instances(u32),
    /// The most this family of chips takes isn't known.
    UnknownFamily(u32),
}

impl fmt::Display for NotOffered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRing => f.write_str("amdgpu has no video ring ready on this card"),
            Self::Instances(0) => f.write_str(
                "amdgpu didn't say how many video instances this card has, and video needs to know",
            ),
            Self::Instances(count) => write!(
                f,
                "amdgpu says this card has {count} video instances, and video is offered on a card with more \
                 than one only from VCN {FIRST_MANY_INSTANCES} on"
            ),
            Self::UnknownFamily(family) => write!(
                f,
                "how much video work this card's chip takes isn't known (amdgpu's family {family}; it is known \
                 for {KNOWN_FAMILIES:?})"
            ),
        }
    }
}

/// The most video work the card's chip takes at once, in macroblocks a second, which the guest's
/// driver has to be told. A card with no answer is one whose video engine isn't offered.
///
/// A card with more than one video instance gets it from VCN 4 on, such as an RX 7900 XTX's two
/// VCN 4.0.0. On a chip with a second instance, amdgpu reads more than the command buffer for work
/// it puts on that instance: it follows the decode message the commands name and maps that with the
/// CPU too, and the daemon copies the message for it, as it does the commands: see
/// [`crate::video_message`]. That is from reading amdgpu's VCN 4.0 code; VCN 4.0.5 and 5.0.0 read
/// nothing there. Before VCN 4 the video engine has no single ring for decode and encode, and what
/// amdgpu reads of work there wasn't looked at, so a card of more than one instance gets none.
/// The count is asked of the card rather than taken from its family, as each of amdgpu's family
/// numbers covers several chips. The guest is told of one instance in any case, as the daemon gives
/// it one node, and amdgpu spreads the work over the instances itself.
pub fn most_throughput(info: &DeviceInfo) -> Result<u32, NotOffered> {
    if !info.video_ring {
        return Err(NotOffered::NoRing);
    }
    let many_allowed = info.video_version.0 >= FIRST_MANY_INSTANCES;
    if info.video_instances == 0 || (info.video_instances > 1 && !many_allowed) {
        return Err(NotOffered::Instances(info.video_instances));
    }
    match info.family {
        family if KNOWN_FAMILIES.contains(&family) => Ok(MOST_THROUGHPUT),
        family => Err(NotOffered::UnknownFamily(family)),
    }
}

/// One open session: whose it is, and the engine and demand it has booked, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Session {
    process: u32,
    booked: Option<(u32, u32)>,
}

/// How one of the three escapes came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// A session was started under this ID.
    Started { session: u32 },
    /// As many sessions as a guest may have are open, so none was started.
    Full,
    /// The session was ended, and what it had booked taken off.
    Ended,
    /// The escape named a session that isn't open, so nothing was changed. What AMD's driver
    /// answers then isn't known. Here it fails, as nothing was done for it.
    NoSuchSession,
    /// The engine's sum after any change, and the most the chip takes.
    Throughput { booked: u32, most: u32 },
}

impl Outcome {
    /// Whether the escape is answered as done.
    pub fn done(&self) -> bool {
        matches!(self, Self::Started { .. } | Self::Ended | Self::Throughput { .. })
    }
}

/// The books of a guest's video sessions. See the module documentation.
#[derive(Debug)]
pub struct Sessions {
    most: u32,
    /// The ID the next session is given, if no open session has it.
    next: u32,
    open: HashMap<u32, Session>,
    /// Whether it has been said that no more sessions may be open. A guest can ask again without
    /// end, so it is said once.
    said_full: bool,
}

impl Sessions {
    /// Empty books for a chip that takes `most` macroblocks a second.
    pub fn new(most: u32) -> Self {
        Self { most, next: FIRST_SESSION, open: HashMap::new(), said_full: false }
    }

    /// Answers one of the three escapes from `process` in its payload, and says whether it did.
    /// False, with nothing written, for any other escape, for one of the three that isn't shaped as
    /// the guest's driver sends it, and for one that can't be done.
    pub fn answer(&mut self, process: u32, code: EscapeCode, payload: &mut [u8]) -> bool {
        let Some(asked) = video_escape::read(code, payload) else {
            return false;
        };
        let outcome = self.settle(process, asked);
        match outcome {
            Outcome::Started { session } => video_escape::give_session(payload, session),
            Outcome::Throughput { booked, most } => video_escape::give_throughput(payload, booked, most),
            Outcome::Full if !self.said_full => {
                self.said_full = true;
                log::warn!(
                    "a guest program asked for a video session with {MOST_SESSIONS} open, which is as many \
                     as a guest may have, so it gets none. This is said once"
                );
            }
            Outcome::Full | Outcome::Ended | Outcome::NoSuchSession => {}
        }
        traffic::session(process, asked, outcome, self.open.len());
        outcome.done()
    }

    /// Changes the books by what was asked, and says what the answer is.
    fn settle(&mut self, process: u32, asked: Asked) -> Outcome {
        match asked {
            Asked::Start if self.open.len() >= MOST_SESSIONS => Outcome::Full,
            Asked::Start => {
                let session = self.unused_id();
                self.open.insert(session, Session { process, booked: None });
                Outcome::Started { session }
            }
            Asked::End { session } => match self.open.remove(&session) {
                Some(_) => Outcome::Ended,
                None => Outcome::NoSuchSession,
            },
            Asked::Throughput { session, engine, change } => {
                let booked = match change {
                    Change::Book(demand) => Some((engine, demand)),
                    Change::Release => None,
                    // Asked before a session is started too, so it names none.
                    Change::Ask => return self.throughput_of(engine),
                };
                let Some(open) = self.open.get_mut(&session) else {
                    return Outcome::NoSuchSession;
                };
                // A session books for itself once. Booking again takes the place of what it had.
                open.booked = booked;
                self.throughput_of(engine)
            }
        }
    }

    fn throughput_of(&self, engine: u32) -> Outcome {
        Outcome::Throughput { booked: self.booked_on(engine), most: self.most }
    }

    /// What the open sessions have booked on an engine, all processes together. It stops at the
    /// most a dword holds, which only a guest sending made-up demands reaches.
    fn booked_on(&self, engine: u32) -> u32 {
        let on_engine = self.open.values().filter_map(|session| session.booked);
        let sum: u64 = on_engine.filter(|&(on, _)| on == engine).map(|(_, demand)| u64::from(demand)).sum();
        u32::try_from(sum).unwrap_or(u32::MAX)
    }

    /// The next ID in the count that no open session has, and never zero. The count starts over
    /// after the last a dword holds.
    fn unused_id(&mut self) -> u32 {
        loop {
            let id = self.next;
            self.next = id.checked_add(1).unwrap_or(FIRST_SESSION);
            if !self.open.contains_key(&id) {
                return id;
            }
        }
    }

    /// A process has ended, however it ended, so its sessions have, and what they booked is taken
    /// off. Its driver sends nothing for them when the process is killed.
    pub fn process_gone(&mut self, process: u32) {
        let before = self.open.len();
        self.open.retain(|_, session| session.process != process);
        let ended = before - self.open.len();
        if ended > 0 {
            log::debug!("ended {ended} video sessions process {process:#x} left open");
        }
    }

    /// The guest has restarted, so none of its sessions are open. The count of IDs goes on.
    pub fn all_gone(&mut self) {
        self.open.clear();
    }
}

/// How many contexts each guest process has on the video node. A process whose last one goes can
/// run no more video work, so its sessions are over: see [`Sessions::process_gone`].
#[derive(Debug, Default)]
pub struct Contexts(HashMap<u32, u32>);

impl Contexts {
    /// A context on the video node was made for `process`.
    pub fn made(&mut self, process: u32) {
        *self.0.entry(process).or_default() += 1;
    }

    /// One of `process`'s contexts on the video node has gone. True when it was the last.
    pub fn gone(&mut self, process: u32) -> bool {
        let Some(count) = self.0.get_mut(&process) else { return false };
        *count -= 1;
        let last = *count == 0;
        if last {
            self.0.remove(&process);
        }
        last
    }

    /// The process has ended, and its contexts with it.
    pub fn process_gone(&mut self, process: u32) {
        self.0.remove(&process);
    }

    /// The guest has restarted.
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::video_escape::tests::{
        CODEC_ENGINE, answered, end, session_given, start, throughput,
    };

    const PROCESS: u32 = 0x4000_0002;
    const OTHER_PROCESS: u32 = 0x4000_0006;
    const MOST: u32 = MOST_THROUGHPUT;

    #[test]
    fn only_one_turns_a_switch_on_and_any_other_word_is_said() {
        let is_on = |value: Option<&str>| switch_is_on(VARIABLE, value.map(OsStr::new));
        assert!(is_on(Some("1")));
        let lines = crate::watch::lines::logged(|| {
            assert!(!is_on(None) && !is_on(Some("0")) && !is_on(Some("")));
        });
        assert!(lines.is_empty(), "{lines:?}");
        let lines = crate::watch::lines::logged(|| {
            assert!(!is_on(Some("yes")) && !is_on(Some("01")) && !is_on(Some(" 1")));
        });
        let warnings = crate::watch::lines::at(log::Level::Warn, &lines);
        assert_eq!(warnings.len(), 3, "{lines:?}");
        assert_eq!(warnings[0], "GUESTHOUSE_AMD_VIDEO is yes, which isn't 1, so it is left off");
    }

    #[test]
    fn video_is_on_unless_its_switch_is_zero_and_any_other_word_is_said() {
        let is_on = |value: Option<&str>| video_is_on(value.map(OsStr::new));
        let lines = crate::watch::lines::logged(|| {
            assert!(is_on(None) && is_on(Some("1")) && is_on(Some("")));
            assert!(!is_on(Some("0")));
        });
        assert!(lines.is_empty(), "{lines:?}");
        let lines = crate::watch::lines::logged(|| assert!(is_on(Some("no"))));
        let warnings = crate::watch::lines::at(log::Level::Warn, &lines);
        assert_eq!(warnings, ["GUESTHOUSE_AMD_VIDEO is no, which isn't 0, so video stays on"]);
    }

    fn card(family: u32, video_ring: bool) -> DeviceInfo {
        DeviceInfo { family, video_ring, video_instances: 1, ..DeviceInfo::default() }
    }

    #[test]
    fn the_most_a_chip_takes_is_given_for_the_families_amds_driver_knows_only() {
        // Phoenix and Strix, where it was first tried, an RDNA4 card such as the R9700, Raphael's
        // 610M, and the RDNA1 to RDNA3 cards.
        for family in [148, 150, 152, 149, 143, 145, 146, 153, 154] {
            assert_eq!(most_throughput(&card(family, true)), Ok(2_937_600), "family {family}");
        }
        // 1080p, which is 1088 lines of macroblocks, 360 times a second.
        assert_eq!(MOST_THROUGHPUT, (1920 / 16) * (1088 / 16) * 360);
        // Before NV, Van Gogh, Mendocino, and past the list.
        for family in [0, 141, 142, 144, 147, 151, 155] {
            assert_eq!(most_throughput(&card(family, true)), Err(NotOffered::UnknownFamily(family)));
        }
    }

    #[test]
    fn a_card_with_no_video_ring_is_not_offered_whatever_its_family() {
        assert_eq!(most_throughput(&card(148, false)), Err(NotOffered::NoRing));
        assert_eq!(most_throughput(&card(151, false)), Err(NotOffered::NoRing));
    }

    #[test]
    fn a_card_with_more_than_one_video_instance_is_offered_from_vcn_4_on() {
        // An RX 7900 XTX: GC 11.0.0, two VCN 4.0.0. And an RDNA4 card with two, if there is one.
        for (family, version) in [(145, (4, 0)), (152, (5, 0)), (150, (4, 0))] {
            for count in [2, 4] {
                let info =
                    DeviceInfo { video_instances: count, video_version: version, ..card(family, true) };
                assert_eq!(most_throughput(&info), Ok(MOST_THROUGHPUT), "family {family}, {count} instances");
            }
        }
        // An RX 6900 XT's two VCN 3.0, and a card that won't say its version.
        for version in [(3, 0), (0, 0)] {
            let info = DeviceInfo { video_instances: 2, video_version: version, ..card(143, true) };
            assert_eq!(most_throughput(&info), Err(NotOffered::Instances(2)), "{version:?}");
        }
        // Two instances doesn't make a family known.
        let info = DeviceInfo { video_instances: 2, video_version: (4, 0), ..card(151, true) };
        assert_eq!(most_throughput(&info), Err(NotOffered::UnknownFamily(151)));
    }

    #[test]
    fn a_card_that_wont_say_its_video_instances_is_not_offered_whatever_its_family() {
        for family in [148, 150, 152, 151] {
            let info = DeviceInfo { video_instances: 0, video_version: (5, 0), ..card(family, true) };
            assert_eq!(most_throughput(&info), Err(NotOffered::Instances(0)));
        }
        // No ring is said first, as it is the plainer reason.
        assert_eq!(
            most_throughput(&DeviceInfo { video_instances: 2, ..card(148, false) }),
            Err(NotOffered::NoRing)
        );
    }

    #[test]
    fn why_a_card_is_not_offered_reads_on_from_but() {
        assert_eq!(NotOffered::NoRing.to_string(), "amdgpu has no video ring ready on this card");
        assert_eq!(
            NotOffered::Instances(2).to_string(),
            "amdgpu says this card has 2 video instances, and video is offered on a card with more than one only \
             from VCN 4 on"
        );
        assert_eq!(
            NotOffered::Instances(0).to_string(),
            "amdgpu didn't say how many video instances this card has, and video needs to know"
        );
        assert_eq!(
            NotOffered::UnknownFamily(151).to_string(),
            "how much video work this card's chip takes isn't known (amdgpu's family 151; it is known for [143, \
             145, 146, 148, 149, 150, 152, 153, 154])"
        );
    }

    /// Starts a session through its escape, and returns the ID the guest reads back.
    fn started(sessions: &mut Sessions, process: u32) -> u32 {
        let (code, mut payload) = start();
        assert!(sessions.answer(process, code, &mut payload));
        session_given(&payload)
    }

    /// Sends a throughput escape, and returns the sum and the most the guest reads back, or `None`
    /// for one answered as failed, with its answer's block as it came.
    fn asked(sessions: &mut Sessions, session: u32, change: Change) -> Option<(u32, u32)> {
        let (code, mut payload) = throughput(session, change);
        let before = payload.clone();
        if sessions.answer(PROCESS, code, &mut payload) {
            return Some(answered(&payload));
        }
        assert_eq!(payload, before, "a failed escape was written to");
        None
    }

    fn ended(sessions: &mut Sessions, session: u32) -> bool {
        let (code, mut payload) = end(session);
        let before = payload.clone();
        let done = sessions.answer(PROCESS, code, &mut payload);
        assert_eq!(payload, before, "the end of a session writes nothing back");
        done
    }

    #[test]
    fn sessions_are_numbered_from_one_and_an_ended_one_is_forgotten() {
        let mut sessions = Sessions::new(MOST);
        assert_eq!(started(&mut sessions, PROCESS), 1);
        assert_eq!(started(&mut sessions, PROCESS), 2);
        assert!(ended(&mut sessions, 1));
        assert!(!ended(&mut sessions, 1), "it was forgotten");
        // The count goes on: an ID isn't given again while the count hasn't come round.
        assert_eq!(started(&mut sessions, OTHER_PROCESS), 3);
    }

    #[test]
    fn the_count_comes_round_past_zero_and_past_the_sessions_still_open() {
        let mut sessions = Sessions::new(MOST);
        assert_eq!(started(&mut sessions, PROCESS), 1);
        sessions.next = u32::MAX;
        assert_eq!(started(&mut sessions, PROCESS), u32::MAX);
        assert_eq!(started(&mut sessions, PROCESS), 2, "not zero, and not the one still open");
    }

    #[test]
    fn asking_changes_nothing_and_needs_no_session() {
        let mut sessions = Sessions::new(MOST);
        assert_eq!(asked(&mut sessions, 0, Change::Ask), Some((0, MOST)));
        let session = started(&mut sessions, PROCESS);
        assert_eq!(asked(&mut sessions, session, Change::Book(209_635)), Some((209_635, MOST)));
        assert_eq!(asked(&mut sessions, 0, Change::Ask), Some((209_635, MOST)));
        assert_eq!(asked(&mut sessions, 77, Change::Ask), Some((209_635, MOST)));
    }

    #[test]
    fn the_sum_is_of_every_open_session_and_a_release_takes_one_sessions_demand_off() {
        let mut sessions = Sessions::new(MOST);
        let first = started(&mut sessions, PROCESS);
        let second = started(&mut sessions, OTHER_PROCESS);
        assert_eq!(asked(&mut sessions, first, Change::Book(209_635)), Some((209_635, MOST)));
        assert_eq!(asked(&mut sessions, second, Change::Book(832_377)), Some((1_042_012, MOST)));
        assert_eq!(asked(&mut sessions, first, Change::Release), Some((832_377, MOST)));
        assert_eq!(
            asked(&mut sessions, first, Change::Release),
            Some((832_377, MOST)),
            "nothing left to take"
        );
        assert_eq!(asked(&mut sessions, second, Change::Release), Some((0, MOST)));
    }

    #[test]
    fn a_session_that_books_again_has_its_new_demand_in_the_sum_once() {
        let mut sessions = Sessions::new(MOST);
        let session = started(&mut sessions, PROCESS);
        assert_eq!(asked(&mut sessions, session, Change::Book(100)), Some((100, MOST)));
        assert_eq!(asked(&mut sessions, session, Change::Book(250)), Some((250, MOST)));
    }

    #[test]
    fn nothing_is_refused_for_want_of_room_and_the_sum_stops_at_a_dwords_most() {
        let mut sessions = Sessions::new(MOST);
        let first = started(&mut sessions, PROCESS);
        let second = started(&mut sessions, PROCESS);
        assert_eq!(asked(&mut sessions, first, Change::Book(MOST)), Some((MOST, MOST)));
        assert_eq!(asked(&mut sessions, second, Change::Book(1)), Some((MOST + 1, MOST)));
        assert_eq!(asked(&mut sessions, first, Change::Book(u32::MAX)), Some((u32::MAX, MOST)));
    }

    #[test]
    fn each_engine_has_a_sum_of_its_own() {
        const ENGINE_AT: usize = 0x0C;
        let mut sessions = Sessions::new(MOST);
        let session = started(&mut sessions, PROCESS);
        assert_eq!(asked(&mut sessions, session, Change::Book(500)), Some((500, MOST)));
        let (code, mut payload) = throughput(0, Change::Ask);
        payload[ENGINE_AT..ENGINE_AT + 4].copy_from_slice(&(CODEC_ENGINE + 7).to_le_bytes());
        assert!(sessions.answer(PROCESS, code, &mut payload));
        assert_eq!(answered(&payload), (0, MOST));
    }

    #[test]
    fn booking_or_releasing_for_a_session_that_is_not_open_fails_and_changes_nothing() {
        let mut sessions = Sessions::new(MOST);
        let session = started(&mut sessions, PROCESS);
        assert_eq!(asked(&mut sessions, session, Change::Book(100)), Some((100, MOST)));
        // Zero is what a guest sends that was never given an ID.
        for unknown in [0, session + 1] {
            assert_eq!(asked(&mut sessions, unknown, Change::Book(50)), None);
            assert_eq!(asked(&mut sessions, unknown, Change::Release), None);
        }
        assert_eq!(asked(&mut sessions, 0, Change::Ask), Some((100, MOST)));
    }

    #[test]
    fn ending_a_session_takes_off_what_it_still_had_booked() {
        let mut sessions = Sessions::new(MOST);
        let session = started(&mut sessions, PROCESS);
        asked(&mut sessions, session, Change::Book(100)).unwrap();
        assert!(ended(&mut sessions, session));
        assert_eq!(asked(&mut sessions, 0, Change::Ask), Some((0, MOST)));
        assert_eq!(asked(&mut sessions, session, Change::Book(100)), None, "it is over");
    }

    #[test]
    fn a_process_that_ends_without_a_word_leaves_nothing_in_the_sum() {
        let mut sessions = Sessions::new(MOST);
        let killed = [started(&mut sessions, PROCESS), started(&mut sessions, PROCESS)];
        let kept = started(&mut sessions, OTHER_PROCESS);
        asked(&mut sessions, killed[0], Change::Book(100)).unwrap();
        asked(&mut sessions, killed[1], Change::Book(200)).unwrap();
        assert_eq!(asked(&mut sessions, kept, Change::Book(400)), Some((700, MOST)));

        sessions.process_gone(PROCESS);
        assert_eq!(asked(&mut sessions, 0, Change::Ask), Some((400, MOST)));
        assert!(!ended(&mut sessions, killed[0]) && !ended(&mut sessions, killed[1]));
        assert!(ended(&mut sessions, kept), "another process's session is left open");
        sessions.process_gone(PROCESS);
    }

    #[test]
    fn a_process_whose_last_video_context_goes_is_told_so_once() {
        let mut contexts = Contexts::default();
        contexts.made(PROCESS);
        contexts.made(PROCESS);
        contexts.made(OTHER_PROCESS);
        assert!(!contexts.gone(PROCESS), "it has another");
        assert!(contexts.gone(PROCESS));
        assert!(!contexts.gone(PROCESS), "none was left to go");
        contexts.process_gone(OTHER_PROCESS);
        assert!(!contexts.gone(OTHER_PROCESS));
        contexts.made(PROCESS);
        contexts.clear();
        assert!(!contexts.gone(PROCESS));
    }

    #[test]
    fn a_process_that_drops_its_video_contexts_without_ending_its_sessions_leaves_nothing_booked() {
        // What the backend does when a process's last context on the video node goes.
        let mut sessions = Sessions::new(MOST);
        let mut contexts = Contexts::default();
        contexts.made(PROCESS);
        let dropped = started(&mut sessions, PROCESS);
        asked(&mut sessions, dropped, Change::Book(209_635)).unwrap();
        let kept = started(&mut sessions, OTHER_PROCESS);
        asked(&mut sessions, kept, Change::Book(100)).unwrap();
        if contexts.gone(PROCESS) {
            sessions.process_gone(PROCESS);
        }
        assert_eq!(asked(&mut sessions, 0, Change::Ask), Some((100, MOST)));
        assert!(!ended(&mut sessions, dropped), "it was ended already");
        assert!(ended(&mut sessions, kept));
    }

    #[test]
    fn a_guest_that_restarts_has_no_sessions_and_its_new_ones_get_new_ids() {
        let mut sessions = Sessions::new(MOST);
        let session = started(&mut sessions, PROCESS);
        asked(&mut sessions, session, Change::Book(100)).unwrap();
        sessions.all_gone();
        assert_eq!(asked(&mut sessions, 0, Change::Ask), Some((0, MOST)));
        assert!(!ended(&mut sessions, session));
        assert_eq!(started(&mut sessions, PROCESS), session + 1);
    }

    #[test]
    fn a_guest_gets_no_more_sessions_than_it_may_have_open() {
        let mut sessions = Sessions::new(MOST);
        let all: Vec<u32> = (0..MOST_SESSIONS).map(|_| started(&mut sessions, PROCESS)).collect();
        let (code, mut payload) = start();
        let before = payload.clone();
        let lines = crate::watch::lines::logged(|| {
            for _ in 0..3 {
                assert!(!sessions.answer(PROCESS, code, &mut payload));
            }
        });
        assert_eq!(payload, before);
        // A guest can ask as often as it likes, and the log hears of it once.
        assert_eq!(crate::watch::lines::at(log::Level::Warn, &lines).len(), 1, "{lines:?}");
        assert!(ended(&mut sessions, all[0]));
        assert_eq!(started(&mut sessions, PROCESS), MOST_SESSIONS as u32 + 1);
    }

    #[test]
    fn another_escape_and_a_misshaped_one_are_left_for_someone_else() {
        let mut sessions = Sessions::new(MOST);
        let (code, mut payload) = start();
        let other = EscapeCode { subfunction: 0x86, ..code };
        assert!(!sessions.answer(PROCESS, other, &mut payload));
        payload.pop();
        assert!(!sessions.answer(PROCESS, code, &mut payload));
        assert_eq!(started(&mut sessions, PROCESS), 1, "neither started a session");
    }
}
