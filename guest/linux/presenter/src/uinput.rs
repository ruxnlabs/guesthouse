//! The viewer's keyboard and pointer, put into the guest as two uinput devices: a keyboard, and a
//! pointer with absolute position as QEMU's USB tablet has it, which libinput takes as a mouse that
//! knows where it is. Any compositor that reads libinput (GNOME, Plasma) takes them alike.

use guesthouse_frames_core::input::{AXIS_HORIZONTAL, BUTTON_EXTRA, BUTTON_LEFT, Input, MOST_KEY};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const SYN_REPORT: u16 = 0;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const REL_HWHEEL: u16 = 6;
const REL_WHEEL: u16 = 8;
/// The pointer's absolute range is 0 to this, across the whole picture.
const ABS_MOST: i32 = 32767;
/// Keys below the buttons' numbers.
const LAST_KEY: u32 = 255;

// The uinput ioctls (linux/uinput.h): _IOW('U', n, int) and the setup structs.
const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
const UI_SET_RELBIT: libc::c_ulong = 0x4004_5566;
const UI_SET_ABSBIT: libc::c_ulong = 0x4004_5567;
const UI_DEV_SETUP: libc::c_ulong = 0x405c_5503;
const UI_ABS_SETUP: libc::c_ulong = 0x401c_5504;
const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_DESTROY: libc::c_ulong = 0x5502;

#[repr(C)]
struct Setup {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
struct AbsSetup {
    code: u16,
    _pad: u16,
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[repr(C)]
struct Event {
    seconds: i64,
    microseconds: i64,
    kind: u16,
    code: u16,
    value: i32,
}

const BUS_VIRTUAL: u16 = 0x06;

struct Device(File);

impl Device {
    fn make(name: &str, product: u16, setup: impl Fn(&File) -> io::Result<()>) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open("/dev/uinput")?;
        setup(&file)?;
        let mut description = Setup {
            bustype: BUS_VIRTUAL,
            vendor: 0x4748,
            product,
            version: 1,
            name: [0; 80],
            ff_effects_max: 0,
        };
        description.name[..name.len()].copy_from_slice(name.as_bytes());
        ioctl(&file, UI_DEV_SETUP, (&raw const description) as libc::c_ulong)?;
        ioctl(&file, UI_DEV_CREATE, 0)?;
        Ok(Self(file))
    }

