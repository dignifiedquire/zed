//! Video frames in Direct3D 11 textures other devices share, opened on the renderer's device as
//! the luma and chroma views of the surface shader.

use std::{os::windows::io::AsRawHandle as _, sync::Arc};

use anyhow::{Context as _, Result, bail, ensure};
use gpui::D3D11Frame;
use windows::{
    Win32::{
        Foundation::{HANDLE, S_OK},
        Graphics::{
            Direct3D::D3D11_SRV_DIMENSION_TEXTURE2D,
            Direct3D11::{
                D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0,
                D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11Device1,
                ID3D11ShaderResourceView, ID3D11Texture2D,
            },
            Dxgi::{
                Common::{
                    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_R8_UNORM,
                    DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM,
                },
                IDXGIKeyedMutex,
            },
        },
    },
    core::Interface,
};

/// How many drawn frames an opened frame outlives its last draw, so that a frame the GPU may
/// still sample stays open.
const KEPT_FRAMES: u64 = 3;
/// The key producers and surfaces hold a frame's keyed mutex with.
const KEY: u64 = 0;
/// How long a draw waits for the producer to release a frame.
const ACQUIRE_TIMEOUT_MS: u32 = 100;

/// The frames surfaces drew lately, opened on the renderer's device.
#[derive(Default)]
pub(crate) struct OpenedFrames {
    frames: Vec<OpenedFrame>,
    drawn: u64,
    /// The last failure, logged once rather than at every draw.
    last_error: Option<String>,
}

/// A frame opened on the renderer's device.
struct OpenedFrame {
    frame: Arc<D3D11Frame>,
    mutex: IDXGIKeyedMutex,
    /// The views of the luma and the chroma plane.
    planes: [Option<ID3D11ShaderResourceView>; 2],
    last_drawn: u64,
}

impl OpenedFrames {
    /// Starts a drawn frame, and closes the frames that stopped drawing.
    pub(crate) fn begin_frame(&mut self) {
        self.drawn += 1;
        let drawn = self.drawn;
        self.frames
            .retain(|frame| drawn - frame.last_drawn <= KEPT_FRAMES);
    }

    /// Runs `draw` with the luma and chroma views of `frame` while it holds the frame's keyed
    /// mutex, opening the frame on `device` at its first draw. A frame that fails to open or to
    /// be acquired draws nothing, and its failure is logged once.
    pub(crate) fn draw(
        &mut self,
        device: &ID3D11Device,
        frame: &Arc<D3D11Frame>,
        draw: impl FnOnce(&[Option<ID3D11ShaderResourceView>; 2]) -> Result<()>,
    ) {
        match self.draw_opened(device, frame, draw) {
            Ok(()) => self.last_error = None,
            Err(error) => {
                let error = format!("{error:#}");
                if self.last_error.as_ref() != Some(&error) {
                    log::warn!("a surface draws nothing: {error}");
                    self.last_error = Some(error);
                }
            }
        }
    }

    fn draw_opened(
        &mut self,
        device: &ID3D11Device,
        frame: &Arc<D3D11Frame>,
        draw: impl FnOnce(&[Option<ID3D11ShaderResourceView>; 2]) -> Result<()>,
    ) -> Result<()> {
        let index = match self
            .frames
            .iter()
            .position(|opened| Arc::ptr_eq(&opened.frame, frame))
        {
            Some(index) => index,
            None => {
                self.frames.push(OpenedFrame::open(device, frame)?);
                self.frames.len() - 1
            }
        };
        let opened = &mut self.frames[index];
        opened.last_drawn = self.drawn;
        // `AcquireSync` reports a timeout and an abandoned texture as success codes, so only
        // `S_OK` means the mutex is held.
        let acquired = unsafe {
            (Interface::vtable(&opened.mutex).AcquireSync)(
                Interface::as_raw(&opened.mutex),
                KEY,
                ACQUIRE_TIMEOUT_MS,
            )
        };
        ensure!(
            acquired == S_OK,
            "the producer holds the frame's texture: {acquired:?}"
        );
        let drawn = draw(&opened.planes);
        let released = unsafe { opened.mutex.ReleaseSync(KEY) };
        drawn?;
        released.context("releasing the frame's texture")
    }
}

impl OpenedFrame {
    fn open(device: &ID3D11Device, frame: &Arc<D3D11Frame>) -> Result<Self> {
        let device: ID3D11Device1 = device
            .cast()
            .context("the device opens no shared textures")?;
        let handle = HANDLE(frame.texture.as_raw_handle());
        let texture: ID3D11Texture2D =
            unsafe { device.OpenSharedResource1(handle) }.context("opening a frame's texture")?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        ensure!(
            (desc.Width, desc.Height) == (frame.width, frame.height),
            "a {} by {} frame's texture is {} by {}",
            frame.width,
            frame.height,
            desc.Width,
            desc.Height
        );
        let depth = frame.coding.bit_depth;
        let (luma, chroma) = match desc.Format {
            DXGI_FORMAT_NV12 if depth == 8 => (DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM),
            DXGI_FORMAT_P010 if depth > 8 => (DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM),
            format => bail!("surfaces draw no {depth}-bit frames in {format:?} textures"),
        };
        let mutex = texture
            .cast()
            .context("a frame's texture has no keyed mutex")?;
        Ok(Self {
            frame: frame.clone(),
            mutex,
            planes: [
                Some(plane_view(&device, &texture, luma)?),
                Some(plane_view(&device, &texture, chroma)?),
            ],
            last_drawn: 0,
        })
    }
}

/// Returns the view of `texture`'s plane that `format` picks.
fn plane_view(
    device: &ID3D11Device1,
    texture: &ID3D11Texture2D,
    format: DXGI_FORMAT,
) -> Result<ID3D11ShaderResourceView> {
    let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    let mut view = None;
    unsafe { device.CreateShaderResourceView(texture, Some(&desc), Some(&mut view)) }
        .with_context(|| format!("viewing a frame's plane as {format:?}"))?;
    view.context("the device returned no view of a frame's plane")
}
