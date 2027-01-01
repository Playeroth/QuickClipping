use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;
/// 20 ms at 48 kHz stereo = 960 frames = 1920 i16 samples = 3840 bytes.
/// Balances low wakeup overhead (50 Hz vs 100 Hz) with low latency and zero Windows 15.6 ms timer underruns.
pub const CHUNK_MS: u64 = 20;
pub const CHUNK_FRAMES: usize = (AUDIO_SAMPLE_RATE as usize * CHUNK_MS as usize) / 1000;
pub const CHUNK_SAMPLES: usize = CHUNK_FRAMES * (AUDIO_CHANNELS as usize);
pub const CHUNK_BYTES: usize = CHUNK_SAMPLES * 2;
/// Minimum queued samples (40 ms = 2 chunks) required before starting playback after silence,
/// giving a 20 ms jitter cushion so Windows' 15.6 ms timer tick never injects silence holes.
const PRIME_SAMPLES: usize = CHUNK_SAMPLES * 2;
/// Maximum queued samples (160 ms) before trimming excess latency.
const MAX_QUEUED_SAMPLES: usize = CHUNK_SAMPLES * 8;
/// Queue depth (80 ms) above which one stereo frame is dropped per chunk. This absorbs the drift
/// between the audio device clock and the PC clock inaudibly, long before an overflow trim.
const DRIFT_TRIM_SAMPLES: usize = CHUNK_SAMPLES * 4;
/// Target queue depth (40 ms) after an overflow trim.
const TRIM_TARGET_SAMPLES: usize = CHUNK_SAMPLES * 2;
/// Audio named pipe outbound buffer size (256 KB = ~1.3s of 48 kHz stereo s16 PCM).
const AUDIO_PIPE_BUFFER_BYTES: u32 = 256 * 1024;
static SILENCE_CHUNK: [u8; CHUNK_BYTES] = [0u8; CHUNK_BYTES];

/// Jitter-tolerant PCM chunk buffer that decouples irregular WASAPI packet arrival + Windows
/// 15.6 ms sleep granularity from fixed-size `CHUNK_BYTES` pipe writes.
pub struct PcmChunkBuffer {
    queue: std::collections::VecDeque<i16>,
    primed: bool,
    last_unprimed_len: usize,
    stale_prime_ticks: u8,
}

impl PcmChunkBuffer {
    pub fn new() -> Self {
        Self {
            queue: std::collections::VecDeque::with_capacity(MAX_QUEUED_SAMPLES),
            primed: false,
            last_unprimed_len: 0,
            stale_prime_ticks: 0,
        }
    }

    pub fn queue_mut(&mut self) -> &mut std::collections::VecDeque<i16> {
        &mut self.queue
    }

    /// Pops one `CHUNK_BYTES` frame into `out_bytes` and returns `Some(peak)`,
    /// or returns `None` when pure silence (`&SILENCE_CHUNK`) should be written.
    pub fn pop_chunk(&mut self, out_bytes: &mut [u8; CHUNK_BYTES]) -> Option<u16> {
        if !self.primed {
            if self.queue.len() >= PRIME_SAMPLES {
                self.primed = true;
                self.last_unprimed_len = 0;
                self.stale_prime_ticks = 0;
            } else if !self.queue.is_empty() {
                // Flush short standalone bursts (<40ms) if no more samples arrive after 2 ticks
                if self.queue.len() == self.last_unprimed_len {
                    self.stale_prime_ticks = self.stale_prime_ticks.saturating_add(1);
                    if self.stale_prime_ticks >= 2 {
                        self.last_unprimed_len = 0;
                        self.stale_prime_ticks = 0;
                        return self.drain_partial(out_bytes);
                    }
                } else {
                    self.last_unprimed_len = self.queue.len();
                    self.stale_prime_ticks = 0;
                }
                return None;
            } else {
                self.last_unprimed_len = 0;
                self.stale_prime_ticks = 0;
                return None;
            }
        }

        if self.queue.len() >= CHUNK_SAMPLES {
            let mut peak: u16 = 0;
            for i in 0..CHUNK_SAMPLES {
                let s = self.queue.pop_front().unwrap_or(0);
                let mag = s.unsigned_abs();
                if mag > peak {
                    peak = mag;
                }
                let b = s.to_le_bytes();
                out_bytes[i * 2] = b[0];
                out_bytes[i * 2 + 1] = b[1];
            }
            if self.queue.len() > MAX_QUEUED_SAMPLES {
                let drop_n = (self.queue.len() - TRIM_TARGET_SAMPLES) & !1;
                self.queue.drain(..drop_n);
            } else if self.queue.len() > DRIFT_TRIM_SAMPLES {
                self.queue.drain(..AUDIO_CHANNELS as usize);
            }
            Some(peak)
        } else if !self.queue.is_empty() {
            self.primed = false;
            self.drain_partial(out_bytes)
        } else {
            self.primed = false;
            None
        }
    }

    fn drain_partial(&mut self, out_bytes: &mut [u8; CHUNK_BYTES]) -> Option<u16> {
        let avail = self.queue.len().min(CHUNK_SAMPLES);
        if avail == 0 {
            return None;
        }
        let mut peak: u16 = 0;
        for i in 0..avail {
            let s = self.queue.pop_front().unwrap_or(0);
            let mag = s.unsigned_abs();
            if mag > peak {
                peak = mag;
            }
            let b = s.to_le_bytes();
            out_bytes[i * 2] = b[0];
            out_bytes[i * 2 + 1] = b[1];
        }
        out_bytes[avail * 2..].fill(0);
        Some(peak)
    }
}

impl Default for PcmChunkBuffer {
    fn default() -> Self {
        Self::new()
    }
}
/// Maximum simultaneous auto-isolated per-app audio tracks (+1 dedicated Microphone track).
pub const MAX_APP_AUDIO_SLOTS: usize = 8;
/// PCM peak magnitude above which a chunk is considered non-silent (~ -60 dBFS).
pub const AUDIBLE_PEAK_THRESHOLD: u16 = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssignedApp {
    pub exe_lower: String,
    pub display_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredAudioApp {
    pub exe_lower: String,
    pub display_name: String,
    pub root_pid: u32,
    pub is_active: bool,
    /// High-priority apps (current foreground game/app and Discord) are always guaranteed a slot.
    pub priority: bool,
}

/// Returns the PID owning the current foreground Windows window, if any.
#[cfg(windows)]
pub fn foreground_window_pid() -> Option<u32> {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        (pid != 0).then_some(pid)
    }
}

#[cfg(not(windows))]
pub fn foreground_window_pid() -> Option<u32> {
    None
}

#[derive(Debug)]
pub struct AudioSlotState {
    pub pid: AtomicU32,
    /// Elapsed ms since session start when this slot last produced audible PCM (0 = never).
    pub last_active_ms: AtomicU64,
    /// Whether this slot produced audible PCM during the current manual recording.
    pub active_in_manual: AtomicBool,
    /// Assigned application metadata (for app slots; `None` if unassigned).
    pub app: Mutex<Option<AssignedApp>>,
    /// Generation counter + condvar waking idle WASAPI ring writers on PID change or shutdown.
    wake: (Mutex<u64>, Condvar),
}

impl AudioSlotState {
    pub fn new() -> Self {
        Self {
            pid: AtomicU32::new(0),
            last_active_ms: AtomicU64::new(0),
            active_in_manual: AtomicBool::new(false),
            app: Mutex::new(None),
            wake: (Mutex::new(0), Condvar::new()),
        }
    }

    pub fn with_label(exe_lower: &str, display_name: &str) -> Self {
        Self {
            pid: AtomicU32::new(0),
            last_active_ms: AtomicU64::new(0),
            active_in_manual: AtomicBool::new(false),
            app: Mutex::new(Some(AssignedApp {
                exe_lower: exe_lower.to_string(),
                display_name: display_name.to_string(),
            })),
            wake: (Mutex::new(0), Condvar::new()),
        }
    }

