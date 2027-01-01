use std::fs::File;
use std::io::Write as IoWrite;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::monitors::View;

/// Optional file sink used during manual recording in zero-copy NVENC mode.
#[cfg(windows)]
pub struct ManualVideoSink {
    pub file: std::io::BufWriter<File>,
    pub started_idr: bool,
    pub start_frame_index: u64,
    pub frame_count: u64,
    pub gop_count: usize,
    pub write_error: Option<String>,
}

#[cfg(windows)]
struct AliveGuard(Arc<AtomicBool>);
#[cfg(windows)]
impl Drop for AliveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Exponential backoff (capped at 1000 ms) for transient DXGI Desktop Duplication init failures
/// (lock screen, UAC, RDP, unsupported GPU) so the capture thread stays near 0% CPU while recovering automatically.
pub(crate) fn dxgi_retry_backoff_ms(consecutive_failures: u32) -> u64 {
    match consecutive_failures {
        0 | 1 => 25,
        2 => 50,
        3 => 100,
        4 => 250,
        5 => 500,
        _ => 1000,
    }
}

/// How long capture may run without a single desktop frame before it is reported to the user.
/// DXGI normally delivers the full desktop on the first acquire, even when nothing moves.
const NO_SIGNAL_GRACE: Duration = Duration::from_secs(3);

/// Tracks whether the encoder is being fed real desktop frames or only the blank startup texture
/// (display asleep, lock screen, duplication unavailable).
#[derive(Default)]
struct SignalMonitor {
    waiting_since: Option<Instant>,
}

impl SignalMonitor {
    /// Returns `true` when no desktop frame has arrived for at least `NO_SIGNAL_GRACE`.
    fn update(&mut self, has_frame: bool, now: Instant) -> bool {
        if has_frame {
            self.waiting_since = None;
            return false;
        }
        let since = *self.waiting_since.get_or_insert(now);
        now.saturating_duration_since(since) >= NO_SIGNAL_GRACE
    }
}

