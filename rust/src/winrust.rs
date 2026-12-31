//! Placing the strip on WinRust's bar (https://github.com/HuhDept/WinRust), which replaces the
//! Windows taskbar.
//!
//! WinRust keeps a `Shell_TrayWnd` of its own so programs can register tray icons, but that window is
//! always hidden; the bars on screen have the classes `topbar` and `topbar_second`. They differ from
//! Explorer's taskbar in two ways that matter here:
//! - they belong to an elevated process, so Windows refuses our strip as a child window. The strip is
//!   a window of its own, kept just above the bar;
//! - they expose no items to UI Automation. What is on a bar is read from the bar's own picture,
//!   which holds neither our strip nor other windows covering the bar.
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent, WINEVENTPROC};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::strip::scaled;
use wireless_battery::tray_probe::has_room;

/// How long a look at a bar counts.
const REFRESH: Duration = Duration::from_millis(900);
/// Rows whose brightness must stand out before a column counts as used, as a divisor of the bar's
/// height: thin glyphs first, then coarser for bars that let the wallpaper through.
const DETAIL: [usize; 3] = [24, 12, 6];
const CONTRAST: i32 = 30;
/// Raises allowed in one second, should another program insist on its own order. The strip then waits
/// for the next regular placement.
const MOST_RAISES: u32 = 30;

struct Look {
    bar: RECT,
    at: Instant,
    /// What `drawn` tells, on the screen.
    drawn: Option<(Vec<(i32, i32)>, i32)>,
}

thread_local! {
    static LOOKS: RefCell<HashMap<isize, Look>> = RefCell::new(HashMap::new());
    static HOMES: RefCell<HashMap<isize, Home>> = RefCell::new(HashMap::new());
    static WATCH: RefCell<Watch> = const { RefCell::new(Watch {
        hooks: Vec::new(), owner: 0, strips: Vec::new(), notify: None, since: None, raises: 0,
    }) };
}

struct Watch {
    hooks: Vec<HWINEVENTHOOK>,
    /// WinRust's process, 0 while the hooks are not in place.
    owner: u32,
    /// (strip, bar)
    strips: Vec<(HWND, HWND)>,
    /// The window to tell that a bar moved, and the message; None while one is on its way.
    notify: Option<(HWND, u32)>,
    since: Option<Instant>,
    raises: u32,
}

/// Keeps these strips above their bars from now on. WinRust puts its bars back on top now and then
/// (over a game about once a second), which would cover a strip until the next placement and make it
/// flash. When a bar appears, leaves or moves (auto-hide, a full screen window), `notify` gets `msg`,
/// so the strip goes along at once. That is told once per call, so call it on every placement. Needs
/// the calling thread's message loop. An empty list ends it.
pub fn watch(strips: Vec<(HWND, HWND)>, notify: HWND, msg: u32) {
    WATCH.with(|watch| {
        let mut watch = watch.borrow_mut();
        let owner = strips.first().map_or(0, |&(_, bar)| process(bar));
        if owner != watch.owner {
            for hook in watch.hooks.drain(..) { let _ = unsafe { UnhookWinEvent(hook) }; }
            if owner != 0 {
                let hook = |first, last, process, callback: WINEVENTPROC| unsafe {
                    SetWinEventHook(first, last, None, callback, process, 0, WINEVENT_OUTOFCONTEXT)
                };
                watch.hooks = vec![
                    hook(EVENT_OBJECT_REORDER, EVENT_OBJECT_REORDER, 0, Some(reordered)),
                    // Only WinRust's own windows: the whole system reports every caret and pointer move.
                    hook(EVENT_OBJECT_SHOW, EVENT_OBJECT_LOCATIONCHANGE, owner, Some(moved)),
                ];
            }
            watch.owner = if watch.hooks.iter().any(|hook| hook.is_invalid()) { 0 } else { owner };
        }
        watch.strips = strips;
        watch.notify = Some((notify, msg));
    });
}

unsafe extern "system" fn moved(_: HWINEVENTHOOK, _: u32, window: HWND, object: i32, _: i32, _: u32, _: u32) {
    if object != OBJID_WINDOW.0 { return }
    WATCH.with(|watch| {
        let Ok(mut watch) = watch.try_borrow_mut() else { return };
        if !watch.strips.iter().any(|&(_, bar)| bar == window) { return }
        // A bar slides in many small steps: one message until the placement it asks for.
        if let Some((notify, msg)) = watch.notify.take() {
            let _ = unsafe { PostMessageW(Some(notify), msg, WPARAM(0), LPARAM(0)) };
        }
    });
}

unsafe extern "system" fn reordered(_: HWINEVENTHOOK, _: u32, parent: HWND, _: i32, _: i32, _: u32, _: u32) {
    // Top-level windows are the desktop's children; other windows report their own children.
    if parent != unsafe { GetDesktopWindow() } { return }
    let strips = WATCH.with(|watch| watch.try_borrow().map(|watch| watch.strips.clone()).unwrap_or_default());
    for (strip, bar) in strips {
        if !unsafe { IsWindowVisible(strip) }.as_bool() || above(bar).any(|window| window == strip) { continue }
        let allowed = WATCH.with(|watch| {
            let Ok(mut watch) = watch.try_borrow_mut() else { return false };
            if watch.since.is_none_or(|since| since.elapsed() >= Duration::from_secs(1)) {
                watch.since = Some(Instant::now());
                watch.raises = 0;
            }
            watch.raises += 1;
            watch.raises <= MOST_RAISES
        });
        if allowed { raise(strip, bar); }
    }
}

