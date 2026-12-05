//! Tries a Linux guest's copy-free screen without a window: registers as the VM's display process,
//! connects to the guest's presenter, and for SECONDS takes its frames as a viewer would
//! (`guesthouse_frames_core::guest_view`), opening each ring's buffers with D3D11 and releasing each
//! frame as soon as it's taken. Prints what came, and a hash of the first frame of each ring.
//!
//! `probe VM-RUNTIME-GUID [SECONDS] [--as-worker] [--save FILE.bmp]`. `--as-worker` borrows the VM's
//! worker's token to register, which needs an elevated administrator. `--save` writes the first frame
//! as a picture.

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use guesthouse_frames_core::Format;
    use guesthouse_frames_core::guest_view::{Change, GuestView};
    use guesthouse_frames_core::wire::{GUEST_PORT, Packet, Reassembly};
    use guesthouse_hcs::hvsock::{HvStream, parse_guid};
    use guesthouse_screen_windows::{d3d, vail};
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};

    let arguments: Vec<String> = std::env::args().collect();
    let Some(vm) = arguments.get(1).and_then(|text| parse_guid(text)) else {
        eprintln!("usage: probe VM-RUNTIME-GUID [SECONDS] [--as-worker] [--save FILE.bmp]");
        return std::process::ExitCode::FAILURE;
    };
    let seconds: u64 = arguments.get(2).and_then(|text| text.parse().ok()).unwrap_or(10);
    let save =
        arguments.iter().position(|argument| argument == "--save").and_then(|at| arguments.get(at + 1));
    let registered = if arguments.iter().any(|argument| argument == "--as-worker") {
        vail::register_as_worker(vm)
    } else {
        vail::register(vm).map_err(|status| format!("{status:#010x}"))
    };
    println!("register: {registered:?}");
    let device = match d3d::Device::on_largest_card() {
        Ok(device) => device,
        Err(error) => {
            eprintln!("d3d11: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    println!("d3d11 on {}", device.adapter);
    let mut stream = match HvStream::connect(vm, GUEST_PORT, Duration::from_secs(5)) {
        Ok(stream) => stream,
        Err(error) => {
            eprintln!("connect to the guest's port {GUEST_PORT}: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let xrgb = Format { fourcc: u32::from_le_bytes(*b"XR24"), modifier: 0 };
    let argb = Format { fourcc: u32::from_le_bytes(*b"AR24"), modifier: 0 };
    let mut view = GuestView::new(vec![xrgb, argb], 60_000, None);
    let mut incoming = Reassembly::default();
    let mut textures = Vec::new();
    let mut hashed = false;
    let (mut frames, mut rings, mut cursors, mut blanks) = (0u64, 0u32, 0u32, 0u32);
    let start = Instant::now();
    let mut bytes = vec![0u8; 64 * 1024];
    let mut failed = None;
    while start.elapsed() < Duration::from_secs(seconds) {
        for packet in view.outgoing() {
            if let Err(error) = stream.write_all(&packet.encode()) {
                failed = Some(format!("write: {error}"));
            }
        }
        let read = match stream.read(&mut bytes) {
            Ok(0) => {
                failed = Some("the guest closed the stream".into());
                break;
            }
            Ok(read) => read,
            Err(error) => {
                failed = Some(format!("read: {error}"));
                break;
            }
        };
        incoming.feed(&bytes[..read]);
        loop {
            let packet: Packet = match incoming.take() {
                Ok(Some(packet)) => packet,
                Ok(None) => break,
                Err(error) => {
                    failed = Some(format!("the stream: {error}"));
                    break;
                }
            };
            match view.take(packet) {
                Ok(Change::Buffers { generation, handles }) => {
                    rings += 1;
                    textures.clear();
                    for handle in &handles {
                        match device.open(*handle) {
                            Ok(texture) => textures.push(texture),
                            Err(error) => {
                                println!("ring {generation}: handle {handle:#x} didn't open: {error}")
                            }
                        }
                    }
                    println!("ring {generation}: {} buffers, {} opened", handles.len(), textures.len());
                    hashed = false;
                }
                Ok(Change::Frame) => {
                    if let Some(frame) = view.next_frame() {
                        frames += 1;
                        if !hashed && let Some(texture) = textures.get(frame.slot as usize) {
                            match device.hash(texture) {
                                Ok((hash, width, height)) => println!(
                                    "ring {} slot {} frame {}: {width}x{height} hash {hash:016x}",
                                    frame.generation, frame.slot, frame.sequence
                                ),
                                Err(error) => println!("hash: {error}"),
                            }
                            hashed = true;
                            if let Some(path) = save {
                                match device
                                    .pixels(texture)
                                    .map(|(pixels, width, height)| bmp(&pixels, width, height))
                                {
                                    Ok(picture) => match std::fs::write(path, picture) {
                                        Ok(()) => println!("saved {path}"),
                                        Err(error) => println!("save {path}: {error}"),
                                    },
                                    Err(error) => println!("pixels: {error}"),
                                }
                            }
                        }
                        view.shown(frame);
                    }
                }
                Ok(Change::Cursor(_)) => cursors += 1,
                Ok(Change::NoPicture) => blanks += 1,
                Ok(_) => {}
                Err(refused) => failed = Some(format!("refused: {refused:?}")),
            }
        }
        if failed.is_some() {
            break;
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    println!(
        "{frames} frames in {elapsed:.1} s ({:.1} a second), {rings} rings, {cursors} cursor pictures, {blanks} no-picture",
        frames as f64 / elapsed
    );
    if let Some(failed) = failed {
        println!("ended: {failed}");
    }
    std::process::ExitCode::SUCCESS
}

/// A 32-bit top-down BMP of BGRX rows.
#[cfg(windows)]
fn bmp(pixels: &[u8], width: u32, height: u32) -> Vec<u8> {
    let mut file = Vec::with_capacity(54 + pixels.len());
    let size = 54 + pixels.len() as u32;
    file.extend_from_slice(b"BM");
    for value in [size, 0, 54, 40] {
        file.extend_from_slice(&value.to_le_bytes());
    }
    file.extend_from_slice(&(width as i32).to_le_bytes());
    file.extend_from_slice(&(-(height as i32)).to_le_bytes());
    file.extend_from_slice(&1u16.to_le_bytes());
    file.extend_from_slice(&32u16.to_le_bytes());
    for value in [0u32, pixels.len() as u32, 2835, 2835, 0, 0] {
        file.extend_from_slice(&value.to_le_bytes());
    }
    file.extend_from_slice(pixels);
    file
}

#[cfg(not(windows))]
fn main() {
    eprintln!("probe runs on a Windows host");
}