    pub fn wake_gen(&self) -> u64 {
        *self.wake.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn notify_wake(&self) {
        let mut guard = self.wake.0.lock().unwrap_or_else(|e| e.into_inner());
        *guard = guard.wrapping_add(1);
        self.wake.1.notify_all();
    }

    /// Waits until `wake_gen` advances, `stop_flag` turns true, or `timeout` elapses.
    /// Returns `true` if the wait timed out.
    pub fn wait_for_wake(
        &self,
        seen_gen: u64,
        timeout: Duration,
        stop_flag: &AtomicBool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self.wake.0.lock().unwrap_or_else(|e| e.into_inner());
        while *guard == seen_gen && !stop_flag.load(Ordering::Acquire) {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return true;
            }
            let (next, _) = self
                .wake
                .1
                .wait_timeout(guard, rem)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
        false
    }
}

fn set_slot_pid(slot: &AudioSlotState, next_pid: u32) {
    if slot.pid.swap(next_pid, Ordering::Release) != next_pid {
        slot.notify_wake();
    }
}

impl Default for AudioSlotState {
    fn default() -> Self {
        Self::new()
    }
}

/// Converts an executable filename (e.g. `browser.exe`, `GameClient.exe`) into a clean UI label.
pub fn friendly_app_name(exe_name: &str) -> String {
    let trimmed = exe_name.trim();
    let stem = trimmed
        .strip_suffix(".exe")
        .or_else(|| trimmed.strip_suffix(".EXE"))
        .unwrap_or(trimmed);
    // WhatsApp for Windows runs as "WhatsApp.Root.exe"
    let stem = stem.strip_suffix(".Root").unwrap_or(stem);
    if stem.is_empty() {
        return "App".to_string();
    }
    // Capitalize first char if all-lowercase, otherwise preserve original CamelCase
    if stem.chars().all(|c| !c.is_ascii_uppercase()) {
        let mut chars = stem.chars();
        match chars.next() {
            Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
            None => "App".to_string(),
        }
    } else {
        stem.to_string()
    }
}

/// Starting from a specific session PID, walks `parent_pid` up while the parent shares the same
/// executable name so multi-process apps capture their full process tree.
pub fn resolve_ancestor_root_for_pid(entries: &[ProcessEntry], pid: u32) -> Option<(u32, String)> {
    let by_pid: HashMap<u32, &ProcessEntry> = entries.iter().map(|e| (e.pid, e)).collect();
    let mut cur = *by_pid.get(&pid)?;
    let target_lower = cur.exe_name.to_ascii_lowercase();
    let mut visited = 0usize;
    while visited < 64 {
        visited += 1;
        if let Some(parent) = by_pid.get(&cur.parent_pid) {
            if parent.pid != cur.pid && parent.exe_name.to_ascii_lowercase() == target_lower {
                cur = *parent;
                continue;
            }
        }
        break;
    }
    Some((cur.pid, cur.exe_name.clone()))
}

/// Whether `ancestor` started `pid`, directly or through other processes.
pub fn is_ancestor_process(entries: &[ProcessEntry], ancestor: u32, pid: u32) -> bool {
    let parent_of = |pid: u32| entries.iter().find(|e| e.pid == pid).map(|e| e.parent_pid);
    let mut cur = pid;
    for _ in 0..64 {
        match parent_of(cur) {
            Some(parent) if parent != cur && parent != 0 => {
                if parent == ancestor {
                    return true;
                }
                cur = parent;
            }
            _ => return false,
        }
    }
    false
}

/// Finds the app an audio session belongs to. Apps built on WebView2 (WhatsApp, Teams) play sound
/// from a helper process, so the session is credited to the app that hosts it.
fn resolve_audio_owner(entries: &[ProcessEntry], pid: u32) -> Option<(u32, String)> {
    let (root_pid, exe_name) = resolve_ancestor_root_for_pid(entries, pid)?;
    if !exe_name.eq_ignore_ascii_case("msedgewebview2.exe") {
        return Some((root_pid, exe_name));
    }
    let host_pid = entries.iter().find(|e| e.pid == root_pid)?.parent_pid;
    resolve_ancestor_root_for_pid(entries, host_pid)
}

fn slot_process_is_running(slot: &AudioSlotState, procs: &[ProcessEntry], exe_lower: &str) -> bool {
    let pid = slot.pid.load(Ordering::Relaxed);
    pid != 0
        && procs
            .iter()
            .any(|p| p.pid == pid && p.exe_name.eq_ignore_ascii_case(exe_lower))
}

/// Reconciles discovered audio-producing apps against the fixed pool of `AudioSlotState` slots.
/// - Updates root PIDs for already-assigned apps.
/// - Sets `pid = 0` when an app closes, preserving its display name until `evict_silence_ms` elapses
///   so clips saved shortly after closing an app still retain its name.
/// - Assigns new apps to empty or recyclable slots, prioritizing `is_active` apps.
pub fn assign_audio_slots(
    slots: &[Arc<AudioSlotState>],
    discovered: &[DiscoveredAudioApp],
    running_procs: &[ProcessEntry],
    now_ms: u64,
    evict_silence_ms: u64,
    is_manual_recording: bool,
) {
    let discovered_by_exe: HashMap<&str, &DiscoveredAudioApp> = discovered
        .iter()
        .map(|d| (d.exe_lower.as_str(), d))
        .collect();

    // Step 1: Refresh existing slot assignments
    for slot in slots {
        let exe_opt = slot.app.lock().unwrap().as_ref().map(|a| a.exe_lower.clone());
        let Some(exe_lower) = exe_opt else {
            set_slot_pid(slot, 0);
            continue;
        };
        if let Some(d) = discovered_by_exe.get(exe_lower.as_str()) {
            set_slot_pid(slot, d.root_pid);
        } else if slot_process_is_running(slot, running_procs, &exe_lower) {
            // Unfocused but still running: keep the same process, since another one with the same
            // exe name may not be the game. Apps that never made a sound give their slot back.
            if slot.last_active_ms.load(Ordering::Relaxed) == 0 && !is_manual_recording {
                *slot.app.lock().unwrap() = None;
                set_slot_pid(slot, 0);
            }
        } else if let Some(pid) = resolve_root_ancestor_pid(running_procs, &exe_lower) {
            // App still running even if its audio session went temporarily dormant
            set_slot_pid(slot, pid);
        } else {
            // App exited: stop loopback immediately, keep label until outside replay window
            set_slot_pid(slot, 0);
            let last_ms = slot.last_active_ms.load(Ordering::Relaxed);
            let protected_by_manual =
                is_manual_recording && slot.active_in_manual.load(Ordering::Relaxed);
            if !protected_by_manual
                && (last_ms == 0 || now_ms.saturating_sub(last_ms) > evict_silence_ms)
            {
                *slot.app.lock().unwrap() = None;
                slot.last_active_ms.store(0, Ordering::Relaxed);
            }
        }
    }

    // Step 2: Assign newly discovered apps (priority apps first, then active sessions)
    let mut pending: Vec<&DiscoveredAudioApp> = discovered.iter().collect();
    pending.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| b.is_active.cmp(&a.is_active))
    });

    for app in pending {
        let already_assigned = slots.iter().any(|s| {
            s.app
                .lock()
                .unwrap()
                .as_ref()
                .map(|a| a.exe_lower == app.exe_lower)
                .unwrap_or(false)
        });
        if already_assigned {
            continue;
        }

        let is_slot_priority = |s: &Arc<AudioSlotState>| -> bool {
            let cur_exe = s.app.lock().unwrap().as_ref().map(|a| a.exe_lower.clone());
            cur_exe
                .as_deref()
                .and_then(|e| discovered_by_exe.get(e))
                .map(|d| d.priority)
                .unwrap_or(false)
        };
        let is_slot_manual_protected = |s: &Arc<AudioSlotState>| -> bool {
            is_manual_recording && s.active_in_manual.load(Ordering::Relaxed)
        };

        // Prefer an empty slot
        let target_slot = slots
            .iter()
            .find(|s| s.app.lock().unwrap().is_none())
            // Otherwise, if this app is priority or actively making sound, recycle a non-priority silent slot
            .or_else(|| {
                if !app.priority && !app.is_active {
                    return None;
                }
                slots.iter().find(|s| {
                    if is_slot_priority(s) || is_slot_manual_protected(s) {
                        return false;
                    }
                    let last_ms = s.last_active_ms.load(Ordering::Relaxed);
                    let cur_exe = s.app.lock().unwrap().as_ref().map(|a| a.exe_lower.clone());
                    let cur_is_active = cur_exe
                        .as_deref()
                        .and_then(|e| discovered_by_exe.get(e))
                        .map(|d| d.is_active)
                        .unwrap_or(false);
                    let outside_window =
                        last_ms == 0 || now_ms.saturating_sub(last_ms) > evict_silence_ms;
                    outside_window && !cur_is_active
                })
            })
            // For priority apps (foreground audio game + Discord), reclaim the stalest non-priority slot
            // (preferring slots already outside the replay window first)
            .or_else(|| {
                if !app.priority {
                    return None;
                }
                slots
                    .iter()
                    .filter(|s| !is_slot_priority(s) && !is_slot_manual_protected(s))
                    .min_by_key(|s| {
                        let last_ms = s.last_active_ms.load(Ordering::Relaxed);
                        let outside_window =
                            last_ms == 0 || now_ms.saturating_sub(last_ms) > evict_silence_ms;
                        (!outside_window, last_ms)
                    })
            });

        if let Some(slot) = target_slot {
            *slot.app.lock().unwrap() = Some(AssignedApp {
                exe_lower: app.exe_lower.clone(),
                display_name: app.display_name.clone(),
            });
            slot.last_active_ms.store(0, Ordering::Relaxed);
            set_slot_pid(slot, app.root_pid);
        }
    }
}

