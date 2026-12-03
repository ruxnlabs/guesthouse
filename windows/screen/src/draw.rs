//! Drawing a guest's buffer in a window, on the GPU: a flip-model swap chain the size of the window,
//! the buffer sampled by a small shader into the largest rectangle of its shape that fits (black
//! around it), and a fence that passes once the GPU has read the buffer, so the viewer can give it
//! back to the guest then and not a frame later. Nothing goes through the CPU.
//!
//! A Windows guest's HDR desktop comes as FP16 in scRGB (linear light, 1.0 at 80 nits), as Windows'
//! own desktops are; the swap chain then turns FP16 in scRGB too and the light goes through as it is,
//! for Windows to show on an HDR monitor or bring into SDR. An 8-bit picture is sRGB, in an 8-bit
//! swap chain. (Seen before: FP16 drawn into the 8-bit chain, blown out.)

use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::Graphics::Direct3D::D3D11_SRV_DIMENSION_TEXTURE2D;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_FENCE_FLAG_NONE, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FILTER_MIN_MAG_MIP_POINT,
    D3D11_SAMPLER_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_VIEWPORT, ID3D11Device5, ID3D11DeviceContext4,
    ID3D11Fence, ID3D11PixelShader, ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_TYPELESS, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_B8G8R8X8_TYPELESS, DXGI_FORMAT_B8G8R8X8_UNORM, DXGI_FORMAT_R8G8B8A8_TYPELESS,
    DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_FORMAT_R16G16B16A16_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R10G10B10A2_TYPELESS,
    DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_FRAME_STATISTICS, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice,
    IDXGIFactory2, IDXGISurface, IDXGISwapChain1, IDXGISwapChain3,
};
use windows::Win32::System::Threading::CreateEventW;
use windows::core::{Interface, Result, s};

use crate::bar::Layout;
use crate::d3d::Device;
use crate::pill::{Content, Painter};
use crate::window_input::Place;

/// One triangle that covers the viewport, and the buffer's colour with alpha made opaque: a guest's
/// XRGB buffer may hold anything in its unused byte.
const SHADERS: &str = r"
Texture2D picture : register(t0);
SamplerState taken : register(s0);
struct Between { float4 place : SV_Position; float2 at : TEXCOORD0; };
Between vs(uint id : SV_VertexID) {
    Between out_;
    out_.at = float2((id << 1) & 2, id & 2);
    out_.place = float4(out_.at * float2(2, -2) + float2(-1, 1), 0, 1);
    return out_;
}
float4 ps(Between in_) : SV_Target { return float4(picture.Sample(taken, in_.at).rgb, 1); }
";

/// A guest's buffer, opened and ready to be sampled.
pub struct Picture {
    pub texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
    pub width: u32,
    pub height: u32,
    pub format: DXGI_FORMAT,
    pub bind_flags: u32,
}

pub struct Draw {
    device: ID3D11Device5,
    context: ID3D11DeviceContext4,
    swap_chain: IDXGISwapChain1,
    target: Option<ID3D11RenderTargetView>,
    size: (u32, u32),
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    linear: ID3D11SamplerState,
    point: ID3D11SamplerState,
    fence: ID3D11Fence,
    signalled: u64,
    /// The bar, drawn over the picture in the same back buffer.
    painter: Painter,
    /// The swap chain is FP16 scRGB, for an HDR picture.
    hdr: bool,
    /// The window's monitor's SDR white over 80 nits, for the bar in scRGB.
    pub sdr_white: f32,
    /// Set when the fence passes the value last asked of [`Draw::wake_at`].
    pub passed: HANDLE,
}