/// The top-level windows of this class.
pub fn top_level(class: PCWSTR) -> impl Iterator<Item = HWND> {
    let mut last = None;
    std::iter::from_fn(move || {
        last = Some(unsafe { FindWindowExW(None, last, class, None) }.ok()?);
        last
    })
}

fn bounds(window: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(window, &mut rect) }.ok()?;
    Some(rect)
}

fn process(window: HWND) -> u32 {
    let mut id = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut id)) };
    id
}

/// WinRust's bars (window, main bar), or None while the Windows taskbar is the one in use.
pub fn bars() -> Option<Vec<(HWND, bool)>> {
    if let Some(main) = top_level(w!("topbar")).next()
        && !top_level(w!("Shell_TrayWnd")).any(|bar| unsafe { IsWindowVisible(bar) }.as_bool())
    {
        let bars: Vec<_> = std::iter::once((main, true))
            .chain(top_level(w!("topbar_second")).map(|bar| (bar, false))).collect();
        track_monitors(&bars);
        Some(bars)
    } else {
        HOMES.with_borrow_mut(HashMap::clear);
        None
    }
}

/// Track even bars with the strip turned off. Settings needs their display IDs too.
fn track_monitors(bars: &[(HWND, bool)]) {
    HOMES.with_borrow_mut(|homes| {
        homes.retain(|&id, _| bars.iter().any(|&(bar, _)| bar.0 as isize == id));
        for &(bar, main) in bars {
            let Some(rect) = bounds(bar) else { continue };
            let nearest = unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST) };
            let visible = unsafe { IsWindowVisible(bar) }.as_bool();
            let id = bar.0 as isize;
            if let Some(home) = homes.get_mut(&id) {
                home.update(rect, visible, nearest, monitor_rect);
                continue;
            }
            let monitor = if main && (!visible || !monitor_rect(nearest).is_some_and(|r| contains(r, rect, 0))) {
                // We may have started mid-slide. Don't remember an ambiguous position.
                let Some(origin) = edge_monitor(rect, bars) else { continue };
                origin
            } else { nearest };
            homes.insert(id, Home::new(monitor));
        }
    });
}

/// Explorer bars stay on their monitor. WinRust can slide a bar onto the next one.
pub fn monitor_for(bar: HWND) -> HMONITOR {
    HOMES.with_borrow(|homes| homes.get(&(bar.0 as isize)).map(|home| home.monitor))
        .unwrap_or_else(|| unsafe { MonitorFromWindow(bar, MONITOR_DEFAULTTONEAREST) })
}

fn monitor_rect(monitor: HMONITOR) -> Option<RECT> {
    let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool().then_some(info.rcMonitor)
}

/// A sliding bar straddles the edge and finally stops just outside it.
fn across_edge(bar: RECT, screen: RECT) -> bool {
    let crosses = |a, b, low, high| a < low && b >= low || a <= high && b > high;
    if vertical(bar) {
        bar.top == screen.top && bar.bottom == screen.bottom && crosses(bar.left, bar.right, screen.left, screen.right)
    } else {
        bar.left >= screen.left && bar.right <= screen.right && crosses(bar.top, bar.bottom, screen.top, screen.bottom)
    }
}

/// On startup, look on either side of the main bar. A neighbouring display with its
/// own secondary bar cannot also be the home of the main one.
fn edge_monitor(rect: RECT, bars: &[(HWND, bool)]) -> Option<HMONITOR> {
    let points = if vertical(rect) {
        let y = (rect.top + rect.bottom) / 2;
        [POINT { x: rect.left - 1, y }, POINT { x: rect.right, y }]
    } else {
        let x = (rect.left + rect.right) / 2;
        [POINT { x, y: rect.top - 1 }, POINT { x, y: rect.bottom }]
    };
    let occupied = |m| bars.iter().any(|&(bar, main)| {
        !main && unsafe { MonitorFromWindow(bar, MONITOR_DEFAULTTONEAREST) } == m
    });
    let mut candidates = points.into_iter().map(|p| unsafe { MonitorFromPoint(p, MONITOR_DEFAULTTONULL) })
        .filter(|&m| monitor_rect(m).is_some_and(|screen| across_edge(rect, screen)))
        .filter(|&m| !occupied(m));
    let first = candidates.next()?;
    candidates.next().is_none().then_some(first)
}

struct Home {
    monitor: HMONITOR,
    pending: Option<HMONITOR>,
}

impl Home {
    fn new(monitor: HMONITOR) -> Self { Self { monitor, pending: None } }

    fn update(&mut self, rect: RECT, visible: bool, nearest: HMONITOR, area: impl Fn(HMONITOR) -> Option<RECT>) {
        let pending = self.pending.take();
        if self.monitor == nearest { return }
        if let Some(screen) = area(self.monitor) {
            if !visible || !area(nearest).is_some_and(|r| contains(r, rect, 0)) { return }
            // A move to the opposite side of a shared edge looks just like the final frame
            // before SW_HIDE. Only accept it if the bar stays visible there.
            if across_edge(rect, screen) && pending != Some(nearest) {
                self.pending = Some(nearest);
                return;
            }
        }
        self.monitor = nearest;
    }
}

fn vertical(rect: RECT) -> bool { rect.bottom - rect.top > rect.right - rect.left }

/// A bar that merely floats takes three fifths of its monitor, however few buttons it has.
fn ends_with_its_buttons(bar: RECT, monitor: RECT) -> bool {
    let along = |rect: RECT| if vertical(bar) { rect.bottom - rect.top } else { rect.right - rect.left };
    along(bar) < along(monitor) && along(bar) != along(monitor) * 3 / 5
}

