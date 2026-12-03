//! One viewer's connection: become ghkms's presenter, and for each commit tell the host which buffer
//! is on screen, sharing each buffer once; give ghkms back what the host releases; follow the
//! window's size; send the cursor's picture and place; put the viewer's keyboard and pointer into
//! the guest ([`crate::uinput`]). Ends when the host goes.

use crate::dxg::Dxg;
use crate::ghkms::{BUFFER_D3D12, BUFFER_MEMORY, Ghkms, Plane};
use crate::hotspot::Hotspot;
use crate::ring::{Held, Ring, Shown, Step};
use crate::uinput::Injector;
use crate::vsock::Stream;
use guesthouse_frames_core::input::Input;
use guesthouse_frames_core::timing::Samples;
use guesthouse_frames_core::wire::{CursorImage, Handles, Packet, Reassembly};
use guesthouse_frames_core::{
    Colour, CursorMove, CursorShape, Descriptor, Format, Frame, Message, Ring as RingMessage,
};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Instant;

/// What is known of the screen as the host last heard it.
struct Screen {
    ring: Ring,
    /// Each buffer's dxg fd, kept so a new ring can share it again, and so a buffer the host
    /// holds stays alive while it does.
    files: HashMap<u64, OwnedFd>,
    /// The frames the host hasn't given back.
    held: Held,
    /// The device the buffers open on, found with the first one.
    device: Option<usize>,
    sequence: u64,
    blank: bool,
    cursor_wanted: bool,
    /// The cursor last sent: its buffer and hotspot. A compositor swaps between a few cursor
    /// buffers, so a change of either is a new picture.
    cursor_sent: Option<(u64, (u32, u32))>,
    hotspot: Hotspot,
    /// The first pointer move put in that the compositor hasn't yet shown, and how long each took
    /// to reach a commit (the cursor plane moved), logged every few seconds.
    moved_at: Option<Instant>,
    to_commit: Samples,
    reported: Instant,
    cursor_shapes: u32,
    cursor_at: Option<(i32, i32)>,
    /// The mode's size, which the pointer's position is in.
    size: (u32, u32),
    input: Option<Injector>,
}

/// Serves one viewer until it goes, or until a newer one waits on `newer` (the listener), which then
/// takes over: a viewer the person closed may not have said so yet, and a second Open screen
/// would otherwise wait behind it (seen).
pub fn serve(ghkms: &Ghkms, devices: &[Dxg], mut stream: Stream, newer: RawFd) -> io::Result<()> {
    // Nothing is shared until the host has spoken: the host's viewer registers as the VM's display
    // process before it sends anything, and a share before that fails on the host (-22, c0000001).
    // The service connects and hands the socket to a viewer that starts after, so the first commit
    // came about 60 ms too early (seen 2026-12-03).
    if !wait_for_host(&stream, newer)? {
        eprintln!("presenter: a newer viewer came first");
        return Ok(());
    }
    // SAFETY: an eventfd this owns.
    let event =
        unsafe { OwnedFd::from_raw_fd(check(libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK))?) };
    ghkms.present(event.as_raw_fd(), 0)?;
    let result = run(ghkms, devices, &mut stream, &event, newer);
    ghkms.stop_presenting();
    result
}

