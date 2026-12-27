//! What is in the window until the graphics card draws in it, which takes
//! Windows several times as long to be ready for as all the rest of a start.

use crate::raster::{Canvas, Pixel};
use crate::times;
use eframe::egui::Color32;
use eframe::{Stopgap, StopgapFrame};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_CLOAK, DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, GdiFlush, GetDC, ReleaseDC, SetDIBitsToDevice,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GetForegroundWindow, MB_ICONERROR, MB_SETFOREGROUND, MessageBoxW,
    SetForegroundWindow, WM_NCACTIVATE,
};

#[derive(Default)]
pub struct Look {
    canvas: Canvas,
    seen: bool,
}

impl Stopgap for Look {
    fn before_first_show(&mut self, window: isize) {
        times::step("a window");
        cover(window as HWND, true);
    }

    fn paint(&mut self, window: isize, frame: &StopgapFrame<'_>) {
        let window = window as HWND;
        let [r, g, b, _] = frame.clear_color.map(|c| (c * 255.0).round() as u8);
        let size = frame.size.map(|side| side as usize);
        let pixels = self.canvas.draw(
            frame.textures,
            frame.primitives,
            frame.pixels_per_point,
            size,
            Color32::from_rgb(r, g, b),
        );
        put(window, pixels, frame.size);
        if !self.seen {
            self.seen = true;
            cover(window, false);
            times::step("a first look");
            front(window);
            times::step("in front of all others");
        }
        times::drawn();
    }
}

/// Has a window that is shown stay out of sight, for as long as there is
/// nothing in it to see. Windows takes in what is drawn on such a one, but not
/// on one that isn't shown.
fn cover(window: HWND, covered: bool) {
    let value = i32::from(covered);
    // SAFETY: a window, and a value of the size and the kind both take.
    unsafe {
        if covered {
            // Its title looks from the start as it does once it is in front.
            DefWindowProcW(window, WM_NCACTIVATE, 1, 0);
        }
        // How it opens is nothing to see either.
        for what in [DWMWA_TRANSITIONS_FORCEDISABLED, DWMWA_CLOAK] {
            DwmSetWindowAttribute(window, what as u32, (&raw const value).cast(), 4);
        }
    }
}

/// Has the window be the one that keys go to.
///
/// Making it that takes Windows longer than all else about a window, so it is
/// shown without at first.
fn front(window: HWND) {
    // SAFETY: calls with a window or nothing.
    unsafe {
        if GetForegroundWindow() == window {
            return;
        }
        SetForegroundWindow(window);
        // Windows has the say, as over someone at work elsewhere by now.
        if GetForegroundWindow() != window {
            DefWindowProcW(window, WM_NCACTIVATE, 0, 0);
        }
    }
}

/// Says why the window that was just there is gone.
pub fn tell(why: &str) {
    let [why, title] = [why, "soundcheck has to close"]
        .map(|text| text.encode_utf16().chain([0]).collect::<Vec<u16>>());
    let how = MB_ICONERROR | MB_SETFOREGROUND;
    // SAFETY: two texts that end in a zero, and no window.
    unsafe { MessageBoxW(std::ptr::null_mut(), why.as_ptr(), title.as_ptr(), how) };
}

/// Puts pixels in all of a window by what Windows itself draws with.
fn put(window: HWND, pixels: &[Pixel], [width, height]: [u32; 2]) {
    assert_eq!(pixels.len(), width as usize * height as usize);
    if pixels.is_empty() {
        return;
    }
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // From the top row down.
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let (from, info) = (pixels.as_ptr().cast(), &raw const info);
    // SAFETY: there are as many pixels as the header says, and what is drawn
    // on is given back.
    unsafe {
        let to = GetDC(window);
        SetDIBitsToDevice(
            to,
            0,
            0,
            width,
            height,
            0,
            0,
            0,
            height,
            from,
            info,
            DIB_RGB_COLORS,
        );
        ReleaseDC(window, to);
        GdiFlush();
    }
}