/// The bar is on the screen: not slid out by auto-hide, and no full screen window over it.
fn on_screen(bar: HWND, rect: RECT, monitor: RECT) -> bool {
    unsafe {
        if !contains(monitor, rect, 2) { return false }
        let owner = process(bar);
        !above(bar).any(|window| {
            IsWindowVisible(window).as_bool()
                && GetWindowLongW(window, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT.0 == 0
                && bounds(window).is_some_and(|over| contains(over, rect, 0))
                && ![owner, std::process::id()].contains(&process(window))
                && !cloaked(window)
        })
    }
}

fn contains(outer: RECT, inner: RECT, slack: i32) -> bool {
    outer.left <= inner.left + slack && outer.top <= inner.top + slack
        && outer.right >= inner.right - slack && outer.bottom >= inner.bottom - slack
}

fn cloaked(window: HWND) -> bool {
    let mut value = 0u32;
    unsafe { DwmGetWindowAttribute(window, DWMWA_CLOAKED, (&mut value as *mut u32).cast(), 4) }.is_ok() && value != 0
}

/// The windows above `window`, nearest first. Bounded: the order can change while walking it.
fn above(window: HWND) -> impl Iterator<Item = HWND> {
    std::iter::successors(Some(window), |&window| unsafe { GetWindow(window, GW_HWNDPREV) }.ok().filter(|next| !next.is_invalid()))
        .skip(1)
        .take(512)
}

/// Keeps `strip` above `bar`, but as low as Windows allows, so menus and full screen windows still
/// cover it. A place right under a window of an elevated program is refused: try the next one up.
pub fn raise(strip: HWND, bar: HWND) {
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    unsafe {
        for window in above(bar).collect::<Vec<_>>() {
            // Reaching the strip itself: it is as low as it can be already.
            if window == strip || SetWindowPos(strip, Some(window), 0, 0, 0, 0, flags).is_ok() { return }
        }
        let _ = SetWindowPos(strip, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
    }
}

/// What is drawn on a bar, as (left, right) in screen x from left to right, or (top, bottom) in screen
/// y on a side bar. None when the picture tells nothing, as with a see-through bar. Looked at again
/// about once a second.
fn items(bar: HWND, rect: RECT) -> Option<Vec<(i32, i32)>> {
    look(bar, rect, |(items, _)| items.clone())
}

/// Whether a bar is light, so the strip needs dark glyphs. Not read from the screen beside
/// the strip: a widget may stand there. None when the picture does not tell.
pub fn light(bar: HWND) -> Option<bool> {
    look(bar, bounds(bar)?, |&(_, background)| background >= 128)
}

fn look<T>(bar: HWND, rect: RECT, answer: impl FnOnce(&(Vec<(i32, i32)>, i32)) -> T) -> Option<T> {
    LOOKS.with(|looks| {
        let mut looks = looks.borrow_mut();
        looks.retain(|_, look| look.at.elapsed() < Duration::from_secs(60));
        let key = bar.0 as isize;
        if let Some(look) = looks.get(&key) && look.bar == rect && look.at.elapsed() < REFRESH {
            return look.drawn.as_ref().map(answer);
        }
        let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
        let mut pixels = picture(bar, width, height);
        let (start, length) = if vertical(rect) { (rect.top, height as usize) } else { (rect.left, width as usize) };
        if vertical(rect) { pixels = pixels.map(|pixels| turned(&pixels, width as usize)); }
        let mut drawn = pixels.and_then(|pixels| drawn(&pixels, length));
        if let Some((items, _)) = &mut drawn {
            for item in items { *item = (start + item.0, start + item.1); }
        }
        let answer = drawn.as_ref().map(answer);
        looks.insert(key, Look { bar: rect, at: Instant::now(), drawn });
        answer
    })
}

/// The bar's own pixels (0x00RRGGBB).
fn picture(bar: HWND, width: i32, height: i32) -> Option<Vec<u32>> {
    if width <= 0 || height <= 0 { return None }
    unsafe {
        let source = GetWindowDC(Some(bar));
        if source.is_invalid() { return None }
        let memory = CreateCompatibleDC(Some(source));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width, biHeight: -height, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut data: *mut c_void = std::ptr::null_mut();
        let mut pixels = None;
        if let Ok(bitmap) = CreateDIBSection(Some(memory), &info, DIB_RGB_COLORS, &mut data, None, 0) {
            let previous = SelectObject(memory, bitmap.into());
            if BitBlt(memory, 0, 0, width, height, Some(source), 0, 0, SRCCOPY).is_ok() {
                let _ = GdiFlush();
                pixels = Some(std::slice::from_raw_parts(data.cast::<u32>(), (width * height) as usize).to_vec());
            }
            let _ = SelectObject(memory, previous);
            let _ = DeleteObject(bitmap.into());
        }
        let _ = DeleteDC(memory);
        ReleaseDC(Some(bar), source);
        pixels
    }
}

/// The picture with its columns as rows, so a side bar reads like the others.
fn turned(pixels: &[u32], width: usize) -> Vec<u32> {
    (0..width).flat_map(|x| pixels[x..].iter().step_by(width).copied()).collect()
}

fn brightness(pixel: u32) -> i32 {
    ((pixel >> 16 & 255) * 299 + (pixel >> 8 & 255) * 587 + (pixel & 255) * 114) as i32 / 1000
}

/// The columns of a bar's picture that differ from the background, joined into (left, right) runs,
/// with whole buttons where these show a title. The background of a row is the brightness most of it
/// has; that of the middle row, 0 to 255, comes along. None when nothing or nearly everything stands
/// out: a bar always shows something, and is never full from end to end.
fn drawn(pixels: &[u32], width: usize) -> Option<(Vec<(i32, i32)>, i32)> {
    let height = pixels.len() / width;
    // The outer rows hold the bar's border line and the marks under running programs, which can be
    // as wide as the buttons.
    let inset = height * 2 / 9;
    let rows: Vec<(Vec<i32>, i32)> = pixels.chunks_exact(width).skip(inset).take(height - 2 * inset).map(|row| {
        let row: Vec<i32> = row.iter().copied().map(brightness).collect();
        let mut sorted = row.clone();
        let background = *sorted.select_nth_unstable(width / 2).1;
        (row, background)
    }).collect();
    let marks: Vec<usize> = (0..width)
        .map(|x| rows.iter().filter(|(row, background)| (row[x] - background).abs() > CONTRAST).count())
        .collect();
    let strongest = rows.iter().flat_map(|(row, background)| row.iter().map(move |value| (value - background).abs())).max()?;
    let titled = titled(pixels, width, strongest);
    DETAIL.iter().find_map(|detail| {
        let needed = (height / detail).max(1);
        let used = marks.iter().filter(|&&count| count >= needed).count();
        if used == 0 || used * 10 > width * 7 { return None }
        let mut runs: Vec<(i32, i32)> = Vec::new();
        for x in (0..width).filter(|&x| marks[x] >= needed || titled[x]) {
            let x = x as i32;
            match runs.last_mut() {
                Some(run) if x - run.1 <= 3 => run.1 = x + 1,
                _ => runs.push((x, x + 1)),
            }
        }
        Some((runs, rows[rows.len() / 2].1))
    })
}

/// The columns of buttons with a window title. Much of such a button can be empty, and it is only about
/// a twentieth of the way from the bar's colour to the text's (`contrast` apart). But its two edges
/// along the bar are straight and sharp, and longer than those of a button with just an icon. The
/// latter are left out: they show up under the pointer and in use, and would push the strip around.
fn titled(pixels: &[u32], width: usize, contrast: i32) -> Vec<bool> {
    let height = pixels.len() / width;
    let least = (contrast / 50).max(2);
    let mut columns = vec![false; width];
    let row = |y: usize| &pixels[y * width..][..width];
    // The last row of the button at either edge, the next one out and one beyond.
    let edges = (height / 16 + 1..height / 6).filter(|&depth| depth >= 3).map(|depth| [depth, depth - 1, depth - 3])
        .flat_map(|depths| [depths.map(row), depths.map(|depth| row(height - 1 - depth))]);
    for [inside, outside, beyond] in edges {
        for shift in [16, 8, 0] {
            let apart = |a: u32, b: u32| (a >> shift & 255) as i32 - (b >> shift & 255) as i32;
            // (first column, end, columns with the step, its direction)
            let mut runs: Vec<(usize, usize, usize, i32)> = Vec::new();
            for x in 1..width {
                // One colour all along, unlike the lines in some bars' patterns.
                if inside[x] != inside[x - 1] { continue }
                let step = apart(inside[x], outside[x]);
                // The bar's own shading goes on beyond the edge.
                if step.abs() < least + apart(outside[x], beyond[x]).abs() { continue }
                match runs.last_mut() {
                    Some(run) if run.3 == step.signum() && x - run.1 <= height / 16 => { run.1 = x + 1; run.2 += 1; }
                    _ => runs.push((x, x + 1, 1, step.signum())),
                }
            }
            for (left, right, found, _) in runs {
                if right - left > height && found * 8 >= (right - left) * 7 {
                    // The corners are round, so the edge is a little shorter than the button.
                    columns[left.saturating_sub(height / 12)..(right + height / 12).min(width)].fill(true);
                }
            }
        }
    }
    columns
}

/// Where the tray of the main bar begins, along the bar: WinRust gives its hidden `Shell_TrayWnd` a
/// `TrayNotifyWnd` with the tray's place.
fn main_tray(bar: HWND, rect: RECT) -> Option<i32> {
    let owner = process(bar);
    let host = top_level(w!("Shell_TrayWnd")).find(|&host| process(host) == owner)?;
    let tray = bounds(unsafe { FindWindowExW(Some(host), None, w!("TrayNotifyWnd"), None) }.ok()?)?;
    let (edge, low, high) = if vertical(rect) { (tray.top, rect.top, rect.bottom) }
        else { (tray.left, rect.left, rect.right) };
    (edge > low && edge < high).then_some(edge)
}

/// Where the tray begins, with the divider line drawn just before it. A wide button there is not one.
fn tray_with_divider(items: &[(i32, i32)], tray: i32, gap: i32) -> i32 {
    let joined = |&&(left, right): &&(i32, i32)| left < tray && (right > tray || right >= tray - gap / 4 && right - left < gap);
    items.iter().find(joined).map_or(tray, |item| item.0)
}

/// Where the last group before `end` (tray, clock) begins: all that has no gap wider than `gap` between
/// it and `end`.
fn last_group(items: &[(i32, i32)], end: i32, gap: i32) -> Option<i32> {
    let mut start = end;
    for &(left, right) in items.iter().rev().filter(|item| item.0 < end) {
        if start - right > gap { break }
        start = left;
    }
    (start < end).then_some(start)
}

/// Where the group at the bar's left end stops; the bar's left end when nothing is there. Small icons
/// leave nearly a whole bar height between them.
fn left_group(items: &[(i32, i32)], bar_left: i32, bar_height: i32) -> i32 {
    let mut end = bar_left;
    for &(left, right) in items {
        if left - end > bar_height { break }
        end = right;
    }
    end
}

/// Widgets above a horizontal bar can be beside the tray or at the left end (Rusty Lyrics).
fn widgets(rect: RECT) -> Vec<RECT> {
    if vertical(rect) { return Vec::new() }
    [w!("ViewBarSpotify"), w!("rusty-lyrics")].into_iter().flat_map(top_level)
        .filter(|&window| unsafe { IsWindowVisible(window) }.as_bool())
        .filter_map(bounds)
        .filter(|widget| widget.top < rect.bottom && widget.bottom > rect.top && widget.bottom - widget.top <= (rect.bottom - rect.top) * 3 / 2)
        .collect()
}

/// What stands on a bar, as far as it can be told.
struct Seen {
    bar: RECT,
    /// None when the bar's picture tells nothing.
    items: Option<Vec<(i32, i32)>>,
    dock: bool,
    tray: Option<i32>,
    widgets: Vec<RECT>,
}

/// Whether the strip goes on a bar this thick. The Windows taskbar has limits of its own, in `taskbar.rs`.
// shortcut: not on a side bar with window titles (172 px or more at 100 %, the other bars have 68 at
// most), until `drawn` sees the app icons along its edge.
fn fits(bar: RECT, scale: i32) -> bool {
    (24..scaled(110, scale)).contains(&(bar.right - bar.left).min(bar.bottom - bar.top))
}

/// Where along its bar a strip of this length goes, on the screen. None when it has no place there.
pub fn place(strip: HWND, bar: HWND, rect: RECT, main: bool, left: bool, length: i32, scale: i32) -> Option<i32> {
    let monitor = monitor_rect(monitor_for(bar))?;
    if !fits(rect, scale) || !on_screen(bar, rect, monitor) { return None }
    let items = items(bar, rect);
    // After the picture, which takes a moment: when a bar moves, WinRust moves its tray window last.
    let tray = main.then(|| main_tray(bar, rect)).flatten();
    let seen = Seen { bar: rect, items, dock: ends_with_its_buttons(rect, monitor), tray, widgets: widgets(rect) };
    spot(&seen, bounds(strip).unwrap_or_default(), left, length, scale)
}

/// `place` in plain numbers; `old` is where the strip is now.
fn spot(seen: &Seen, old: RECT, left: bool, length: i32, scale: i32) -> Option<i32> {
    let (bar, tray, side) = (seen.bar, seen.tray, vertical(seen.bar));
    let height = bar.bottom - bar.top;
    // Without a readable picture nothing tells where the left end is free, and on a dock no place is.
    if seen.items.is_none() && (left && !side || seen.dock) { return None }
    let items = seen.items.as_deref().unwrap_or_default();
    let gap = scaled(40, scale);
    // A secondary bar can have both tray and clock switched off. Only reserve space for
    // unseen controls when the picture itself is unreadable.
    let reserve = |size| if seen.items.is_none() { scaled(size, scale) } else { 0 };
    // Along the bar: the strip's place, and the stretch it has to stay in.
    let (mut at, first, last) = if side {
        // The clock can stand above the tray (Caelestia).
        let edge = last_group(items, tray.unwrap_or(bar.bottom), gap).or(tray)
            .unwrap_or(bar.bottom - reserve(220)) - scaled(4, scale);
        (edge - length, bar.top + height / 3, edge)
    } else if left {
        (left_group(items, bar.left, height) + scaled(8, scale), bar.left, tray.unwrap_or(bar.right))
    } else {
        let edge = match tray {
            Some(tray) => tray_with_divider(items, tray, gap),
            None => last_group(items, bar.right, gap).unwrap_or(bar.right - reserve(330)),
        };
        (edge - length, bar.left, edge)
    };
    // Widgets are separate windows, absent from the bar's picture. Move past each one
    // towards the centre, and check the old position against them too.
    let widget_at = |x| seen.widgets.iter().find(|w| w.left < x + length && w.right > x);
    while let Some(widget) = widget_at(at) {
        at = if left { widget.right + scaled(8, scale) } else { widget.left - length };
    }
    let free = |at: i32| at >= first && at + length <= last && has_room(items, at, at + length) && widget_at(at).is_none();
    // A button looks wider in use or under the pointer. The strip stays rather than follow that.
    let (before, size) = if side { (old.top, old.bottom - old.top) } else { (old.left, old.right - old.left) };
    if size == length && (before - at).abs() <= scaled(12, scale) && free(before) { at = before; }
    free(at).then_some(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDTH: usize = 600;
    const HEIGHT: usize = 48;

    fn bar(marks: &[(usize, usize, usize, usize)]) -> Vec<u32> {
        // Slightly lighter towards the bottom, with a border line at the top.
        let mut pixels: Vec<u32> = (0..WIDTH * HEIGHT)
            .map(|i| if i < WIDTH { 0xFF_FFFF } else { (0x14 + (i / WIDTH / 8) as u32) * 0x01_0101 }).collect();
        for &(left, right, top, bottom) in marks {
            for y in top..bottom { for x in left..right { pixels[y * WIDTH + x] = 0xE0_E0E0; } }
        }
        pixels
    }

    #[test]
    fn finds_what_is_drawn_on_a_bar() {
        let items = drawn(&bar(&[(20, 40, 14, 34), (300, 324, 12, 36), (500, 510, 22, 24), (540, 590, 10, 40)]), WIDTH);
        assert_eq!(items.unwrap().0, [(20, 40), (300, 324), (500, 510), (540, 590)]);
        assert_eq!(drawn(&bar(&[]), WIDTH), None); // an empty or unreadable picture tells nothing
    }

    #[test]
    fn finds_whole_buttons_with_a_title_but_not_lit_icon_buttons() {
        const GLYPH: u32 = 0xE0_E0E0;
        // A button with an icon and a short title, one with an icon under the pointer, the clock.
        let mut pixels = bar(&[(108, 128, 14, 34), (136, 150, 18, 30), (310, 330, 14, 34), (540, 590, 12, 36)]);
        for (left, right) in [(100, 260), (300, 340)] {
            for y in 4..HEIGHT - 4 { for pixel in &mut pixels[y * WIDTH..][left..right] {
                if *pixel != GLYPH { *pixel = 0x23_2323; }
            } }
        }
        let items = drawn(&pixels, WIDTH).unwrap().0;
        assert_eq!(items[1..], [(310, 330), (540, 590)]);
        assert!((92..=104).contains(&items[0].0) && (256..=268).contains(&items[0].1), "{items:?}");
    }

    #[test]
    fn marks_under_running_programs_do_not_count() {
        // A very small bar full of buttons, each with a line as wide as itself, and the clock.
        let mut pixels = vec![0x16_1618; WIDTH * 36];
        for x in (0..480).filter(|x| x % 36 < 32) { for y in 28..31 { pixels[y * WIDTH + x] = 0x8E_8E93; } }
        for x in 540..590 { for y in 10..26 { pixels[y * WIDTH + x] = 0xE0_E0E0; } }
        assert_eq!(drawn(&pixels, WIDTH).unwrap().0, [(540, 590)]);
    }

    #[test]
    fn a_side_bar_reads_from_top_to_bottom() {
        assert_eq!(turned(&[1, 2, 3, 4, 5, 6], 2), [1, 3, 5, 2, 4, 6]);
    }

    #[test]
    fn auto_hide_keeps_the_bar_on_its_own_display() {
        // Two side-by-side screens. Sliding out to the right puts the main bar on the second.
        let (a, b) = (HMONITOR(1 as _), HMONITOR(2 as _));
        let area = |m| match m {
            m if m == a => Some(RECT { left: 0, top: 0, right: 2560, bottom: 1440 }),
            m if m == b => Some(RECT { left: 2560, top: 0, right: 4480, bottom: 1080 }),
            _ => None,
        };
        let bar = |left| RECT { left, top: 0, right: left + 60, bottom: 1440 };
        let mut home = Home::new(a);
        for (x, visible, nearest) in [(2545, true, b), (2560, false, b), (2558, true, b), (2500, true, a)] {
            home.update(bar(x), visible, nearest, area);
            assert_eq!(home.monitor, a);
        }
        // A real move and a disconnected display both invalidate the old assignment.
        let moved = RECT { left: 4420, top: 0, right: 4480, bottom: 1080 };
        home.update(moved, true, b, area);
        assert_eq!(home.monitor, b);
        home.update(bar(2500), false, a, |m| area(m).filter(|_| m != b));
        assert_eq!(home.monitor, a);
    }

    #[test]
    fn hidden_bottom_bar_keeps_its_display_above_the_other_one() {
        let (a, b) = (HMONITOR(1 as _), HMONITOR(2 as _));
        let area = |m| {
            let top = if m == a { -1080 } else { 0 };
            Some(RECT { left: 0, top, right: 1920, bottom: top + 1080 })
        };
        let hidden = RECT { left: 0, top: 0, right: 1920, bottom: 48 };
        let mut home = Home::new(a);
        for visible in [true, false, false, true] {
            home.update(hidden, visible, b, area);
            assert_eq!(home.monitor, a);
        }
        // Moving the bar to the upper edge of the lower display gives the same rectangle.
        home.update(hidden, true, b, area);
        assert_eq!(home.monitor, b);
    }

    #[test]
    fn finds_the_home_display_when_starting_with_a_hidden_main_bar() {
        let primary = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
        let screen = monitor_rect(primary).unwrap();
        let bar = unsafe {
            CreateWindowExW(WS_EX_TOOLWINDOW, w!("STATIC"), None, WS_POPUP, 0, 0, 1, 1, None, None, None, None)
        }.unwrap();
        for rect in [
            RECT { left: screen.right, right: screen.right + 60, ..screen },
            RECT { left: screen.left - 60, right: screen.left, ..screen },
            RECT { top: screen.bottom, bottom: screen.bottom + 48, ..screen },
            RECT { top: screen.top - 48, bottom: screen.top, ..screen },
        ] {
            unsafe {
                SetWindowPos(bar, None, rect.left, rect.top, rect.right - rect.left, rect.bottom - rect.top,
                    SWP_NOACTIVATE | SWP_NOZORDER).unwrap();
            }
            track_monitors(&[(bar, true)]);
            assert_eq!(monitor_for(bar), primary);
            track_monitors(&[]);
            assert!(HOMES.with_borrow(HashMap::is_empty));
        }
        unsafe { let _ = DestroyWindow(bar); }
    }

    #[test]
    fn starting_mid_slide_uses_the_display_the_bar_spans() {
        let home = RECT { left: 0, top: 0, right: 2560, bottom: 1440 };
        let neighbour = RECT { left: 2560, top: 0, right: 4480, bottom: 1080 };
        let sliding = RECT { left: 2545, top: 0, right: 2605, bottom: 1440 };
        assert!(across_edge(sliding, home));
        assert!(!across_edge(sliding, neighbour));
        assert!(!across_edge(RECT { left: 2500, right: 2560, ..sliding }, home));
    }

    #[test]
    fn only_a_dock_ends_with_its_buttons() {
        let monitor = RECT { left: 2560, top: 0, right: 5120, bottom: 1440 };
        let bar = |left, right| RECT { left, top: 1392, right, bottom: 1440 };
        assert!(!ends_with_its_buttons(bar(2560, 5120), monitor));
        assert!(!ends_with_its_buttons(bar(3072, 4608), monitor)); // floating, always as wide
        assert!(ends_with_its_buttons(bar(3600, 4080), monitor));
        assert!(!ends_with_its_buttons(RECT { left: 2560, top: 0, right: 2620, bottom: 1440 }, monitor));
    }

    #[test]
    fn background_is_not_what_stands_on_the_bar() {
        let dark = bar(&[(20, 40, 14, 34), (300, 560, 8, 40)]);
        let light: Vec<u32> = dark.iter().map(|pixel| 0xFF_FFFF - pixel).collect();
        assert!(drawn(&dark, WIDTH).unwrap().1 < 64);
        assert!(drawn(&light, WIDTH).unwrap().1 > 200);
    }

    #[test]
    fn tray_begins_at_its_divider() {
        let items = [(1532, 1556), (2283, 2284), (2297, 2304), (2320, 2345), (2490, 2546)];
        assert_eq!(tray_with_divider(&items, 2288, 40), 2283);
        assert_eq!(tray_with_divider(&items[..1], 2288, 40), 2288);
        // A button with a title that ends just before the tray is not a divider.
        assert_eq!(tray_with_divider(&[(2120, 2284), (2297, 2304)], 2288, 40), 2288);
    }

    #[test]
    fn clock_above_the_tray_of_a_side_bar_belongs_to_it() {
        // Buttons, the clock's three lines, the tray in its frame, the power button further on.
        let items = [(60, 196), (846, 862), (869, 880), (885, 896), (918, 1003), (1060, 1076)];
        assert_eq!(last_group(&items, 924, 40), Some(846));
        assert_eq!(last_group(&items[..5], 1030, 40), Some(846)); // its place not known
    }

    #[test]
    fn tray_of_a_second_bar_is_what_stands_together_at_the_right_end() {
        let items = [(3320, 3344), (3698, 3722), (4384, 4392), (4410, 4466)];
        assert_eq!(last_group(&items, 4480, 40), Some(4384));
        assert_eq!(last_group(&items[..2], 4480, 40), None); // nothing at the right end
        assert_eq!(last_group(&[], 4480, 40), None);
    }

    #[test]
    fn left_group_ends_before_the_first_wide_gap() {
        assert_eq!(left_group(&[(18, 30), (1010, 1022)], 0, 48), 30);
        assert_eq!(left_group(&[(18, 42), (62, 86), (106, 130), (900, 950)], 0, 48), 130);
        assert_eq!(left_group(&[(18, 30), (64, 76), (110, 124), (160, 184), (900, 950)], 0, 48), 184); // small icons
        assert_eq!(left_group(&[(1010, 1022)], 0, 48), 0);
    }

    #[test]
    fn left_strip_clears_lyrics_and_never_keeps_a_covered_position() {
        let bar = RECT { left: 0, top: 1032, right: 1920, bottom: 1080 };
        let lyrics = RECT { right: 384, ..bar };
        let mut seen = Seen { bar, items: Some(vec![(840, 865), (885, 910)]), dock: false,
            tray: Some(1690), widgets: vec![lyrics] };
        assert_eq!(spot(&seen, RECT::default(), true, 132, 96), Some(392));
        // The old spot is close enough to keep, but the lyrics now reach into it.
        let old = RECT { left: 382, right: 514, ..bar };
        assert_eq!(spot(&seen, old, true, 132, 96), Some(392));
        // Another widget before the buttons, in reverse window order.
        seen.widgets.insert(0, RECT { left: 410, right: 720, ..bar });
        assert_eq!(spot(&seen, old, true, 132, 96), None);
    }

    #[test]
    fn secondary_bar_without_tray_or_clock_uses_its_free_end() {
        // Twenty centred buttons leave 261 px at each end. Reserving 330 px would hit a button.
        let bar = RECT { left: 0, top: 0, right: 1280, bottom: 48 };
        let icons = (0..20).map(|i| (267 + 38 * i, 291 + 38 * i)).collect();
        let mut seen = Seen { bar, items: Some(icons), dock: false, tray: None, widgets: vec![] };
        assert_eq!(spot(&seen, RECT::default(), false, 132, 96), Some(1148));
        assert_eq!(spot(&seen, RECT::default(), false, 300, 96), None);
        seen.items = None;
        assert_eq!(spot(&seen, RECT::default(), false, 132, 96), Some(818));
    }

    #[test]
    fn secondary_side_bar_without_tray_or_clock_uses_its_free_end() {
        let bar = RECT { left: -60, top: 0, right: 0, bottom: 1080 };
        let mut seen = Seen { bar, items: Some(vec![(220, 860)]), dock: false, tray: None, widgets: vec![] };
        assert_eq!(spot(&seen, RECT::default(), false, 84, 96), Some(992));
        seen.items = None;
        assert_eq!(spot(&seen, RECT::default(), false, 84, 96), Some(772));
    }

    #[test]
    fn strip_goes_where_the_bar_is_free() {
        let new = RECT::default(); // a strip that was not placed yet
        let seen = |bar, items, tray| Seen { bar, items, dock: false, tray, widgets: Vec::new() };
        let bar = RECT { left: 0, top: 1392, right: 2560, bottom: 1440 };
        // Two small icons, a button, the divider, the tray.
        let row = || seen(bar, Some(vec![(18, 30), (64, 76), (1200, 1400), (2283, 2284), (2297, 2546)]), Some(2288));
        // Right: before the tray's divider, and before a widget that stands there.
        assert_eq!(spot(&row(), new, false, 100, 96), Some(2183));
        let widget = RECT { left: 2100, top: 1396, right: 2280, bottom: 1436 };
        assert_eq!(spot(&Seen { widgets: vec![widget], ..row() }, new, false, 100, 96), Some(2000));
        // Left: after the small icons, but not over the button or the tray further on.
        assert_eq!(spot(&row(), new, true, 100, 96), Some(84));
        assert_eq!(spot(&row(), new, true, 1200, 96), None);
        assert_eq!(spot(&seen(bar, Some(vec![(18, 30)]), Some(2288)), new, true, 2300, 96), None);
        // Nothing to read: room for a clock on the right, no guess on the left or on a dock.
        let blank = || seen(bar, None, None);
        assert_eq!(spot(&blank(), new, false, 100, 96), Some(2130));
        assert_eq!(spot(&blank(), new, true, 100, 96), None);
        assert_eq!(spot(&Seen { dock: true, ..blank() }, new, false, 100, 96), None);
        // It stays through a small change and follows a larger one.
        let at = |left| RECT { left, top: 1392, right: left + 100, bottom: 1440 };
        assert_eq!(spot(&row(), at(2175), false, 100, 96), Some(2175));
        assert_eq!(spot(&row(), at(2100), false, 100, 96), Some(2183));
        // Side bar: above the clock, which stands above the tray, but not in the upper third.
        let side = RECT { left: 0, top: 0, right: 60, bottom: 1440 };
        let column = || seen(side, Some(vec![(60, 196), (1246, 1262), (1269, 1280), (1285, 1296), (1318, 1403)]), Some(1324));
        assert_eq!(spot(&column(), new, false, 84, 96), Some(1158));
        assert_eq!(spot(&column(), new, false, 800, 96), None);
    }

    #[test]
    fn strip_fits_every_bar_but_a_side_bar_with_window_titles() {
        let bar = |right, bottom| RECT { right, bottom, ..Default::default() };
        assert!(fits(bar(2560, 48), 96) && fits(bar(60, 1440), 96));
        assert!(fits(bar(3840, 112), 144) && fits(bar(136, 2160), 144)); // the large ones at 200 % on a 4K monitor
        assert!(!fits(bar(172, 1440), 96) && !fits(bar(344, 2160), 144)); // the narrowest with window titles
        assert!(!fits(bar(2560, 2), 96)); // a sliver
    }

    /// A small always-on-top window outside the screen, above those made before.
    fn window() -> HWND {
        unsafe {
            CreateWindowExW(WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, w!("STATIC"), None, WS_POPUP | WS_VISIBLE,
                -300, -300, 10, 10, None, None, None, None)
        }.unwrap()
    }

    #[test]
    fn strip_goes_below_what_covers_its_bar() {
        let (bar, menu, strip) = (window(), window(), window());
        raise(strip, bar);
        let order: Vec<HWND> = above(bar).filter(|window| [menu, strip].contains(window)).collect();
        assert_eq!(order, [strip, menu]);
        unsafe { let _ = (DestroyWindow(strip), DestroyWindow(menu), DestroyWindow(bar)); }
    }

    #[test]
    fn tells_when_a_bar_moves_hides_or_returns() {
        let (bar, strip, other, notify) = (window(), window(), window(), window());
        let told = |wait: u64| {
            let start = Instant::now();
            let mut count = 0;
            while start.elapsed() < Duration::from_millis(wait) && count == 0 {
                let mut message = MSG::default();
                while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                    if message.hwnd == notify && message.message == WM_APP { count += 1; }
                    unsafe { DispatchMessageW(&message) };
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            count
        };
        let place = |window, y| unsafe { SetWindowPos(window, None, -300, y, 10, 10, SWP_NOZORDER | SWP_NOACTIVATE) }.unwrap();
        let show = |how| unsafe { let _ = ShowWindow(bar, how); };
        let listen = || watch(vec![(strip, bar)], notify, WM_APP);
        listen();
        told(50); // what the new windows caused
        listen();
        place(other, -400);
        assert_eq!(told(100), 0);
        for step in 1..=5 { place(bar, -300 - step); }
        assert_eq!(told(900), 1); // once for the whole slide
        for how in [SW_HIDE, SW_SHOWNOACTIVATE] {
            listen();
            show(how);
            assert_eq!(told(900), 1);
        }
        watch(Vec::new(), HWND::default(), WM_NULL);
        place(bar, -500);
        assert_eq!(told(100), 0);
        unsafe { for window in [bar, strip, other, notify] { let _ = DestroyWindow(window); } }
    }

    #[test]
    fn strip_returns_at_once_when_its_bar_is_put_on_top() {
        let (bar, strip) = (window(), window());
        let is_above = || above(bar).any(|window| window == strip);
        let raise_bar = || unsafe { SetWindowPos(bar, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE) }.unwrap();
        // Runs this thread's messages until the strip is above the bar.
        let returns = || {
            let start = Instant::now();
            while !is_above() && start.elapsed() < Duration::from_millis(900) {
                let mut message = MSG::default();
                while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() { unsafe { DispatchMessageW(&message) }; }
                std::thread::sleep(Duration::from_millis(1));
            }
            is_above()
        };
        watch(vec![(strip, bar)], HWND::default(), WM_NULL);
        for _ in 0..3 {
            raise_bar();
            assert!(!is_above());
            assert!(returns());
        }
        watch(Vec::new(), HWND::default(), WM_NULL);
        raise_bar();
        assert!(!returns());
        unsafe { let _ = (DestroyWindow(strip), DestroyWindow(bar)); }
    }

    #[test]
    fn full_screen_covers_the_bar_and_a_menu_does_not() {
        let bar = RECT { left: 0, top: 1392, right: 2560, bottom: 1440 };
        assert!(contains(RECT { left: 0, top: 0, right: 2560, bottom: 1440 }, bar, 0));
        assert!(!contains(RECT { left: 0, top: 0, right: 2560, bottom: 1392 }, bar, 0)); // maximized
        assert!(!contains(RECT { left: 2200, top: 1000, right: 2560, bottom: 1440 }, bar, 0));
    }
}
