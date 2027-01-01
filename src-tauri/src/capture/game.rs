//! Finds the game being played and captures only its window (Windows Graphics Capture), so the
//! desktop, notifications and other windows never end up in a clip.

/// Programs that are never the game, even in fullscreen or inside a game folder.
const NOT_GAMES: &[&str] = &[
    // This app, Windows and remote desktops
    "quickclipping", "explorer", "applicationframehost", "searchhost", "startmenuexperiencehost",
    "shellexperiencehost", "lockapp", "logonui", "rundll32", "taskmgr", "snippingtool", "photos",
    "windowsterminal", "powershell", "pwsh", "cmd", "conhost", "mstsc", "anydesk", "teamviewer",
    "parsecd", "textinputhost", "systemsettings", "nvidia overlay", "nvidia app",
    // Browsers
    "chrome", "msedge", "msedgewebview2", "firefox", "zen", "brave", "opera", "vivaldi", "arc",
    // Game launchers
    "steam", "steamwebhelper", "epicgameslauncher", "epicwebhelper", "riotclientservices",
    "riotclientux", "riotclientuxrender", "riot client", "leagueclient", "leagueclientux",
    "leagueclientuxrender", "battle.net", "eadesktop", "ealauncher", "origin", "upc",
    "ubisoftconnect", "uplaywebcore", "galaxyclient", "xboxpcapp", "wallpaper32", "wallpaper64",
    "ui32", "ui64", "crashpad_handler", "unitycrashhandler64",
    // Chat, media and work
    "discord", "discordptb", "discordcanary", "spotify", "whatsapp", "whatsapp.root", "telegram",
    "slack", "teams", "ms-teams", "zoom", "vlc", "mpv", "mpc-hc", "mpc-hc64", "mpc-be64",
    "potplayermini64", "wmplayer", "obs32", "obs64", "medal", "powerpnt", "winword", "excel",
    "acrobat", "code", "cursor", "devenv", "claude",
];

/// Folders where stores install games.
const GAME_FOLDERS: &[&str] = &[
    r"\steamapps\common\",
    r"\epic games\",
    r"\riot games\",
    r"\xboxgames\",
    r"\gog games\",
    r"\gog galaxy\games\",
    r"\ubisoft game launcher\games\",
    r"\ea games\",
    r"\origin games\",
    r"\roblox\",
    r"\.minecraft\",
];

/// Decides whether the program at `exe_path` is a game. `known_to_windows` asks the Windows game
/// list and only runs when the cheaper rules do not settle it.
pub(crate) fn looks_like_game(
    exe_path: &str,
    fullscreen: bool,
    known_to_windows: impl FnOnce(&str) -> bool,
) -> bool {
    let path = exe_path.to_lowercase();
    let file = path.rsplit('\\').next().unwrap_or(&path);
    let name = file.strip_suffix(".exe").unwrap_or(file);
    if name.is_empty() || NOT_GAMES.contains(&name) {
        return false;
    }
    fullscreen || GAME_FOLDERS.iter().any(|f| path.contains(f)) || known_to_windows(&path)
}

/// Largest centered area of `target` with the shape of `src`: `(left, top, right, bottom)`.
/// Even edges keep the half-resolution color plane aligned.
pub(crate) fn fit_centered(src: (u32, u32), target: (u32, u32)) -> (i32, i32, i32, i32) {
    let (sw, sh) = (src.0.max(1) as u64, src.1.max(1) as u64);
    let (tw, th) = (target.0 as u64, target.1 as u64);
    let (w, h) = if sw * th >= sh * tw {
        (tw, (tw * sh + sw / 2) / sw)
    } else {
        ((th * sw + sh / 2) / sh, th)
    };
    let w = (w.max(2) & !1).min(tw);
    let h = (h.max(2) & !1).min(th);
    let left = ((tw - w) / 2) & !1;
    let top = ((th - h) / 2) & !1;
    (left as i32, top as i32, (left + w) as i32, (top + h) as i32)
}

