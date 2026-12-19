use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Captures the primary display via DXGI Desktop Duplication + D3D11 `ID3D11VideoProcessor`
/// (GPU BGRA→NV12 + fixed target scaling) and paces fixed-rate CFR frames using the shared QPC clock
/// into Windows Named Pipe 0 (`pipe_name`).
#[cfg(windows)]
pub fn run_video_pipe_writer(
    pipe_name: String,
    target_width: u32,
    target_height: u32,
    target_fps: u32,
    capture_cursor: bool,
    stop_flag: Arc<AtomicBool>,
    start_instant: Instant,
) {
    use std::io::Write;

    let Ok(mut pipe) =
        super::create_and_connect_named_pipe(&pipe_name, &stop_flag, 4 * 1024 * 1024)
    else {
        return;
    };

    let nv12_size = (target_width as usize) * (target_height as usize) * 3 / 2;
    let mut desktop_nv12 = vec![16u8; nv12_size];
    // Studio-range (16..235) neutral black (Y=16, UV=128) before first desktop frame
    let y_size = (target_width as usize) * (target_height as usize);
    desktop_nv12[y_size..].fill(128);
    let mut frame_nv12 = desktop_nv12.clone();

    let mut capturer = D3d11DuplicationCapturer::new(target_width, target_height).ok();
    let frame_period_ns = 1_000_000_000u64 / (target_fps.max(15) as u64);
    let mut frame_index: u64 = 0;

    while !stop_flag.load(Ordering::Relaxed) {
        if capturer.is_none() {
            capturer = D3d11DuplicationCapturer::new(target_width, target_height).ok();
        }

        if let Some(ref mut cap) = capturer {
            match cap.grab_nv12_frame(&mut desktop_nv12, capture_cursor) {
                Ok(_) => {}
                Err(DuplicationError::AccessLost) => {
                    // Fullscreen alt-tab or resolution change -> cleanly recreate capturer
                    capturer = None;
                }
                Err(DuplicationError::Timeout) => {
                    // Static desktop -> keep duplicating desktop_nv12 for steady CFR
                }
            }
        }

        let out_slice: &[u8] = if capture_cursor {
            if let Some(ref cap) = capturer {
                if cap.has_visible_cursor() {
                    frame_nv12.copy_from_slice(&desktop_nv12);
                    cap.composite_cursor_onto_nv12(&mut frame_nv12);
                    &frame_nv12
                } else {
                    &desktop_nv12
                }
            } else {
                &desktop_nv12
            }
        } else {
            &desktop_nv12
        };

        let target_time = start_instant + Duration::from_nanos((frame_index + 1) * frame_period_ns);
        let now = Instant::now();
        if target_time > now {
            std::thread::sleep(target_time - now);
        }

        if pipe.write_all(out_slice).is_err() {
            break;
        }
        frame_index += 1;
    }
}

#[cfg(windows)]
#[derive(Default)]
struct CursorState {
    visible: bool,
    x: i32,
    y: i32,
    shape_type: u32,
    width: u32,
    height: u32,
    pitch: u32,
    hot_x: i32,
    hot_y: i32,
    data: Vec<u8>,
}

#[cfg(windows)]
enum DuplicationError {
    Timeout,
    AccessLost,
}

#[cfg(windows)]
struct D3d11DuplicationCapturer {
    device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    duplication: windows::Win32::Graphics::Dxgi::IDXGIOutputDuplication,
    video_device: windows::Win32::Graphics::Direct3D11::ID3D11VideoDevice,
    video_context: windows::Win32::Graphics::Direct3D11::ID3D11VideoContext,
    processor: windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessor,
    processor_enum: windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessorEnumerator,
    nv12_gpu_tex: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    nv12_staging_tex: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    out_view: windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessorOutputView,
    src_width: u32,
    src_height: u32,
    target_width: u32,
    target_height: u32,
    cursor: CursorState,
}

