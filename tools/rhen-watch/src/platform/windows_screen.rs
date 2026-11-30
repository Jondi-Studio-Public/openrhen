//! Reading a window: its title, and (on its own thread) the text on it. The window is asked to draw
//! itself into memory (`PrintWindow`) and the text recogniser built into Windows reads that picture. Nothing
//! here writes to disk, sends input, restores a window or moves focus. The caller only names a window the engine
//! allows: never a denylisted game.

use std::ops::Range;
use std::ptr::null_mut;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use windows::Graphics::Imaging::{BitmapBufferAccessMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Win32::System::WinRT::{IMemoryBufferByteAccess, RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::Interface;
use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
    EnumDisplayMonitors, GdiFlush, GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITOR_DEFAULTTONULL, MONITORINFOEXW,
    MonitorFromWindow, SelectObject,
};
use windows_sys::Win32::Storage::Xps::PrintWindow;
use windows_sys::Win32::UI::Shell::{QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetForegroundWindow, GetWindowLongW, GetWindowRect, GetWindowTextW, IsHungAppWindow, IsIconic,
    IsWindowVisible, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
};
use windows_sys::core::BOOL;

use crate::content::{Shot, ShotDone, ShotRequest};

/// Draw the window's real content, including what the graphics card composes (browsers, Electron apps).
const PW_RENDERFULLCONTENT: u32 = 2;
/// Bigger than any real window; a guard against a nonsense rectangle.
const MAX_SIDE: i32 = 16_384;
const MIN_SIDE: i32 = 50;
/// Smaller than this, a window on top of a monitor is a pop-up, not what the monitor is showing.
const MIN_WATCHED_WIDTH: i32 = 200;
const MIN_WATCHED_HEIGHT: i32 = 150;

/// On screen as far as the window manager knows: not minimised, hidden, or cloaked (another virtual desktop, a
/// suspended store app).
fn showing(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    unsafe {
        if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
            return false;
        }
        let size = std::mem::size_of::<u32>() as u32;
        DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED as u32, (&raw mut cloaked).cast(), size) != 0 || cloaked == 0
    }
}

/// Every monitor, left to right and then top to bottom.
fn monitors() -> Vec<HMONITOR> {
    unsafe extern "system" fn each(monitor: HMONITOR, _: HDC, rect: *mut RECT, list: LPARAM) -> BOOL {
        let (list, rect) = unsafe { (&mut *(list as *mut Vec<(i32, i32, HMONITOR)>), &*rect) };
        list.push((rect.left, rect.top, monitor));
        1
    }
    let mut list: Vec<(i32, i32, HMONITOR)> = Vec::new();
    unsafe { EnumDisplayMonitors(null_mut(), std::ptr::null(), Some(each), (&raw mut list) as LPARAM) };
    list.sort_by_key(|m| (m.0, m.1));
    list.into_iter().map(|m| m.2).collect()
}

/// The monitor a window is on, as `monitor 1 (DISPLAY2)`: its place counted from the left, and the name Windows
/// gives it, which stays put when monitors are rearranged. Empty for a window on no monitor.
pub fn monitor_of(window: usize) -> String {
    let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    let monitor = unsafe { MonitorFromWindow(window as HWND, MONITOR_DEFAULTTONULL) };
    if monitor.is_null() || unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast()) } == 0 {
        return String::new();
    }
    let len = info.szDevice.iter().position(|&c| c == 0).unwrap_or(info.szDevice.len());
    let device = String::from_utf16_lossy(&info.szDevice[..len]);
    let place = monitors().iter().position(|&m| m == monitor).map_or(0, |i| i + 1);
    format!("monitor {place} ({})", device.trim_start_matches(['\\', '.']))
}

/// Windows that could be the one on top of a monitor, front to back, with the monitor's name. Tool windows,
/// click-through and never-activated overlays and small pop-ups are left out. Only the window manager is asked:
/// no window is sent anything.
pub fn candidates() -> Vec<(String, usize)> {
    unsafe extern "system" fn each(hwnd: HWND, list: LPARAM) -> BOOL {
        let list = unsafe { &mut *(list as *mut Vec<(String, usize)>) };
        let style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        if !showing(hwnd) || style & (WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE) != 0 {
            return 1;
        }
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if unsafe { GetWindowRect(hwnd, &mut rect) } == 0
            || rect.right - rect.left < MIN_WATCHED_WIDTH
            || rect.bottom - rect.top < MIN_WATCHED_HEIGHT
        {
            return 1;
        }
        let monitor = monitor_of(hwnd as usize);
        if !monitor.is_empty() {
            list.push((monitor, hwnd as usize));
        }
        1
    }
    let mut list: Vec<(String, usize)> = Vec::new();
    unsafe { EnumWindows(Some(each), (&raw mut list) as LPARAM) };
    list
}

