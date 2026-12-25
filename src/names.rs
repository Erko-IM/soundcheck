//! Which names a folder already has, asked for thousands of files at a time
//! while the window waits: a memory card goes through its whole list of files
//! for each name it is asked about, so with thousands there, asking for each
//! would hold the window up on every letter typed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::explorer::folded;

/// The names in the folders asked about, each folder read once.
#[derive(Default)]
pub struct Names(HashMap<PathBuf, Option<HashSet<String>>>);

impl Names {
    /// Whether the disk may have something at `path`: false only where it
    /// surely has nothing, and otherwise worth asking it.
    pub fn may_have(&mut self, path: &Path) -> bool {
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
            return true;
        };
        if !self.0.contains_key(dir) {
            self.0.insert(dir.to_owned(), list(dir));
        }
        match self.0.get(dir) {
            Some(Some(names)) => names.contains(&loosely(&name.to_string_lossy())),
            _ => true,
        }
    }
}

/// The names in `dir`, or none where it cannot be read whole.
fn list(dir: &Path) -> Option<HashSet<String>> {
    std::fs::read_dir(dir)
        .ok()?
        .map(|entry| Some(loosely(&entry.ok()?.file_name().to_string_lossy())))
        .collect()
}

/// `name` with any two names a disk takes for one made the same. Most ignore
/// case, and a Mac's how an accent is written; the letters that share a
/// capital, as σ and ς do, are one only by way of it.
fn loosely(name: &str) -> String {
    folded(&name.to_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_free_only_where_no_disk_would_take_it_for_one_there() {
        let dir = std::env::temp_dir().join(format!("soundcheck-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["Kõiv.wav", "οδος.wav", "STRASSE.wav", ".hidden"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        let mut names = Names::default();
        for there in [
            "Kõiv.wav",
            "KÕIV.WAV",
            "Ko\u{303}iv.wav",
            "ΟΔΟΣ.wav",
            "οδοσ.wav",
            "straße.wav",
            ".hidden",
        ] {
            assert!(names.may_have(&dir.join(there)), "{there}");
        }
        for free in ["Koiv.wav", "Kõiv 2.wav", "Kõiv.flac", "hidden"] {
            assert!(!names.may_have(&dir.join(free)), "{free}");
        }
        // Nothing is known of a folder that cannot be read.
        assert!(names.may_have(&dir.join("not there").join("a.wav")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
