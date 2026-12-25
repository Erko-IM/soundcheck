//! What the explorer's rows say of each recording past its name: its length,
//! its size, and whatever else is picked in the gear's menu. Read on threads
//! of their own and only for the rows in view, so neither a folder of a
//! hundred thousand recordings nor a slow card reader holds up the list.

use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use eframe::egui;
use serde::{Deserialize, Serialize};

use crate::search::{self, DateKind, Entry};
use crate::views;

/// One thing a row can say of its recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Detail {
    Recorded,
    Format,
    Rate,
    Bits,
    Channels,
    Length,
    Size,
}

impl Detail {
    pub fn name(self) -> &'static str {
        match self {
            Self::Recorded => "Recorded",
            Self::Format => "Format",
            Self::Rate => "Sample rate",
            Self::Bits => "Bit depth",
            Self::Channels => "Channels",
            Self::Length => "Length",
            Self::Size => "Size",
        }
    }

    /// A text as long as they come, bar the odd one, for its column to be as
    /// wide as.
    pub fn widest(self) -> &'static str {
        match self {
            Self::Recorded => "2000-00-00 00:00",
            Self::Format => "WEBM",
            Self::Rate => "44.1kHz",
            Self::Bits => "24-bit",
            Self::Channels => "00 ch",
            Self::Length => "00:00:00",
            Self::Size => "000.0 MB",
        }
    }

    /// What `entry` has of it, if the file says.
    pub fn of(self, entry: &Entry) -> Option<String> {
        let info = entry.info.as_ref();
        match self {
            Self::Recorded => entry.date(DateKind::Recorded).map(|stamp| stamp.minute()),
            Self::Format => info.map(|i| i.container.clone()),
            Self::Rate => info.map(|i| format!("{}Hz", views::hz(i.sample_rate as f32))),
            Self::Bits => info.and_then(|i| i.bits).map(|b| format!("{b}-bit")),
            Self::Channels => info.map(|i| format!("{} ch", i.channels)),
            Self::Length => entry.seconds().map(views::clock),
            Self::Size => Some(views::size(entry.bytes())),
        }
    }
}

/// Which details the rows show.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Picked {
    recorded: bool,
    format: bool,
    rate: bool,
    bits: bool,
    channels: bool,
    length: bool,
    size: bool,
}

impl Default for Picked {
    fn default() -> Self {
        Self {
            length: true,
            size: true,
            ..Self::none()
        }
    }
}

impl Picked {
    pub fn none() -> Self {
        Self {
            recorded: false,
            format: false,
            rate: false,
            bits: false,
            channels: false,
            length: false,
            size: false,
        }
    }

    /// Every detail and whether it shows, as the columns go from left to
    /// right.
    pub fn each(&mut self) -> [(Detail, &mut bool); 7] {
        [
            (Detail::Recorded, &mut self.recorded),
            (Detail::Format, &mut self.format),
            (Detail::Rate, &mut self.rate),
            (Detail::Bits, &mut self.bits),
            (Detail::Channels, &mut self.channels),
            (Detail::Length, &mut self.length),
            (Detail::Size, &mut self.size),
        ]
    }

    pub fn shown(mut self) -> Vec<Detail> {
        self.each()
            .into_iter()
            .filter(|(_, on)| **on)
            .map(|(detail, _)| detail)
            .collect()
    }
}

/// A recording asked for, and what was read of it before.
type Wanted = (PathBuf, Option<Arc<Entry>>);

#[derive(Default)]
struct State {
    wanted: VecDeque<Wanted>,
    /// On some thread now.
    reading: HashSet<PathBuf>,
    /// Read, but not yet taken, each with the round it was read in: `None`
    /// for a file that is gone.
    done: Vec<(u64, PathBuf, Option<Arc<Entry>>)>,
    round: u64,
    quit: bool,
}

type Shared = (Mutex<State>, Condvar);

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Reads the recordings in view.
#[derive(Default)]
pub struct Facts {
    shared: Arc<Shared>,
    started: bool,
    /// Those looked at in this round, which need no other look.
    fresh: HashSet<PathBuf>,
}

impl Facts {
    /// Starts a new round: each recording is looked at again once it is in
    /// view, and read again if it changed.
    pub fn again(&mut self) {
        self.fresh.clear();
        lock(&self.shared.0).round += 1;
    }

    /// What was read since the last call.
    pub fn take(&mut self) -> Vec<Arc<Entry>> {
        let mut state = lock(&self.shared.0);
        let round = state.round;
        let mut read = Vec::new();
        for (when, path, entry) in state.done.drain(..) {
            // One from an earlier round may have changed since.
            if when == round {
                self.fresh.insert(path);
            }
            read.extend(entry);
        }
        read
    }