/// Zero-copy GPU capture loop: DXGI Desktop Duplication -> VRAM `desktop_bgra_tex` ->
/// `ID3D11VideoProcessor` (BT.709 Studio NV12 + GPU substream cursor) -> direct `NvencSession`
/// (`nvEncodeAPI64.dll`) -> `H264GopRingBuffer`. Zero raw-frame RAM copies and zero FFmpeg processes.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_video_nvenc_loop(
    target_width: u32,
    target_height: u32,
    target_fps: u32,
    quality: super::nvenc::EncodeQuality,
    view: View,
    capture_cursor: bool,
    h264_ring: Arc<Mutex<super::ring_buffer::H264GopRingBuffer>>,
    audio_rings: Vec<Arc<Mutex<super::pcm_ring::PcmRingBuffer>>>,
    manual_sink: Arc<Mutex<Option<ManualVideoSink>>>,
    force_manual_idr: Arc<AtomicBool>,
    video_alive: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
    no_video_signal: Arc<AtomicBool>,
    waiting_for_game: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    start_instant: Instant,
) {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_NORMAL,
    };

    let _alive_guard = AliveGuard(Arc::clone(&video_alive));

    let fps = target_fps.max(15);
    // Above 60 fps a tick lasts about 8 ms: waiting behind a busy game would repeat frames
    let priority = if fps > 60 {
        THREAD_PRIORITY_NORMAL
    } else {
        THREAD_PRIORITY_BELOW_NORMAL
    };
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), priority);
    }
    let gop_frames = (fps / 2).max(1) as u64;
    let frame_period_ns = 1_000_000_000u64 / (fps as u64);

    let mut capturer: Option<D3d11DuplicationCapturer> = None;
    let mut encoder: Option<super::nvenc::NvencSession> = None;
    let mut frame_index: u64 = 0;
    let mut force_idr_next = true;
    let mut dirty_render = true;
    let mut consecutive_init_failures: u32 = 0;
    let mut consecutive_dxgi_failures: u32 = 0;
    // Once NVENC has worked, later failures are transient (driver reset, session limit): keep
    // retrying instead of ending the session and losing the whole replay buffer.
    let mut ever_ready = false;
    let mut capturer_ready_at = Instant::now();
    let timer = super::HighResTimer::new();

    let mut signal = SignalMonitor::default();
    let mut audio_paused = false;

    while !stop_flag.load(Ordering::Relaxed) {
        // Having no game to record is normal, not a missing picture
        let has_frame = capturer
            .as_ref()
            .is_some_and(|c| c.has_desktop_frame || c.game_missing());
        no_video_signal.store(signal.update(has_frame, Instant::now()), Ordering::Relaxed);

        // Initialize or recover D3D11 capturer + zero-copy NVENC session together
        if capturer.is_none() || encoder.is_none() {
            encoder = None;
            capturer = None;
            match D3d11DuplicationCapturer::new_with_options(
                target_width,
                target_height,
                false,
                &view,
                capture_cursor,
            ) {
                Ok(cap) => {
                    match super::nvenc::NvencSession::new(
                        &cap.device,
                        &cap.nv12_gpu_tex,
                        target_width,
                        target_height,
                        fps,
                        quality,
                        gop_frames as u32,
                    ) {
                        Ok(enc) => {
                            capturer = Some(cap);
                            encoder = Some(enc);
                            force_idr_next = true;
                            dirty_render = true;
                            consecutive_init_failures = 0;
                            consecutive_dxgi_failures = 0;
                            ever_ready = true;
                            capturer_ready_at = Instant::now();
                            *last_error.lock().unwrap() = None;
                            video_alive.store(true, Ordering::Release);
                        }
                        Err(e) => {
                            consecutive_init_failures += 1;
                            *last_error.lock().unwrap() = Some(format!("NVENC init failed: {e}"));
                            if !ever_ready && consecutive_init_failures >= 5 {
                                break;
                            }
                            sleep_unless_stopped(
                                dxgi_retry_backoff_ms(consecutive_init_failures).max(100),
                                &stop_flag,
                            );
                            continue;
                        }
                    }
                }
                Err(_) => {
                    // Transient DXGI desktop duplication unavailability (e.g. UAC / lock screen / RDP)
                    consecutive_dxgi_failures = consecutive_dxgi_failures.saturating_add(1);
                    sleep_unless_stopped(
                        dxgi_retry_backoff_ms(consecutive_dxgi_failures),
                        &stop_flag,
                    );
                    continue;
                }
            }
        }

        if let Some(ref mut cap) = capturer {
            match cap.acquire_to_vram(capture_cursor) {
                Ok(changed) => {
                    if changed {
                        dirty_render = true;
                    }
                }
                Err(DuplicationError::AccessLost) => {
                    // Cleanly unregister NVENC texture before dropping D3D11 capturer
                    encoder = None;
                    capturer = None;
                    force_idr_next = true;
                    dirty_render = true;
                }
                Err(DuplicationError::Timeout) => {}
            }

            // Without a game the buffer stands still: it costs nothing and the last moments of a
            // game that was just closed can still be saved.
            let game_missing = capturer.as_ref().is_some_and(|c| c.game_missing());
            waiting_for_game.store(game_missing, Ordering::Relaxed);
            let pause = game_missing && manual_sink.lock().unwrap().is_none();
            if pause != audio_paused {
                for ring in &audio_rings {
                    ring.lock().unwrap().set_paused(pause);
                }
                audio_paused = pause;
            }
            if pause {
                capturer_ready_at = Instant::now();
                sleep_unless_stopped(100, &stop_flag);
                continue;
            }

            // A new capturer starts with a blank texture. Wait for the first real image so start-up
            // and alt-tab gaps are bridged with that image instead of black frames.
            if capturer.as_ref().is_some_and(|c| !c.has_desktop_frame)
                && capturer_ready_at.elapsed() < FIRST_IMAGE_WAIT
            {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }

            if dirty_render {
                if let Some(ref mut cap) = capturer {
                    cap.render_vram_to_nv12(capture_cursor);
                    dirty_render = false;
                }
            }
        }

        // Strict CFR pacing against the shared session QPC clock
        let target_time = start_instant + Duration::from_nanos((frame_index + 1) * frame_period_ns);
        let now = Instant::now();
        if target_time > now {
            timer.sleep_for(target_time - now);
        }

        // Determine how many CFR ticks elapsed (fills missed ticks after Alt-Tab/ACCESS_LOST
        // so raw H.264 frame count stays locked to QPC audio chunk_index).
        let elapsed_ns = start_instant.elapsed().as_nanos() as u64;
        let expected_index = elapsed_ns / frame_period_ns;

        if let Some(ref mut enc) = encoder {
            let behind = expected_index.saturating_sub(frame_index);
            // After a very long stall (e.g. Windows lock screen) when not manually recording,
            // reset the replay ring instead of burst-encoding minutes of still frames. Shorter
            // interruptions are bridged so the footage from before them survives.
            if behind > (fps as u64) * MAX_BRIDGED_GAP_SECS && manual_sink.lock().unwrap().is_none() {
                h264_ring.lock().unwrap().clear();
                frame_index = expected_index;
                force_idr_next = true;
            }
            let ticks_to_emit = expected_index
                .saturating_sub(frame_index)
                .clamp(1, fps as u64);

            for _ in 0..ticks_to_emit {
                if stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                let manual_idr = force_manual_idr.swap(false, Ordering::AcqRel);
                let force_idr = force_idr_next || manual_idr || (frame_index % gop_frames == 0);
                let ts_us = (frame_index * 1_000_000) / (fps as u64);

                match enc.encode_frame(force_idr, frame_index as u32, ts_us) {
                    Ok(encoded) => {
                        force_idr_next = false;
                        {
                            let mut rb = h264_ring.lock().unwrap();
                            rb.push_frame(frame_index, &encoded.bytes, encoded.is_idr);
                        }
                        {
                            let mut sink_guard = manual_sink.lock().unwrap();
                            if let Some(ref mut sink) = *sink_guard {
                                if !sink.started_idr && encoded.is_idr {
                                    sink.started_idr = true;
                                    sink.start_frame_index = frame_index;
                                }
                                if sink.started_idr && sink.write_error.is_none() {
                                    match sink.file.write_all(&encoded.bytes) {
                                        Ok(()) => {
                                            sink.frame_count += 1;
                                            if encoded.is_idr {
                                                sink.gop_count += 1;
                                            }
                                        }
                                        Err(e) => {
                                            sink.write_error = Some(format!("Manual video write failed: {e}"));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        *last_error.lock().unwrap() = Some(format!("NVENC encode error: {e}"));
                        // Force clean session recreation on next tick
                        encoder = None;
                        capturer = None;
                        force_idr_next = true;
                        break;
                    }
                }
                frame_index += 1;
            }
        }
        // When encoder is None (transient DXGI_ERROR_ACCESS_LOST recovery), do NOT advance
        // frame_index so recovery bridges the exact gap with duplicate CFR frames.
    }
}

/// Longest capture interruption filled with still frames before the replay buffer is reset.
#[cfg(windows)]
const MAX_BRIDGED_GAP_SECS: u64 = 30;
/// How long a new capturer may wait for its first desktop image before encoding black.
#[cfg(windows)]
const FIRST_IMAGE_WAIT: Duration = Duration::from_millis(500);

#[cfg(windows)]
fn sleep_unless_stopped(mut remaining_ms: u64, stop_flag: &AtomicBool) {
    while remaining_ms > 0 && !stop_flag.load(Ordering::Relaxed) {
        let step = remaining_ms.min(50);
        std::thread::sleep(Duration::from_millis(step));
        remaining_ms -= step;
    }
}

/// Captures the primary display via DXGI Desktop Duplication + D3D11 `ID3D11VideoProcessor`
/// (GPU BGRA→NV12 + fixed target scaling) and paces fixed-rate CFR frames using the shared QPC clock
/// into Windows Named Pipe 0 (`pipe_name`).
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_video_pipe_writer(
    pipe_name: String,
    target_width: u32,
    target_height: u32,
    target_fps: u32,
    view: View,
    capture_cursor: bool,
    waiting_for_game: Arc<AtomicBool>,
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

    let open = || {
        D3d11DuplicationCapturer::new_with_options(
            target_width,
            target_height,
            true,
            &view,
            capture_cursor,
        )
        .ok()
    };
    let mut capturer = open();
    let frame_period_ns = 1_000_000_000u64 / (target_fps.max(15) as u64);
    let mut frame_index: u64 = 0;
    let timer = super::HighResTimer::new();

    while !stop_flag.load(Ordering::Relaxed) {
        if capturer.is_none() {
            capturer = open();
        }

        if let Some(ref mut cap) = capturer {
            waiting_for_game.store(cap.game_missing(), Ordering::Relaxed);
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
            timer.sleep_for(target_time - now);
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
    /// Older way to capture a monitor, for when `monitors` is not available.
    duplication: Option<windows::Win32::Graphics::Dxgi::IDXGIOutputDuplication>,
    game: Option<super::game::GameCapture>,
    monitors: Option<super::monitors::MonitorCapture>,
    video_device: windows::Win32::Graphics::Direct3D11::ID3D11VideoDevice,
    video_context: windows::Win32::Graphics::Direct3D11::ID3D11VideoContext,
    processor: windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessor,
    processor_enum: windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessorEnumerator,
    nv12_gpu_tex: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    nv12_staging_tex: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    desktop_bgra_tex: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    desktop_in_view: Option<windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessorInputView>,
    cursor_bgra_tex: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    cursor_in_view: Option<windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessorInputView>,
    cursor_tex_dims: (u32, u32),
    max_input_streams: u32,
    out_view: windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessorOutputView,
    src_width: u32,
    src_height: u32,
    target_width: u32,
    target_height: u32,
    cursor: CursorState,
    /// Set once a presented desktop image has been copied into `desktop_bgra_tex`.
    has_desktop_frame: bool,
}

/// Picks the primary desktop output using half-open coordinates (`left <= 0 < right`, `top <= 0 < bottom`),
/// falling back to index `0` when non-empty.
pub(crate) fn choose_primary_output(coords: &[(i32, i32, i32, i32)]) -> Option<usize> {
    if coords.is_empty() {
        return None;
    }
    coords
        .iter()
        .position(|&(left, top, right, bottom)| left <= 0 && 0 < right && top <= 0 && 0 < bottom)
        .or(Some(0))
}

#[cfg(windows)]
const NVIDIA_VENDOR_ID: u32 = 0x10DE;

/// Finds a monitor by device name, or the primary one when `name` is `None`.
#[cfg(windows)]
unsafe fn find_adapter_and_output(name: Option<&str>) -> Option<(
    windows::Win32::Graphics::Dxgi::IDXGIAdapter1,
    windows::Win32::Graphics::Dxgi::IDXGIOutput1,
)> {
    use windows::core::Interface;
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput1};

    let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
    let mut candidates = Vec::new();
    let mut coords = Vec::new();

    let mut ai = 0u32;
    while let Ok(adapter) = factory.EnumAdapters1(ai) {
        let mut oi = 0u32;
        while let Ok(output) = adapter.EnumOutputs(oi) {
            if let Ok(output1) = output.cast::<IDXGIOutput1>() {
                if let Ok(desc) = output1.GetDesc() {
                    let len = desc.DeviceName.iter().position(|c| *c == 0).unwrap_or(0);
                    let wanted = name
                        .is_none_or(|n| n == String::from_utf16_lossy(&desc.DeviceName[..len]));
                    if wanted && desc.AttachedToDesktop.as_bool() {
                        let r = desc.DesktopCoordinates;
                        coords.push((r.left, r.top, r.right, r.bottom));
                        candidates.push((adapter.clone(), output1));
                    }
                }
            }
            oi += 1;
        }
        ai += 1;
    }

    let idx = choose_primary_output(&coords)?;
    candidates.into_iter().nth(idx)
}

#[cfg(windows)]
impl D3d11DuplicationCapturer {
    fn new_with_options(
        target_width: u32,
        target_height: u32,
        with_staging: bool,
        view: &View,
        capture_cursor: bool,
    ) -> Result<Self, ()> {
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN};
        use windows::Win32::Graphics::Direct3D11::*;
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
        };
        use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIOutput1};

        unsafe {
            let mut device = None;
            let mut context = None;
            let mut chosen_output: Option<IDXGIOutput1> = None;

            let monitor = match view {
                View::Monitor(id) => id.as_deref(),
                View::Game | View::AllMonitors => None,
            };
            let mut found = find_adapter_and_output(monitor);
            if monitor.is_some() && found.is_none() {
                // The chosen monitor is not connected: never record another one in its place
                return Err(());
            }
            // A monitor plugged into the motherboard is still encoded by the NVIDIA card
            let is_nvidia = |adapter: &windows::Win32::Graphics::Dxgi::IDXGIAdapter1| {
                adapter.GetDesc1().is_ok_and(|d| d.VendorId == NVIDIA_VENDOR_ID)
            };
            if monitor.is_some() && found.as_ref().is_some_and(|(a, _)| !is_nvidia(a)) {
                if let Some(main) = find_adapter_and_output(None).filter(|(a, _)| is_nvidia(a)) {
                    found = Some(main);
                }
            }
            if let Some((adapter, output1)) = found {
                let adapter_base: windows::Win32::Graphics::Dxgi::IDXGIAdapter =
                    adapter.cast().map_err(|_| ())?;
                if D3D11CreateDevice(
                    &adapter_base,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .is_ok()
                {
                    chosen_output = Some(output1);
                }
            }

            if device.is_none() {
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
            }

            let device = device.ok_or(())?;
            let context = context.ok_or(())?;
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
            let mut game = None;
            let mut monitors = None;
            match view {
                View::Game => {
                    game = Some(
                        super::game::GameCapture::new(&device, capture_cursor).map_err(|_| ())?,
                    );
                }
                View::Monitor(_) | View::AllMonitors => {
                    let capture =
                        super::monitors::MonitorCapture::new(&device, view, capture_cursor);
                    match (capture, view) {
                        (Ok(capture), _) => monitors = Some(capture),
                        // Older Windows: the main monitor can still be captured the older way
                        (Err(_), View::Monitor(None)) => {}
                        (Err(_), _) => return Err(()),
                    }
                }
            }
            let use_duplication = game.is_none() && monitors.is_none();
            let (duplication, src_w, src_h) = if !use_duplication {
                (None, target_width, target_height)
            } else {
                let output1 = match chosen_output {
                    Some(o) => o,
                    None => {
                        let dxgi_device: IDXGIDevice = device.cast().map_err(|_| ())?;
                        let adapter = dxgi_device.GetAdapter().map_err(|_| ())?;
                        let output = adapter.EnumOutputs(0).map_err(|_| ())?;
                        output.cast().map_err(|_| ())?
                    }
                };
                let desc = output1.GetDesc().map_err(|_| ())?;
                let r = desc.DesktopCoordinates;
                let duplication = output1.DuplicateOutput(&device).map_err(|_| ())?;
                (
                    Some(duplication),
                    (r.right - r.left).max(1) as u32,
                    (r.bottom - r.top).max(1) as u32,
                )
            };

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
            let mut vp_caps = D3D11_VIDEO_PROCESSOR_CAPS::default();
            let max_input_streams = if processor_enum.GetVideoProcessorCaps(&mut vp_caps).is_ok() {
                vp_caps.MaxInputStreams
            } else {
                1
            };
            let processor = video_device
                .CreateVideoProcessor(&processor_enum, 0)
                .map_err(|_| ())?;
            configure_video_processor_color_space(&video_context, &processor);
            if max_input_streams >= 2 {
                configure_video_processor_substream_color_space(&video_context, &processor, 1);
            }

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

            // Optional CPU-readable NV12 staging texture (legacy FFmpeg pipe fallback only)
            let nv12_staging_tex = if with_staging {
                let staging_desc = D3D11_TEXTURE2D_DESC {
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    ..gpu_desc
                };
                let mut tex = None;
                device
                    .CreateTexture2D(&staging_desc, None, Some(&mut tex))
                    .map_err(|_| ())?;
                Some(tex.ok_or(())?)
            } else {
                None
            };

            // Clean VRAM copy of the desktop BGRA frame for zero-copy GPU cursor re-compositing
            // (prevents cursor ghost trails when the cursor moves over a static desktop).
            // Other sources create their texture with the first picture, when its size is known.
            let (desktop_bgra_tex, desktop_in_view) = if !with_staging && use_duplication {
                let bgra_desc = D3D11_TEXTURE2D_DESC {
                    Width: src_w,
                    Height: src_h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: 0,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut tex = None;
                device
                    .CreateTexture2D(&bgra_desc, None, Some(&mut tex))
                    .map_err(|_| ())?;
                let tex = tex.ok_or(())?;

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
                let mut view = None;
                video_device
                    .CreateVideoProcessorInputView(
                        &tex,
                        &processor_enum,
                        &in_view_desc,
                        Some(&mut view),
                    )
                    .map_err(|_| ())?;
                (Some(tex), Some(view.ok_or(())?))
            } else {
                (None, None)
            };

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
                game,
                monitors,
                video_device,
                video_context,
                processor,
                processor_enum,
                nv12_gpu_tex,
                nv12_staging_tex,
                desktop_bgra_tex,
                desktop_in_view,
                cursor_bgra_tex: None,
                cursor_in_view: None,
                cursor_tex_dims: (0, 0),
                max_input_streams,
                out_view,
                src_width: src_w,
                src_height: src_h,
                target_width,
                target_height,
                cursor: CursorState::default(),
                has_desktop_frame: false,
            })
        }
    }

    /// Only the game is captured and no game is open.
    fn game_missing(&self) -> bool {
        self.game.as_ref().is_some_and(|g| !g.has_game())
    }

    /// Copies what the game window or the monitors drew since the last call into
    /// `desktop_bgra_tex`. Returns `true` when there is a new picture to encode.
    fn acquire_wgc(&mut self) -> Result<bool, DuplicationError> {
        let (size, frames) = if let Some(monitors) = self.monitors.as_mut() {
            if monitors.layout_changed() {
                return Err(DuplicationError::AccessLost);
            }
            (monitors.size(), monitors.next_frames())
        } else if let Some(game) = self.game.as_mut() {
            if game.follow_game() {
                self.has_desktop_frame = false;
            }
            let Some(frame) = game.next_frame() else {
                return Ok(false);
            };
            // Only the game itself, without title bar and borders
            let size = (
                frame.area.right - frame.area.left,
                frame.area.bottom - frame.area.top,
            );
            (size, vec![(frame.texture, frame.area, (0, 0))])
        } else {
            return Ok(false);
        };
        if frames.is_empty() || !self.ensure_picture_texture(size) {
            return Ok(false);
        }
        let Some(ref dst) = self.desktop_bgra_tex else {
            return Ok(false);
        };
        for (texture, area, (x, y)) in &frames {
            unsafe {
                self.context
                    .CopySubresourceRegion(dst, 0, *x, *y, 0, texture, 0, Some(area));
            }
        }
        self.has_desktop_frame = true;
        Ok(true)
    }

    /// Makes `desktop_bgra_tex` exactly `size`. Returns `false` if the GPU refuses.
    fn ensure_picture_texture(&mut self, size: (u32, u32)) -> bool {
        use windows::Win32::Graphics::Direct3D11::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

        if self.desktop_bgra_tex.is_some() && (self.src_width, self.src_height) == size {
            return true;
        }
        let (w, h) = size;
        // Starts black, for the corners that no monitor covers
        let black = vec![0u8; w as usize * h as usize * 4];
        let initial = D3D11_SUBRESOURCE_DATA {
            pSysMem: black.as_ptr() as *const _,
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        unsafe {
            let mut tex = None;
            let _ = self.device.CreateTexture2D(&desc, Some(&initial), Some(&mut tex));
            let Some(tex) = tex else { return false };
            let mut view = None;
            let _ = self.video_device.CreateVideoProcessorInputView(
                &tex,
                &self.processor_enum,
                &view_desc,
                Some(&mut view),
            );
            let Some(view) = view else { return false };
            self.desktop_bgra_tex = Some(tex);
            self.desktop_in_view = Some(view);
            self.src_width = w;
            self.src_height = h;
            self.place_picture();
        }
        true
    }

    /// Centers the picture in the clip, keeping its shape, with black bars where it does not fit.
    unsafe fn place_picture(&self) {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA,
        };

        let (left, top, right, bottom) = super::game::fit_centered(
            (self.src_width, self.src_height),
            (self.target_width, self.target_height),
        );
        let src = RECT {
            left: 0,
            top: 0,
            right: self.src_width as i32,
            bottom: self.src_height as i32,
        };
        let dst = RECT { left, top, right, bottom };
        let vc = &self.video_context;
        vc.VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&src));
        vc.VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&dst));
        let black = D3D11_VIDEO_COLOR {
            Anonymous: D3D11_VIDEO_COLOR_0 {
                RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0.0, G: 0.0, B: 0.0, A: 1.0 },
            },
        };
        vc.VideoProcessorSetOutputBackgroundColor(&self.processor, false, &black);
    }

    fn has_visible_cursor(&self) -> bool {
        self.cursor.visible && self.cursor.width > 0 && self.cursor.height > 0 && !self.cursor.data.is_empty()
    }

    /// Copies the converted picture from the GPU into `out_nv12` (FFmpeg pipe fallback only).
    fn read_nv12(&self, out_nv12: &mut [u8]) {
        use windows::Win32::Graphics::Direct3D11::{D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ};
        unsafe {
            if let Some(ref staging) = self.nv12_staging_tex {
                self.context.CopyResource(staging, &self.nv12_gpu_tex);

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                if self
                    .context
                    .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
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
                    self.context.Unmap(staging, 0);
                }
            }
        }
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
        if cw <= 0 || ch <= 0 {
            return;
        }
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
        if self.duplication.is_none() {
            if !self.acquire_wgc()? {
                return Err(DuplicationError::Timeout);
            }
            self.render_vram_to_nv12(false);
            self.read_nv12(out_nv12);
            return Ok(());
        }
        let Some(duplication) = self.duplication.clone() else {
            return Err(DuplicationError::AccessLost);
        };
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D11::*;
        use windows::Win32::Graphics::Dxgi::{
            DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
            DXGI_OUTDUPL_POINTER_SHAPE_INFO,
        };

        unsafe {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            match duplication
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
                    if duplication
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
                let _ = duplication.ReleaseFrame();
                return Err(DuplicationError::Timeout);
            }

            let Some(res) = resource else {
                let _ = duplication.ReleaseFrame();
                return Err(DuplicationError::Timeout);
            };
            let bgra_tex: ID3D11Texture2D = match res.cast() {
                Ok(t) => t,
                Err(_) => {
                    let _ = duplication.ReleaseFrame();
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

                    self.read_nv12(out_nv12);
                }
            }

            let _ = duplication.ReleaseFrame();
            let _ = &self.device;
            Ok(())
        }
    }

    /// Uploads the cached cursor bitmap once per shape change into a small BGRA GPU texture
    /// (converting monochrome/masked XOR cursors into crisp high-contrast BGRA for GPU substream blending).
    fn upload_cursor_texture(&mut self) {
        use windows::Win32::Graphics::Direct3D11::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
        use windows::Win32::Graphics::Dxgi::{
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
        };

        let c = &self.cursor;
        if c.width == 0 || c.height == 0 || c.data.is_empty() {
            return;
        }
        let is_mono = c.shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
        let cw = c.width;
        let ch = if is_mono { c.height / 2 } else { c.height };
        if cw == 0 || ch == 0 {
            return;
        }

        let mut bgra = vec![0u8; (cw as usize) * (ch as usize) * 4];
        let pitch = c.pitch as usize;

        for row in 0..(ch as usize) {
            for col in 0..(cw as usize) {
                let dst = (row * (cw as usize) + col) * 4;
                if is_mono {
                    let and_off = row * pitch + col / 8;
                    let xor_off = (row + (ch as usize)) * pitch + col / 8;
                    if xor_off >= c.data.len() {
                        continue;
                    }
                    let mask = 0x80u8 >> (col & 7);
                    let and_bit = (c.data[and_off] & mask) != 0;
                    let xor_bit = (c.data[xor_off] & mask) != 0;
                    match (and_bit, xor_bit) {
                        (false, false) => {
                            bgra[dst..dst + 4].copy_from_slice(&[0, 0, 0, 255]);
                        }
                        (false, true) | (true, true) => {
                            bgra[dst..dst + 4].copy_from_slice(&[255, 255, 255, 255]);
                        }
                        (true, false) => {}
                    }
                } else {
                    let off = row * pitch + col * 4;
                    if off + 3 >= c.data.len() {
                        continue;
                    }
                    let b = c.data[off];
                    let g = c.data[off + 1];
                    let r = c.data[off + 2];
                    let a = c.data[off + 3];
                    if c.shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 {
                        bgra[dst..dst + 4].copy_from_slice(&[b, g, r, a]);
                    } else if c.shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
                        if a == 0 {
                            bgra[dst..dst + 4].copy_from_slice(&[b, g, r, 255]);
                        } else if (r | g | b) != 0 {
                            bgra[dst..dst + 4].copy_from_slice(&[255 - b, 255 - g, 255 - r, 255]);
                        }
                    }
                }
            }
        }

        unsafe {
            if self.cursor_tex_dims != (cw, ch) || self.cursor_bgra_tex.is_none() {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: cw,
                    Height: ch,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: 0,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut tex = None;
                if self.device.CreateTexture2D(&desc, None, Some(&mut tex)).is_err() {
                    return;
                }
                let Some(tex) = tex else { return };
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
                let mut view = None;
                if self
                    .video_device
                    .CreateVideoProcessorInputView(
                        &tex,
                        &self.processor_enum,
                        &in_view_desc,
                        Some(&mut view),
                    )
                    .is_err()
                {
                    return;
                }
                self.cursor_bgra_tex = Some(tex);
                self.cursor_in_view = view;
                self.cursor_tex_dims = (cw, ch);
            }

            if let Some(ref tex) = self.cursor_bgra_tex {
                self.context.UpdateSubresource(
                    tex,
                    0,
                    None,
                    bgra.as_ptr() as *const _,
                    cw * 4,
                    0,
                );
            }
        }
    }

    /// Zero-copy VRAM acquisition: copies any updated DXGI desktop texture into `desktop_bgra_tex`
    /// and updates the cached GPU cursor texture on shape changes. Returns `Ok(true)` if either
    /// the desktop or cursor changed and `nv12_gpu_tex` should be re-blitted.
    fn acquire_to_vram(&mut self, capture_cursor: bool) -> Result<bool, DuplicationError> {
        if self.duplication.is_none() {
            return self.acquire_wgc();
        }
        let Some(duplication) = self.duplication.clone() else {
            return Err(DuplicationError::AccessLost);
        };
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
        use windows::Win32::Graphics::Dxgi::{
            DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
            DXGI_OUTDUPL_POINTER_SHAPE_INFO,
        };

        unsafe {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            match duplication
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

            let mut changed = false;

            if capture_cursor && frame_info.LastMouseUpdateTime != 0 {
                let new_vis = frame_info.PointerPosition.Visible.as_bool();
                let new_x = frame_info.PointerPosition.Position.x;
                let new_y = frame_info.PointerPosition.Position.y;
                if new_vis != self.cursor.visible || new_x != self.cursor.x || new_y != self.cursor.y
                {
                    self.cursor.visible = new_vis;
                    self.cursor.x = new_x;
                    self.cursor.y = new_y;
                    changed = true;
                }
                if frame_info.PointerShapeBufferSize > 0 {
                    let needed = frame_info.PointerShapeBufferSize as usize;
                    if self.cursor.data.len() < needed {
                        self.cursor.data.resize(needed, 0);
                    }
                    let mut req_size = 0u32;
                    let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
                    if duplication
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
                        self.upload_cursor_texture();
                        changed = true;
                    }
                }
            }

            if frame_info.LastPresentTime != 0 || frame_info.AccumulatedFrames != 0 {
                if let Some(res) = resource {
                    if let Ok(bgra_tex) = res.cast::<ID3D11Texture2D>() {
                        if let Some(ref dst) = self.desktop_bgra_tex {
                            self.context.CopyResource(dst, &bgra_tex);
                            self.has_desktop_frame = true;
                            changed = true;
                        }
                    }
                }
            }

            let _ = duplication.ReleaseFrame();
            Ok(changed)
        }
    }

    /// Blits `desktop_bgra_tex` (+ optional GPU substream 1 cursor) into `nv12_gpu_tex` in VRAM.
    fn render_vram_to_nv12(&mut self, capture_cursor: bool) {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_PROCESSOR_STREAM;

        let Some(ref desktop_view) = self.desktop_in_view else {
            return;
        };

        unsafe {
            let mut cursor_stream: Option<D3D11_VIDEO_PROCESSOR_STREAM> = None;

            if capture_cursor
                && self.has_visible_cursor()
                && self.max_input_streams >= 2
                && self.cursor_in_view.is_some()
            {
                let (cw, ch) = self.cursor_tex_dims;
                if cw > 0 && ch > 0 {
                    let sx = (self.target_width as f64) / (self.src_width.max(1) as f64);
                    let sy = (self.target_height as f64) / (self.src_height.max(1) as f64);
                    let dst_l = (self.cursor.x as f64 * sx).round() as i32;
                    let dst_t = (self.cursor.y as f64 * sy).round() as i32;
                    let dst_w = ((cw as f64 * sx).round() as i32).max(1);
                    let dst_h = ((ch as f64 * sy).round() as i32).max(1);
                    let dst_r = dst_l + dst_w;
                    let dst_b = dst_t + dst_h;

                    let tw = self.target_width as i32;
                    let th = self.target_height as i32;
                    let clip_l = dst_l.clamp(0, tw);
                    let clip_t = dst_t.clamp(0, th);
                    let clip_r = dst_r.clamp(0, tw);
                    let clip_b = dst_b.clamp(0, th);

                    if clip_r > clip_l && clip_b > clip_t {
                        let src_l = (((clip_l - dst_l) as f64) / sx).floor().clamp(0.0, (cw - 1) as f64) as i32;
                        let src_t = (((clip_t - dst_t) as f64) / sy).floor().clamp(0.0, (ch - 1) as f64) as i32;
                        let src_r = (((clip_r - dst_l) as f64) / sx).ceil().clamp((src_l + 1) as f64, cw as f64) as i32;
                        let src_b = (((clip_b - dst_t) as f64) / sy).ceil().clamp((src_t + 1) as f64, ch as f64) as i32;

                        let src_rect = RECT {
                            left: src_l,
                            top: src_t,
                            right: src_r,
                            bottom: src_b,
                        };
                        let dst_rect = RECT {
                            left: clip_l,
                            top: clip_t,
                            right: clip_r,
                            bottom: clip_b,
                        };
                        self.video_context.VideoProcessorSetStreamSourceRect(
                            &self.processor,
                            1,
                            true,
                            Some(&src_rect),
                        );
                        self.video_context.VideoProcessorSetStreamDestRect(
                            &self.processor,
                            1,
                            true,
                            Some(&dst_rect),
                        );
                        self.video_context.VideoProcessorSetStreamAlpha(
                            &self.processor,
                            1,
                            true,
                            1.0,
                        );
                        cursor_stream = Some(D3D11_VIDEO_PROCESSOR_STREAM {
                            Enable: true.into(),
                            pInputSurface: std::mem::ManuallyDrop::new(self.cursor_in_view.clone()),
                            ..Default::default()
                        });
                    }
                }
            }

            let stream0 = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(desktop_view.clone())),
                ..Default::default()
            };

            if let Some(stream1) = cursor_stream {
                let mut streams = [stream0, stream1];
                let _ = self.video_context.VideoProcessorBlt(
                    &self.processor,
                    &self.out_view,
                    0,
                    &streams,
                );
                std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
                std::mem::ManuallyDrop::drop(&mut streams[1].pInputSurface);
            } else {
                let mut streams = [stream0];
                let _ = self.video_context.VideoProcessorBlt(
                    &self.processor,
                    &self.out_view,
                    0,
                    &streams,
                );
                std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
            }
        }
    }
}