/// Enumerates all applications with an audio session on the default Windows render device
/// (excluding QuickClipping itself and Windows system sounds), deduplicated by executable name.
#[cfg(windows)]
pub fn enumerate_active_audio_apps(running_procs: &[ProcessEntry]) -> Vec<DiscoveredAudioApp> {
    use windows::core::Interface;
    use windows::Win32::Foundation::S_OK;
    use windows::Win32::Media::Audio::{
        eConsole, eRender, AudioSessionStateActive, AudioSessionStateExpired, IAudioSessionControl2,
        IAudioSessionManager2, IMMDeviceEnumerator, MMDeviceEnumerator,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
    };

    let self_pid = std::process::id();
    let mut by_exe: HashMap<String, DiscoveredAudioApp> = HashMap::new();

    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let should_uninit = hr.is_ok();
        if let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        {
            if let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
                if let Ok(mgr) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) {
                    if let Ok(session_enum) = mgr.GetSessionEnumerator() {
                        let count = session_enum.GetCount().unwrap_or(0);
                        for i in 0..count {
                            let Ok(ctrl) = session_enum.GetSession(i) else {
                                continue;
                            };
                            let state = ctrl.GetState().unwrap_or(AudioSessionStateExpired);
                            if state == AudioSessionStateExpired {
                                continue;
                            }
                            let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                                continue;
                            };
                            if ctrl2.IsSystemSoundsSession() == S_OK {
                                continue;
                            }
                            let Ok(pid) = ctrl2.GetProcessId() else {
                                continue;
                            };
                            if pid == 0 || pid == self_pid {
                                continue;
                            }
                            let Some((root_pid, exe_name)) =
                                resolve_audio_owner(running_procs, pid)
                            else {
                                continue;
                            };
                            let exe_lower = exe_name.to_ascii_lowercase();
                            if exe_lower == "quickclipping.exe" {
                                continue;
                            }
                            let is_active = state == AudioSessionStateActive;
                            by_exe
                                .entry(exe_lower.clone())
                                .and_modify(|existing| {
                                    if is_active {
                                        existing.is_active = true;
                                        existing.root_pid = root_pid;
                                    }
                                })
                                .or_insert_with(|| DiscoveredAudioApp {
                                    exe_lower,
                                    display_name: friendly_app_name(&exe_name),
                                    root_pid,
                                    is_active,
                                    priority: false,
                                });
                        }
                    }
                }
            }
        }
        if should_uninit {
            CoUninitialize();
        }
    }

    let mut out: Vec<DiscoveredAudioApp> = by_exe.into_values().collect();
    out.sort_by(|a, b| {
        b.is_active
            .cmp(&a.is_active)
            .then_with(|| a.display_name.cmp(&b.display_name))
    });
    out
}

#[cfg(not(windows))]
pub fn enumerate_active_audio_apps(_running_procs: &[ProcessEntry]) -> Vec<DiscoveredAudioApp> {
    Vec::new()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProcessEntry {
    pub pid: u32,
    pub parent_pid: u32,
    pub exe_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
}

/// Walks `parent_pid` chains to find the root ancestor PID for multi-process apps.
pub fn resolve_root_ancestor_pid(entries: &[ProcessEntry], target_exe: &str) -> Option<u32> {
    let target_lower = target_exe.trim().to_ascii_lowercase();
    if target_lower.is_empty() {
        return None;
    }

    let by_pid: HashMap<u32, &ProcessEntry> = entries.iter().map(|e| (e.pid, e)).collect();
    let matching: Vec<&ProcessEntry> = entries
        .iter()
        .filter(|e| e.exe_name.to_ascii_lowercase() == target_lower)
        .collect();

    if matching.is_empty() {
        return None;
    }

    // Prefer a matching process whose parent is NOT the same exe (the true tree root).
    let mut roots: Vec<u32> = Vec::new();
    for entry in &matching {
        let mut cur = *entry;
        let mut visited = 0usize;
        while visited < 64 {
            visited += 1;
            if let Some(parent) = by_pid.get(&cur.parent_pid) {
                if parent.pid != cur.pid
                    && parent.exe_name.to_ascii_lowercase() == target_lower
                {
                    cur = *parent;
                    continue;
                }
            }
            break;
        }
        if !roots.contains(&cur.pid) {
            roots.push(cur.pid);
        }
    }

    roots.sort_unstable();
    roots.first().copied()
}

/// Tracks changes to the isolated app's root PID and signals when BOTH Track 0 (EXCLUDE)
/// and Track 2 (INCLUDE) must atomically re-initialize.
#[derive(Debug, Default)]
pub struct AudioIsolationWatcher {
    current_root_pid: Option<u32>,
}

impl AudioIsolationWatcher {
    pub fn new(initial_pid: Option<u32>) -> Self {
        Self {
            current_root_pid: initial_pid,
        }
    }

    pub fn current_pid(&self) -> Option<u32> {
        self.current_root_pid
    }

    /// Returns `true` if the root PID changed and coordinated Track 0 + Track 2 re-init is required.
    pub fn update_pid(&mut self, next_pid: Option<u32>) -> bool {
        if self.current_root_pid != next_pid {
            self.current_root_pid = next_pid;
            true
        } else {
            false
        }
    }
}

/// Normalizes interleaved `f32` PCM from arbitrary channel layouts (mono, stereo, 5.1/7.1)
/// and sample rates into canonical 48 kHz stereo `s16` PCM.
pub fn normalize_pcm_to_48k_stereo_s16(
    input: &[f32],
    src_channels: u16,
    src_rate: u32,
) -> Vec<i16> {
    if input.is_empty() || src_channels == 0 || src_rate == 0 {
        return Vec::new();
    }

    let ch = src_channels as usize;
    let in_frames = input.len() / ch;
    if in_frames == 0 {
        return Vec::new();
    }

    // Step 1: fold to stereo f32
    let mut stereo = Vec::with_capacity(in_frames * 2);
    for f in 0..in_frames {
        let base = f * ch;
        let (l, r) = match ch {
            1 => (input[base], input[base]),
            2 => (input[base], input[base + 1]),
            _ => {
                // Standard surround folddown (FL, FR, FC, LFE, RL, RR...)
                let fl = input[base];
                let fr = input[base + 1];
                let fc = if ch >= 3 { input[base + 2] * 0.707 } else { 0.0 };
                let rl = if ch >= 5 { input[base + 4] * 0.5 } else { 0.0 };
                let rr = if ch >= 6 { input[base + 5] * 0.5 } else { 0.0 };
                (fl + fc + rl, fr + fc + rr)
            }
        };
        stereo.push(l);
        stereo.push(r);
    }

    // Step 2: linear resample to 48 kHz if needed
    let out_frames = if src_rate == AUDIO_SAMPLE_RATE {
        in_frames
    } else {
        ((in_frames as f64) * (AUDIO_SAMPLE_RATE as f64) / (src_rate as f64))
            .round()
            .max(1.0) as usize
    };

    let mut out = Vec::with_capacity(out_frames * 2);
    if src_rate == AUDIO_SAMPLE_RATE {
        for s in stereo {
            out.push((s.clamp(-1.0, 1.0) * 32767.0).round() as i16);
        }
    } else {
        let ratio = (in_frames as f64) / (out_frames as f64);
        for i in 0..out_frames {
            let pos = i as f64 * ratio;
            let idx0 = (pos.floor() as usize).min(in_frames - 1);
            let idx1 = (idx0 + 1).min(in_frames - 1);
            let frac = (pos - idx0 as f64) as f32;
            let l = stereo[idx0 * 2] * (1.0 - frac) + stereo[idx1 * 2] * frac;
            let r = stereo[idx0 * 2 + 1] * (1.0 - frac) + stereo[idx1 * 2 + 1] * frac;
            out.push((l.clamp(-1.0, 1.0) * 32767.0).round() as i16);
            out.push((r.clamp(-1.0, 1.0) * 32767.0).round() as i16);
        }
    }

    out
}

/// Enumerates running Windows processes via Toolhelp32 snapshot.
#[cfg(windows)]
pub fn enumerate_processes_toolhelp32() -> Vec<ProcessEntry> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    let mut result = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return result;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let exe_name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                result.push(ProcessEntry {
                    pid: entry.th32ProcessID,
                    parent_pid: entry.th32ParentProcessID,
                    exe_name,
                });
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    result
}