    /// Whether `path` was looked at in this round.
    pub fn has(&self, path: &Path) -> bool {
        self.fresh.contains(path)
    }

    /// Has `wanted` read next, top first, in place of whatever was asked
    /// before and not yet started: rows scrolled past are not worth reading.
    pub fn ask(&mut self, wanted: Vec<Wanted>, ctx: &egui::Context) {
        if !self.started {
            if wanted.is_empty() {
                return;
            }
            self.started = true;
            for _ in 0..search::READERS {
                let (shared, ctx) = (Arc::clone(&self.shared), ctx.clone());
                std::thread::spawn(move || work(&shared, &ctx));
            }
        }
        let (state, wake) = &*self.shared;
        let mut state = lock(state);
        let State { reading, done, .. } = &*state;
        let wanted: VecDeque<Wanted> = wanted
            .into_iter()
            .filter(|(path, _)| !reading.contains(path) && done.iter().all(|(_, p, _)| p != path))
            .collect();
        state.wanted = wanted;
        if !state.wanted.is_empty() {
            wake.notify_all();
        }
    }
}

impl Drop for Facts {
    /// Each thread finishes the file it is on, then stops; the window does
    /// not wait for it.
    fn drop(&mut self) {
        let (state, wake) = &*self.shared;
        lock(state).quit = true;
        wake.notify_all();
    }
}

fn work((state, wake): &Shared, ctx: &egui::Context) {
    let mut held = lock(state);
    loop {
        if held.quit {
            return;
        }
        let Some((path, known)) = held.wanted.pop_front() else {
            held = wake.wait(held).unwrap_or_else(PoisonError::into_inner);
            continue;
        };
        let round = held.round;
        held.reading.insert(path.clone());
        drop(held);
        let entry = fs::metadata(&path)
            .ok()
            .map(|disk| search::look(&path, &disk, known.as_ref()));
        held = lock(state);
        held.reading.remove(&path);
        held.done.push((round, path, entry));
        ctx.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wav;
    use std::time::{Duration, Instant};

    /// `seconds` of silence at 48 kHz.
    fn recording(path: &Path, seconds: usize) {
        fs::write(
            path,
            wav::tests::build(false, &[], &vec![0; 48_000 * seconds]),
        )
        .unwrap();
    }

    /// Asks for `path` until it has been looked at in this round.
    fn look(facts: &mut Facts, path: &Path, known: Option<&Arc<Entry>>) -> Option<Arc<Entry>> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut last = None;
        while !facts.has(path) {
            facts.ask(
                vec![(path.to_owned(), known.cloned())],
                &egui::Context::default(),
            );
            std::thread::sleep(Duration::from_millis(1));
            last = facts.take().pop().or(last);
            assert!(Instant::now() < deadline, "it was never read");
        }
        last
    }

    #[test]
    fn a_recording_says_its_details_and_is_read_again_only_once_it_changed() {
        let name = format!("soundcheck-facts-{}.wav", std::process::id());
        let path = std::env::temp_dir().join(name);
        recording(&path, 2);
        let mut facts = Facts::default();
        let first = look(&mut facts, &path, None).unwrap();
        let said = |entry: &Entry| {
            let mut all = Picked::none();
            all.each().into_iter().for_each(|(_, on)| *on = true);
            all.shown()
                .into_iter()
                .map(|detail| detail.of(entry).unwrap_or_default())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            said(&first),
            ["", "WAV", "48kHz", "16-bit", "1 ch", "0:02", "192 KB"]
        );
        facts.again();
        assert!(!facts.has(&path), "a new round looks again");
        let same = look(&mut facts, &path, Some(&first)).unwrap();
        assert!(Arc::ptr_eq(&first, &same), "unchanged, it is not read");
        recording(&path, 3);
        facts.again();
        let longer = look(&mut facts, &path, Some(&first)).unwrap();
        assert_eq!(said(&longer)[5..], ["0:03", "288 KB"]);
        fs::remove_file(&path).unwrap();
        facts.again();
        assert!(look(&mut facts, &path, Some(&longer)).is_none(), "gone");
    }

    #[test]
    fn a_file_that_is_no_recording_still_says_its_size() {
        let name = format!("soundcheck-facts-no-{}.wav", std::process::id());
        let path = std::env::temp_dir().join(name);
        fs::write(&path, [0; 1_234]).unwrap();
        let entry = look(&mut Facts::default(), &path, None).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(Detail::Size.of(&entry).as_deref(), Some("1 KB"));
        assert_eq!(Detail::Length.of(&entry), None);
    }
}
