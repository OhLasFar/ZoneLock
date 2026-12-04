//! Drag-snap overlay (FancyZones-style). One click-through translucent
//! window per monitor shows the zone outlines while the user drags a
//! window with the configured modifier held (`hotkeys.drag_snap`, Shift
//! by default; empty = no key needed, every drag shows the zones); the
//! zone under the cursor is highlighted and, on drop, the window is
//! placed there.
//!
//! Lives entirely on the watcher thread: that thread already owns a
//! message loop and our own-process WinEvents are filtered out, so these
//! windows never feed back into the engine. `WS_EX_TRANSPARENT` makes
//! them click-through so the drag itself is never disturbed.
//!
//! The modifier may be held before the drag starts OR pressed mid-drag:
//! the drag is always tracked and the overlay opens/closes live with its
//! state until MOVESIZEEND. Drop snaps only while the overlay is
//! visible.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::HOT_KEY_MODIFIERS;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::monitor::Monitor;
use crate::rect::Rect;
use crate::uidraw as ui;
use crate::zones::{Layout, LayoutSet};

const CLASS: PCWSTR = w!("ZoneLockDragZones");
const ALPHA: u8 = 150; // backdrop dim

struct DragWin {
    hwnd: HWND,
    mon: Monitor,
    layout: Layout,
    hot: Option<usize>,
}

thread_local! {
    static WINS: RefCell<Vec<DragWin>> = const { RefCell::new(Vec::new()) };
    /// Monitor+layout snapshot taken at MOVESIZESTART.
    static PENDING: RefCell<Vec<(Monitor, Layout)>> = const { RefCell::new(Vec::new()) };
    /// Modifier set that opens the overlay for the current drag
    /// (None = no key needed, the overlay follows every drag).
    static TRIGGER: Cell<Option<HOT_KEY_MODIFIERS>> = const { Cell::new(None) };
    static DRAGGED: Cell<isize> = const { Cell::new(0) };
    /// The overlay windows are visible (alpha > 0). They are created and
    /// painted fully transparent at MOVESIZESTART, so showing them is
    /// only an alpha change: every screen at once, no paint delay.
    static SHOWN: Cell<bool> = const { Cell::new(false) };
    /// Unsnap ended the move loop (WM_CANCELMODE) and restarts it with
    /// SC_DRAGMOVE: (hwnd, when). The MOVESIZEEND/START pair in between
    /// is not a drop, the drag and its overlay carry on.
    static RESTART: Cell<Option<(isize, Instant)>> = const { Cell::new(None) };
    /// Time spent creating + painting the hidden overlay (log only).
    static PREP_MS: Cell<u32> = const { Cell::new(0) };
}

/// How long a restarted move loop may take to begin before the drag is
/// dropped (app ignored SC_DRAGMOVE).
const RESTART_GRACE: Duration = Duration::from_millis(500);

/// The move loop of `hwnd` is about to end and restart (unsnap).
pub fn expect_restart(hwnd: isize) {
    if dragged() == hwnd {
        RESTART.with(|r| r.set(Some((hwnd, Instant::now()))));
    }
}

/// `hwnd`'s move loop is being restarted: its MOVESIZEEND is no drop.
pub fn restarting(hwnd: isize) -> bool {
    RESTART.with(|r| matches!(r.get(), Some((h, _)) if h == hwnd))
}

/// The overlay is visible.
pub fn active() -> bool {
    SHOWN.with(|v| v.get())
}

fn created() -> bool {
    WINS.with(|w| !w.borrow().is_empty())
}

/// A window drag is being tracked (overlay may be hidden).
pub fn dragging() -> bool {
    DRAGGED.with(|d| d.get() != 0)
}

/// Hwnd currently being dragged, if any.
pub fn dragged() -> isize {
    DRAGGED.with(|d| d.get())
}

/// True while the trigger condition is met: every configured modifier
/// held, or always when no key is configured.
pub fn trigger_held() -> bool {
    TRIGGER.with(|t| match t.get() {
        None => true,
        Some(m) => crate::hotkeys::mods_held(m),
    })
}