    /// Events, then the report that ends them. One that can't be written now is dropped: the
    /// next says the same, and a late key is worse than a lost one.
    fn send(&mut self, events: &[(u16, u16, i32)]) {
        let mut bytes = Vec::with_capacity((events.len() + 1) * size_of::<Event>());
        for &(kind, code, value) in events.iter().chain([&(EV_SYN, SYN_REPORT, 0)]) {
            let event = Event { seconds: 0, microseconds: 0, kind, code, value };
            // SAFETY: a plain repr(C) struct read as its bytes.
            let raw =
                unsafe { std::slice::from_raw_parts((&raw const event).cast::<u8>(), size_of::<Event>()) };
            bytes.extend_from_slice(raw);
        }
        let _ = self.0.write(&bytes);
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = ioctl(&self.0, UI_DEV_DESTROY, 0);
    }
}

fn ioctl(file: &File, request: libc::c_ulong, argument: libc::c_ulong) -> io::Result<()> {
    // SAFETY: uinput's own requests, with a value or a struct that lives for the call.
    if unsafe { libc::ioctl(file.as_raw_fd(), request, argument) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub struct Injector {
    keyboard: Device,
    pointer: Device,
    /// The keys and buttons down now, let go of when the viewer goes.
    down: Vec<(bool, u16)>,
}

impl Injector {
    pub fn new() -> io::Result<Self> {
        let keyboard = Device::make("Guesthouse keyboard", 1, |file| {
            ioctl(file, UI_SET_EVBIT, EV_KEY.into())?;
            (1..=LAST_KEY).try_for_each(|key| ioctl(file, UI_SET_KEYBIT, key.into()))
        })?;
        let pointer = Device::make("Guesthouse pointer", 2, |file| {
            ioctl(file, UI_SET_EVBIT, EV_KEY.into())?;
            (BUTTON_LEFT..=BUTTON_EXTRA).try_for_each(|button| ioctl(file, UI_SET_KEYBIT, button.into()))?;
            ioctl(file, UI_SET_EVBIT, EV_REL.into())?;
            ioctl(file, UI_SET_RELBIT, REL_WHEEL.into())?;
            ioctl(file, UI_SET_RELBIT, REL_HWHEEL.into())?;
            ioctl(file, UI_SET_EVBIT, EV_ABS.into())?;
            for axis in [ABS_X, ABS_Y] {
                ioctl(file, UI_SET_ABSBIT, axis.into())?;
                let range = AbsSetup {
                    code: axis,
                    _pad: 0,
                    value: 0,
                    minimum: 0,
                    maximum: ABS_MOST,
                    fuzz: 0,
                    flat: 0,
                    resolution: 0,
                };
                ioctl(file, UI_ABS_SETUP, (&raw const range) as libc::c_ulong)?;
            }
            Ok(())
        })?;
        Ok(Self { keyboard, pointer, down: Vec::new() })
    }

    /// One line from the viewer. `size` is the picture's, which the pointer's position is in.
    pub fn take(&mut self, input: Input, size: (u32, u32)) {
        match input {
            Input::MoveTo { x, y } => {
                let x = absolute(x, size.0);
                let y = absolute(y, size.1);
                self.pointer.send(&[(EV_ABS, ABS_X, x), (EV_ABS, ABS_Y, y)]);
            }
            Input::Button { code, down } if (BUTTON_LEFT..=BUTTON_EXTRA).contains(&code) => {
                self.press(false, code as u16, down);
            }
            Input::Key { code, down } if (1..=LAST_KEY.min(MOST_KEY)).contains(&code) => {
                self.press(true, code as u16, down);
            }
            Input::Scroll { axis, steps } => {
                // The line's steps are positive downwards; a wheel's are positive upwards.
                let (wheel, value) =
                    if axis == AXIS_HORIZONTAL { (REL_HWHEEL, steps) } else { (REL_WHEEL, -steps) };
                self.pointer.send(&[(EV_REL, wheel, value)]);
            }
            Input::Button { .. } | Input::Key { .. } => {}
        }
    }

    fn press(&mut self, key: bool, code: u16, down: bool) {
        self.down.retain(|held| *held != (key, code));
        if down {
            self.down.push((key, code));
        }
        let device = if key { &mut self.keyboard } else { &mut self.pointer };
        device.send(&[(EV_KEY, code, i32::from(down))]);
    }

    /// Lets go of everything still held, as when the viewer goes mid-press.
    pub fn release_all(&mut self) {
        for (key, code) in std::mem::take(&mut self.down) {
            let device = if key { &mut self.keyboard } else { &mut self.pointer };
            device.send(&[(EV_KEY, code, 0)]);
        }
    }
}

/// A position in a picture `size` pixels long as the pointer's absolute value: libinput puts value
/// v at `v * size / (ABS_MOST + 1)`.
fn absolute(position: f64, size: u32) -> i32 {
    if size == 0 {
        return 0;
    }
    let value = position * f64::from(ABS_MOST + 1) / f64::from(size);
    (value.round() as i32).clamp(0, ABS_MOST)
}

#[cfg(test)]
mod tests {
    use super::absolute;

    #[test]
    fn the_pictures_edges_are_the_ranges_ends() {
        assert_eq!(absolute(0.0, 1280), 0);
        assert_eq!(absolute(640.0, 1280), 16384);
        assert_eq!(absolute(1279.9, 1280), 32765);
        assert_eq!(absolute(5000.0, 1280), 32767);
        assert_eq!(absolute(-3.0, 1280), 0);
        assert_eq!(absolute(10.0, 0), 0);
    }
}
