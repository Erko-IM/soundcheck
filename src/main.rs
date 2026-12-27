// Release builds on Windows would otherwise open a console window next to
// the app; debug builds keep it for their log output.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
mod convert;
mod convert_ui;
mod cpu;
mod edit;
mod explorer;
mod export;
mod facts;
mod finder;
#[cfg(windows)]
mod first;
mod flac;
mod levels;
#[cfg(target_os = "macos")]
mod memory;
mod meta;
mod names;
mod playback;
mod probe;
#[cfg(any(windows, test))]
mod raster;
mod rename;
mod rename_ui;
mod save;
mod search;
mod spectrogram;
mod tags;
mod times;
mod views;
mod wav;

#[cfg(target_os = "macos")]
#[global_allocator]
static MEMORY: memory::Allocator = memory::Allocator;

fn main() -> eframe::Result {
    let mut arguments = std::env::args_os().skip(1).peekable();
    if arguments.next_if(|first| first == "--start").is_some() {
        times::begin();
    }
    // A path typed in a terminal goes by the folder the terminal is in, and
    // the explorer needs the folders above it too.
    let initial = arguments
        .next()
        .map(|path| std::path::absolute(&path).unwrap_or_else(|_| path.into()));
    let inbox = finder::Inbox::new();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("soundcheck")
            .with_inner_size([1440.0, 880.0])
            .with_min_inner_size([900.0, 520.0])
            // Windows takes long to have keys go to a new window, so `first`
            // sees to that once there is something in it.
            .with_active(!cfg!(windows))
            .with_icon(window_icon()),
        #[cfg(windows)]
        stopgap: Some(Box::new(first::Look::default())),
        #[cfg(windows)]
        wgpu_options: graphics(),
        ..Default::default()
    };
    let ran = eframe::run_native(
        "soundcheck",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc, initial, inbox)))),
    );
    #[cfg(windows)]
    if let Err(e) = &ran
        && !times::on()
    {
        first::tell(&e.to_string());
    }
    ran
}

/// Direct3D 12, which every Windows it runs on has, or Vulkan, and not OpenGL:
/// for that wgpu 30 opens a hidden window that never answers, and Windows asks
/// every window once the keyboard changes its language, so the app would hang.
#[cfg(windows)]
fn graphics() -> eframe::WgpuConfiguration {
    let mut options = eframe::NativeOptions::default().wgpu_options;
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(new) = &mut options.wgpu_setup {
        let backends = &mut new.instance_descriptor.backends;
        backends.remove(eframe::wgpu::Backends::GL);
    }
    options
}

/// Empty on a Mac, where the Dock shows the app bundle's icon: that keeps
/// eframe's own logo out of the Dock, as putting it there holds up the first
/// frame by about 16 ms.
#[cfg(target_os = "macos")]
fn window_icon() -> egui::IconData {
    egui::IconData::default()
}

/// The window's icon on Windows and Linux, as build.rs made it from
/// packaging/icon.png.
#[cfg(not(target_os = "macos"))]
fn window_icon() -> egui::IconData {
    let rgba = include_bytes!(concat!(env!("OUT_DIR"), "/window-icon.rgba")).to_vec();
    // Square, at four bytes a pixel.
    let side = ((rgba.len() / 4) as f64).sqrt() as u32;
    egui::IconData {
        rgba,
        width: side,
        height: side,
    }
}