#[cfg(windows)]
unsafe fn configure_video_processor_substream_color_space(
    video_context: &windows::Win32::Graphics::Direct3D11::ID3D11VideoContext,
    processor: &windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessor,
    stream_index: u32,
) {
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D11::ID3D11VideoContext1;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;

    video_context.VideoProcessorSetStreamAutoProcessingMode(processor, stream_index, false);
    if let Ok(vc1) = video_context.cast::<ID3D11VideoContext1>() {
        vc1.VideoProcessorSetStreamColorSpace1(
            processor,
            stream_index,
            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
        );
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
    fn test_signal_monitor_reports_only_after_grace_and_recovers() {
        let t0 = Instant::now();
        let mut m = SignalMonitor::default();
        assert!(!m.update(false, t0));
        assert!(!m.update(false, t0 + NO_SIGNAL_GRACE - Duration::from_millis(1)));
        assert!(m.update(false, t0 + NO_SIGNAL_GRACE));
        assert!(!m.update(true, t0 + NO_SIGNAL_GRACE * 2));
        // A later outage gets its own full grace period
        assert!(!m.update(false, t0 + NO_SIGNAL_GRACE * 3));
        assert!(m.update(false, t0 + NO_SIGNAL_GRACE * 4));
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

    #[test]
    fn test_choose_primary_output_half_open_bounds() {
        assert_eq!(choose_primary_output(&[]), None);
        // Monitor directly left of primary ends at x == 0 and must NOT match (0, 0).
        assert_eq!(
            choose_primary_output(&[(-1920, 0, 0, 1080), (0, 0, 2560, 1440)]),
            Some(1)
        );
        // Fallback to index 0 if no output contains (0, 0).
        assert_eq!(
            choose_primary_output(&[(100, 0, 2020, 1080), (2020, 0, 3940, 1080)]),
            Some(0)
        );
    }

    #[test]
    fn test_dxgi_retry_backoff_caps_at_1000ms() {
        assert_eq!(dxgi_retry_backoff_ms(1), 25);
        assert_eq!(dxgi_retry_backoff_ms(2), 50);
        assert_eq!(dxgi_retry_backoff_ms(3), 100);
        assert_eq!(dxgi_retry_backoff_ms(4), 250);
        assert_eq!(dxgi_retry_backoff_ms(5), 500);
        assert_eq!(dxgi_retry_backoff_ms(6), 1000);
        assert_eq!(dxgi_retry_backoff_ms(100), 1000);
    }
}