/// Pure hit-test: zone pixel-rect under (x, y), or None.
pub fn target_at(layout: &Layout, mon: &Rect, x: i32, y: i32) -> Option<Rect> {
    layout
        .zone_at_point(mon, x, y)
        .and_then(|i| layout.zone_frac(i))
        .map(|f| f.to_pixels(mon, 0))
}

/// Track a window drag. The overlay itself appears as soon as the
/// trigger is held, now or mid-drag.
pub fn begin(
    hwnd: isize,
    mons: &[Monitor],
    layouts: &LayoutSet,
    trigger: Option<HOT_KEY_MODIFIERS>,
) {
    if restarting(hwnd) {
        // same drag, new move loop: keep the overlay as it is
        RESTART.with(|r| r.set(None));
        poll();
        return;
    }
    end();
    DRAGGED.with(|d| d.set(hwnd));
    TRIGGER.with(|t| t.set(trigger));
    PENDING.with(|p| {
        *p.borrow_mut() = mons
            .iter()
            .filter_map(|m| {
                layouts
                    .for_monitor(&m.name, m.index)
                    .cloned()
                    .map(|l| (m.clone(), l))
            })
            .collect();
    });
    create_hidden();
    if trigger_held() {
        open_now();
    }
}

/// Create one overlay window per screen, painted but fully transparent
/// (and click-through), ready to be revealed.
fn create_hidden() {
    if created() {
        return;
    }
    let set = PENDING.with(|p| p.borrow().clone());
    if set.is_empty() {
        return;
    }
    let t0 = Instant::now();
    let wanted = set.len();
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        for (mon, layout) in set {
            let hot = layout.zone_at_point(&mon.work, pt.x, pt.y);
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW,
                CLASS,
                w!("ZoneLock zones"),
                WS_POPUP | WS_VISIBLE,
                mon.rect.left,
                mon.rect.top,
                mon.rect.width(),
                mon.rect.height(),
                None,
                None,
                Some(hinst.into()),
                None,
            );
            let Ok(hwnd) = hwnd else {
                crate::log::line(format!("drag-overlay: no window for {}", mon.name));
                continue;
            };
            // fully transparent until every screen is painted, then all
            // are revealed together (not one screen after the other)
            let _ = SetLayeredWindowAttributes(
                hwnd,
                windows::Win32::Foundation::COLORREF(0),
                0,
                LWA_ALPHA,
            );
            WINS.with(|w| {
                w.borrow_mut().push(DragWin {
                    hwnd,
                    mon: mon.clone(),
                    layout,
                    hot,
                })
            });
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            // paint now: a queued WM_PAINT waits behind the WinEvent flood
            // of the drag and a quick drop never saw the zones
            let _ = UpdateWindow(hwnd);
        }
    }
    let made = WINS.with(|w| w.borrow().len());
    if made != wanted {
        crate::log::line(format!("drag-overlay: {made}/{wanted} screens"));
    }
    PREP_MS.with(|c| c.set(t0.elapsed().as_millis() as u32));
}

fn set_alpha(a: u8) {
    let hwnds: Vec<HWND> = WINS.with(|w| w.borrow().iter().map(|d| d.hwnd).collect());
    for h in hwnds {
        unsafe {
            let _ = SetLayeredWindowAttributes(
                h,
                windows::Win32::Foundation::COLORREF(0),
                a,
                LWA_ALPHA,
            );
        }
    }
}

/// Reveal the overlay on every screen at once.
fn open_now() {
    if active() {
        return;
    }
    create_hidden();
    if !created() {
        return;
    }
    update_hot(); // the cursor moved since the windows were painted
    set_alpha(ALPHA);
    SHOWN.with(|v| v.set(true));
    crate::log::line(format!(
        "drag-overlay open hwnd={:#x} screens={} (prepared in {} ms)",
        dragged(),
        WINS.with(|w| w.borrow().len()),
        PREP_MS.with(|c| c.get())
    ));
}

