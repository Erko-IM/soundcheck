//! `--start`: opens a file as always, says how long each step to all of it
//! being in the window took, and closes again.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// What there was, in turn, and when. `None` as long as nobody asked for it.
static STEPS: Mutex<Option<Vec<(&str, Instant)>>> = Mutex::new(None);

fn with<T>(does: impl FnOnce(&mut Option<Vec<(&'static str, Instant)>>) -> T) -> T {
    does(&mut STEPS.lock().unwrap_or_else(PoisonError::into_inner))
}

pub fn begin() {
    with(|steps| *steps = Some(vec![("the program itself", began())]));
    step("its first line");
}

pub fn on() -> bool {
    with(|steps| steps.is_some())
}

/// Notes that this is done now. It counts the first time only.
pub fn step(what: &'static str) {
    with(|steps| {
        if let Some(steps) = steps
            && steps.iter().all(|(before, _)| *before != what)
        {
            steps.push((what, Instant::now()));
            if cfg!(debug_assertions) {
                // How far one came that never got to say it all.
                eprintln!("{what}");
            }
        }
    });
}

/// What the frame being made has in it, which counts once it is `drawn`.
static IN_FRAME: Mutex<Vec<&str>> = Mutex::new(Vec::new());

pub fn in_frame(what: &'static str) {
    let mut all = IN_FRAME.lock().unwrap_or_else(PoisonError::into_inner);
    if !all.contains(&what) {
        all.push(what);
    }
}

/// The frame is in the window.
pub fn drawn() {
    let all = std::mem::take(&mut *IN_FRAME.lock().unwrap_or_else(PoisonError::into_inner));
    all.into_iter().for_each(step);
}

pub fn done(what: &'static str) -> bool {
    with(|steps| steps.iter().flatten().any(|(done, _)| *done == what))
}

/// Prints what there was, for a program made for a window too, which Windows
/// gives no terminal to print to but the one it was started from.
pub fn say() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        // SAFETY: a call with nothing but a number.
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }
    print!("{}", said());
}

/// A line for each, with the time since the start and since the one before.
fn said() -> String {
    with(|steps| {
        let steps = steps.take().unwrap_or_default();
        let ms = |time: Duration| time.as_secs_f64() * 1e3;
        let since = |i: usize| ms(steps[i].1.saturating_duration_since(steps[0].1));
        let line = |i: usize| {
            let (all, one) = (since(i), since(i) - since(i - 1));
            format!("{all:7.1} ms  {one:+7.1}  {}\n", steps[i].0)
        };
        (1..steps.len()).map(line).collect()
    })
}

/// When the system started this process.
#[cfg(windows)]
fn began() -> Instant {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut now, mut start, mut unused) = (zero, zero, [zero; 3]);
    let [exit, kernel, user] = &mut unused;
    // SAFETY: this process, and room for each of the times.
    let known = unsafe {
        GetSystemTimePreciseAsFileTime(&raw mut now);
        GetProcessTimes(GetCurrentProcess(), &raw mut start, exit, kernel, user)
    };
    let count = |t: FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
    // In steps of 100 ns.
    let ago = if known == 0 {
        0
    } else {
        count(now).saturating_sub(count(start))
    };
    let ago = Duration::from_nanos(ago * 100);
    Instant::now().checked_sub(ago).unwrap_or_else(Instant::now)
}

#[cfg(not(windows))]
fn began() -> Instant {
    Instant::now()
}