/// Waits until the host has sent something or gone, reading nothing: true; or false when a newer
/// viewer comes first.
fn wait_for_host(stream: &Stream, newer: RawFd) -> io::Result<bool> {
    loop {
        let mut watched = [
            libc::pollfd { fd: stream.raw(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: newer, events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: two pollfds of our own.
        if unsafe { libc::poll(watched.as_mut_ptr(), 2, -1) } >= 0 {
            return Ok(watched[0].revents != 0 || watched[1].revents == 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 { Err(io::Error::last_os_error()) } else { Ok(result) }
}

fn run(ghkms: &Ghkms, devices: &[Dxg], stream: &mut Stream, event: &OwnedFd, newer: RawFd) -> io::Result<()> {
    let mut screen = Screen {
        ring: Ring::default(),
        files: HashMap::new(),
        held: Held::default(),
        device: None,
        sequence: 0,
        blank: false,
        cursor_wanted: false,
        cursor_sent: None,
        hotspot: Hotspot::default(),
        moved_at: None,
        to_commit: Samples::default(),
        reported: Instant::now(),
        cursor_shapes: 0,
        cursor_at: None,
        size: (0, 0),
        input: Injector::new()
            .inspect_err(|error| eprintln!("presenter: no keyboard or pointer for the viewer: {error}"))
            .ok(),
    };
    let result = serve_screen(ghkms, devices, stream, event, newer, &mut screen);
    if let Some(input) = &mut screen.input {
        input.release_all();
    }
    result
}

fn serve_screen(
    ghkms: &Ghkms,
    devices: &[Dxg],
    stream: &mut Stream,
    event: &OwnedFd,
    newer: RawFd,
    screen: &mut Screen,
) -> io::Result<()> {
    let mut incoming = Reassembly::default();
    let mut bytes = vec![0u8; 64 * 1024];
    loop {
        let mut watched = [
            libc::pollfd { fd: event.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: stream.raw(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: newer, events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: three pollfds of our own.
        let timeout = screen.hotspot.wait(Instant::now()).map_or(1000, |left| left.as_millis() as i32 + 1);
        if unsafe { libc::poll(watched.as_mut_ptr(), 3, timeout) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if watched[2].revents != 0 {
            eprintln!("presenter: a newer viewer came, which takes over");
            return Ok(());
        }
        if screen.reported.elapsed() >= std::time::Duration::from_secs(5) {
            screen.reported = Instant::now();
            if let Some(summary) = screen.to_commit.take() {
                eprintln!("presenter: pointer move to the compositor's commit: {summary}");
            }
        }
        if watched[1].revents != 0 {
            let read = stream.read(&mut bytes)?;
            if read == 0 {
                return Ok(());
            }
            incoming.feed(&bytes[..read]);
            while let Some(packet) = incoming.take().map_err(io::Error::other)? {
                from_host(ghkms, screen, packet)?;
            }
        }
        if watched[0].revents != 0 {
            let mut count = 0u64;
            // SAFETY: an eventfd's counter is eight bytes.
            unsafe { libc::read(event.as_raw_fd(), (&raw mut count).cast(), 8) };
            let packets = commit(ghkms, devices, screen)?;
            for packet in packets {
                stream.write_all(&packet.encode())?;
            }
        } else if screen.cursor_wanted && screen.cursor_at.is_some() {
            // No commit, but the pointer may have settled: the cursor again, if its hotspot changed.
            let scanout = ghkms.scanout()?;
            let packets = cursor(ghkms, screen, &scanout.cursor);
            ghkms.close(scanout.primary.handle);
            ghkms.close(scanout.cursor.handle);
            for packet in packets {
                stream.write_all(&packet.encode())?;
            }
        }
    }
}

fn from_host(ghkms: &Ghkms, screen: &mut Screen, packet: Packet) -> io::Result<()> {
    match packet {
        Packet::Message(Message::Release(release)) => {
            if let Some(buffer) = screen.held.released(release.generation, release.slot) {
                ghkms.release(buffer)?;
                if !screen.ring.has(buffer) && !screen.held.holds(buffer) {
                    // The host is done with a buffer no longer in the ring: it may go now.
                    screen.files.remove(&buffer);
                }
            }
        }
        Packet::Message(Message::CursorWanted) => {
            screen.cursor_wanted = true;
            screen.cursor_sent = None;
        }
        Packet::Mode(mode) => {
            let refresh = mode.refresh_millihertz.div_ceil(1000);
            if let Err(error) = ghkms.mode(mode.width, mode.height, refresh) {
                eprintln!("presenter: the screen can't be {}x{}: {error}", mode.width, mode.height);
            }
        }
        Packet::Input(input) => {
            if let Input::MoveTo { x, y } = input {
                let now = Instant::now();
                screen.hotspot.pointer_moved((x, y), now);
                screen.moved_at.get_or_insert(now);
            }
            if let Some(injector) = &mut screen.input {
                injector.take(input, screen.size);
            }
        }
        Packet::Message(Message::Hello(_)) => {}
        other => return Err(io::Error::other(format!("the host sent what only a guest sends: {other:?}"))),
    }
    Ok(())
}

/// What a commit means for the host.
fn commit(ghkms: &Ghkms, devices: &[Dxg], screen: &mut Screen) -> io::Result<Vec<Packet>> {
    let scanout = ghkms.scanout()?;
    screen.size = (scanout.width, scanout.height);
    let mut packets = Vec::new();
    let primary = scanout.primary;
    if primary.kind == BUFFER_D3D12 {
        screen.blank = false;
        packets.extend(frame(ghkms, devices, screen, &primary)?);
    } else if !screen.blank {
        screen.blank = true;
        packets.push(Packet::NoPicture);
    }
    if screen.cursor_wanted {
        packets.extend(cursor(ghkms, screen, &scanout.cursor));
    }
    ghkms.close(primary.handle);
    ghkms.close(scanout.cursor.handle);
    Ok(packets)
}

fn frame(ghkms: &Ghkms, devices: &[Dxg], screen: &mut Screen, plane: &Plane) -> io::Result<Vec<Packet>> {
    let shown = Shown {
        buffer_id: plane.buffer_id,
        width: plane.width,
        height: plane.height,
        pitch: plane.pitch,
        format: plane.format,
        modifier: plane.modifier,
    };
    if let Entry::Vacant(entry) = screen.files.entry(plane.buffer_id) {
        entry.insert(ghkms.export(plane.handle)?);
    }
    let mut packets = Vec::new();
    let (generation, slot) = match screen.ring.shown(shown) {
        Step::Show { generation, slot } => (generation, slot),
        Step::NewRing { generation, buffers, slot } => {
            let mut handles = Vec::new();
            for buffer in &buffers {
                handles.push(share(devices, screen, buffer.buffer_id)?);
            }
            let ring = RingMessage { generation, slots: buffers.len() as u32, size: shown.size() };
            packets.push(Packet::Message(Message::Ring(ring)));
            packets.push(Packet::Handles(Handles { generation, handles }));
            // Buffers that left the ring go, unless the host still holds a frame of one.
            let held = &screen.held;
            screen
                .files
                .retain(|id, _| buffers.iter().any(|buffer| buffer.buffer_id == *id) || held.holds(*id));
            (generation, slot)
        }
    };
    screen.sequence += 1;
    screen.held.sent(generation, slot, plane.buffer_id);
    let format = Format { fourcc: plane.format, modifier: plane.modifier };
    let descriptor = Descriptor {
        width: plane.width,
        height: plane.height,
        stride: plane.pitch,
        offset: 0,
        format,
        colour: Colour::SRGB,
    };
    packets.push(Packet::Message(Message::Frame(Frame {
        generation,
        slot,
        sequence: screen.sequence,
        descriptor,
    })));
    Ok(packets)
}

/// Shares a buffer with the host, on the device it opens on.
fn share(devices: &[Dxg], screen: &mut Screen, buffer_id: u64) -> io::Result<u64> {
    let file = screen.files.get(&buffer_id).ok_or_else(|| io::Error::other("a buffer with no file"))?;
    if let Some(index) = screen.device {
        return devices[index].share(file.as_fd());
    }
    let mut last = io::Error::other("no adapter in this guest");
    for (index, device) in devices.iter().enumerate() {
        match device.share(file.as_fd()) {
            Ok(handle) => {
                screen.device = Some(index);
                eprintln!("presenter: buffers open on the adapter with LUID {:#x}", device.adapter_luid);
                return Ok(handle);
            }
            Err(error) => last = error,
        }
    }
    Err(last)
}

fn cursor(ghkms: &Ghkms, screen: &mut Screen, plane: &Plane) -> Vec<Packet> {
    let mut packets = Vec::new();
    let visible = plane.kind == BUFFER_MEMORY;
    let now = Instant::now();
    if visible {
        screen.hotspot.placed((plane.x, plane.y), (plane.width, plane.height), now);
    }
    let hot = screen.hotspot.now(now);
    let sent = Some((plane.buffer_id, hot));
    if visible
        && sent != screen.cursor_sent
        && let Some(pixels) = read_cursor(ghkms, plane)
    {
        screen.cursor_sent = sent;
        screen.cursor_shapes = screen.cursor_shapes.wrapping_add(1);
        let shape = screen.cursor_shapes;
        let size = plane.pitch * plane.height;
        let hot = CursorShape {
            shape,
            width: plane.width,
            height: plane.height,
            pitch: plane.pitch,
            hot_x: hot.0,
            hot_y: hot.1,
            size,
        };
        packets.push(Packet::Message(Message::CursorShape(hot)));
        packets.push(Packet::CursorImage(CursorImage { shape, pixels }));
    }
    let at = visible.then_some((plane.x, plane.y));
    if at != screen.cursor_at {
        if let Some(moved) = screen.moved_at.take() {
            screen.to_commit.add(now.duration_since(moved));
        }
        screen.cursor_at = at;
        let (x, y) = at.unwrap_or((0, 0));
        packets.push(Packet::Message(Message::CursorMove(CursorMove { x, y, visible, sdr_white_nits: 0 })));
    }
    packets
}

/// A cursor's pixels, from its memory buffer. Only when the cursor changes, and small.
fn read_cursor(ghkms: &Ghkms, plane: &Plane) -> Option<Vec<u8>> {
    let length = plane.pitch as usize * plane.height as usize;
    if plane.width > 256 || plane.height > 256 || length == 0 {
        return None;
    }
    let file = ghkms.prime(plane.handle).ok()?;
    // SAFETY: a read-only shared mapping of the dma-buf, unmapped before returning.
    unsafe {
        let map =
            libc::mmap(std::ptr::null_mut(), length, libc::PROT_READ, libc::MAP_SHARED, file.as_raw_fd(), 0);
        if map == libc::MAP_FAILED {
            return None;
        }
        let pixels = std::slice::from_raw_parts(map.cast::<u8>(), length).to_vec();
        libc::munmap(map, length);
        Some(pixels)
    }
}