impl Draw {
    pub fn new(device: &Device, window: HWND) -> Result<Self> {
        let device5: ID3D11Device5 = device.device.cast()?;
        let context: ID3D11DeviceContext4 = device.context.cast()?;
        // SAFETY: COM calls on interfaces this owns, with descriptions that live for each call.
        unsafe {
            let factory: IDXGIFactory2 = device5.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
            let description = DXGI_SWAP_CHAIN_DESC1 {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                ..Default::default()
            };
            let swap_chain = factory.CreateSwapChainForHwnd(&device5, window, &description, None, None)?;
            factory.MakeWindowAssociation(window, DXGI_MWA_NO_ALT_ENTER)?;
            let vertex_code = compile("vs", "vs_5_0")?;
            let pixel_code = compile("ps", "ps_5_0")?;
            let mut vertex = None;
            device5.CreateVertexShader(blob(&vertex_code), None, Some(&mut vertex))?;
            let mut pixel = None;
            device5.CreatePixelShader(blob(&pixel_code), None, Some(&mut pixel))?;
            let mut fence: Option<ID3D11Fence> = None;
            device5.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut fence)?;
            let fence = fence.expect("made");
            let passed = CreateEventW(None, false, false, None)?;
            let painter = Painter::new(&device.device)?;
            let mut draw = Self {
                linear: sampler(&device5, true)?,
                point: sampler(&device5, false)?,
                device: device5,
                context,
                swap_chain,
                target: None,
                size: (0, 0),
                vertex: vertex.expect("made"),
                pixel: pixel.expect("made"),
                fence,
                signalled: 0,
                painter,
                hdr: false,
                sdr_white: 1.0,
                passed,
            };
            draw.fit()?;
            Ok(draw)
        }
    }

    /// Opens a guest's buffer by the handle it arrived as, to be sampled.
    pub fn picture(&self, device: &Device, handle: u64) -> Result<Picture> {
        self.picture_of(device.open(handle)?)
    }

    /// A texture of this device's, to be sampled.
    pub fn picture_of(&self, texture: ID3D11Texture2D) -> Result<Picture> {
        let mut description = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: reads the texture's description, then makes a view of it with a description that
        // lives for the call.
        unsafe {
            texture.GetDesc(&mut description);
            let format = typed(description.Format);
            let view_description = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: format,
                ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 },
                },
            };
            let mut view = None;
            self.device.CreateShaderResourceView(&texture, Some(&view_description), Some(&mut view))?;
            Ok(Picture {
                texture,
                view: view.expect("made"),
                width: description.Width,
                height: description.Height,
                format: description.Format,
                bind_flags: description.BindFlags,
            })
        }
    }

    /// The swap chain to the window's size, after the window changed size.
    pub fn fit(&mut self) -> Result<()> {
        self.remake(DXGI_FORMAT_UNKNOWN)
    }

    /// The swap chain in FP16 scRGB for an HDR picture, or 8-bit sRGB, if it isn't already.
    fn light(&mut self, hdr: bool) -> Result<()> {
        if hdr == self.hdr {
            return Ok(());
        }
        let (format, space) = if hdr {
            (DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709)
        } else {
            (DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709)
        };
        self.remake(format)?;
        // SAFETY: a plain setting of our swap chain, after its buffers took the format.
        unsafe { self.swap_chain.cast::<IDXGISwapChain3>()?.SetColorSpace1(space)? };
        self.hdr = hdr;
        Ok(())
    }

    /// The back buffers made again at the window's size, in `format` (unknown keeps theirs).
    fn remake(&mut self, format: DXGI_FORMAT) -> Result<()> {
        // SAFETY: the old view of the back buffer goes before the buffers are resized.
        unsafe {
            self.target = None;
            self.painter.let_go();
            self.swap_chain.ResizeBuffers(0, 0, 0, format, DXGI_SWAP_CHAIN_FLAG(0))?;
            let description = self.swap_chain.GetDesc1()?;
            self.size = (description.Width, description.Height);
            let back: ID3D11Texture2D = self.swap_chain.GetBuffer(0)?;
            let mut target = None;
            self.device.CreateRenderTargetView(&back, None, Some(&mut target))?;
            self.target = target;
        }
        Ok(())
    }

    /// Where the bar's parts are in a window `width` wide at `scale`, for the machine `name`.
    pub fn bar_layout(&mut self, width: f32, scale: f32, name: &str) -> Result<Layout> {
        self.painter.layout(width, scale, name)
    }

    /// Draws `picture`, or black for `None`, and the bar over it when it shows, and shows them.
    /// Returns the fence value that passes once the GPU has finished reading the picture.
    pub fn show(&mut self, picture: Option<&Picture>, bar: Option<(&Layout, &Content)>) -> Result<u64> {
        if let Some(picture) = picture {
            self.light(is_hdr(picture.format))?;
        }
        let Some(target) = self.target.clone() else { return Ok(self.signalled) };
        // SAFETY: draws with resources this owns into the swap chain's back buffer, then unbinds
        // the picture so the guest's buffer isn't left bound.
        unsafe {
            let context = &self.context;
            context.ClearRenderTargetView(&target, &[0.0, 0.0, 0.0, 1.0]);
            if let Some(picture) = picture {
                let (place, exact) = fitted(self.size, (picture.width, picture.height));
                context.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
                context.RSSetViewports(Some(&[place]));
                context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                context.IASetInputLayout(None);
                context.VSSetShader(&self.vertex, None);
                context.PSSetShader(&self.pixel, None);
                context.PSSetShaderResources(0, Some(&[Some(picture.view.clone())]));
                let sampler = if exact { &self.point } else { &self.linear };
                context.PSSetSamplers(0, Some(&[Some(sampler.clone())]));
                context.Draw(3, 0);
                context.PSSetShaderResources(0, Some(&[None]));
            }
            if let Some((layout, content)) = bar {
                // Buffer 0 of a flip-model swap chain is always the one being drawn.
                let back: IDXGISurface = self.swap_chain.GetBuffer(0)?;
                let white = self.hdr.then_some(self.sdr_white);
                self.painter.draw(&back, white, layout, content)?;
            }
            self.signalled += 1;
            context.Signal(&self.fence, self.signalled)?;
            context.Flush();
            self.swap_chain.Present(0, DXGI_PRESENT(0)).ok()?;
        }
        Ok(self.signalled)
    }

    /// Where a picture of this size is drawn in the window.
    pub fn place(&self, picture: (u32, u32)) -> Place {
        let (rectangle, _) = fitted(self.size, picture);
        Place {
            left: rectangle.TopLeftX,
            top: rectangle.TopLeftY,
            width: rectangle.Width,
            height: rectangle.Height,
            picture,
        }
    }

    /// The fence value of the last draw: everything drawn so far is read once the GPU passes it.
    pub fn last_value(&self) -> u64 {
        self.signalled
    }

    /// How many presents the swap chain has had, the last one included.
    pub fn present_count(&self) -> Option<u32> {
        // SAFETY: a plain query on our swap chain.
        unsafe { self.swap_chain.GetLastPresentCount() }.ok()
    }

    /// The last present on the screen, and the vblank it was shown at (QPC ticks), when DXGI knows.
    pub fn on_screen(&self) -> Option<(u32, i64)> {
        let mut statistics = DXGI_FRAME_STATISTICS::default();
        // SAFETY: fills the struct given.
        unsafe { self.swap_chain.GetFrameStatistics(&mut statistics) }.ok()?;
        Some((statistics.PresentCount, statistics.SyncQPCTime))
    }

    /// Why the device was removed, if it was.
    pub fn removed_reason(&self) -> Option<windows::core::Error> {
        // SAFETY: a plain query on our device.
        let reason = unsafe { self.device.GetDeviceRemovedReason() };
        reason.err()
    }

    /// The last value the GPU has passed.
    pub fn passed_value(&self) -> u64 {
        // SAFETY: reads the fence's value.
        unsafe { self.fence.GetCompletedValue() }
    }

    /// Sets [`Draw::passed`] once the fence reaches `value`.
    pub fn wake_at(&self, value: u64) -> Result<()> {
        // SAFETY: the event lives as long as this.
        unsafe { self.fence.SetEventOnCompletion(value, self.passed) }
    }
}