pub fn in_front(window: usize) -> bool {
    window != 0 && unsafe { GetForegroundWindow() } == window as HWND
}

/// The window's caption, from Windows' own copy: no message is sent to the program.
pub fn title(window: usize) -> Option<String> {
    let mut buf = [0u16; 1024];
    let n = unsafe { GetWindowTextW(window as HWND, buf.as_mut_ptr(), buf.len() as i32) };
    (n > 0).then(|| String::from_utf16_lossy(&buf[..n as usize]))
}

struct Worker {
    requests: SyncSender<ShotRequest>,
    done: Mutex<Receiver<ShotDone>>,
}

/// One thread, one request at a time: a program that hangs while drawing holds up only this thread.
fn worker() -> Option<&'static Worker> {
    static WORKER: OnceLock<Option<Worker>> = OnceLock::new();
    WORKER
        .get_or_init(|| {
            let (requests, rx) = sync_channel::<ShotRequest>(1);
            let (tx, done) = sync_channel::<ShotDone>(4);
            let spawned = std::thread::Builder::new().name("rhen-watch-screen".into()).spawn(move || {
                // Already initialised is fine; a real failure shows up as the recogniser failing.
                let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
                let mut engine: Option<OcrEngine> = None;
                while let Ok(req) = rx.recv() {
                    let started = Instant::now();
                    let shot = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| shoot(&req, &mut engine))).unwrap_or_else(|_| {
                        Shot::Unreadable {
                            reason: "the reader failed".into(),
                        }
                    });
                    let took_ms = started.elapsed().as_millis() as i64;
                    if tx
                        .send(ShotDone {
                            seq: req.seq,
                            shot,
                            took_ms,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            });
            spawned.ok().map(|_| Worker {
                requests,
                done: Mutex::new(done),
            })
        })
        .as_ref()
}

pub fn start(req: ShotRequest) -> bool {
    worker().is_some_and(|w| w.requests.try_send(req).is_ok())
}

pub fn take() -> Option<ShotDone> {
    worker()?.done.lock().ok()?.try_recv().ok()
}

/// A window drawn into memory Windows lent us; given back when dropped.
struct Picture {
    width: i32,
    height: i32,
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *const u8,
}

impl Picture {
    /// Blue, green, red, alpha, top row first.
    fn bgra(&self) -> &[u8] {
        // The bitmap holds exactly this many bytes and lives as long as `self`.
        unsafe { std::slice::from_raw_parts(self.bits, self.width as usize * self.height as usize * 4) }
    }
}

impl Drop for Picture {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.previous);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

fn unreadable(reason: impl Into<String>) -> Shot {
    Shot::Unreadable { reason: reason.into() }
}

fn shoot(req: &ShotRequest, engine: &mut Option<OcrEngine>) -> Shot {
    let hwnd = req.window as HWND;
    let there = || showing(hwnd) && (!req.front || in_front(req.window));
    if !there() {
        return Shot::Gone;
    }
    if unsafe { IsHungAppWindow(hwnd) } != 0 {
        return unreadable("the window is not responding");
    }
    // A game that has taken over the screen is left alone, whether or not it is on the denylist.
    let mut state = 0;
    if unsafe { SHQueryUserNotificationState(&mut state) } >= 0 && state == QUNS_RUNNING_D3D_FULL_SCREEN {
        return unreadable("a full screen game or video");
    }
    let picture = match capture(hwnd) {
        Ok(Some(p)) => p,
        Ok(None) => return Shot::Gone,
        Err(e) => return unreadable(e),
    };
    if !there() {
        return Shot::Gone;
    }
    // One colour all over: protected video, or a window that did not draw.
    let pixels = picture.bgra();
    if pixels.as_chunks::<4>().0.iter().all(|p| p[..3] == pixels[..3]) {
        return unreadable("blank picture (protected, or not drawn)");
    }
    let hash = fingerprint(pixels);
    if req.last_hash == Some(hash) {
        return Shot::Unchanged;
    }
    match recognise(picture, engine) {
        Ok(text) => Shot::Text { text, hash },
        Err(e) => unreadable(format!("text recognition failed: {e}")),
    }
}

