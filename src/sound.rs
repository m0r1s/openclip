//! Two short sounds: a clip was saved, and a clip was not saved. They are calculated here, so there is no sound file.
//! The popup process plays them. The recorder itself loads nothing for them.

use windows::core::PCWSTR;
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT, SND_SYNC};

const RATE: usize = 48_000;

/// Start in seconds, pitch in Hz, time until the note is quiet.
type Note = (f32, f32, f32);

/// Two light notes that go up: it worked.
const SAVED: [Note; 2] = [(0.0, 659.3, 0.075), (0.080, 987.8, 0.120)];
/// Two low notes that go down: it did not work.
const FAILED: [Note; 2] = [(0.0, 311.1, 0.080), (0.130, 207.7, 0.150)];

fn samples(notes: &[Note]) -> Vec<i16> {
    let end = notes.iter().map(|n| n.0 + 5.5 * n.2).fold(0.0, f32::max);
    let mut v = vec![0f32; (end * RATE as f32) as usize];
    for (at, hz, long) in notes {
        for (i, s) in v.iter_mut().enumerate().skip((at * RATE as f32) as usize) {
            let t = i as f32 / RATE as f32 - at;
            // Like a small wooden bar: the high parts are gone sooner. A soft start, so there is no click.
            let part = |k: f32, loud: f32, fast: f32| loud * (std::f32::consts::TAU * hz * k * t).sin() * (-t * fast / long).exp();
            *s += (t / 0.003).min(1.0) * (part(1.0, 1.0, 1.0) + part(2.0, 0.22, 2.2) + part(3.9, 0.16, 5.0));
        }
    }
    let top = v.iter().fold(0f32, |a, b| a.max(b.abs()));
    let n = v.len();
    // The end goes to zero.
    v.iter().enumerate().map(|(i, s)| (s / top * 0.34 * ((n - i) as f32 / 480.0).min(1.0) * 32767.0) as i16).collect()
}

/// A complete WAV file, one channel.
fn wav(ok: bool) -> Vec<u8> {
    let data: Vec<u8> = samples(if ok { &SAVED } else { &FAILED }).iter().flat_map(|s| s.to_le_bytes()).collect();
    let n = data.len() as u32;
    let rate = RATE as u32;
    // One channel, 16 bit
    [&b"RIFF"[..], &(36 + n).to_le_bytes(), b"WAVEfmt \x10\0\0\0\x01\0\x01\0", &rate.to_le_bytes(), &(rate * 2).to_le_bytes(), b"\x02\0\x10\0data", &n.to_le_bytes(), &data].concat()
}

/// `wait`: return when the sound is over. Else it plays while the popup is there.
pub fn play(ok: bool, wait: bool) {
    // Windows reads the memory until the end of the sound. The process is short, so nobody frees it.
    let f: &'static [u8] = Box::leak(wav(ok).into_boxed_slice());
    unsafe {
        let _ = PlaySoundW(PCWSTR(f.as_ptr() as *const u16), None, SND_MEMORY | SND_NODEFAULT | if wait { SND_SYNC } else { SND_ASYNC });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Short, not too loud, quiet at both ends. Nothing is played. `OPENCLIP_SOUNDS` = folder for the two files.
    #[test]
    fn sounds() {
        for (ok, name) in [(true, "saved.wav"), (false, "failed.wav")] {
            let s = samples(if ok { &SAVED } else { &FAILED });
            let top = s.iter().map(|v| v.unsigned_abs()).max().unwrap();
            println!("{name}: {} ms, top {top}", s.len() * 1000 / RATE);
            assert!(s.len() < RATE && (10_000..12_000).contains(&top));
            assert!(s[0].abs() < 50 && s[s.len() - 1].abs() < 50);
            let f = wav(ok);
            assert_eq!(f.len(), 44 + s.len() * 2);
            if let Ok(d) = std::env::var("OPENCLIP_SOUNDS") {
                std::fs::write(std::path::Path::new(&d).join(name), f).unwrap();
            }
        }
    }
}
