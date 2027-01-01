//! The connected monitors, and what each video of a capture session shows.

use crate::config::{AppSettings, CaptureSource};
use serde::Serialize;

/// Widest or tallest picture that H.264 encoders accept.
const MAX_SIDE: f64 = 4096.0;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Monitor {
    /// Windows device name, such as `\\.\DISPLAY1`.
    pub id: String,
    /// 1 is the main monitor; the others follow from left to right.
    pub number: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(skip)]
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) handle: isize,
}

/// What one video shows.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum View {
    Game,
    /// One monitor by device name, or the main one.
    Monitor(Option<String>),
    AllMonitors,
}

/// One video to record: what it shows, its size and bitrate ceiling.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Output {
    pub view: View,
    /// Added to the file name when several clips are saved at once.
    pub label: Option<String>,
    pub size: (u32, u32),
    pub bitrate_kbps: u32,
}

impl Output {
    pub fn apply_to(&self, settings: &mut AppSettings) {
        (settings.width, settings.height) = self.size;
        settings.bitrate_kbps = self.bitrate_kbps;
    }
}

/// The videos that `settings` asks for. Never empty; the first one is the main monitor or game.
pub(crate) fn plan(settings: &AppSettings, monitors: &[Monitor]) -> Vec<Output> {
    let target = (settings.width, settings.height);
    let output = |view, label, size: (u32, u32)| {
        let pixels = |s: (u32, u32)| s.0 as f64 * s.1 as f64;
        let growth = (pixels(size) / pixels(target).max(1.0)).powf(0.85).max(1.0);
        Output {
            view,
            label,
            size,
            bitrate_kbps: (settings.bitrate_kbps as f64 * growth) as u32,
        }
    };
    let own_size = |m: &Monitor| {
        output_size((m.width, m.height), m.width.min(m.height), target)
    };
    match settings.capture_source {
        CaptureSource::Game => vec![output(View::Game, None, target)],
        CaptureSource::Monitor => {
            let id = settings.capture_monitor.clone();
            let size = match &id {
                Some(id) => monitors.iter().find(|m| &m.id == id),
                None => monitors.first(),
            }
            .map_or(target, own_size);
            vec![output(View::Monitor(id), None, size)]
        }
        CaptureSource::AllSeparate if monitors.len() > 1 => monitors
            .iter()
            .map(|m| {
                let label = Some(format!("monitor{}", m.number));
                output(View::Monitor(Some(m.id.clone())), label, own_size(m))
            })
            .collect(),
        CaptureSource::AllTogether | CaptureSource::AllSeparate => {
            let (_, canvas) = arrange(monitors);
            let sharpest = monitors.iter().map(|m| m.width.min(m.height)).max();
            let size = sharpest.map_or(target, |side| output_size(canvas, side, target));
            vec![output(View::AllMonitors, None, size)]
        }
    }
}

/// Size of a clip showing `src`: same shape, scaled so that a monitor whose short side is
/// `short_side` gets the chosen resolution. Common 16:9 monitors get exactly `target`.
fn output_size(src: (u32, u32), short_side: u32, target: (u32, u32)) -> (u32, u32) {
    let (sw, sh) = (src.0.max(1) as f64, src.1.max(1) as f64);
    let (tw, th) = (target.0 as f64, target.1 as f64);
    if ((sw / sh) / (tw / th) - 1.0).abs() < 0.01 && short_side == src.1 {
        return target;
    }
    let scale = (th / short_side.max(1) as f64).min(MAX_SIDE / sw.max(sh));
    let even = |v: f64| ((v * scale / 2.0).round() as u32 * 2).clamp(320, MAX_SIDE as u32);
    (even(sw), even(sh))
}

/// Places monitors as they are arranged in Windows: the top-left corner of each one, and the
/// size of the picture that holds them all.
pub(crate) fn arrange(monitors: &[Monitor]) -> (Vec<(u32, u32)>, (u32, u32)) {
    let left = monitors.iter().map(|m| m.x).min().unwrap_or(0);
    let top = monitors.iter().map(|m| m.y).min().unwrap_or(0);
    let spots: Vec<(u32, u32)> = monitors
        .iter()
        .map(|m| ((m.x - left) as u32, (m.y - top) as u32))
        .collect();
    let width = monitors.iter().zip(&spots).map(|(m, s)| s.0 + m.width).max();
    let height = monitors.iter().zip(&spots).map(|(m, s)| s.1 + m.height).max();
    (spots, (width.unwrap_or(0), height.unwrap_or(0)))
}