#[cfg(windows)]
pub(crate) use win::GameCapture;

#[cfg(windows)]
mod win {
    use super::looks_like_game;
    use std::time::{Duration, Instant};
    use windows::core::{Interface, PWSTR};
    use windows::Foundation::TimeSpan;
    use windows::Graphics::Capture::{
        Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
    };
    use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
    use windows::Graphics::DirectX::DirectXPixelFormat;
    use windows::Graphics::SizeInt32;
    use windows::Win32::Foundation::{CloseHandle, HWND, POINT, RECT};
    use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D, D3D11_BOX};
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;
    use windows::Win32::Graphics::Gdi::{
        ClientToScreen, GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
        RRF_RT_REG_SZ,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::System::WinRT::Direct3D11::{
        CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
    };
    use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClientRect, GetForegroundWindow, GetWindow, GetWindowThreadProcessId, IsWindow,
        IsWindowVisible, GW_OWNER,
    };

    /// How often the window in front is checked.
    const POLL: Duration = Duration::from_millis(500);
    /// Smaller windows are splash screens or dialogs.
    const MIN_CLIENT: (i32, i32) = (480, 270);
    const BUFFERS: i32 = 3;

    pub(crate) struct GameFrame {
        pub texture: ID3D11Texture2D,
        /// The game's picture inside `texture`, without title bar and borders.
        pub area: D3D11_BOX,
    }

    struct Target {
        hwnd: HWND,
        pool: Direct3D11CaptureFramePool,
        session: GraphicsCaptureSession,
        size: SizeInt32,
        cursor_on: bool,
    }

    impl Drop for Target {
        fn drop(&mut self) {
            let _ = self.session.Close();
            let _ = self.pool.Close();
        }
    }

    pub(crate) struct GameCapture {
        device: IDirect3DDevice,
        capture_cursor: bool,
        target: Option<Target>,
        last_poll: Option<Instant>,
        /// Last window judged (window, process, fullscreen), so its path is read only once.
        verdict: Option<((isize, u32, bool), bool)>,
    }

    impl GameCapture {
        pub fn new(device: &ID3D11Device, capture_cursor: bool) -> windows::core::Result<Self> {
            let dxgi: IDXGIDevice = device.cast()?;
            let device = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
            Ok(Self {
                device,
                capture_cursor,
                target: None,
                last_poll: None,
                verdict: None,
            })
        }

        pub fn has_game(&self) -> bool {
            self.target.is_some()
        }

        /// Follows the game in front. Returns `true` when a different window is now captured.
        /// A game left behind another window stays selected until it closes.
        pub fn follow_game(&mut self) -> bool {
            if self.last_poll.is_some_and(|t| t.elapsed() < POLL) {
                return false;
            }
            self.last_poll = Some(Instant::now());

            if self.target.as_ref().is_some_and(|t| !unsafe { IsWindow(t.hwnd) }.as_bool()) {
                self.target = None;
            }
            let front = unsafe { GetForegroundWindow() };
            if let Some(t) = self.target.as_mut() {
                // The pointer belongs in the clip only while the game is in front
                let want = self.capture_cursor && t.hwnd == front;
                if want != t.cursor_on && t.session.SetIsCursorCaptureEnabled(want).is_ok() {
                    t.cursor_on = want;
                }
                if t.hwnd == front {
                    return false;
                }
            }
            if front.is_invalid() || !self.is_game_window(front) {
                return false;
            }
            match self.open(front) {
                Ok(target) => {
                    self.target = Some(target);
                    true
                }
                Err(e) => {
                    eprintln!("[QuickClipping] Could not capture the game window: {e}");
                    false
                }
            }
        }

        fn is_game_window(&mut self, hwnd: HWND) -> bool {
            unsafe {
                if !IsWindowVisible(hwnd).as_bool()
                    || GetWindow(hwnd, GW_OWNER).is_ok_and(|o| !o.is_invalid())
                {
                    return false;
                }
                let Some(client) = client_on_screen(hwnd) else {
                    return false;
                };
                if client.right - client.left < MIN_CLIENT.0
                    || client.bottom - client.top < MIN_CLIENT.1
                {
                    return false;
                }
                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                let key = (hwnd.0 as isize, pid, fills_monitor(hwnd, &client));
                if let Some((seen, verdict)) = self.verdict {
                    if seen == key {
                        return verdict;
                    }
                }
                let verdict = process_path(pid)
                    .is_some_and(|path| looks_like_game(&path, key.2, in_windows_game_list));
                self.verdict = Some((key, verdict));
                verdict
            }
        }

        fn open(&self, hwnd: HWND) -> windows::core::Result<Target> {
            let interop =
                windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd)? };
            let size = item.Size()?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &self.device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                BUFFERS,
                size,
            )?;
            let session = pool.CreateCaptureSession(&item)?;
            // Older Windows versions lack these options and keep their defaults
            let _ = session.SetIsBorderRequired(false);
            let _ = session.SetIsCursorCaptureEnabled(self.capture_cursor);
            // Without this, recent Windows versions deliver at most 60 images per second
            let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 10_000 });
            session.StartCapture()?;
            Ok(Target {
                hwnd,
                pool,
                session,
                size,
                cursor_on: self.capture_cursor,
            })
        }

        /// Newest picture of the game, or `None` when nothing was drawn since the last call.
        pub fn next_frame(&mut self) -> Option<GameFrame> {
            let t = self.target.as_mut()?;
            let mut newest = None;
            while let Ok(frame) = t.pool.TryGetNextFrame() {
                newest = Some(frame);
            }
            let frame = newest?;
            let size = frame.ContentSize().ok()?;
            if size != t.size {
                // The window was resized: this picture may be cut, the next one will not be
                drop(frame);
                if size.Width > 0
                    && size.Height > 0
                    && t.pool
                        .Recreate(
                            &self.device,
                            DirectXPixelFormat::B8G8R8A8UIntNormalized,
                            BUFFERS,
                            size,
                        )
                        .is_ok()
                {
                    t.size = size;
                }
                return None;
            }
            let access: IDirect3DDxgiInterfaceAccess = frame.Surface().ok()?.cast().ok()?;
            let texture: ID3D11Texture2D = unsafe { access.GetInterface().ok()? };
            let area = client_area(t.hwnd, size)?;
            Some(GameFrame { texture, area })
        }
    }

    unsafe fn client_on_screen(hwnd: HWND) -> Option<RECT> {
        let mut r = RECT::default();
        GetClientRect(hwnd, &mut r).ok()?;
        let mut origin = POINT::default();
        if !ClientToScreen(hwnd, &mut origin).as_bool() {
            return None;
        }
        Some(RECT {
            left: origin.x,
            top: origin.y,
            right: origin.x + r.right,
            bottom: origin.y + r.bottom,
        })
    }

    unsafe fn fills_monitor(hwnd: HWND, client: &RECT) -> bool {
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(monitor, &mut info).as_bool()
            && client.left <= info.rcMonitor.left
            && client.top <= info.rcMonitor.top
            && client.right >= info.rcMonitor.right
            && client.bottom >= info.rcMonitor.bottom
    }

    /// Where the game's picture sits inside a captured image of its whole window.
    fn client_area(hwnd: HWND, size: SizeInt32) -> Option<D3D11_BOX> {
        unsafe {
            let client = client_on_screen(hwnd)?;
            let mut window = RECT::default();
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut window as *mut _ as *mut _,
                std::mem::size_of::<RECT>() as u32,
            )
            .ok()?;
            let left = (client.left - window.left).clamp(0, size.Width);
            let top = (client.top - window.top).clamp(0, size.Height);
            let right = (client.right - window.left).clamp(left, size.Width);
            let bottom = (client.bottom - window.top).clamp(top, size.Height);
            // A minimized window has no picture
            if right - left < 16 || bottom - top < 16 {
                return None;
            }
            Some(D3D11_BOX {
                left: left as u32,
                top: top as u32,
                front: 0,
                right: right as u32,
                bottom: bottom as u32,
                back: 1,
            })
        }
    }

    unsafe fn process_path(pid: u32) -> Option<String> {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let read = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(process);
        read.ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }

    /// Windows keeps the games it recognized (for Game Bar) in the current user's registry.
    fn in_windows_game_list(path_lower: &str) -> bool {
        unsafe {
            let mut root = HKEY::default();
            if RegOpenKeyExW(
                HKEY_CURRENT_USER,
                windows::core::w!(r"System\GameConfigStore\Children"),
                0,
                KEY_READ,
                &mut root,
            )
            .is_err()
            {
                return false;
            }
            let mut found = false;
            let mut index = 0u32;
            loop {
                let mut name = [0u16; 256];
                let mut name_len = name.len() as u32;
                if RegEnumKeyExW(
                    root,
                    index,
                    PWSTR(name.as_mut_ptr()),
                    &mut name_len,
                    None,
                    PWSTR::null(),
                    None,
                    None,
                )
                .is_err()
                {
                    break;
                }
                index += 1;
                let mut value = [0u16; 1024];
                let mut bytes = std::mem::size_of_val(&value) as u32;
                let read = RegGetValueW(
                    root,
                    PWSTR(name.as_mut_ptr()),
                    windows::core::w!("MatchedExeFullPath"),
                    RRF_RT_REG_SZ,
                    None,
                    Some(value.as_mut_ptr() as *mut _),
                    Some(&mut bytes),
                );
                if read.is_ok() {
                    let chars = (bytes as usize / 2).min(value.len());
                    let listed = String::from_utf16_lossy(&value[..chars]);
                    if listed.trim_end_matches('\0').to_lowercase() == path_lower {
                        found = true;
                        break;
                    }
                }
            }
            let _ = RegCloseKey(root);
            found
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNKNOWN: fn(&str) -> bool = |_| false;

    #[test]
    fn games_are_found_by_folder_windows_list_or_fullscreen() {
        let steam = r"D:\SteamLibrary\steamapps\common\Some Game\bin64\game.exe";
        assert!(looks_like_game(steam, false, UNKNOWN));
        assert!(!looks_like_game(r"C:\Tools\editor.exe", false, UNKNOWN));
        assert!(looks_like_game(r"C:\Games\Indie.exe", false, |p| p == r"c:\games\indie.exe"));
        assert!(looks_like_game(r"C:\Games\Indie.exe", true, UNKNOWN));
    }

    #[test]
    fn launchers_browsers_and_chat_are_never_the_game() {
        for path in [
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Riot Games\League of Legends\LeagueClientUx.exe",
            r"C:\Program Files (x86)\Steam\steamapps\common\wallpaper_engine\ui32.exe",
            r"C:\Users\me\AppData\Local\Discord\app-1\Discord.exe",
            r"C:\Windows\explorer.exe",
            "",
        ] {
            assert!(!looks_like_game(path, true, |_| true), "{path}");
        }
    }

    #[test]
    fn picture_keeps_its_shape_inside_the_clip() {
        assert_eq!(fit_centered((1920, 1080), (1920, 1080)), (0, 0, 1920, 1080));
        assert_eq!(fit_centered((2560, 1440), (1920, 1080)), (0, 0, 1920, 1080));
        // 4:3 gets bars on the sides, ultrawide above and below
        assert_eq!(fit_centered((1024, 768), (1920, 1080)), (240, 0, 1680, 1080));
        assert_eq!(fit_centered((3440, 1440), (1920, 1080)), (0, 138, 1920, 942));
        for src in [(1, 5000), (5000, 1), (1919, 1017), (801, 601)] {
            let (l, t, r, b) = fit_centered(src, (1280, 720));
            assert!(l >= 0 && t >= 0 && r <= 1280 && b <= 720 && l < r && t < b, "{src:?}");
            assert!([l, t, r, b].iter().all(|v| v % 2 == 0), "{src:?}");
        }
    }
}