#[cfg(not(windows))]
pub fn enumerate_processes_toolhelp32() -> Vec<ProcessEntry> {
    Vec::new()
}

/// Enumerates active Windows audio capture (microphone) endpoints.
#[cfg(windows)]
pub fn list_audio_input_devices() -> Vec<AudioDeviceInfo> {
    use windows::Win32::Media::Audio::{
        eCapture, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED, STGM_READ,
    };
    use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
    use windows::core::GUID;

    // PKEY_Device_FriendlyName = {a45c254e-df1c-4efd-8020-67d146a850e0}, 14
    const PKEY_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 14,
    };

    let mut devices = Vec::new();
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let should_uninit = hr.is_ok();
        if let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        {
            if let Ok(collection) = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) {
                let count = collection.GetCount().unwrap_or(0);
                for i in 0..count {
                    if let Ok(dev) = collection.Item(i) {
                        let id = dev
                            .GetId()
                            .ok()
                            .map(|p| {
                                let s = p.to_string().unwrap_or_default();
                                CoTaskMemFree(Some(p.0 as *const _));
                                s
                            })
                            .unwrap_or_default();
                        let name = dev
                            .OpenPropertyStore(STGM_READ)
                            .ok()
                            .and_then(|store| store.GetValue(&PKEY_FRIENDLY_NAME).ok())
                            .map(|prop| prop.to_string())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| format!("Microphone {}", i + 1));
                        if !id.is_empty() {
                            devices.push(AudioDeviceInfo { id, name });
                        }
                    }
                }
            }
        }
        if should_uninit {
            CoUninitialize();
        }
    }
    devices
}

#[cfg(not(windows))]
pub fn list_audio_input_devices() -> Vec<AudioDeviceInfo> {
    Vec::new()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WasapiMode {
    /// System/Game loopback; excludes `isolated_pid` process tree when `Some(pid)`.
    SystemLoopbackExclude,
    /// Microphone capture (`eCapture`).
    Microphone,
    /// Isolated app process loopback (`INCLUDE_TARGET_PROCESS_TREE`).
    IsolatedAppInclude,
}

#[cfg(windows)]
struct ComGuard(bool);

#[cfg(windows)]
impl ComGuard {
    fn init_mta() -> Self {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        let ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
        Self(ok)
    }
}

#[cfg(windows)]
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
        }
    }
}

/// Runs a dedicated WASAPI capture loop writing continuous QPC-paced 48 kHz stereo `s16` PCM
/// chunks to `pipe_name`. Automatically pads silence when silent/absent and re-initializes
/// Track 0 + Track 2 cleanly whenever `shared_isolated_pid` changes.
#[cfg(windows)]
pub fn run_wasapi_pipe_writer(
    pipe_name: String,
    mode: WasapiMode,
    mic_enabled: bool,
    mic_device_id: Option<String>,
    slot: Arc<AudioSlotState>,
    stop_flag: Arc<AtomicBool>,
    start_instant: Instant,
) {
    use std::io::Write;

    let _com = ComGuard::init_mta();

    let Ok(mut pipe) =
        super::create_and_connect_named_pipe(&pipe_name, &stop_flag, AUDIO_PIPE_BUFFER_BYTES)
    else {
        return;
    };

    let mut out_bytes = [0u8; CHUNK_BYTES];
    let mut pcm_buf = PcmChunkBuffer::new();
    let mut active_pid = slot.pid.load(Ordering::Relaxed);
    let mut client = open_wasapi_client(mode, mic_enabled, mic_device_id.as_deref(), active_pid);
    let mut last_retry = Instant::now();

    let mut chunk_index: u64 = 0;
    let timer = super::HighResTimer::new();
    while !stop_flag.load(Ordering::Relaxed) {
        // Re-initialize loopback whenever the slot's target PID changes
        if matches!(
            mode,
            WasapiMode::SystemLoopbackExclude | WasapiMode::IsolatedAppInclude
        ) {
            let latest_pid = slot.pid.load(Ordering::Relaxed);
            if latest_pid != active_pid {
                active_pid = latest_pid;
                pcm_buf = PcmChunkBuffer::new();
                client = open_wasapi_client(mode, mic_enabled, mic_device_id.as_deref(), active_pid);
                last_retry = Instant::now();
            }
        }

        // Periodic recovery if a device was transiently invalidated (e.g. mic unplugged / default switch)
        if client.is_none() && last_retry.elapsed() >= Duration::from_secs(2) {
            let should_retry = match mode {
                WasapiMode::Microphone => mic_enabled,
                WasapiMode::IsolatedAppInclude => active_pid != 0,
                WasapiMode::SystemLoopbackExclude => true,
            };
            if should_retry {
                client = open_wasapi_client(mode, mic_enabled, mic_device_id.as_deref(), active_pid);
            }
            last_retry = Instant::now();
        }

        // Pace strictly to CHUNK_MS intervals from shared QPC clock FIRST, then drain WASAPI
        // so all audio packets produced during the sleep interval are available immediately.
        let target_time = start_instant + Duration::from_millis((chunk_index + 1) * CHUNK_MS);
        let now = Instant::now();
        if target_time > now {
            timer.sleep_for((target_time - now).min(Duration::from_millis(CHUNK_MS)));
        }

        // Drain available WASAPI packets into pcm_buf
        if let Some(ref mut cap) = client {
            if let Err(_) = cap.drain_into(pcm_buf.queue_mut()) {
                // Device invalidated or app exited — drop and retry cleanly
                client = None;
            }
        }

        let payload: &[u8] = if let Some(peak) = pcm_buf.pop_chunk(&mut out_bytes) {
            if peak > AUDIBLE_PEAK_THRESHOLD {
                let elapsed_ms = (start_instant.elapsed().as_millis() as u64).max(1);
                slot.last_active_ms.store(elapsed_ms, Ordering::Relaxed);
                slot.active_in_manual.store(true, Ordering::Relaxed);
            }
            &out_bytes
        } else {
            &SILENCE_CHUNK
        };

        if pipe.write_all(payload).is_err() {
            break;
        }
        chunk_index += 1;
    }
}