#[cfg(windows)]
impl D3d11DuplicationCapturer {
    fn new(target_width: u32, target_height: u32) -> Result<Self, ()> {
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
        use windows::Win32::Graphics::Direct3D11::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC};
        use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIOutput1};

        unsafe {
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|_| ())?;

            let device = device.ok_or(())?;
            let context = context.ok_or(())?;
            let dxgi_device: IDXGIDevice = device.cast().map_err(|_| ())?;
            let adapter = dxgi_device.GetAdapter().map_err(|_| ())?;
            let output = adapter.EnumOutputs(0).map_err(|_| ())?;
            let output1: IDXGIOutput1 = output.cast().map_err(|_| ())?;
            let desc = output1.GetDesc().map_err(|_| ())?;
            let src_w = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left).max(1) as u32;
            let src_h = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top).max(1) as u32;
            let duplication = output1.DuplicateOutput(&device).map_err(|_| ())?;

            let video_device: ID3D11VideoDevice = device.cast().map_err(|_| ())?;
            let video_context: ID3D11VideoContext = context.cast().map_err(|_| ())?;

            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                InputWidth: src_w,
                InputHeight: src_h,
                OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                OutputWidth: target_width,
                OutputHeight: target_height,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let processor_enum = video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|_| ())?;
            let processor = video_device
                .CreateVideoProcessor(&processor_enum, 0)
                .map_err(|_| ())?;
            configure_video_processor_color_space(&video_context, &processor);

            // GPU NV12 output texture (fixed target resolution)
            let gpu_desc = D3D11_TEXTURE2D_DESC {
                Width: target_width,
                Height: target_height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut nv12_gpu_tex = None;
            device
                .CreateTexture2D(&gpu_desc, None, Some(&mut nv12_gpu_tex))
                .map_err(|_| ())?;
            let nv12_gpu_tex = nv12_gpu_tex.ok_or(())?;

            // CPU-readable NV12 staging texture (~187 MB/s at 1080p60 vs ~498 MB/s BGRA)
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..gpu_desc
            };
            let mut nv12_staging_tex = None;
            device
                .CreateTexture2D(&staging_desc, None, Some(&mut nv12_staging_tex))
                .map_err(|_| ())?;
            let nv12_staging_tex = nv12_staging_tex.ok_or(())?;

            let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut out_view = None;
            video_device
                .CreateVideoProcessorOutputView(
                    &nv12_gpu_tex,
                    &processor_enum,
                    &out_view_desc,
                    Some(&mut out_view),
                )
                .map_err(|_| ())?;
            let out_view = out_view.ok_or(())?;

            Ok(Self {
                device,
                context,
                duplication,
                video_device,
                video_context,
                processor,
                processor_enum,
                nv12_gpu_tex,
                nv12_staging_tex,
                out_view,
                src_width: src_w,
                src_height: src_h,
                target_width,
                target_height,
                cursor: CursorState::default(),
            })
        }
    }

    fn has_visible_cursor(&self) -> bool {
        self.cursor.visible && self.cursor.width > 0 && self.cursor.height > 0 && !self.cursor.data.is_empty()
    }

    /// Composites the cached DXGI hardware pointer onto an NV12 (Studio BT.709) buffer.
    fn composite_cursor_onto_nv12(&self, nv12: &mut [u8]) {
        use windows::Win32::Graphics::Dxgi::{
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
        };
        let c = &self.cursor;
        if !self.has_visible_cursor() {
            return;
        }
        let tw = self.target_width as i32;
        let th = self.target_height as i32;
        let sx = (self.target_width as f64) / (self.src_width.max(1) as f64);
        let sy = (self.target_height as f64) / (self.src_height.max(1) as f64);

        // DXGI PointerPosition.Position is already the top-left corner of the pointer bitmap.
        let base_x = (c.x as f64 * sx).round() as i32;
        let base_y = (c.y as f64 * sy).round() as i32;
        let is_mono = c.shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
        let cw = c.width as i32;
        let ch = if is_mono { (c.height / 2) as i32 } else { c.height as i32 };
        let dst_w = ((cw as f64 * sx).round() as i32).max(1);
        let dst_h = ((ch as f64 * sy).round() as i32).max(1);
        let pitch = c.pitch as usize;
        let y_plane_len = (self.target_width as usize) * (self.target_height as usize);
        let tw_usize = self.target_width as usize;

        let blend_pixel = |nv12: &mut [u8], dx: i32, dy: i32, r: u8, g: u8, b: u8, a: u8| {
            if dx < 0 || dy < 0 || dx >= tw || dy >= th || a == 0 {
                return;
            }
            let rf = r as f32;
            let gf = g as f32;
            let bf = b as f32;
            // BT.709 Studio-range (16..235 Y, 16..240 UV)
            let cy = (16.0 + 0.182586 * rf + 0.614231 * gf + 0.062007 * bf).clamp(16.0, 235.0);
            let cu = (128.0 - 0.100644 * rf - 0.338572 * gf + 0.439216 * bf).clamp(16.0, 240.0);
            let cv = (128.0 + 0.439216 * rf - 0.398942 * gf - 0.040274 * bf).clamp(16.0, 240.0);
            let alpha = (a as f32) / 255.0;
            let y_idx = (dy as usize) * tw_usize + (dx as usize);
            if a == 255 {
                nv12[y_idx] = cy as u8;
            } else {
                let old_y = nv12[y_idx] as f32;
                nv12[y_idx] = (old_y * (1.0 - alpha) + cy * alpha).round() as u8;
            }
            if (dx & 1) == 0 && (dy & 1) == 0 {
                let uv_idx = y_plane_len + ((dy as usize) / 2) * tw_usize + (dx as usize);
                if uv_idx + 1 < nv12.len() {
                    if a == 255 {
                        nv12[uv_idx] = cu as u8;
                        nv12[uv_idx + 1] = cv as u8;
                    } else {
                        let old_u = nv12[uv_idx] as f32;
                        let old_v = nv12[uv_idx + 1] as f32;
                        nv12[uv_idx] = (old_u * (1.0 - alpha) + cu * alpha).round() as u8;
                        nv12[uv_idx + 1] = (old_v * (1.0 - alpha) + cv * alpha).round() as u8;
                    }
                }
            }
        };

        // Inverse-map each destination pixel once so XOR cursors never double-invert on downscale
        // and upscaled cursors never have gaps.
        for dy_off in 0..dst_h {
            let dy = base_y + dy_off;
            if dy < 0 || dy >= th {
                continue;
            }
            let row = (((dy_off as f64) / sy).floor() as i32).clamp(0, ch - 1);
            for dx_off in 0..dst_w {
                let dx = base_x + dx_off;
                if dx < 0 || dx >= tw {
                    continue;
                }
                let col = (((dx_off as f64) / sx).floor() as i32).clamp(0, cw - 1);
                if is_mono {
                    let and_off = (row as usize) * pitch + (col as usize) / 8;
                    let xor_off = ((row + ch) as usize) * pitch + (col as usize) / 8;
                    if xor_off >= c.data.len() {
                        continue;
                    }
                    let mask = 0x80u8 >> (col & 7);
                    let and_bit = (c.data[and_off] & mask) != 0;
                    let xor_bit = (c.data[xor_off] & mask) != 0;
                    match (and_bit, xor_bit) {
                        (false, false) => blend_pixel(nv12, dx, dy, 0, 0, 0, 255),
                        (false, true) => blend_pixel(nv12, dx, dy, 255, 255, 255, 255),
                        (true, true) => {
                            let y_idx = (dy as usize) * tw_usize + (dx as usize);
                            nv12[y_idx] = 251u8.saturating_sub(nv12[y_idx]).clamp(16, 235);
                        }
                        (true, false) => {} // transparent
                    }
                } else {
                    let off = (row as usize) * pitch + (col as usize) * 4;
                    if off + 3 >= c.data.len() {
                        continue;
                    }
                    let b = c.data[off];
                    let g = c.data[off + 1];
                    let r = c.data[off + 2];
                    let a = c.data[off + 3];
                    if c.shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 {
                        blend_pixel(nv12, dx, dy, r, g, b, a);
                    } else if c.shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
                        if a == 0 {
                            blend_pixel(nv12, dx, dy, r, g, b, 255);
                        } else if (r | g | b) != 0 {
                            let y_idx = (dy as usize) * tw_usize + (dx as usize);
                            nv12[y_idx] = 251u8.saturating_sub(nv12[y_idx]).clamp(16, 235);
                        }
                    }
                }
            }
        }
    }

    fn grab_nv12_frame(
        &mut self,
        out_nv12: &mut [u8],
        capture_cursor: bool,
    ) -> Result<(), DuplicationError> {
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D11::*;
        use windows::Win32::Graphics::Dxgi::{
            DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
            DXGI_OUTDUPL_POINTER_SHAPE_INFO,
        };

        unsafe {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            match self
                .duplication
                .AcquireNextFrame(1, &mut frame_info, &mut resource)
            {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    return Err(DuplicationError::Timeout);
                }
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    return Err(DuplicationError::AccessLost);
                }
                Err(_) => return Err(DuplicationError::AccessLost),
            }

            if capture_cursor && frame_info.LastMouseUpdateTime != 0 {
                self.cursor.visible = frame_info.PointerPosition.Visible.as_bool();
                self.cursor.x = frame_info.PointerPosition.Position.x;
                self.cursor.y = frame_info.PointerPosition.Position.y;
                if frame_info.PointerShapeBufferSize > 0 {
                    let needed = frame_info.PointerShapeBufferSize as usize;
                    if self.cursor.data.len() < needed {
                        self.cursor.data.resize(needed, 0);
                    }
                    let mut req_size = 0u32;
                    let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
                    if self
                        .duplication
                        .GetFramePointerShape(
                            frame_info.PointerShapeBufferSize,
                            self.cursor.data.as_mut_ptr() as *mut _,
                            &mut req_size,
                            &mut shape_info,
                        )
                        .is_ok()
                    {
                        self.cursor.shape_type = shape_info.Type;
                        self.cursor.width = shape_info.Width;
                        self.cursor.height = shape_info.Height;
                        self.cursor.pitch = shape_info.Pitch;
                        self.cursor.hot_x = shape_info.HotSpot.x;
                        self.cursor.hot_y = shape_info.HotSpot.y;
                        self.cursor.data.truncate(req_size as usize);
                    }
                }
            }

            // Skip GPU Blt + 3.1 MB CPU copy on cursor-only / zero-pixel-change DXGI notifications
            if frame_info.LastPresentTime == 0 && frame_info.AccumulatedFrames == 0 {
                let _ = self.duplication.ReleaseFrame();
                return Err(DuplicationError::Timeout);
            }

            let Some(res) = resource else {
                let _ = self.duplication.ReleaseFrame();
                return Err(DuplicationError::Timeout);
            };
            let bgra_tex: ID3D11Texture2D = match res.cast() {
                Ok(t) => t,
                Err(_) => {
                    let _ = self.duplication.ReleaseFrame();
                    return Err(DuplicationError::AccessLost);
                }
            };

            let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut in_view = None;
            let view_ok = self
                .video_device
                .CreateVideoProcessorInputView(
                    &bgra_tex,
                    &self.processor_enum,
                    &in_view_desc,
                    Some(&mut in_view),
                )
                .is_ok();

            if view_ok {
                if let Some(in_view) = in_view {
                    let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                        Enable: true.into(),
                        pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
                        ..Default::default()
                    }];
                    let _ = self.video_context.VideoProcessorBlt(
                        &self.processor,
                        &self.out_view,
                        0,
                        &streams,
                    );
                    // Release COM reference held inside ManuallyDrop so input view + DXGI texture never leak
                    std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);

                    self.context
                        .CopyResource(&self.nv12_staging_tex, &self.nv12_gpu_tex);

                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    if self
                        .context
                        .Map(&self.nv12_staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .is_ok()
                    {
                        let w = self.target_width as usize;
                        let h = self.target_height as usize;
                        let pitch = mapped.RowPitch as usize;
                        let src = mapped.pData as *const u8;

                        // Copy Y plane (h rows) + interleaved UV plane (h/2 rows)
                        let total_nv12 = w * h * 3 / 2;
                        if pitch == w {
                            let s = std::slice::from_raw_parts(src, total_nv12);
                            out_nv12[..total_nv12].copy_from_slice(s);
                        } else {
                            for row in 0..h {
                                let s = std::slice::from_raw_parts(src.add(row * pitch), w);
                                out_nv12[row * w..(row + 1) * w].copy_from_slice(s);
                            }
                            let y_bytes = w * h;
                            let uv_src = src.add(h * pitch);
                            for row in 0..(h / 2) {
                                let s = std::slice::from_raw_parts(uv_src.add(row * pitch), w);
                                out_nv12[y_bytes + row * w..y_bytes + (row + 1) * w]
                                    .copy_from_slice(s);
                            }
                        }
                        self.context.Unmap(&self.nv12_staging_tex, 0);
                    }
                }
            }

            let _ = self.duplication.ReleaseFrame();
            let _ = &self.device;
            Ok(())
        }
    }
}

