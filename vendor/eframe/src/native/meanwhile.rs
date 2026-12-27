//! What draws the window while the graphics card is being set up, see [`crate::Stopgap`].

use std::sync::{Arc, mpsc};
use std::time::Instant;

use parking_lot::Mutex;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_NOREMOVE, PM_QS_SENDMESSAGE, PeekMessageW, QS_SENDMESSAGE,
};
use winit::dpi::PhysicalSize;
use winit::window::Window;

use egui_wgpu::WgpuError;
use egui_wgpu::winit::Painter;

/// Wakes the thread of the window, from any other, and has it paint.
pub struct Bell {
    event: HANDLE,

    /// When there is to be another frame.
    paint_at: Mutex<Option<Instant>>,
}

// SAFETY: a handle of an event may be used by any thread.
#[expect(unsafe_code)]
unsafe impl Send for Bell {}
// SAFETY: as above.
#[expect(unsafe_code)]
unsafe impl Sync for Bell {}

#[expect(unsafe_code)]
impl Bell {
    fn new() -> Self {
        // SAFETY: an event without a name, that is off and goes off again once it woke someone.
        let event = unsafe { CreateEventW(core::ptr::null(), 0, 0, core::ptr::null()) };
        let paint_at = Mutex::new(Some(Instant::now()));
        Self { event, paint_at }
    }

    fn ring(&self) {
        // SAFETY: the handle is closed with `self` only.
        unsafe { SetEvent(self.event) };
    }

    pub fn paint_at(&self, when: Instant) {
        let mut paint_at = self.paint_at.lock();
        *paint_at = Some(paint_at.map_or(when, |before| before.min(when)));
        drop(paint_at);
        self.ring();
    }

    /// Whether it is time for another frame, which is then taken care of, or else when it is.
    pub fn due(&self, not_before: Instant) -> Result<(), Option<Instant>> {
        let mut paint_at = self.paint_at.lock();
        match paint_at.map(|when| when.max(not_before)) {
            Some(when) if when <= Instant::now() => {
                *paint_at = None;
                Ok(())
            }
            when => Err(when),
        }
    }

    /// Waits for a ring, but no longer than this. What other threads send the window meanwhile is
    /// answered: setting up its graphics asks it things, and waits for what it says. Keys, clicks
    /// and all else stay in line for the event loop.
    pub fn wait(&self, until: Option<Instant>) {
        let ms = until.map_or(INFINITE, |until| {
            let left = until.saturating_duration_since(Instant::now());
            left.as_micros().div_ceil(1000).min(1000) as u32
        });
        // SAFETY: one handle, that is open, and room for one message, which is left where it is.
        unsafe {
            MsgWaitForMultipleObjectsEx(1, &raw const self.event, ms, QS_SENDMESSAGE, MWMO_INPUTAVAILABLE);
            let mut message: MSG = core::mem::zeroed();
            let only_sent = PM_NOREMOVE | PM_QS_SENDMESSAGE;
            PeekMessageW(&raw mut message, core::ptr::null_mut(), 0, 0, only_sent);
        }
    }
}

#[expect(unsafe_code)]
impl Drop for Bell {
    fn drop(&mut self) {
        // SAFETY: nobody else has it any more.
        unsafe { CloseHandle(self.event) };
    }
}

/// A painter, and how large the window was when it made a surface for it, unless that changed
/// meanwhile.
pub type Ready = (Painter, Option<PhysicalSize<u32>>);

type Made = std::thread::Result<Result<Ready, WgpuError>>;

/// A painter that is made on a thread of its own, from before there is a window.
pub struct PainterAhead {
    pub bell: Arc<Bell>,
    window: mpsc::Sender<Arc<Window>>,
    made: mpsc::Receiver<Made>,
}

impl PainterAhead {
    pub fn new(painter: impl Future<Output = Painter> + Send + 'static) -> Self {
        let bell = Arc::new(Bell::new());
        let (window, windows) = mpsc::channel::<Arc<Window>>();
        let (tell, made) = mpsc::channel();
        let ring = Arc::clone(&bell);
        let make = move || {
            let mut painter = pollster::block_on(painter);
            let mut size = None;
            if let Ok(window) = windows.recv() {
                let before = window.inner_size();
                let given = Some(Arc::clone(&window));
                pollster::block_on(painter.set_window(egui::ViewportId::ROOT, given))?;
                size = Some(before).filter(|before| *before == window.inner_size());
            }
            Ok((painter, size))
        };
        std::thread::spawn(move || {
            // Whatever goes wrong, somebody waits for it.
            let made = std::panic::catch_unwind(core::panic::AssertUnwindSafe(make));
            tell.send(made).ok();
            ring.ring();
        });
        Self { bell, window, made }
    }

    /// Goes on to all that takes a window.
    pub fn give(&self, window: Arc<Window>) {
        self.window.send(window).ok();
    }

    /// `None` for as long as it isn't done.
    pub fn take(&self) -> Option<Result<Ready, WgpuError>> {
        match self.made.try_recv() {
            Ok(Ok(made)) => Some(made),
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            Err(_) => None,
        }
    }
}