/// Optional framed binary PCM sink used during manual recording in zero-copy NVENC mode.
#[cfg(windows)]
pub struct ManualAudioSink {
    pub file: std::io::BufWriter<std::fs::File>,
    pub has_audio: bool,
    pub write_error: Option<String>,
}

/// Zero-copy-mode WASAPI capture loop: writes non-silent 48 kHz stereo s16 PCM directly into
/// `PcmRingBuffer` (keyed by exact `chunk_index`, 0 bytes stored for silence) and optionally into
/// a framed manual-recording log. Runs at `THREAD_PRIORITY_BELOW_NORMAL` with zero named pipes.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
pub fn run_wasapi_ring_writer(
    mode: WasapiMode,
    mic_enabled: bool,
    mic_device_id: Option<String>,
    slot: Arc<AudioSlotState>,
    ring: Arc<Mutex<super::pcm_ring::PcmRingBuffer>>,
    manual_sink: Arc<Mutex<Option<ManualAudioSink>>>,
    stop_flag: Arc<AtomicBool>,
    start_instant: Instant,
) {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };

    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }

    let _com = ComGuard::init_mta();

    let mut out_bytes = [0u8; CHUNK_BYTES];
    let mut pcm_buf = PcmChunkBuffer::new();
    let mut active_pid = slot.pid.load(Ordering::Relaxed);
    let mut active_exe = slot
        .app
        .lock()
        .unwrap()
        .as_ref()
        .map(|a| a.exe_lower.clone());
    let mut client = open_wasapi_client(mode, mic_enabled, mic_device_id.as_deref(), active_pid);
    let mut last_retry = Instant::now();

    let mut chunk_index: u64 = 0;
    let timer = super::HighResTimer::new();
    while !stop_flag.load(Ordering::Acquire) {
        // Capture wake generation BEFORE checking `slot.pid` and `stop_flag` so concurrent
        // updates can never be missed by the idle Condvar wait below.
        let seen_gen = slot.wake_gen();
        if stop_flag.load(Ordering::Acquire) {
            break;
        }

        if matches!(
            mode,
            WasapiMode::SystemLoopbackExclude | WasapiMode::IsolatedAppInclude
        ) {
            let latest_pid = slot.pid.load(Ordering::Acquire);
            if latest_pid != active_pid {
                active_pid = latest_pid;
                let latest_exe = slot
                    .app
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|a| a.exe_lower.clone());
                // Clear stale PCM if this slot was reassigned to a different application
                if latest_exe != active_exe {
                    active_exe = latest_exe;
                    ring.lock().unwrap().clear();
                }
                pcm_buf = PcmChunkBuffer::new();
                client = open_wasapi_client(mode, mic_enabled, mic_device_id.as_deref(), active_pid);
                last_retry = Instant::now();
            }
        }

        // Sleep completely idle when no audio client is active (0 wakeups/sec for unassigned slots)
        if client.is_none() {
            let should_retry = match mode {
                WasapiMode::Microphone => mic_enabled,
                WasapiMode::IsolatedAppInclude => active_pid != 0,
                WasapiMode::SystemLoopbackExclude => true,
            };
            let wait_timeout = if should_retry {
                Duration::from_secs(2)
            } else {
                Duration::from_secs(30)
            };
            let timed_out = slot.wait_for_wake(seen_gen, wait_timeout, &stop_flag);
            let now_chunk = (start_instant.elapsed().as_millis() as u64) / CHUNK_MS;
            if now_chunk > chunk_index {
                chunk_index = now_chunk;
                pcm_buf = PcmChunkBuffer::new();
                ring.lock().unwrap().advance_clock(chunk_index);
            }
            if !stop_flag.load(Ordering::Acquire)
                && should_retry
                && (timed_out || last_retry.elapsed() >= Duration::from_secs(2))
            {
                client = open_wasapi_client(mode, mic_enabled, mic_device_id.as_deref(), active_pid);
                last_retry = Instant::now();
            }
            continue;
        }

        let expected_before = (start_instant.elapsed().as_millis() as u64) / CHUNK_MS;
        if expected_before > chunk_index.saturating_add(10) {
            chunk_index = expected_before;
            pcm_buf = PcmChunkBuffer::new();
        }
        let target_time = start_instant + Duration::from_millis((chunk_index + 1) * CHUNK_MS);
        let now = Instant::now();
        if target_time > now {
            let wait_dur = (target_time - now).min(Duration::from_millis(CHUNK_MS));
            if let Some(ref cap) = client {
                if let Some(ref evt) = cap.event {
                    unsafe {
                        let _ = windows::Win32::System::Threading::WaitForSingleObject(
                            evt.0,
                            wait_dur.as_millis().max(1) as u32,
                        );
                    }
                } else {
                    timer.sleep_for(wait_dur);
                }
            }
        }

        if let Some(ref mut cap) = client {
            if cap.drain_into(pcm_buf.queue_mut()).is_err() {
                client = None;
                last_retry = Instant::now();
                continue;
            }
        }

        // Gate chunk emission strictly on QPC elapsed time so 10 ms EVENTCALLBACK wakeups
        // never advance `chunk_index` at 2x speed.
        let ready_chunk = (start_instant.elapsed().as_millis() as u64) / CHUNK_MS;
        while chunk_index < ready_chunk {
            if let Some(peak) = pcm_buf.pop_chunk(&mut out_bytes) {
                if peak > AUDIBLE_PEAK_THRESHOLD {
                    let elapsed_ms = (start_instant.elapsed().as_millis() as u64).max(1);
                    slot.last_active_ms.store(elapsed_ms, Ordering::Relaxed);
                    slot.active_in_manual.store(true, Ordering::Relaxed);
                    ring.lock().unwrap().push_chunk(chunk_index, &out_bytes);
                    let mut sink_guard = manual_sink.lock().unwrap();
                    if let Some(ref mut sink) = *sink_guard {
                        if sink.write_error.is_none() {
                            match super::pcm_ring::append_framed_pcm_chunk(
                                &mut sink.file,
                                chunk_index,
                                &out_bytes,
                            ) {
                                Ok(()) => sink.has_audio = true,
                                Err(e) => {
                                    sink.write_error = Some(format!("Manual audio write failed: {e}"));
                                }
                            }
                        }
                    }
                } else {
                    ring.lock().unwrap().advance_clock(chunk_index);
                }
            } else {
                ring.lock().unwrap().advance_clock(chunk_index);
            }
            chunk_index += 1;
        }
    }
}

#[cfg(windows)]
struct EventHandle(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for EventHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(windows)]
struct ActiveWasapiCapture {
    _client: windows::Win32::Media::Audio::IAudioClient,
    capture: windows::Win32::Media::Audio::IAudioCaptureClient,
    // Declared AFTER `_client`/`capture` so Rust stops the client and releases references
    // before `EventHandle::drop` closes the event handle.
    event: Option<EventHandle>,
    channels: u16,
    sample_rate: u32,
    is_float: bool,
}

#[cfg(windows)]
impl Drop for ActiveWasapiCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = self._client.Stop();
        }
    }
}