/// Configures the D3D11 VideoProcessor to convert Full-Range sRGB desktop frames (0..255)
/// into Studio/Limited-Range BT.709 NV12 (16..235) with driver auto-processing disabled so
/// dark grays are never crushed to black by standard TV-range H.264 playback.
#[cfg(windows)]
unsafe fn configure_video_processor_color_space(
    video_context: &windows::Win32::Graphics::Direct3D11::ID3D11VideoContext,
    processor: &windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessor,
) {
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D11::ID3D11VideoContext1;
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    };

    video_context.VideoProcessorSetStreamAutoProcessingMode(processor, 0, false);
    if let Ok(vc1) = video_context.cast::<ID3D11VideoContext1>() {
        vc1.VideoProcessorSetStreamColorSpace1(
            processor,
            0,
            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
        );
        vc1.VideoProcessorSetOutputColorSpace1(
            processor,
            DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
        );
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// Converts a solid BGRA color through the real D3D11 GPU VideoProcessor and returns
    /// the center pixel's NV12 luma (Y) value.
    fn gpu_convert_bgra_to_nv12_luma(r: u8, g: u8, b: u8) -> u8 {
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
        use windows::Win32::Graphics::Direct3D11::*;
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
        };

        let (w, h) = (64u32, 64u32);
        unsafe {
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .expect("D3D11CreateDevice");
            let device = device.unwrap();
            let context = context.unwrap();
            let video_device: ID3D11VideoDevice = device.cast().unwrap();
            let video_context: ID3D11VideoContext = context.cast().unwrap();

            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                InputWidth: w,
                InputHeight: h,
                OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                OutputWidth: w,
                OutputHeight: h,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let proc_enum = video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .unwrap();
            let processor = video_device.CreateVideoProcessor(&proc_enum, 0).unwrap();
            configure_video_processor_color_space(&video_context, &processor);

            let mut bgra_pixels = vec![0u8; (w * h * 4) as usize];
            for px in bgra_pixels.chunks_exact_mut(4) {
                px[0] = b;
                px[1] = g;
                px[2] = r;
                px[3] = 255;
            }
            let init_data = D3D11_SUBRESOURCE_DATA {
                pSysMem: bgra_pixels.as_ptr() as *const _,
                SysMemPitch: w * 4,
                SysMemSlicePitch: 0,
            };
            let in_desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut in_tex = None;
            device
                .CreateTexture2D(&in_desc, Some(&init_data), Some(&mut in_tex))
                .unwrap();
            let in_tex = in_tex.unwrap();

            let out_desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut out_tex = None;
            device
                .CreateTexture2D(&out_desc, None, Some(&mut out_tex))
                .unwrap();
            let out_tex = out_tex.unwrap();

            let staging_desc = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..out_desc
            };
            let mut staging_tex = None;
            device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging_tex))
                .unwrap();
            let staging_tex = staging_tex.unwrap();

            let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
                },
            };
            let mut in_view = None;
            video_device
                .CreateVideoProcessorInputView(&in_tex, &proc_enum, &in_view_desc, Some(&mut in_view))
                .unwrap();

            let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut out_view = None;
            video_device
                .CreateVideoProcessorOutputView(&out_tex, &proc_enum, &out_view_desc, Some(&mut out_view))
                .unwrap();
            let out_view = out_view.unwrap();

            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: std::mem::ManuallyDrop::new(in_view),
                ..Default::default()
            }];
            video_context
                .VideoProcessorBlt(&processor, &out_view, 0, &streams)
                .unwrap();
            std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);

            context.CopyResource(&staging_tex, &out_tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .unwrap();
            let pitch = mapped.RowPitch as usize;
            let src = mapped.pData as *const u8;
            let y = *src.add((h as usize / 2) * pitch + (w as usize / 2));
            context.Unmap(&staging_tex, 0);
            y
        }
    }

    #[test]
    fn test_d3d11_video_processor_preserves_studio_range_and_dark_grays() {
        let y_black = gpu_convert_bgra_to_nv12_luma(0, 0, 0);
        let y_dark_gray = gpu_convert_bgra_to_nv12_luma(24, 24, 27);
        let y_white = gpu_convert_bgra_to_nv12_luma(255, 255, 255);

        assert!(
            (15..=17).contains(&y_black),
            "Expected Studio-range black Y~16, got {y_black}"
        );
        assert!(
            (35..=39).contains(&y_dark_gray),
            "Expected Studio-range dark gray (#18181b) Y~37, got {y_dark_gray}"
        );
        assert!(
            (234..=236).contains(&y_white),
            "Expected Studio-range white Y~235, got {y_white}"
        );
    }
}