#[cfg(not(windows))]
pub fn list() -> Vec<Monitor> {
    Vec::new()
}

#[cfg(windows)]
pub use win::list;
#[cfg(windows)]
pub(crate) use win::MonitorCapture;

#[cfg(windows)]
mod win {
    use super::{arrange, Monitor, View};
    use crate::capture::wgc::{item_factory, winrt_device, Stream};
    use std::time::{Duration, Instant};
    use windows::Graphics::Capture::GraphicsCaptureItem;
    use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
    use windows::Win32::Foundation::{BOOL, LPARAM, RECT, TRUE};
    use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D, D3D11_BOX};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
    };

    /// How often a changed monitor arrangement is looked for.
    const LAYOUT_CHECK: Duration = Duration::from_secs(1);

    unsafe extern "system" fn collect(m: HMONITOR, _: HDC, _: *mut RECT, out: LPARAM) -> BOOL {
        (*(out.0 as *mut Vec<HMONITOR>)).push(m);
        TRUE
    }

    /// Connected monitors, the main one first and the others from left to right.
    pub fn list() -> Vec<Monitor> {
        let mut handles: Vec<HMONITOR> = Vec::new();
        unsafe {
            let out = LPARAM(&mut handles as *mut _ as isize);
            let _ = EnumDisplayMonitors(HDC::default(), None, Some(collect), out);
        }
        let mut found: Vec<Monitor> = handles
            .into_iter()
            .filter_map(|handle| {
                let mut info = MONITORINFOEXW::default();
                info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
                let ok = unsafe {
                    GetMonitorInfoW(handle, &mut info as *mut _ as *mut _).as_bool()
                };
                let r = info.monitorInfo.rcMonitor;
                let len = info.szDevice.iter().position(|c| *c == 0).unwrap_or(0);
                (ok && r.right > r.left && r.bottom > r.top).then(|| Monitor {
                    id: String::from_utf16_lossy(&info.szDevice[..len]),
                    number: 0,
                    x: r.left,
                    y: r.top,
                    width: (r.right - r.left) as u32,
                    height: (r.bottom - r.top) as u32,
                    handle: handle.0 as isize,
                })
            })
            .collect();
        // Windows places the main monitor at 0,0
        found.sort_by_key(|m| ((m.x, m.y) != (0, 0), m.x, m.y));
        for (i, m) in found.iter_mut().enumerate() {
            m.number = i as u32 + 1;
        }
        found
    }

    /// The connected monitors that `view` shows.
    fn shown(view: &View) -> Vec<Monitor> {
        let mut monitors = list();
        match view {
            View::Game => monitors.clear(),
            View::Monitor(None) => monitors.truncate(1),
            View::Monitor(Some(id)) => monitors.retain(|m| &m.id == id),
            View::AllMonitors => {}
        }
        monitors
    }

    /// Captures one or all monitors and tells where each picture goes in the shared one.
    pub(crate) struct MonitorCapture {
        device: IDirect3DDevice,
        view: View,
        monitors: Vec<Monitor>,
        streams: Vec<(Stream, (u32, u32))>,
        size: (u32, u32),
        last_check: Instant,
    }

    impl MonitorCapture {
        pub fn new(
            device: &ID3D11Device,
            view: &View,
            capture_cursor: bool,
        ) -> windows::core::Result<Self> {
            let monitors = shown(view);
            let device = winrt_device(device)?;
            let factory = item_factory()?;
            let (spots, size) = arrange(&monitors);
            let mut streams = Vec::with_capacity(monitors.len());
            for (m, spot) in monitors.iter().zip(spots) {
                let handle = HMONITOR(m.handle as *mut _);
                let item: GraphicsCaptureItem = unsafe { factory.CreateForMonitor(handle)? };
                streams.push((Stream::start(&device, &item, capture_cursor)?, spot));
            }
            if streams.is_empty() {
                return Err(windows::Win32::Foundation::E_FAIL.into());
            }
            Ok(Self {
                device,
                view: view.clone(),
                monitors,
                streams,
                size,
                last_check: Instant::now(),
            })
        }

        pub fn size(&self) -> (u32, u32) {
            self.size
        }

        /// A captured monitor was connected, removed, moved or resized since the capture started.
        pub fn layout_changed(&mut self) -> bool {
            if self.last_check.elapsed() < LAYOUT_CHECK {
                return false;
            }
            self.last_check = Instant::now();
            shown(&self.view) != self.monitors
        }

        /// New pictures since the last call: texture, area to copy and destination corner.
        pub fn next_frames(&mut self) -> Vec<(ID3D11Texture2D, D3D11_BOX, (u32, u32))> {
            let mut out = Vec::new();
            for ((stream, spot), m) in self.streams.iter_mut().zip(&self.monitors) {
                let Some(texture) = stream.next(&self.device) else {
                    continue;
                };
                let size = stream.size();
                let area = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: (size.Width as u32).min(m.width),
                    bottom: (size.Height as u32).min(m.height),
                    back: 1,
                };
                out.push((texture, area, *spot));
            }
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(number: u32, x: i32, y: i32, width: u32, height: u32) -> Monitor {
        let id = format!(r"\\.\DISPLAY{number}");
        Monitor { id, number, x, y, width, height, handle: 0 }
    }

    fn settings(source: CaptureSource) -> AppSettings {
        AppSettings { capture_source: source, ..Default::default() }
    }

    #[test]
    fn one_monitor_keeps_its_shape() {
        let both = [monitor(1, 0, 0, 3440, 1440), monitor(2, -1920, 0, 1920, 1080)];
        let mut s = settings(CaptureSource::Monitor);
        let main = plan(&s, &both);
        assert_eq!((main.len(), main[0].size), (1, (2580, 1080)));
        assert_eq!(main[0].view, View::Monitor(None));
        assert!(main[0].bitrate_kbps > s.bitrate_kbps);

        s.capture_monitor = Some(both[1].id.clone());
        let second = plan(&s, &both);
        assert_eq!((second[0].size, second[0].bitrate_kbps), ((1920, 1080), s.bitrate_kbps));
        // Upright monitors are not laid down or squeezed
        let upright = plan(&settings(CaptureSource::Monitor), &[monitor(1, 0, 0, 1080, 1920)]);
        assert_eq!(upright[0].size, (1080, 1920));
    }

    #[test]
    fn together_keeps_the_windows_arrangement() {
        let both = [monitor(1, 0, 0, 1920, 1080), monitor(2, -1920, 120, 1920, 1080)];
        assert_eq!(arrange(&both), (vec![(1920, 0), (0, 120)], (3840, 1200)));
        let out = plan(&settings(CaptureSource::AllTogether), &both);
        assert_eq!((out.len(), out[0].size), (1, (3840, 1200)));
        // Wider than encoders accept: scaled down, same shape
        let wide = [monitor(1, 0, 0, 3440, 1440), monitor(2, 3440, 0, 3440, 1440)];
        assert_eq!(plan(&settings(CaptureSource::AllTogether), &wide)[0].size, (4096, 858));
    }

    #[test]
    fn separate_makes_one_video_per_monitor() {
        let both = [monitor(1, 0, 0, 1920, 1080), monitor(2, 1920, 0, 2560, 1440)];
        let out = plan(&settings(CaptureSource::AllSeparate), &both);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].view, View::Monitor(Some(both[1].id.clone())));
        assert_eq!(out[1].label.as_deref(), Some("monitor2"));
        assert!(out.iter().all(|o| o.size == (1920, 1080)));
        // With a single monitor there is nothing to separate
        let single = plan(&settings(CaptureSource::AllSeparate), &both[..1]);
        assert_eq!((single.len(), &single[0].label), (1, &None));
    }

    #[test]
    fn there_is_always_something_to_record() {
        for source in [
            CaptureSource::Game,
            CaptureSource::Monitor,
            CaptureSource::AllTogether,
            CaptureSource::AllSeparate,
        ] {
            assert_eq!(plan(&settings(source), &[])[0].size, (1920, 1080), "{source:?}");
        }
    }
}