#[cfg(windows)]
impl ActiveWasapiCapture {
    fn drain_into(&mut self, out: &mut std::collections::VecDeque<i16>) -> Result<(), ()> {
        use windows::Win32::Media::Audio::AUDCLNT_BUFFERFLAGS_SILENT;
        unsafe {
            loop {
                let packet_len = self.capture.GetNextPacketSize().map_err(|_| ())?;
                if packet_len == 0 {
                    break;
                }
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut flags = 0u32;
                self.capture
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                    .map_err(|_| ())?;

                let frames = num_frames as usize;
                let ch = self.channels as usize;
                if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null() {
                    let silence_samples = ((frames as f64) * (AUDIO_SAMPLE_RATE as f64)
                        / (self.sample_rate as f64))
                        .round() as usize
                        * 2;
                    for _ in 0..silence_samples {
                        out.push_back(0);
                    }
                } else if self.is_float {
                    let slice = std::slice::from_raw_parts(data_ptr as *const f32, frames * ch);
                    let norm =
                        normalize_pcm_to_48k_stereo_s16(slice, self.channels, self.sample_rate);
                    out.extend(norm);
                } else {
                    let slice = std::slice::from_raw_parts(data_ptr as *const i16, frames * ch);
                    if self.channels == AUDIO_CHANNELS && self.sample_rate == AUDIO_SAMPLE_RATE {
                        out.extend(slice.iter().copied());
                    } else {
                        let f32_buf: Vec<f32> =
                            slice.iter().map(|&s| (s as f32) / 32768.0).collect();
                        let norm = normalize_pcm_to_48k_stereo_s16(
                            &f32_buf,
                            self.channels,
                            self.sample_rate,
                        );
                        out.extend(norm);
                    }
                }

                let _ = self.capture.ReleaseBuffer(num_frames);
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
unsafe fn start_wasapi_client_with_event_fallback(
    make_client: impl Fn() -> Option<windows::Win32::Media::Audio::IAudioClient>,
    base_flags: u32,
    fmt: &windows::Win32::Media::Audio::WAVEFORMATEX,
) -> Option<ActiveWasapiCapture> {
    use windows::Win32::Media::Audio::{
        IAudioCaptureClient, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    };
    use windows::Win32::System::Threading::CreateEventW;

    // Attempt event-driven wakeup first. Because `IAudioClient::Initialize` succeeds only once
    // per COM instance, fall back by activating a fresh client if EVENTCALLBACK setup fails.
    if let Some(client) = make_client() {
        let ev_flags = base_flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
        if client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, ev_flags, 1_000_000, 0, fmt, None)
            .is_ok()
        {
            if let Ok(raw_ev) = CreateEventW(None, false, false, None) {
                let evt = EventHandle(raw_ev);
                if client.SetEventHandle(evt.0).is_ok() {
                    if let Ok(capture) = client.GetService::<IAudioCaptureClient>() {
                        if client.Start().is_ok() {
                            return Some(ActiveWasapiCapture {
                                _client: client,
                                capture,
                                event: Some(evt),
                                channels: AUDIO_CHANNELS,
                                sample_rate: AUDIO_SAMPLE_RATE,
                                is_float: false,
                            });
                        }
                    }
                }
                // Release `client` before `evt` drops so Audio Engine never sees a closed event handle.
                drop(client);
            }
        }
    }

    let client = make_client()?;
    client
        .Initialize(AUDCLNT_SHAREMODE_SHARED, base_flags, 1_000_000, 0, fmt, None)
        .ok()?;
    let capture: IAudioCaptureClient = client.GetService().ok()?;
    client.Start().ok()?;
    Some(ActiveWasapiCapture {
        _client: client,
        capture,
        event: None,
        channels: AUDIO_CHANNELS,
        sample_rate: AUDIO_SAMPLE_RATE,
        is_float: false,
    })
}

#[cfg(windows)]
fn open_wasapi_client(
    mode: WasapiMode,
    mic_enabled: bool,
    mic_device_id: Option<&str>,
    isolated_pid: u32,
) -> Option<ActiveWasapiCapture> {
    use windows::Win32::Media::Audio::{
        eCapture, eConsole, eRender, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX, WAVE_FORMAT_PCM,
    };
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

    unsafe {
        match mode {
            WasapiMode::IsolatedAppInclude => {
                if isolated_pid == 0 {
                    return None;
                }
                activate_process_loopback(isolated_pid, true)
            }
            WasapiMode::SystemLoopbackExclude => {
                if isolated_pid != 0 {
                    if let Some(cap) = activate_process_loopback(isolated_pid, false) {
                        return Some(cap);
                    }
                }
                // Fallback to standard system loopback when no isolated app is running
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
                let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
                let fmt = canonical_s16_waveformat();
                let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
                start_wasapi_client_with_event_fallback(
                    || device.Activate::<IAudioClient>(CLSCTX_ALL, None).ok(),
                    flags,
                    &fmt,
                )
            }
            WasapiMode::Microphone => {
                if !mic_enabled {
                    return None;
                }
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
                let device = if let Some(id) = mic_device_id {
                    let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
                    enumerator
                        .GetDevice(windows::core::PCWSTR(wide.as_ptr()))
                        .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eConsole))
                        .ok()?
                } else {
                    enumerator.GetDefaultAudioEndpoint(eCapture, eConsole).ok()?
                };
                let fmt = canonical_s16_waveformat();
                let flags =
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
                let _ = WAVE_FORMAT_PCM;
                let _ = std::mem::size_of::<WAVEFORMATEX>();
                start_wasapi_client_with_event_fallback(
                    || device.Activate::<IAudioClient>(CLSCTX_ALL, None).ok(),
                    flags,
                    &fmt,
                )
            }
        }
    }
}

#[cfg(windows)]
fn canonical_s16_waveformat() -> windows::Win32::Media::Audio::WAVEFORMATEX {
    use windows::Win32::Media::Audio::{WAVEFORMATEX, WAVE_FORMAT_PCM};
    let bits = 16u16;
    let block_align = AUDIO_CHANNELS * (bits / 8);
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: AUDIO_CHANNELS,
        nSamplesPerSec: AUDIO_SAMPLE_RATE,
        nAvgBytesPerSec: AUDIO_SAMPLE_RATE * (block_align as u32),
        nBlockAlign: block_align,
        wBitsPerSample: bits,
        cbSize: 0,
    }
}

/// Activates Windows 10/11 Process Loopback (`VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`)
/// in either INCLUDE (`include == true`) or EXCLUDE (`include == false`) mode.
#[cfg(windows)]
unsafe fn activate_process_loopback(
    target_pid: u32,
    include: bool,
) -> Option<ActiveWasapiCapture> {
    use windows::Win32::Media::Audio::{
        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    };

    let fmt = canonical_s16_waveformat();
    // Explicit WAVEFORMATEX + AUTOCONVERTPCM (GetMixFormat returns E_NOTIMPL on process loopback)
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    start_wasapi_client_with_event_fallback(
        || activate_process_loopback_client(target_pid, include),
        flags,
        &fmt,
    )
}

