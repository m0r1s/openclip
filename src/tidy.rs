//! The storage limit: when all clips need more than the user wants, the oldest ones go to the recycle bin.
//! It is its own process (`openclip.exe --tidy`) after a save, so the recorder does not wait for the disk.

use crate::media::{self, Clip};
use crate::settings::Settings;
use std::path::{Path, PathBuf};

pub const LIMITS: [(u32, &str); 5] = [(0, "Off"), (20, "20 GB"), (50, "50 GB"), (100, "100 GB"), (250, "250 GB")];

/// Only files that OpenClip made can go: the folder can have other videos too.
fn ours(p: &Path) -> bool {
    // A drive without NTFS has no labels. The file itself tells it too.
    crate::games::label(p).is_some() || crate::cut::is_ours(p)
}

/// New files stay: a recording of an hour must not go because of the next clip.
const NEW: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// The clips that must go for this limit in bytes, the oldest first. `clips` has the newest one first.
/// The favorites and the newest clip always stay. Only the files in `ours` count: nobody can make room with the others.
pub fn too_much(clips: &[Clip], limit: u64, ours: &dyn Fn(&Path) -> bool, stays: &dyn Fn(&Path) -> bool) -> Vec<PathBuf> {
    let sum = |v: &[&Clip]| v.iter().map(|c| c.bytes).sum::<u64>();
    let mut clips: Vec<&Clip> = clips.iter().collect();
    let mut out = vec![];
    // It takes time to look into each file, and most of the time it is not necessary.
    if sum(&clips) > limit {
        clips.retain(|c| ours(&c.path));
    }
    let mut used = sum(&clips);
    for c in clips.iter().skip(1).rev() {
        if used <= limit {
            break;
        }
        if !stays(&c.path) {
            used -= c.bytes;
            out.push(c.path.clone());
        }
    }
    out
}

fn is_new(clips: &[Clip], p: &Path) -> bool {
    // A time in the future gives an error. Such a file counts as new.
    clips.iter().any(|c| c.path == p && c.time.elapsed().map_or(true, |t| t < NEW))
}

/// The same for the clips folder as it is now. `gb` = 0: there is no limit.
pub fn list(clips: &[Clip], gb: u32, is_favorite: &dyn Fn(&Path) -> bool) -> Vec<PathBuf> {
    if gb == 0 {
        return vec![];
    }
    too_much(clips, gb as u64 * 1_000_000_000, &ours, &|p| is_favorite(p) || is_new(clips, p))
}

pub fn run() {
    let s = Settings::load();
    // Without the list of the favorites nothing goes. No file means that there are none.
    let favorites: Vec<PathBuf> = match crate::settings::read_text(&Settings::favorites_path()) {
        Ok(t) => t.lines().map(PathBuf::from).collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
        Err(e) => return crate::log::fault(format!("The list of favorites cannot be read, so nothing is deleted: {e}")),
    };
    // The same folder can come with other cases of its letters.
    let same = |a: &Path, b: &Path| a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase();
    let l = list(&media::scan(&s.folder), s.limit_gb, &|p| favorites.iter().any(|f| same(f, p)));
    if !l.is_empty() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
            crate::log::note(format!("Storage limit of {} GB: {} of {} clips went to the recycle bin", s.limit_gb, media::recycle(&l, true).0.len(), l.len()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn the_oldest_go_first() {
        let clip = |i: u64, bytes: u64| Clip { path: format!("{i}.mp4").into(), time: SystemTime::UNIX_EPOCH + Duration::from_secs(100 - i), bytes, len: None, game: None };
        // 0 is the newest.
        let clips = [clip(0, 50), clip(1, 10), clip(2, 10), clip(3, 10), clip(4, 10)];
        let names = |limit: u64, stays: &[&str]| -> Vec<String> {
            too_much(&clips, limit, &|p| p != Path::new("foreign.mp4"), &|p| stays.iter().any(|s| Path::new(s) == p)).iter().map(|p| p.display().to_string()).collect()
        };
        assert!(names(90, &[]).is_empty());
        assert_eq!(names(89, &[]), ["4.mp4"]);
        assert_eq!(names(70, &[]), ["4.mp4", "3.mp4"]);
        // Videos of other programs do not push the clips out.
        let mixed = [clip(0, 50), Clip { path: "foreign.mp4".into(), ..clip(1, 900) }, clip(2, 10), clip(3, 10)];
        let gone = |limit| too_much(&mixed, limit, &|p| p != Path::new("foreign.mp4"), &|_| false).len();
        assert_eq!((gone(70), gone(60)), (0, 1));
        // Favorites stay, and the next ones go.
        assert_eq!(names(70, &["4.mp4"]), ["3.mp4", "2.mp4"]);
        // The newest clip stays, also when it is larger than the limit.
        assert_eq!(names(1, &["2.mp4"]), ["4.mp4", "3.mp4", "1.mp4"]);
        // Files of the last 24 hours stay.
        let now = SystemTime::now();
        let young = [Clip { time: now - Duration::from_secs(3600), ..clip(0, 10) }, Clip { time: now - Duration::from_secs(90_000), ..clip(1, 10) }, Clip { time: now + Duration::from_secs(900), ..clip(2, 10) }];
        assert_eq!([0, 1, 2].map(|i| is_new(&young, &young[i].path)), [true, false, true]);
        assert!(too_much(&[], 1, &|_| true, &|_| false).is_empty() && list(&clips, 0, &|_| false).is_empty());
    }
}