/// Hide the overlay but keep it ready for the next trigger press.
fn hide_now() {
    set_alpha(0);
    SHOWN.with(|v| v.set(false));
}

fn close_now() {
    SHOWN.with(|v| v.set(false));
    let hwnds: Vec<HWND> =
        WINS.with(|w| w.borrow_mut().drain(..).map(|d| d.hwnd).collect());
    for h in hwnds {
        unsafe {
            let _ = DestroyWindow(h);
        }
    }
}

/// Called on the fast watcher tick while a drag is tracked: shows /
/// hides the overlay with the live trigger state and refreshes the hot
/// zone.
pub fn poll() {
    if !dragging() {
        return;
    }
    // the restarted move loop never began: drop the drag once the button
    // is up (or after a grace period)
    if RESTART.with(|r| r.get()).is_some_and(|(_, t)| {
        t.elapsed() > RESTART_GRACE || !crate::hotkeys::button_down()
    }) {
        end();
        return;
    }
    if trigger_held() {
        if !active() {
            open_now();
        } else {
            update_hot();
        }
    } else {
        if active() {
            hide_now();
            crate::log::line("drag-overlay hidden (trigger released)");
        }
        // keep the hidden overlay's highlight under the cursor, so a
        // trigger press shows it with no repaint
        update_hot();
    }
}

fn update_hot() {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let changed: Vec<HWND> = WINS.with(|w| {
        w.borrow_mut()
            .iter_mut()
            .filter_map(|dw| {
                let hot = dw.layout.zone_at_point(&dw.mon.work, pt.x, pt.y);
                (hot != dw.hot).then(|| {
                    dw.hot = hot;
                    dw.hwnd
                })
            })
            .collect()
    });
    // repaint now, outside the borrow: WM_PAINT is sent synchronously and
    // the wndproc reads WINS again
    for h in changed {
        unsafe {
            let _ = InvalidateRect(Some(h), None, false);
            let _ = UpdateWindow(h);
        }
    }
}

/// Zone rect under the cursor right now (None when the overlay is
/// hidden, so a drop without Shift is left alone).
pub fn target_at_cursor() -> Option<Rect> {
    if !active() {
        return None;
    }
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    WINS.with(|w| {
        w.borrow().iter().find_map(|dw| {
            target_at(&dw.layout, &dw.mon.work, pt.x, pt.y)
        })
    })
}