impl Drop for Draw {
    fn drop(&mut self) {
        // SAFETY: the event is this one's own.
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.passed) };
    }
}

/// The largest rectangle of the picture's shape that fits in the window, centred, and whether it's
/// pixel for pixel.
fn fitted(window: (u32, u32), picture: (u32, u32)) -> (D3D11_VIEWPORT, bool) {
    let (window_width, window_height) = (window.0 as f32, window.1 as f32);
    let (width, height) = (picture.0.max(1) as f32, picture.1.max(1) as f32);
    let scale = (window_width / width).min(window_height / height);
    let (shown_width, shown_height) = ((width * scale).round(), (height * scale).round());
    let place = D3D11_VIEWPORT {
        TopLeftX: ((window_width - shown_width) / 2.0).floor(),
        TopLeftY: ((window_height - shown_height) / 2.0).floor(),
        Width: shown_width,
        Height: shown_height,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    };
    (place, shown_width == width && shown_height == height)
}

/// Whether a picture of this format is HDR: FP16, which a Windows desktop fills in scRGB.
pub fn is_hdr(format: DXGI_FORMAT) -> bool {
    format == DXGI_FORMAT_R16G16B16A16_FLOAT || format == DXGI_FORMAT_R16G16B16A16_TYPELESS
}

/// A format a view can be made with, for a buffer made typeless.
fn typed(format: DXGI_FORMAT) -> DXGI_FORMAT {
    match format {
        DXGI_FORMAT_R16G16B16A16_TYPELESS => DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_FORMAT_B8G8R8A8_TYPELESS => DXGI_FORMAT_B8G8R8A8_UNORM,
        DXGI_FORMAT_B8G8R8X8_TYPELESS => DXGI_FORMAT_B8G8R8X8_UNORM,
        DXGI_FORMAT_R8G8B8A8_TYPELESS => DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_FORMAT_R10G10B10A2_TYPELESS => DXGI_FORMAT_R10G10B10A2_UNORM,
        other => other,
    }
}