#[cfg(windows)]
unsafe fn activate_process_loopback_client(
    target_pid: u32,
    include: bool,
) -> Option<windows::Win32::Media::Audio::IAudioClient> {
    use std::sync::{Condvar, Mutex};
    use windows::core::{implement, IUnknown, Interface, HRESULT, PROPVARIANT};
    use windows::Win32::Media::Audio::{
        ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
        IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
        IAudioClient, AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
        AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
        PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
        PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    };
    use windows::Win32::System::Variant::VT_BLOB;

    #[implement(IActivateAudioInterfaceCompletionHandler)]
    struct CompletionHandler {
        done: Arc<(Mutex<bool>, Condvar)>,
    }

    impl IActivateAudioInterfaceCompletionHandler_Impl for CompletionHandler_Impl {
        fn ActivateCompleted(
            &self,
            _op: Option<&IActivateAudioInterfaceAsyncOperation>,
        ) -> windows::core::Result<()> {
            let (lock, cvar) = &*self.done;
            let mut finished = lock.lock().unwrap();
            *finished = true;
            cvar.notify_all();
            Ok(())
        }
    }

    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: target_pid,
                ProcessLoopbackMode: if include {
                    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
                } else {
                    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
                },
            },
        },
    };
    let mut prop = std::mem::ManuallyDrop::new(PROPVARIANT::default());
    let raw_ptr = (&mut *prop as *mut PROPVARIANT) as *mut u8;
    *(raw_ptr as *mut u16) = VT_BLOB.0;
    *(raw_ptr.add(8) as *mut u32) = std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32;
    *(raw_ptr.add(16) as *mut *mut u8) =
        (&mut params as *mut AUDIOCLIENT_ACTIVATION_PARAMS) as *mut u8;

    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let handler: IActivateAudioInterfaceCompletionHandler = CompletionHandler {
        done: Arc::clone(&done),
    }
    .into();

    let op_res = ActivateAudioInterfaceAsync(
        VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
        &IAudioClient::IID,
        Some(&*prop as *const PROPVARIANT),
        &handler,
    );
    *(raw_ptr as *mut u16) = 0;
    let op = op_res.ok()?;

    let (lock, cvar) = &*done;
    let mut finished = lock.lock().unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !*finished {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return None;
        }
        let (guard, _) = cvar.wait_timeout(finished, rem).unwrap();
        finished = guard;
    }

    let mut activate_hr = HRESULT(0);
    let mut iface: Option<IUnknown> = None;
    op.GetActivateResult(&mut activate_hr, &mut iface).ok()?;
    if activate_hr.is_err() {
        return None;
    }
    iface?.cast().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_root_ancestor_pid_resolution_walks_parent_chain() {
        let procs = vec![
            ProcessEntry {
                pid: 100,
                parent_pid: 4,
                exe_name: "explorer.exe".into(),
            },
            ProcessEntry {
                pid: 500,
                parent_pid: 100,
                exe_name: "VoiceApp.exe".into(),
            },
            ProcessEntry {
                pid: 501,
                parent_pid: 500,
                exe_name: "VoiceApp.exe".into(),
            },
            ProcessEntry {
                pid: 502,
                parent_pid: 501,
                exe_name: "VoiceApp.exe".into(),
            },
        ];

        assert_eq!(resolve_root_ancestor_pid(&procs, "voiceapp.exe"), Some(500));
        assert_eq!(resolve_root_ancestor_pid(&procs, "MusicApp.exe"), None);
    }

    #[test]
    fn test_process_watcher_triggers_coordinated_reinit_on_pid_change() {
        let mut watcher = AudioIsolationWatcher::new(None);
        assert!(!watcher.update_pid(None));
        assert!(watcher.update_pid(Some(1234)));
        assert!(!watcher.update_pid(Some(1234)));
        assert!(watcher.update_pid(Some(5678))); // App restarted with new root PID
        assert!(watcher.update_pid(None)); // App closed
    }

    #[test]
    fn test_pcm_normalizer_converts_mono_and_surround_to_48k_stereo() {
        // 480 mono frames at 48 kHz -> 960 stereo i16 samples
        let mono = vec![0.5f32; 480];
        let out_mono = normalize_pcm_to_48k_stereo_s16(&mono, 1, 48_000);
        assert_eq!(out_mono.len(), 960);
        assert!((out_mono[0] - 16384).abs() <= 1);
        assert_eq!(out_mono[0], out_mono[1]);

        // 441 frames of 6-channel surround at 44.1 kHz -> ~480 frames (960 stereo samples) at 48 kHz
        let surround = vec![0.25f32; 441 * 6];
        let out_surr = normalize_pcm_to_48k_stereo_s16(&surround, 6, 44_100);
        assert_eq!(out_surr.len(), 960);
    }

    #[test]
    fn test_friendly_app_name_and_slot_assignment() {
        assert_eq!(friendly_app_name("browser.exe"), "Browser");
        assert_eq!(friendly_app_name("MyGameClient.exe"), "MyGameClient");
        assert_eq!(friendly_app_name("VoiceApp.exe"), "VoiceApp");

        let slots: Vec<Arc<AudioSlotState>> = (0..3).map(|_| Arc::new(AudioSlotState::new())).collect();
        let procs = vec![
            ProcessEntry { pid: 10, parent_pid: 1, exe_name: "browser.exe".into() },
            ProcessEntry { pid: 20, parent_pid: 1, exe_name: "VoiceApp.exe".into() },
            ProcessEntry { pid: 30, parent_pid: 1, exe_name: "MediaApp.exe".into() },
        ];
        let discovered = vec![
            DiscoveredAudioApp {
                exe_lower: "browser.exe".into(),
                display_name: "Browser".into(),
                root_pid: 10,
                is_active: true,
                priority: false,
            },
            DiscoveredAudioApp {
                exe_lower: "voiceapp.exe".into(),
                display_name: "VoiceApp".into(),
                root_pid: 20,
                is_active: false,
                priority: false,
            },
        ];

        assign_audio_slots(&slots, &discovered, &procs, 1000, 150_000, false);
        assert_eq!(slots[0].pid.load(Ordering::Relaxed), 10);
        assert_eq!(slots[0].app.lock().unwrap().as_ref().unwrap().display_name, "Browser");
        assert_eq!(slots[1].pid.load(Ordering::Relaxed), 20);
        assert_eq!(slots[2].pid.load(Ordering::Relaxed), 0);

        // Priority apps (e.g. foreground game + Discord) must reclaim stalest non-priority slots
        // during normal replay buffering EVEN IF active_in_manual was set by earlier audible chunks
        let priority_procs = vec![
            ProcessEntry { pid: 10, parent_pid: 1, exe_name: "browser.exe".into() },
            ProcessEntry { pid: 20, parent_pid: 1, exe_name: "VoiceApp.exe".into() },
            ProcessEntry { pid: 30, parent_pid: 1, exe_name: "MediaApp.exe".into() },
            ProcessEntry { pid: 40, parent_pid: 1, exe_name: "GameClient.exe".into() },
            ProcessEntry { pid: 50, parent_pid: 1, exe_name: "Discord.exe".into() },
        ];
        let full_slots: Vec<Arc<AudioSlotState>> =
            (0..2).map(|_| Arc::new(AudioSlotState::new())).collect();
        let bg = vec![
            DiscoveredAudioApp {
                exe_lower: "browser.exe".into(),
                display_name: "Browser".into(),
                root_pid: 10,
                is_active: true,
                priority: false,
            },
            DiscoveredAudioApp {
                exe_lower: "mediaapp.exe".into(),
                display_name: "MediaApp".into(),
                root_pid: 30,
                is_active: true,
                priority: false,
            },
        ];
        assign_audio_slots(&full_slots, &bg, &priority_procs, 1000, 150_000, false);
        full_slots[0].last_active_ms.store(500, Ordering::Relaxed);
        full_slots[0].active_in_manual.store(true, Ordering::Relaxed);
        full_slots[1].last_active_ms.store(900, Ordering::Relaxed);
        full_slots[1].active_in_manual.store(true, Ordering::Relaxed);

        let with_priority = vec![
            bg[0].clone(),
            bg[1].clone(),
            DiscoveredAudioApp {
                exe_lower: "gameclient.exe".into(),
                display_name: "GameClient".into(),
                root_pid: 40,
                is_active: true,
                priority: true,
            },
            DiscoveredAudioApp {
                exe_lower: "discord.exe".into(),
                display_name: "Discord".into(),
                root_pid: 50,
                is_active: false,
                priority: true,
            },
        ];
        // While manual recording is active, audible manual tracks must NOT be evicted
        assign_audio_slots(&full_slots, &with_priority, &priority_procs, 2000, 150_000, true);
        let during_manual: Vec<String> = full_slots
            .iter()
            .filter_map(|s| s.app.lock().unwrap().as_ref().map(|a| a.exe_lower.clone()))
            .collect();
        assert!(during_manual.contains(&"browser.exe".to_string()));
        assert!(during_manual.contains(&"mediaapp.exe".to_string()));

        // During normal replay buffering, priority apps reclaim non-priority slots cleanly
        assign_audio_slots(&full_slots, &with_priority, &priority_procs, 2000, 150_000, false);
        let assigned_exes: Vec<String> = full_slots
            .iter()
            .filter_map(|s| s.app.lock().unwrap().as_ref().map(|a| a.exe_lower.clone()))
            .collect();
        assert!(assigned_exes.contains(&"gameclient.exe".to_string()));
        assert!(assigned_exes.contains(&"discord.exe".to_string()));

        // Simulate Browser producing sound then closing — label must survive inside replay window
        slots[0].last_active_ms.store(1500, Ordering::Relaxed);
        let procs_after = vec![
            ProcessEntry { pid: 20, parent_pid: 1, exe_name: "VoiceApp.exe".into() },
        ];
        assign_audio_slots(&slots, &discovered[1..], &procs_after, 5000, 150_000, false);
        assert_eq!(slots[0].pid.load(Ordering::Relaxed), 0);
        assert_eq!(slots[0].app.lock().unwrap().as_ref().unwrap().display_name, "Browser");

        // After replay window passes, closed Browser slot is recycled
        assign_audio_slots(&slots, &discovered[1..], &procs_after, 200_000, 150_000, false);
        assert!(slots[0].app.lock().unwrap().is_none());
    }

    #[test]
    fn test_webview_sound_belongs_to_its_host_app() {
        let procs = vec![
            ProcessEntry { pid: 10, parent_pid: 1, exe_name: "WhatsApp.Root.exe".into() },
            ProcessEntry { pid: 11, parent_pid: 10, exe_name: "msedgewebview2.exe".into() },
            ProcessEntry { pid: 12, parent_pid: 11, exe_name: "msedgewebview2.exe".into() },
            ProcessEntry { pid: 20, parent_pid: 1, exe_name: "QuickClipping.exe".into() },
            ProcessEntry { pid: 21, parent_pid: 20, exe_name: "msedgewebview2.exe".into() },
            ProcessEntry { pid: 30, parent_pid: 999, exe_name: "msedgewebview2.exe".into() },
        ];
        assert_eq!(resolve_audio_owner(&procs, 12), Some((10, "WhatsApp.Root.exe".into())));
        assert_eq!(friendly_app_name("WhatsApp.Root.exe"), "WhatsApp");
        // The editor's own preview resolves to QuickClipping, which is never recorded
        assert_eq!(resolve_audio_owner(&procs, 21), Some((20, "QuickClipping.exe".into())));
        assert_eq!(resolve_audio_owner(&procs, 30), None);
    }

    #[test]
    fn test_app_silent_for_longer_than_the_clip_gives_its_slot_to_a_playing_one() {
        let slots = vec![Arc::new(AudioSlotState::new())];
        let procs = vec![
            ProcessEntry { pid: 10, parent_pid: 1, exe_name: "old.exe".into() },
            ProcessEntry { pid: 20, parent_pid: 1, exe_name: "spotify.exe".into() },
        ];
        let app = |exe: &str, root_pid, is_active| DiscoveredAudioApp {
            exe_lower: exe.into(),
            display_name: exe.into(),
            root_pid,
            is_active,
            priority: false,
        };
        let apps = [app("old.exe", 10, false), app("spotify.exe", 20, true)];
        assign_audio_slots(&slots, &apps[..1], &procs, 1_000, 15_000, false);
        slots[0].last_active_ms.store(1_000, Ordering::Relaxed);
        let current = || slots[0].app.lock().unwrap().as_ref().unwrap().exe_lower.clone();
        assign_audio_slots(&slots, &apps, &procs, 10_000, 15_000, false);
        assert_eq!(current(), "old.exe");
        assign_audio_slots(&slots, &apps, &procs, 20_000, 15_000, false);
        assert_eq!(current(), "spotify.exe");
    }

    #[test]
    fn test_unfocused_app_keeps_its_process_and_silent_app_frees_its_slot() {
        let slots: Vec<Arc<AudioSlotState>> =
            (0..2).map(|_| Arc::new(AudioSlotState::new())).collect();
        let procs = vec![
            ProcessEntry { pid: 10, parent_pid: 1, exe_name: "javaw.exe".into() },
            ProcessEntry { pid: 50, parent_pid: 1, exe_name: "javaw.exe".into() },
            ProcessEntry { pid: 60, parent_pid: 1, exe_name: "notepad.exe".into() },
        ];
        let app = |exe: &str, pid: u32| DiscoveredAudioApp {
            exe_lower: exe.into(),
            display_name: exe.into(),
            root_pid: pid,
            is_active: false,
            priority: true,
        };
        let focused = [app("javaw.exe", 50), app("notepad.exe", 60)];
        assign_audio_slots(&slots, &focused, &procs, 0, 150_000, false);
        slots[0].last_active_ms.store(500, Ordering::Relaxed);

        assign_audio_slots(&slots, &[], &procs, 3000, 150_000, false);
        assert_eq!(slots[0].pid.load(Ordering::Relaxed), 50);
        assert!(slots[1].app.lock().unwrap().is_none());
        assert_eq!(slots[1].pid.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_fast_audio_device_drift_is_absorbed_without_jumps() {
        let mut buf = PcmChunkBuffer::new();
        let mut out = [0u8; CHUNK_BYTES];
        buf.queue_mut().extend(std::iter::repeat_n(1000i16, PRIME_SAMPLES));
        // +100 ppm: about one extra stereo frame every 10 chunks, for two hours
        for tick in 0..360_000usize {
            let extra = if tick % 10 == 0 { 2 } else { 0 };
            buf.queue_mut()
                .extend(std::iter::repeat_n(1000i16, CHUNK_SAMPLES + extra));
            assert!(buf.pop_chunk(&mut out).is_some());
            assert!(buf.queue.len() <= DRIFT_TRIM_SAMPLES + 4);
        }
    }

    #[test]
    fn test_pcm_chunk_buffer_survives_windows_timer_jitter_without_silence_holes() {
        // Simulate Windows 15.625 ms timer jitter around a 20 ms chunk loop while WASAPI
        // delivers steady 10 ms packets (480 stereo frames = 960 i16 samples per packet).
        let packet_samples = (AUDIO_SAMPLE_RATE as usize / 100) * (AUDIO_CHANNELS as usize);
        let mut buf = PcmChunkBuffer::new();
        let mut out = [0u8; CHUNK_BYTES];
        let mut next_sample: i16 = 100;

        // Pattern of WASAPI 10ms packets arriving per 20ms wake under 15.6ms Windows tick jitter
        // (averages 2 packets = 20ms per iteration, alternating 1 and 3 packets).
        let arrivals = [2usize, 2, 1, 3, 1, 3, 2, 1, 3, 2, 1, 3, 2, 2, 1, 3];
        let mut primed_seen = false;
        let mut silence_holes_after_prime = 0usize;
        let mut emitted_samples = Vec::new();

        for &pkts in &arrivals {
            for _ in 0..(pkts * packet_samples) {
                buf.queue_mut().push_back(next_sample);
                next_sample = next_sample.wrapping_add(1);
                if next_sample == 0 {
                    next_sample = 1;
                }
            }
            if let Some(peak) = buf.pop_chunk(&mut out) {
                primed_seen = true;
                assert!(peak > 0);
                for chunk in out.chunks_exact(2) {
                    emitted_samples.push(i16::from_le_bytes([chunk[0], chunk[1]]));
                }
            } else if primed_seen {
                silence_holes_after_prime += 1;
            }
        }

        assert!(primed_seen, "buffer should prime after initial cushion");
        assert_eq!(
            silence_holes_after_prime, 0,
            "Windows timer jitter must not inject silence holes during continuous audio"
        );
        // Verify emitted PCM is strictly contiguous with zero dropped or zeroed samples
        assert!(emitted_samples.len() >= CHUNK_SAMPLES * 10);
        for w in emitted_samples.windows(2) {
            let expected = if w[0].wrapping_add(1) == 0 {
                1
            } else {
                w[0].wrapping_add(1)
            };
            assert_eq!(w[1], expected, "PCM stream must remain contiguous without drops");
        }
    }

    #[test]
    fn test_audio_slot_wake_interrupts_wait() {
        let slot = Arc::new(AudioSlotState::new());
        let stop = Arc::new(AtomicBool::new(false));
        let seen = slot.wake_gen();

        let slot_tx = Arc::clone(&slot);
        let start = Instant::now();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            set_slot_pid(&slot_tx, 12345);
        });

        let timed_out = slot.wait_for_wake(seen, Duration::from_secs(5), &stop);
        t.join().unwrap();
        assert!(!timed_out);
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
