//! Windows Graphics Capture stream shared by the game window and multi-monitor sources.

use windows::core::Interface;
use windows::Foundation::TimeSpan;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

const BUFFERS: i32 = 3;
const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

pub(crate) fn winrt_device(device: &ID3D11Device) -> windows::core::Result<IDirect3DDevice> {
    let dxgi: IDXGIDevice = device.cast()?;
    unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()
}

pub(crate) fn item_factory() -> windows::core::Result<IGraphicsCaptureItemInterop> {
    windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
}

pub(crate) struct Stream {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: SizeInt32,
    cursor_on: bool,
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

impl Stream {
    pub fn start(
        device: &IDirect3DDevice,
        item: &GraphicsCaptureItem,
        capture_cursor: bool,
    ) -> windows::core::Result<Self> {
        let size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(device, FORMAT, BUFFERS, size)?;
        let session = pool.CreateCaptureSession(item)?;
        // Older Windows versions lack these options and keep their defaults
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetIsCursorCaptureEnabled(capture_cursor);
        // Without this, recent Windows versions deliver at most 60 images per second
        let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 10_000 });
        session.StartCapture()?;
        Ok(Self {
            pool,
            session,
            size,
            cursor_on: capture_cursor,
        })
    }

    pub fn show_cursor(&mut self, show: bool) {
        if show != self.cursor_on && self.session.SetIsCursorCaptureEnabled(show).is_ok() {
            self.cursor_on = show;
        }
    }

    pub fn size(&self) -> SizeInt32 {
        self.size
    }

    /// Newest picture, or `None` when nothing was drawn since the last call.
    pub fn next(&mut self, device: &IDirect3DDevice) -> Option<ID3D11Texture2D> {
        let mut newest = None;
        while let Ok(frame) = self.pool.TryGetNextFrame() {
            newest = Some(frame);
        }
        let frame = newest?;
        let size = frame.ContentSize().ok()?;
        if size != self.size {
            // The source was resized: this picture may be cut, the next one will not be
            drop(frame);
            if size.Width > 0
                && size.Height > 0
                && self.pool.Recreate(device, FORMAT, BUFFERS, size).is_ok()
            {
                self.size = size;
            }
            return None;
        }
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface().ok()?.cast().ok()?;
        unsafe { access.GetInterface().ok() }
    }
}