/// Tells one picture from the next. A 4K window is 33 MB and is compared at every look, so this takes it eight
/// bytes at a time; nothing rests on it being hard to forge.
fn fingerprint(pixels: &[u8]) -> u64 {
    pixels.as_chunks::<8>().0.iter().fold(pixels.len() as u64, |h, chunk| {
        (h.rotate_left(5) ^ u64::from_le_bytes(*chunk)).wrapping_mul(0x517c_c1b7_2722_0a95)
    })
}

/// `Ok(None)`: the window has no useful size.
fn capture(hwnd: HWND) -> Result<Option<Picture>, String> {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
        return Ok(None);
    }
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    if !(MIN_SIDE..=MAX_SIDE).contains(&width) || !(MIN_SIDE..=MAX_SIDE).contains(&height) {
        return Ok(None);
    }
    let mut info: BITMAPINFO = unsafe { std::mem::zeroed() };
    info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    info.bmiHeader.biWidth = width;
    // Negative: the top row comes first.
    info.bmiHeader.biHeight = -height;
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 32;
    info.bmiHeader.biCompression = BI_RGB;
    unsafe {
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return Err("no memory to draw into".into());
        }
        let mut bits: *mut core::ffi::c_void = null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bitmap.is_null() || bits.is_null() {
            DeleteDC(dc);
            return Err("no memory to draw into".into());
        }
        let previous = SelectObject(dc, bitmap);
        let picture = Picture {
            width,
            height,
            dc,
            bitmap,
            previous,
            bits: bits as *const u8,
        };
        if PrintWindow(hwnd, dc, PW_RENDERFULLCONTENT) == 0 {
            return Err("the window refused to draw".into());
        }
        GdiFlush();
        Ok(Some(picture))
    }
}

/// A recogniser handed a whole 4K picture can return nothing at all, though it reads the same text from half of
/// it. So a tall picture is read in bands no higher than this.
const BAND_ROWS: usize = 1080;
/// How far each band reaches into its neighbours, so a line on the boundary is whole in one of them.
const BAND_OVERLAP: usize = 64;

/// For each band of a picture `height` rows high: the rows to read, and the rows whose lines it keeps.
fn bands(height: usize) -> Vec<(Range<usize>, Range<usize>)> {
    let count = height.div_ceil(BAND_ROWS);
    (0..count)
        .map(|i| {
            let own = i * height / count..(i + 1) * height / count;
            (own.start.saturating_sub(BAND_OVERLAP)..(own.end + BAND_OVERLAP).min(height), own)
        })
        .collect()
}

/// Copy `rows` of the picture into a bitmap the recogniser takes, keeping every `step`th pixel.
fn bitmap_of(picture: &Picture, rows: &Range<usize>, step: usize) -> windows::core::Result<SoftwareBitmap> {
    let (width, height) = (picture.width as usize / step, rows.len() / step);
    let bitmap = SoftwareBitmap::Create(BitmapPixelFormat::Bgra8, width as i32, height as i32)?;
    {
        let locked = bitmap.LockBuffer(BitmapBufferAccessMode::Write)?;
        let plane = locked.GetPlaneDescription(0)?;
        let reference = locked.CreateReference()?;
        let (mut data, mut size) = (null_mut::<u8>(), 0u32);
        unsafe { reference.cast::<IMemoryBufferByteAccess>()?.GetBuffer(&mut data, &mut size)? };
        // The pointer is good until the reference and the lock are closed at the end of this block.
        let target = unsafe { std::slice::from_raw_parts_mut(data, size as usize) };
        let source = picture.bgra();
        for y in 0..height {
            let from = (rows.start + y * step) * picture.width as usize * 4;
            let to = plane.StartIndex as usize + y * plane.Stride as usize;
            let row = &mut target[to..to + width * 4];
            for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let at = from + x * step * 4;
                // PrintWindow leaves the alpha byte at zero, which reads as fully transparent.
                *pixel = [source[at], source[at + 1], source[at + 2], 255];
            }
        }
        reference.Close()?;
        locked.Close()?;
    }
    Ok(bitmap)
}

