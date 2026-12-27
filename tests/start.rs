//! The program itself, started with a file as a double-click does.
#![cfg(windows)]

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Two seconds of a tone, as a WAV file.
fn sound() -> Vec<u8> {
    const RATE: u32 = 48_000;
    let samples: Vec<u8> = (0..2 * RATE)
        .flat_map(|i| ((i % 48) as i16 * 100).to_le_bytes())
        .collect();
    let long = samples.len() as u32;
    let mut file = b"RIFF".to_vec();
    file.extend((36 + long).to_le_bytes());
    file.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    file.extend(RATE.to_le_bytes());
    file.extend((2 * RATE).to_le_bytes());
    file.extend(b"\x02\0\x10\0data");
    file.extend(long.to_le_bytes());
    file.extend(samples);
    file
}

#[test]
fn a_file_is_seen_before_the_graphics_card_is_ready_and_all_of_it_after() {
    let file = std::env::temp_dir().join(format!("soundcheck-{}.wav", std::process::id()));
    std::fs::write(&file, sound()).unwrap();
    // The one an installer put there, if told where, or else the one just built.
    let exe = std::env::var_os("SOUNDCHECK_EXE");
    let mut program = Command::new(exe.unwrap_or(env!("CARGO_BIN_EXE_soundcheck").into()))
        .arg("--start")
        .arg(&file)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = program.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            program.kill().unwrap();
            panic!("it was still open after a minute");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut said = String::new();
    let mut out = program.stdout.take().unwrap();
    out.read_to_string(&mut said).unwrap();
    std::fs::remove_file(&file).unwrap();
    println!("{said}");
    assert!(status.success(), "it ended with {status}");
    let at = |step: &str| {
        let line = said.lines().position(|line| line.ends_with(step));
        line.unwrap_or_else(|| panic!("no word of {step:?}"))
    };
    assert!(at("  a window") < at("  a first look"));
    assert!(at("  a first look") < at("  the graphics card set up"));
    assert!(at("  the graphics card set up") < at("  drawn by the graphics card"));
    at("  all of the file");
}
