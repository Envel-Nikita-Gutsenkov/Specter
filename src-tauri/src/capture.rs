use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::ring_buffer::RingBuffer;
use crate::settings::Settings;
use crate::storage::StorageManager;
use crate::supervisor::ProcessSupervisor;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct BufferStats {
    pub used_mb: f64,
    pub limit_mb: f64,
    pub duration_seconds: f64,
    pub is_recording_to_disk: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Monitor {
    pub id: String,
    pub name: String,
    pub resolution: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct WindowInfo {
    pub pid: u32,
    pub title: String,
    pub exe: String,
}

pub struct DiskRecordingState {
    pub writer: BufWriter<File>,
    pub temp_path: PathBuf,
    pub final_path: PathBuf,
    pub start_timestamp: f64,
    pub initial_duration: f64,
    pub total_bytes: usize,
}

pub struct CaptureEngine {
    buffer: Arc<Mutex<Option<RingBuffer>>>,
    settings: Arc<Mutex<Option<Settings>>>,
    reader_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
    worker_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
    supervisor: Arc<Mutex<Option<ProcessSupervisor>>>,
    disk_recording: Arc<Mutex<Option<DiskRecordingState>>>,
}

impl CaptureEngine {
    pub fn new() -> Self {
        Self {
            buffer: Arc::new(Mutex::new(None)),
            settings: Arc::new(Mutex::new(None)),
            reader_handle: Arc::new(Mutex::new(None)),
            worker_handle: Arc::new(Mutex::new(None)),
            supervisor: Arc::new(Mutex::new(None)),
            disk_recording: Arc::new(Mutex::new(None)),
        }
    }

    pub fn start(&self, settings: Settings) -> anyhow::Result<()> {
        let (supervisor, stdout) = ProcessSupervisor::spawn(&settings)?;

        let limit_mb = settings.ram_limit_mb;
        let max_minutes = settings.buffer_minutes;
        let buf_arc = Arc::clone(&self.buffer);
        let disk_rec_arc = Arc::clone(&self.disk_recording);

        {
            let mut b = buf_arc.lock().unwrap();
            *b = Some(RingBuffer::new(limit_mb, max_minutes));
        }
        {
            let mut s = self.settings.lock().unwrap();
            *s = Some(settings);
        }
        {
            let mut sup = self.supervisor.lock().unwrap();
            *sup = Some(supervisor);
        }

        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(1024);

        let reader_thread = std::thread::Builder::new()
            .name("specter-pipe-drainer".to_string())
            .spawn(move || {
                let mut reader = stdout;
                let mut tmp = vec![0u8; 65536];
                loop {
                    match reader.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => {
                            if tx.send(tmp[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            })
            .context("Failed to spawn capture pipe reader thread")?;

        let worker_thread = std::thread::Builder::new()
            .name("specter-buffer-worker".to_string())
            .spawn(move || {
                while let Ok(chunk) = rx.recv() {
                    let ts = Self::current_timestamp();
                    let mut rec_guard = disk_rec_arc.lock().unwrap();
                    if let Some(rec) = rec_guard.as_mut() {
                        let _ = rec.writer.write_all(&chunk);
                        rec.total_bytes += chunk.len();
                    } else {
                        drop(rec_guard);
                        let mut guard = buf_arc.lock().unwrap();
                        if let Some(inner) = guard.as_mut() {
                            inner.push(&chunk, ts);
                        }
                    }
                }
            })
            .context("Failed to spawn buffer worker thread")?;

        {
            let mut rh = self.reader_handle.lock().unwrap();
            *rh = Some(reader_thread);
        }
        {
            let mut wh = self.worker_handle.lock().unwrap();
            *wh = Some(worker_thread);
        }

        Ok(())
    }

    pub fn stop(&self) -> anyhow::Result<()> {
        // Finalize any in-progress disk recording first; its result is surfaced to
        // the caller instead of being silently dropped.
        let finalize = if self.is_recording_to_disk() {
            self.stop_disk_recording().map(|_| ()).err()
        } else {
            None
        };
        if let Some(mut sup) = self.supervisor.lock().unwrap().take() {
            sup.terminate();
        }
        if let Some(handle) = self.reader_handle.lock().unwrap().take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.worker_handle.lock().unwrap().take() {
            let _ = handle.join();
        }
        {
            let mut b = self.buffer.lock().unwrap();
            if let Some(inner) = b.as_mut() {
                inner.clear();
            }
            *b = None;
        }
        match finalize {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    pub fn is_running(&self) -> bool {
        self.buffer.lock().unwrap().is_some()
    }

    pub fn is_recording_to_disk(&self) -> bool {
        self.disk_recording.lock().unwrap().is_some()
    }

    pub fn start_disk_recording(&self) -> anyhow::Result<String> {
        if self.is_recording_to_disk() {
            anyhow::bail!("Already recording to disk");
        }

        let output_folder = {
            let s_guard = self.settings.lock().unwrap();
            let s = s_guard.as_ref().context("No settings configured")?;
            s.output_folder.clone()
        };

        let folder = StorageManager::resolve_output_folder(&output_folder);
        std::fs::create_dir_all(&folder).context("Failed to create destination directory")?;

        let timestamp = StorageManager::format_timestamp();
        let final_filename = format!("Specter_{}.mp4", timestamp);
        let final_path = folder.join(&final_filename);
        let temp_path = folder.join(format!(".Specter_{}.mp4.tmp", timestamp));

        let file = File::create(&temp_path).context("Failed to create temporary recording file")?;
        let mut writer = BufWriter::new(file);

        let (initial_duration, total_bytes) = {
            let mut buf_guard = self.buffer.lock().unwrap();
            let inner = buf_guard.as_mut().context("No active replay buffer")?;
            inner.flush_pending(Self::current_timestamp());

            let dur = match (inner.chunks.front(), inner.chunks.back()) {
                (Some(first), Some(last)) => (last.timestamp - first.timestamp).max(0.0),
                _ => 0.0,
            };

            inner
                .save_to_writer(&mut writer)
                .context("Failed to write buffer pre-roll to file")?;
            writer.flush().context("Failed to flush writer")?;

            let bytes = inner.total_bytes;

            inner.chunks.clear();
            inner.chunks.shrink_to_fit();
            inner.total_bytes = inner.init_header.len();

            (dur, bytes)
        };

        let state = DiskRecordingState {
            writer,
            temp_path,
            final_path: final_path.clone(),
            start_timestamp: Self::current_timestamp(),
            initial_duration,
            total_bytes,
        };

        *self.disk_recording.lock().unwrap() = Some(state);

        Ok(final_path.to_string_lossy().to_string())
    }

    pub fn stop_disk_recording(&self) -> anyhow::Result<String> {
        let rec_opt = self.disk_recording.lock().unwrap().take();
        let mut rec = rec_opt.context("No active disk recording to stop")?;

        let _ = rec.writer.flush();
        drop(rec.writer);

        StorageManager::finalize_temp_file(&rec.temp_path, &rec.final_path)?;

        Ok(rec.final_path.to_string_lossy().to_string())
    }

    /// Write the current replay window to a real file and return its path.
    ///
    /// Every invocation must yield a file on disk immediately: an "instant
    /// replay" save that only starts an ongoing disk recording and defers the
    /// actual file until some later stop (or never, if the app is closed) is
    /// indistinguishable from data loss. `continue_recording` therefore only
    /// controls whether buffering keeps running after the file is written.
    pub fn save_clip(&self, continue_recording: bool) -> anyhow::Result<String> {
        if self.is_recording_to_disk() {
            let final_path = self.stop_disk_recording()?;
            if !continue_recording {
                self.stop()?;
            }
            return Ok(final_path);
        }

        let output_folder = {
            let settings = self.settings.lock().unwrap();
            let s = settings.as_ref().context("No settings configured")?;
            s.output_folder.clone()
        };

        let final_path = {
            let mut buf = self.buffer.lock().unwrap();
            let inner = buf.as_mut().context("No active replay buffer")?;
            inner.flush_pending(Self::current_timestamp());
            StorageManager::save_atomic(inner, &output_folder)?
        };

        if !continue_recording {
            self.stop()?;
        }
        Ok(final_path)
    }

    pub fn get_stats(&self) -> BufferStats {
        let rec_guard = self.disk_recording.lock().unwrap();
        if let Some(rec) = rec_guard.as_ref() {
            let now = Self::current_timestamp();
            let live_duration = (now - rec.start_timestamp).max(0.0);
            let duration_seconds = rec.initial_duration + live_duration;
            let used_mb = rec.total_bytes as f64 / (1024.0 * 1024.0);
            let settings = self.settings.lock().unwrap();
            let limit_mb = settings.as_ref().map(|s| s.ram_limit_mb).unwrap_or(500);
            return BufferStats {
                used_mb,
                limit_mb: limit_mb as f64,
                duration_seconds,
                is_recording_to_disk: true,
            };
        }
        drop(rec_guard);

        let buf = self.buffer.lock().unwrap();
        if let Some(inner) = buf.as_ref() {
            let settings = self.settings.lock().unwrap();
            let limit_mb = settings.as_ref().map(|s| s.ram_limit_mb).unwrap_or(500);
            let used_mb = inner.total_bytes as f64 / (1024.0 * 1024.0);
            let duration_seconds = match (inner.chunks.front(), inner.chunks.back()) {
                (Some(first), Some(last)) => (last.timestamp - first.timestamp).max(0.0),
                _ => 0.0,
            };
            BufferStats {
                used_mb,
                limit_mb: limit_mb as f64,
                duration_seconds,
                is_recording_to_disk: false,
            }
        } else {
            BufferStats::default()
        }
    }

    fn current_timestamp() -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_secs_f64()
    }
}

#[derive(Clone, Debug)]
pub struct MonitorRect {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

#[cfg(windows)]
pub fn enumerate_monitors_with_rect() -> Vec<MonitorRect> {
    use std::mem;

    type BOOL = i32;
    type HMONITOR = *mut std::ffi::c_void;
    type HDC = *mut std::ffi::c_void;
    type LPRECT = *mut RECT;
    type LPARAM = isize;

    #[repr(C)]
    struct RECT {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct MONITORINFOEXW {
        cb_size: u32,
        rc_monitor: RECT,
        rc_work: RECT,
        dw_flags: u32,
        sz_device: [u16; 32],
    }

    #[link(name = "user32")]
    extern "system" {
        fn EnumDisplayMonitors(
            hdc: HDC,
            lprcClip: *const RECT,
            lpfnEnum: Option<unsafe extern "system" fn(HMONITOR, HDC, LPRECT, LPARAM) -> BOOL>,
            dwData: LPARAM,
        ) -> BOOL;
        fn GetMonitorInfoW(hMonitor: HMONITOR, lpmi: *mut MONITORINFOEXW) -> BOOL;
    }

    let mut rects: Vec<MonitorRect> = Vec::new();

    unsafe extern "system" fn callback(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: LPRECT,
        lparam: LPARAM,
    ) -> BOOL {
        let list = &mut *(lparam as *mut Vec<MonitorRect>);
        let mut info: MONITORINFOEXW = mem::zeroed();
        info.cb_size = mem::size_of::<MONITORINFOEXW>() as u32;

        if GetMonitorInfoW(hmon, &mut info) != 0 {
            let width = info.rc_monitor.right - info.rc_monitor.left;
            let height = info.rc_monitor.bottom - info.rc_monitor.top;
            list.push(MonitorRect {
                left: info.rc_monitor.left,
                top: info.rc_monitor.top,
                width,
                height,
            });
        }
        1
    }

    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(callback),
            &mut rects as *mut _ as LPARAM,
        );
    }

    rects
}

#[cfg(not(windows))]
pub fn enumerate_monitors_with_rect() -> Vec<MonitorRect> {
    vec![]
}

#[cfg(windows)]
pub fn enumerate_monitors() -> Vec<Monitor> {
    let rects = enumerate_monitors_with_rect();
    if rects.is_empty() {
        return vec![Monitor {
            id: "screen:0".to_string(),
            name: "Display 1 (Primary)".to_string(),
            resolution: "1920x1080".to_string(),
        }];
    }

    rects
        .into_iter()
        .enumerate()
        .map(|(idx, r)| Monitor {
            id: format!("screen:{}", idx),
            name: if idx == 0 {
                format!("Display {} (Primary)", idx + 1)
            } else {
                format!("Display {}", idx + 1)
            },
            resolution: format!("{}x{}", r.width, r.height),
        })
        .collect()
}

#[cfg(not(windows))]
pub fn enumerate_monitors() -> Vec<Monitor> {
    vec![Monitor {
        id: "screen:0".to_string(),
        name: "Display 1 (Primary)".to_string(),
        resolution: "1920x1080".to_string(),
    }]
}

#[cfg(windows)]
pub fn enumerate_windows() -> Vec<WindowInfo> {
    type HWND = *mut std::ffi::c_void;
    type BOOL = i32;
    type LPARAM = isize;
    type DWORD = u32;

    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(
            lpEnumFunc: unsafe extern "system" fn(HWND, LPARAM) -> BOOL,
            lParam: LPARAM,
        ) -> BOOL;
        fn IsWindowVisible(hWnd: HWND) -> BOOL;
        fn GetWindowTextLengthW(hWnd: HWND) -> i32;
        fn GetWindowTextW(hWnd: HWND, lpString: *mut u16, nMaxCount: i32) -> i32;
        fn GetWindowThreadProcessId(hWnd: HWND, lpdwProcessId: *mut DWORD) -> DWORD;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(
            dwDesiredAccess: DWORD,
            bInheritHandle: BOOL,
            dwProcessId: DWORD,
        ) -> *mut std::ffi::c_void;
        fn QueryFullProcessImageNameW(
            hProcess: *mut std::ffi::c_void,
            dwFlags: DWORD,
            lpExeName: *mut u16,
            lpdwSize: *mut DWORD,
        ) -> BOOL;
        fn CloseHandle(hObject: *mut std::ffi::c_void) -> BOOL;
    }

    let mut windows: Vec<WindowInfo> = Vec::new();

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if unsafe { IsWindowVisible(hwnd) } == 0 {
            return 1;
        }

        let len = unsafe { GetWindowTextLengthW(hwnd) };
        if len <= 0 {
            return 1;
        }

        let mut title_buf = vec![0u16; (len + 1) as usize];
        let copied = unsafe { GetWindowTextW(hwnd, title_buf.as_mut_ptr(), len + 1) };
        if copied <= 0 {
            return 1;
        }

        let title = String::from_utf16_lossy(&title_buf[..copied as usize]);
        if title == "Program Manager" || title == "Settings" || title == "Specter" {
            return 1;
        }

        let mut pid: DWORD = 0;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };

        let mut exe_name = String::new();
        let proc_handle = unsafe { OpenProcess(0x1000, 0, pid) };
        if !proc_handle.is_null() {
            let mut name_buf = vec![0u16; 1024];
            let mut size: DWORD = 1024;
            if unsafe {
                QueryFullProcessImageNameW(proc_handle, 0, name_buf.as_mut_ptr(), &mut size)
            } != 0
            {
                let full_path = String::from_utf16_lossy(&name_buf[..size as usize]);
                if let Some(name) = std::path::Path::new(&full_path).file_name() {
                    exe_name = name.to_string_lossy().to_string();
                }
            }
            unsafe { CloseHandle(proc_handle) };
        }

        let list = unsafe { &mut *(lparam as *mut Vec<WindowInfo>) };
        list.push(WindowInfo {
            pid,
            title,
            exe: exe_name,
        });

        1
    }

    unsafe {
        EnumWindows(enum_proc, &mut windows as *mut _ as LPARAM);
    }

    windows
}

#[cfg(not(windows))]
pub fn enumerate_windows() -> Vec<WindowInfo> {
    vec![]
}

/// Desktop capture input selected for FFmpeg.
///
/// `hardware_frames` is true when the input produces D3D11 hardware frames
/// (`ddagrab`), which the filter chain must download and convert before a
/// software encoder or `-vf` scale can process them.
pub struct DesktopCapture {
    pub args: Vec<String>,
    pub hardware_frames: bool,
}

/// Chooses the fastest available desktop capture source.
///
/// On Windows 10/11 a monitor (`screen:X`) is captured with `ddagrab` (Desktop
/// Duplication API), which runs on the GPU and does not stall on hardware
/// accelerated windows the way GDI BitBlt does. Window capture (`window:X`) has
/// no Desktop Duplication equivalent, and older FFmpeg builds may lack the
/// filter, so both fall back to `gdigrab`.
pub fn desktop_capture_args(
    capture_source: &str,
    fps: u32,
    draw_mouse: bool,
    backend: &str,
) -> DesktopCapture {
    #[cfg(windows)]
    {
        let mouse = if draw_mouse { "1" } else { "0" };
        let is_screen = capture_source.starts_with("screen:");
        let use_dda = backend != "gdi" && ddagrab_available();

        if is_screen && use_dda {
            let index: usize = capture_source["screen:".len()..].parse().unwrap_or(0);
            if index == 0 {
                // Desktop Duplication identifies monitors by DXGI output index, not by
                // screen offset, so no `offset_x`/`offset_y` is needed or accepted.
                // Secondary monitors (`index > 0`) may live on another adapter or have
                // a different DXGI order, so they use `gdigrab` with explicit rects.
                let graph = format!(
                    "ddagrab=output_idx={}:framerate={}:draw_mouse={}",
                    index, fps, mouse
                );
                return DesktopCapture {
                    args: vec![
                        "-f".to_string(),
                        "lavfi".to_string(),
                        "-i".to_string(),
                        graph,
                    ],
                    hardware_frames: true,
                };
            }
        }

        let mut args: Vec<String> = vec![
            "-f".to_string(),
            "gdigrab".to_string(),
            "-framerate".to_string(),
            fps.to_string(),
            "-draw_mouse".to_string(),
            mouse.to_string(),
        ];

        if is_screen {
            let index: usize = capture_source["screen:".len()..].parse().unwrap_or(0);
            let rects = enumerate_monitors_with_rect();
            if let Some(rect) = rects.get(index) {
                args.extend([
                    "-offset_x".to_string(),
                    rect.left.to_string(),
                    "-offset_y".to_string(),
                    rect.top.to_string(),
                    "-video_size".to_string(),
                    format!("{}x{}", rect.width, rect.height),
                ]);
            }
            args.extend(["-i".to_string(), "desktop".to_string()]);
        } else if capture_source.starts_with("window:") {
            let pid: u32 = capture_source["window:".len()..]
                .split(':')
                .next()
                .unwrap_or("0")
                .parse()
                .unwrap_or(0);
            let title = enumerate_windows()
                .into_iter()
                .find(|window| window.pid == pid)
                .map(|window| window.title);
            match title {
                Some(title) => args.extend(["-i".to_string(), format!("title={}", title)]),
                None => args.extend(["-i".to_string(), "desktop".to_string()]),
            }
        } else {
            args.extend(["-i".to_string(), "desktop".to_string()]);
        }

        DesktopCapture {
            args,
            hardware_frames: false,
        }
    }

    #[cfg(not(windows))]
    {
        let _ = backend;
        let display = std::env::var("DISPLAY").unwrap_or_else(|_| ":0.0".to_string());
        DesktopCapture {
            args: vec![
                "-f".to_string(),
                "x11grab".to_string(),
                "-framerate".to_string(),
                fps.to_string(),
                "-draw_mouse".to_string(),
                if draw_mouse { "1" } else { "0" }.to_string(),
                "-i".to_string(),
                display,
            ],
            hardware_frames: false,
        }
    }
}

/// True when the resolved FFmpeg binary exposes the `ddagrab` filter. The probe
/// runs once per process; a missing filter simply means `gdigrab` is used.
#[cfg(windows)]
fn ddagrab_available() -> bool {
    use std::sync::OnceLock;

    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let ffmpeg_bin = ProcessSupervisor::resolve_ffmpeg_binary();
        let output = std::process::Command::new(&ffmpeg_bin)
            .args(["-hide_banner", "-h", "filter=ddagrab"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        match output {
            Ok(out) => {
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                text.contains("ddagrab")
            }
            Err(_) => false,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn test_gdi_backend_forces_gdigrab() {
        let capture = desktop_capture_args("screen:0", 60, false, "gdi");
        assert!(!capture.hardware_frames);
        assert!(capture.args.iter().any(|arg| arg == "gdigrab"));
        assert!(!capture.args.iter().any(|arg| arg.starts_with("ddagrab=")));
    }

    #[cfg(windows)]
    #[test]
    fn test_window_capture_never_uses_ddagrab() {
        // DDA captures a desktop output, not a window, so window capture must use
        // GDI regardless of the configured backend.
        let capture = desktop_capture_args("window:1234", 60, false, "auto");
        assert!(!capture.hardware_frames);
        assert!(capture.args.iter().any(|arg| arg == "gdigrab"));
    }

    #[test]
    fn test_capture_engine_idle_lifecycle() {
        let engine = CaptureEngine::new();
        let stats = engine.get_stats();
        assert_eq!(stats.used_mb, 0.0);
        assert_eq!(stats.duration_seconds, 0.0);
        assert!(engine.stop().is_ok());
    }

    #[test]
    fn test_capture_engine_buffer_lifecycle_and_save_continue() {
        let engine = CaptureEngine::new();
        let mut settings = Settings::default();
        let temp_dir = std::env::temp_dir().join("specter_test_save_continue");
        let _ = std::fs::remove_dir_all(&temp_dir);
        settings.output_folder = temp_dir.to_string_lossy().to_string();

        {
            let mut b = engine.buffer.lock().unwrap();
            *b = Some(RingBuffer::new(
                settings.ram_limit_mb,
                settings.buffer_minutes,
            ));
        }
        {
            let mut s = engine.settings.lock().unwrap();
            *s = Some(settings);
        }

        {
            let mut guard = engine.buffer.lock().unwrap();
            let buf = guard.as_mut().unwrap();
            buf.push(b"ftypisommoovheader", 1000.0);
            buf.push(b"moof_fragment_1", 1001.0);
            buf.push(b"moof_fragment_2", 1003.5);
        }

        let stats = engine.get_stats();
        assert!(stats.used_mb > 0.0);
        assert_eq!(stats.duration_seconds, 2.5);

        // Save + Continue must write a real file immediately while keeping the
        // buffer alive, never deferring the artifact to a later stop.
        let first_path = engine
            .save_clip(true)
            .expect("Save + Continue must write a file immediately");
        assert!(std::path::Path::new(&first_path).exists());
        assert!(std::fs::metadata(&first_path).unwrap().len() > 0);
        assert!(!engine.is_recording_to_disk());
        assert!(engine.buffer.lock().unwrap().is_some());

        // A second save produces another file and still keeps buffering.
        let second_path = engine
            .save_clip(true)
            .expect("Second Save + Continue must also write a file");
        assert!(std::path::Path::new(&second_path).exists());
        assert!(engine.buffer.lock().unwrap().is_some());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_capture_engine_save_and_stop() {
        let engine = CaptureEngine::new();
        let mut settings = Settings::default();
        let temp_dir = std::env::temp_dir().join("specter_test_save_stop");
        let _ = std::fs::remove_dir_all(&temp_dir);
        settings.output_folder = temp_dir.to_string_lossy().to_string();

        {
            let mut b = engine.buffer.lock().unwrap();
            *b = Some(RingBuffer::new(
                settings.ram_limit_mb,
                settings.buffer_minutes,
            ));
        }
        {
            let mut s = engine.settings.lock().unwrap();
            *s = Some(settings);
        }

        {
            let mut guard = engine.buffer.lock().unwrap();
            let buf = guard.as_mut().unwrap();
            buf.push(b"ftypisommoovheader", 100.0);
            buf.push(b"moof_chunk_1", 102.0);
        }

        let saved_path = engine.save_clip(false).expect("Save + Stop must succeed");
        assert!(std::path::Path::new(&saved_path).exists());
        assert!(engine.buffer.lock().unwrap().is_none());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