fn compile(entry: &str, target: &str) -> Result<ID3DBlob> {
    let entry = std::ffi::CString::new(entry).expect("no nul");
    let target = std::ffi::CString::new(target).expect("no nul");
    let mut code = None;
    let mut errors = None;
    // SAFETY: compiles the source above; the strings live for the call.
    let compiled = unsafe {
        D3DCompile(
            SHADERS.as_ptr().cast(),
            SHADERS.len(),
            s!("guesthouse-screen"),
            None,
            None,
            windows::core::PCSTR(entry.as_ptr().cast()),
            windows::core::PCSTR(target.as_ptr().cast()),
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    compiled?;
    Ok(code.expect("made"))
}

fn blob(code: &ID3DBlob) -> &[u8] {
    // SAFETY: the blob's own pointer and size, borrowed as long as the blob.
    unsafe { std::slice::from_raw_parts(code.GetBufferPointer().cast(), code.GetBufferSize()) }
}

fn sampler(device: &ID3D11Device5, linear: bool) -> Result<ID3D11SamplerState> {
    let description = D3D11_SAMPLER_DESC {
        Filter: if linear { D3D11_FILTER_MIN_MAG_MIP_LINEAR } else { D3D11_FILTER_MIN_MAG_MIP_POINT },
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        MaxLOD: f32::MAX,
        ..Default::default()
    };
    let mut made = None;
    // SAFETY: a description that lives for the call.
    unsafe { device.CreateSamplerState(&description, Some(&mut made))? };
    Ok(made.expect("made"))
}

#[cfg(test)]
mod tests {
    use super::fitted;

    #[test]
    fn same_size_is_pixel_for_pixel() {
        let (place, exact) = fitted((1920, 1080), (1920, 1080));
        assert!(exact);
        assert_eq!((place.TopLeftX, place.TopLeftY, place.Width, place.Height), (0.0, 0.0, 1920.0, 1080.0));
    }

    #[test]
    fn a_wider_window_gets_bars_at_the_sides() {
        let (place, exact) = fitted((2000, 1000), (500, 500));
        assert!(!exact);
        assert_eq!((place.TopLeftX, place.Width, place.Height), (500.0, 1000.0, 1000.0));
    }
}