/// Stop tracking the drag and destroy any overlay windows.
pub fn end() {
    DRAGGED.with(|d| d.set(0));
    RESTART.with(|r| r.set(None));
    TRIGGER.with(|t| t.set(None));
    PENDING.with(|p| p.borrow_mut().clear());
    close_now();
}

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let (mw, mh) = WINS
                .with(|w| {
                    w.borrow()
                        .iter()
                        .find(|d| d.hwnd == hwnd)
                        .map(|d| (d.mon.rect.width(), d.mon.rect.height()))
                })
                .unwrap_or((0, 0));
            ui::buffered_paint(hwnd, mw, mh, |hdc| paint(hwnd, hdc));
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn paint(hwnd: HWND, hdc: HDC) {
    WINS.with(|w| {
        let map = w.borrow();
        let Some(dw) = map.iter().find(|d| d.hwnd == hwnd) else {
            return;
        };
        let mon = dw.mon.rect;
        let dpi = dw.mon.dpi_x.max(96);
        let rc = RECT {
            left: 0,
            top: 0,
            right: mon.width(),
            bottom: mon.height(),
        };
        ui::fill(hdc, &rc, ui::BG);

        SetBkMode(hdc, TRANSPARENT);
        let font = ui::segoe(15, 700, dpi);
        let mut g = ui::GdiGuard::new(hdc);
        g.font(font);

        for (i, z) in dw.layout.zones.iter().enumerate() {
            let p = z.rect.to_pixels(&dw.mon.work, 0);
            let zr = RECT {
                left: p.left - mon.left + ui::sx(4, dpi),
                top: p.top - mon.top + ui::sx(4, dpi),
                right: p.right - mon.left - ui::sx(4, dpi),
                bottom: p.bottom - mon.top - ui::sx(4, dpi),
            };
            let hot = dw.hot == Some(i);
            let (fill_a, edge_a, pen_w) =
                if hot { (72, 255, 2) } else { (26, 120, 1) };
            ui::round_box(
                hdc,
                &zr,
                ui::sx(10, dpi),
                ui::blend(ui::ACCENT, ui::BG, fill_a),
                Some((ui::blend(ui::ACCENT, ui::BG, edge_a), ui::sx(pen_w, dpi))),
            );
            if hot {
                // soft outer glow: a second, fainter outline around it
                let grow = RECT {
                    left: zr.left - ui::sx(3, dpi),
                    top: zr.top - ui::sx(3, dpi),
                    right: zr.right + ui::sx(3, dpi),
                    bottom: zr.bottom + ui::sx(3, dpi),
                };
                ui::round_box(
                    hdc,
                    &grow,
                    ui::sx(13, dpi),
                    ui::blend(ui::ACCENT, ui::BG, 0),
                    Some((ui::blend(ui::ACCENT, ui::BG, 90), 1)),
                );
            }

            // number badge centered in the zone
            let cx = (zr.left + zr.right) / 2;
            let cy = (zr.top + zr.bottom) / 2;
            let rad = ui::sx(16, dpi);
            let badge_bg = if hot { ui::ACCENT } else { ui::blend(ui::ACCENT, ui::BG, 200) };
            ui::dot(hdc, cx, cy, rad, badge_bg);
            SetTextColor(hdc, ui::cr(if hot { ui::BG } else { ui::TXT }));
            let label = format!("{}", i + 1);
            let mut br = RECT {
                left: cx - rad,
                top: cy - rad,
                right: cx + rad,
                bottom: cy + rad,
            };
            ui::text(hdc, &mut br, &label, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }

        // hint pill, bottom center
        let hint = "drop to snap into the highlighted zone";
        let hint_font = ui::segoe(10, 400, dpi);
        SelectObject(hdc, hint_font.into());
        SetTextColor(hdc, ui::cr(ui::MUTED));
        let tw = ui::text_w(hdc, hint);
        let th = ui::sx(30, dpi);
        let hx = (mon.width() - tw) / 2;
        let hy = mon.height() - th - ui::sx(24, dpi);
        let mut hr = RECT {
            left: hx - ui::sx(14, dpi),
            top: hy,
            right: hx + tw + ui::sx(14, dpi),
            bottom: hy + th,
        };
        ui::round_box(hdc, &hr, ui::sx(15, dpi), ui::blend(ui::CARD, ui::BG, 220), Some((ui::EDGE, 1)));
        ui::text(hdc, &mut hr, hint, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        let _ = DeleteObject(hint_font.into());
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rect::FracRect;
    use crate::zones::Zone;

    fn halves() -> (Layout, Rect) {
        let mon = Rect::new(0, 0, 1920, 1080);
        let l = Layout {
            name: "halves".into(),
            zones: vec![
                Zone {
                    name: "left".into(),
                    rect: FracRect {
                        left: 0.0,
                        top: 0.0,
                        right: 0.5,
                        bottom: 1.0,
                    },
                },
                Zone {
                    name: "right".into(),
                    rect: FracRect {
                        left: 0.5,
                        top: 0.0,
                        right: 1.0,
                        bottom: 1.0,
                    },
                },
            ],
        };
        (l, mon)
    }

    #[test]
    fn target_hit_test() {
        let (l, mon) = halves();
        assert_eq!(
            target_at(&l, &mon, 100, 500),
            Some(Rect::new(0, 0, 960, 1080))
        );
        assert_eq!(
            target_at(&l, &mon, 1500, 500),
            Some(Rect::new(960, 0, 1920, 1080))
        );
        assert_eq!(target_at(&l, &mon, 5000, 500), None);
    }
}