fn recognise(picture: Picture, engine: &mut Option<OcrEngine>) -> Result<String, String> {
    let say = |e: windows::core::Error| e.message().to_string();
    if engine.is_none() {
        *engine = Some(
            OcrEngine::TryCreateFromUserProfileLanguages()
                .map_err(|e| format!("no text recognition for your Windows languages ({})", e.message()))?,
        );
    }
    let Some(engine) = engine.as_ref() else {
        return Err("no text recognition".into());
    };
    let max = (OcrEngine::MaxImageDimension().map_err(say)? as usize).max(BAND_ROWS + 2 * BAND_OVERLAP);
    // A picture wider than the recogniser takes is shrunk by keeping every nth pixel.
    let step = (picture.width as usize).div_ceil(max).max(1);
    let bands = bands(picture.height as usize);
    let mut picture = Some(picture);
    let mut text = String::new();
    for (i, (rows, own)) in bands.iter().enumerate() {
        let Some(source) = picture.as_ref() else { break };
        let bitmap = bitmap_of(source, rows, step).map_err(say)?;
        // The drawing is large: give it back as soon as the last band is copied.
        if i + 1 == bands.len() {
            picture = None;
        }
        let result = engine.RecognizeAsync(&bitmap).map_err(say)?.join().map_err(say)?;
        for line in result.Lines().map_err(say)? {
            let first = line.Words().map_err(say)?.GetAt(0).map_err(say)?.BoundingRect().map_err(say)?;
            let middle = rows.start + (first.Y + first.Height / 2.0).max(0.0) as usize * step;
            // A line in the overlap belongs to the band its middle is in.
            if own.contains(&middle) {
                text.push_str(&line.Text().map_err(say)?.to_string());
                text.push('\n');
            }
        }
        // Free the pixels now rather than when the object is collected.
        bitmap.Close().map_err(say)?;
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use windows_sys::Win32::Graphics::Gdi::{CreateFontW, DeleteObject, UpdateWindow};
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, SW_SHOWNOACTIVATE, SendMessageW, ShowWindow,
        WM_SETFONT, WS_POPUP,
    };

    /// (processor milliseconds, working set bytes, peak working set bytes) of this process.
    fn cost() -> (u64, usize, usize) {
        unsafe {
            let mut times = [std::mem::zeroed::<windows_sys::Win32::Foundation::FILETIME>(); 4];
            let [c, e, k, u] = &mut times;
            GetProcessTimes(GetCurrentProcess(), c, e, k, u);
            let ticks = |f: &windows_sys::Win32::Foundation::FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
            let mut memory: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
            memory.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            K32GetProcessMemoryInfo(GetCurrentProcess(), &mut memory, memory.cb);
            ((ticks(k) + ticks(u)) / 10_000, memory.WorkingSetSize, memory.PeakWorkingSetSize)
        }
    }

    /// A window holding `body`, off every screen and never activated, until told to stop.
    fn own_window(body: &str, (width, height): (i32, i32), font_px: i32, made: &SyncSender<usize>, stop: &AtomicBool) {
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                wide("STATIC").as_ptr(),
                wide(body).as_ptr(),
                WS_POPUP,
                -20_000,
                0,
                width,
                height,
                null_mut(),
                null_mut(),
                null_mut(),
                std::ptr::null(),
            );
            assert!(!hwnd.is_null());
            let font = CreateFontW(-font_px, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide("Segoe UI").as_ptr());
            SendMessageW(hwnd, WM_SETFONT, font as usize, 1);
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            UpdateWindow(hwnd);
            made.send(hwnd as usize).expect("the test is waiting");
            while !stop.load(Ordering::Relaxed) {
                let mut message: MSG = std::mem::zeroed();
                while PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&message);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            DestroyWindow(hwnd);
            DeleteObject(font);
        }
    }

    /// The real picture and text recognition, on a window made here: off every screen, never activated, holding
    /// made-up text. Needs a Windows with a text recognition language, so it runs by hand:
    /// `cargo test --release reads_its_own_window -- --ignored --nocapture`
    #[test]
    fn bands_cover_a_picture_once_and_overlap() {
        for height in [50, 1080, 1081, 2160, 2184, 16_384] {
            let all = bands(height);
            assert_eq!((all[0].1.start, all[all.len() - 1].1.end), (0, height));
            assert!(all.windows(2).all(|p| p[0].1.end == p[1].1.start), "{height}");
            for (rows, own) in &all {
                assert!(own.len() <= BAND_ROWS && rows.start <= own.start && rows.end >= own.end && rows.end <= height);
            }
        }
        assert_eq!(bands(2160), [(0..1144, 0..1080), (1016..2160, 1080..2160)]);
    }

    #[test]
    #[ignore = "needs Windows text recognition; run by hand"]
    fn reads_its_own_window() {
        const WORDS: [&str; 8] = [
            "orchard", "lantern", "bicycle", "harbour", "pancake", "umbrella", "mountain", "teaspoon",
        ];
        const READS: u32 = 20;
        let body = |lines: usize| -> String {
            (0..lines)
                .map(|i| {
                    format!(
                        "Line {i}: the {} sits beside the {} near the {}.\n",
                        WORDS[i % 8],
                        WORDS[(i + 3) % 8],
                        WORDS[(i + 5) % 8]
                    )
                })
                .collect()
        };
        let mut results = Vec::new();
        // A modest window, then one covering a 4K screen with large and with small text. The text of the larger
        // ones runs across a boundary between two bands.
        for (width, height, font_px, lines) in [(1600, 1200, 28, 30), (3840, 2160, 28, 50), (3840, 2160, 16, 70)] {
            let (body, expected) = (body(lines), lines * 3);
            // The window lives on its own thread with its own message loop, as another program's would.
            let stop = Arc::new(AtomicBool::new(false));
            let (made, window) = sync_channel(1);
            let owner = {
                let (stop, body) = (stop.clone(), body.clone());
                std::thread::spawn(move || own_window(&body, (width, height), font_px, &made, &stop))
            };
            let hwnd = window.recv().expect("a window") as HWND;
            // Let the window finish painting before the first picture of it.
            std::thread::sleep(Duration::from_millis(500));
            assert!(title(hwnd as usize).is_some_and(|t| t.starts_with("Line 0:")));
            let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
            let (_, before, _) = cost();
            let mut engine = None;
            // A plain window can be pictured while it is still drawing, so one read may be partial.
            let (mut text, mut found, mut whole) = (String::new(), 0, 0);
            let (mut capture_ms, mut read_ms) = (0, 0);
            let (cpu_start, _, _) = cost();
            for _ in 0..READS {
                let started = Instant::now();
                let picture = capture(hwnd).expect("a picture").expect("a size");
                capture_ms += started.elapsed().as_millis();
                let started = Instant::now();
                let read = recognise(picture, &mut engine).expect("text");
                read_ms += started.elapsed().as_millis();
                let lower = read.to_lowercase();
                let words: usize = WORDS.iter().map(|w| lower.matches(w).count()).sum();
                whole += u32::from(words * 10 >= expected * 9);
                if words >= found {
                    (text, found) = (read, words);
                }
            }
            let (cpu_end, after, peak) = cost();
            stop.store(true, Ordering::Relaxed);
            owner.join().expect("the window thread");
            let cpu = (cpu_end - cpu_start) / u64::from(READS);
            println!(
                "best read found {found} of {expected} made-up words; {whole} of {READS} reads were whole ({} characters)",
                text.len()
            );
            println!(
                "per look: picture {} ms, reading {} ms, processor {cpu} ms",
                capture_ms / u128::from(READS),
                read_ms / u128::from(READS)
            );
            println!(
                "{width}x{height} working set: {} MB before, {} MB after, {} MB peak so far",
                before / 1_048_576,
                after / 1_048_576,
                peak / 1_048_576
            );
            println!("one look every 30 s costs {:.3} % of one core", cpu as f64 / 300.0);
            results.push((width, font_px, found, expected, text));
        }
        for (width, font_px, found, expected, text) in results {
            // Nearly every word, and none twice over.
            assert!(
                found * 10 >= expected * 9 && found <= expected,
                "{width} wide at {font_px} px, {found} of {expected}: {text}"
            );
        }
    }
}
