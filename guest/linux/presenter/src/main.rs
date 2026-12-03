//! `guesthouse-presenter`: a Linux guest's screen for the Windows host. It waits for the host on a
//! Hyper-V socket (vsock port [`GUEST_PORT`]), one viewer at a time (a newer one takes over, as a
//! Windows guest's display driver lets it), and for each serves `ghkms`'s
//! commits as the shared frame messages: the compositor's own buffers, shared with the host as they
//! are, with no copy. Runs as root, as only root may be ghkms's presenter.

// The ring's rules have no ioctl in them, so they're built and tested everywhere.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod ring;
// Nor has the hotspot's reckoning.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod hotspot;

#[cfg(target_os = "linux")]
mod dxg;
#[cfg(target_os = "linux")]
mod ghkms;
#[cfg(target_os = "linux")]
mod serve;
#[cfg(target_os = "linux")]
mod uinput;
#[cfg(target_os = "linux")]
mod vsock;

#[cfg(target_os = "linux")]
use guesthouse_frames_core::wire::GUEST_PORT;

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    let ghkms = match ghkms::Ghkms::open() {
        Ok(ghkms) => ghkms,
        Err(error) => {
            eprintln!("presenter: {}: {error}", ghkms::PATH);
            return std::process::ExitCode::FAILURE;
        }
    };
    let devices = match dxg::Dxg::devices() {
        Ok(devices) if !devices.is_empty() => devices,
        Ok(_) => {
            eprintln!("presenter: dxgkrnl lists no adapter");
            return std::process::ExitCode::FAILURE;
        }
        Err(error) => {
            eprintln!("presenter: /dev/dxg: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let listener = match vsock::Listener::bind(GUEST_PORT) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("presenter: vsock port {GUEST_PORT}: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    eprintln!("presenter: {} adapter(s), waiting for the host on vsock port {GUEST_PORT}", devices.len());
    loop {
        match listener.accept() {
            Ok(stream) => {
                eprintln!("presenter: a viewer came");
                match serve::serve(&ghkms, &devices, stream, listener.raw()) {
                    Ok(()) => eprintln!("presenter: the viewer went"),
                    Err(error) => eprintln!("presenter: the viewer's stream ended: {error}"),
                }
            }
            Err(error) => {
                eprintln!("presenter: accept: {error}");
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("guesthouse-presenter runs in a Linux guest");
}
