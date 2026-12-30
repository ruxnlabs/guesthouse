use super::*;
use windows::Win32::Graphics::Direct3D11::{D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA};
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

#[test]
fn d3d11_staging_readback_encodes_gpu_texture_to_png() {
    let device = Device::for_tests();
    // 4x4 BGRA8 solid blue pixel [B=255, G=0, R=0, A=255].
    let row = [255u8, 0, 0, 255].repeat(4);
    let pixels = row.repeat(4);
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 4,
        Height: 4,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: windows::Win32::Graphics::Direct3D11::D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init =
        D3D11_SUBRESOURCE_DATA { pSysMem: pixels.as_ptr().cast(), SysMemPitch: 16, SysMemSlicePitch: 0 };
    let mut tex: Option<ID3D11Texture2D> = None;
    // SAFETY: `pixels` outlives CreateTexture2D.
    unsafe {
        device.device.CreateTexture2D(&desc, Some(&init), Some(&mut tex)).unwrap();
    }
    let tex = tex.unwrap();
    let encoded = readback_texture(&device, &tex, "png", 80, None).unwrap();
    assert_eq!((encoded.width, encoded.height), (4, 4));
    assert_eq!(encoded.format, "png");
    assert!(encoded.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
}

/// It draws nothing, so it opens no card.
#[test]
fn a_next_vmm_that_cannot_be_reached_ends_the_view_and_says_why() {
    use guesthouse_hcs::hvsock::handoff::{Handoff, HelperSays};
    use std::io::Write;
    let (input, mut service) = std::io::pipe().unwrap();
    let later = Some(Later::read(input).unwrap());
    let connection = Connection { screen: None, helper: None, to_helper: None, later, card: None };
    let mut state = PumpState::new(0, None, true, connection);
    state.awaits_vmm = true;
    // The way to the guest's screen helper isn't the VMM's, and no later record brings another.
    let (to_helper, mut tells, _texts) = crate::to_helper::tests::made();
    state.to_helper = Some(to_helper);
    let vmm = OwnVmm::Named {
        process: std::process::id(),
        frames: r"\\.\pipe\guesthouse-mcp-test-of-none".into(),
        input: String::new(),
    };
    let next = Handoff { vm: 0, name: "win".into(), screen: None, helper: None, own_vmm: Some(vmm) };
    service.write_all(&next.record()).unwrap();
    let started = Instant::now();
    while !state.link_closed {
        assert!(started.elapsed() < Duration::from_secs(60), "it waits on");
        drain_later(&mut state);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(state.link.is_none() && !state.awaits_vmm);
    tells.write_all(&[HelperSays::There as u8]).unwrap();
    while !state.to_helper.as_mut().expect("it's kept").is_there() {
        assert!(started.elapsed() < Duration::from_secs(60), "the service isn't heard");
        std::thread::sleep(Duration::from_millis(1));
    }
    let told = state.disconnected().message;
    assert!(told.contains("disconnected: the machine's next VMM: the VMM's pipe"), "{told}");
}

#[test]
fn initial_mcp_view_does_not_force_resize() {
    let mut view = new_guest_view(None);
    let packets = view.outgoing();
    assert!(!packets.iter().any(|p| matches!(p, Packet::Mode(_))));
}

#[test]
fn route_outgoing_sends_windows_input_mode_and_clipboard_to_helper_only() {
    let input = Packet::Input(guesthouse_frames_core::input::Input::Key { code: 28, down: true });
    let mode = Packet::Mode(Mode { width: 1600, height: 900, refresh_millihertz: 60_000 });
    let clip = Packet::Clipboard("café".into());
    let hello = new_guest_view(None).outgoing().into_iter().next().unwrap();

    let (win_helper, win_guest) =
        route_outgoing(vec![hello.clone(), input.clone(), mode.clone(), clip.clone()], false);
    assert_eq!(win_helper.len(), 3);
    assert_eq!(win_guest.len(), 1);

    let (lin_helper, lin_guest) = route_outgoing(vec![hello, input, mode, clip], true);
    assert!(lin_helper.is_empty());
    assert_eq!(lin_guest.len(), 4);
}

#[test]
fn pixel_format_accepts_hdr_10bit_and_fp16() {
    assert_eq!(
        pixel_format(DXGI_FORMAT_R10G10B10A2_UNORM).unwrap(),
        PixelFormat::Xbgr2101010Pq { sdr_white_nits: 0 }
    );
    assert_eq!(pixel_format(DXGI_FORMAT_R16G16B16A16_FLOAT).unwrap(), PixelFormat::Rgba16F);
}
