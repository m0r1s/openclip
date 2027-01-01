//! The replay buffer: the last N seconds of encoded video, in RAM or in a temporary file.

use crate::mp4::Frame;
use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use crate::queue::{channel, Receiver};
use std::sync::{Arc, Condvar, Mutex};

/// The bytes of one frame.
#[derive(Clone)]
pub enum Data {
    Ram(Arc<[u8]>),
    /// The block, the place in the block and the length.
    Disk(Arc<Block>, u32, u32),
}

impl<T: Into<Arc<[u8]>>> From<T> for Data {
    fn from(d: T) -> Data {
        Data::Ram(d.into())
    }
}

impl Data {
    pub fn len(&self) -> usize {
        match self {
            Data::Ram(d) => d.len(),
            Data::Disk(_, _, n) => *n as usize,
        }
    }

    pub fn read(&self) -> io::Result<Cow<'_, [u8]>> {
        match self {
            Data::Ram(d) => Ok(Cow::from(&d[..])),
            Data::Disk(b, at, n) => {
                let mut v = vec![0; *n as usize];
                b.store.read(b.at + *at as u64, &mut v)?;
                Ok(v.into())
            }
        }
    }
}

/// A frame of this size for tests, without the data.
#[cfg(test)]
pub fn large(store: &Arc<Store>, size: u32) -> Data {
    Data::Disk(Arc::new(Block { store: store.clone(), at: 0 }), 0, size)
}

/// A temporary file. Windows removes it when the program ends, also after a crash.
pub struct Store {
    file: File,
    /// The used parts: start and end, in order.
    used: Mutex<Vec<(u64, u64)>>,
}

/// A part of the file. It is free again when no frame needs it.
pub struct Block {
    store: Arc<Store>,
    at: u64,
}

impl Drop for Block {
    fn drop(&mut self) {
        self.store.used.lock().unwrap().retain(|u| u.0 != self.at);
    }
}

impl Store {
    pub fn new() -> io::Result<Arc<Store>> {
        const TEMPORARY: u32 = 0x100;
        const DELETE_ON_CLOSE: u32 = 0x0400_0000;
        static NR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let nr = NR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("openclip-replay-{}-{nr}.tmp", std::process::id()));
        // No other program can open it.
        let file = File::options().read(true).write(true).create(true).truncate(true).share_mode(0).attributes(TEMPORARY).custom_flags(DELETE_ON_CLOSE).open(path)?;
        Ok(Arc::new(Store { file, used: Default::default() }))
    }

    fn read(&self, mut at: u64, mut v: &mut [u8]) -> io::Result<()> {
        while !v.is_empty() {
            let n = self.file.seek_read(v, at)?;
            if n == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            (at, v) = (at + n as u64, &mut v[n..]);
        }
        Ok(())
    }

    /// Write one block into the first gap that is large enough.
    fn write(self: &Arc<Store>, mut v: &[u8]) -> io::Result<Arc<Block>> {
        let n = v.len() as u64;
        let block = {
            let mut used = self.used.lock().unwrap();
            let (mut at, mut i) = (0, 0);
            while i < used.len() && used[i].0 - at < n {
                at = used[i].1;
                i += 1;
            }
            used.insert(i, (at, at + n));
            Arc::new(Block { store: self.clone(), at })
        };
        let mut at = block.at;
        while !v.is_empty() {
            let k = self.file.seek_write(v, at)?;
            if k == 0 {
                return Err(ErrorKind::WriteZero.into());
            }
            (at, v) = (at + k as u64, &v[k..]);
        }
        Ok(block)
    }
}

/// Frames for the disk: the number of the first one, and all frames up to the next keyframe.
type Part = (u64, Vec<Arc<[u8]>>);

/// Writes to the file. Its own thread, so a slow disk never stops the recording: the frames stay in RAM until then.
struct Writer {
    todo: Arc<Queue>,
    done: Receiver<(u64, Arc<Block>)>,
}

#[derive(Default)]
struct Queue {
    /// The parts, and true for the end.
    parts: Mutex<(VecDeque<Part>, bool)>,
    news: Condvar,
}

impl Queue {
    /// A disk that is too slow must not fill the RAM: the parts before frame `oldest` are not in the replay any more.
    fn add(&self, part: Part, oldest: u64) {
        let mut p = self.parts.lock().unwrap();
        p.0.retain(|x| x.0 >= oldest);
        p.0.push_back(part);
        self.news.notify_one();
    }

    fn next(&self) -> Option<Part> {
        let mut p = self.news.wait_while(self.parts.lock().unwrap(), |p| p.0.is_empty() && !p.1).unwrap();
        if p.1 { None } else { p.0.pop_front() }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.todo.parts.lock().unwrap().1 = true;
        self.todo.news.notify_one();
    }
}

impl Writer {
    fn new(store: Arc<Store>) -> Writer {
        let todo = Arc::new(Queue::default());
        let parts = todo.clone();
        let (tell, done) = channel();
        crate::go(move || {
            let (mut v, mut bad) = (vec![], false);
            while let Some((first, frames)) = parts.next() {
                v.clear();
                frames.iter().for_each(|f| v.extend_from_slice(f));
                drop(frames);
                // After an error (disk full) these frames stay in RAM. The next ones try again.
                match store.write(&v) {
                    Ok(b) => {
                        bad = false;
                        let _ = tell.send((first, b));
                    }
                    // One line for all errors in a row.
                    Err(e) => {
                        if !std::mem::replace(&mut bad, true) {
                            crate::log::fault(format!("The replay cannot be written to the disk, so it stays in RAM: {e}"));
                        }
                    }
                }
            }
        });
        Writer { todo, done }
    }
}

pub struct Ring {
    frames: VecDeque<Frame>,
    /// Frame numbers of the keyframes in `frames`.
    keys: VecDeque<u64>,
    max_frames: u64,
    pub bytes: usize,
    /// How much of `bytes` is in RAM.
    pub ram: usize,
    /// No frame is older than this number.
    pub from: u64,
    writer: Option<Writer>,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
    /// Only HEVC has it.
    pub vps: Vec<u8>,
}

impl Ring {
    pub fn new(max_frames: u64) -> Self {
        Ring { frames: VecDeque::new(), keys: VecDeque::new(), max_frames, bytes: 0, ram: 0, from: 0, writer: None, sps: Vec::new(), pps: Vec::new(), vps: Vec::new() }
    }

    /// Keep the frames in this file. Only the newest seconds are in RAM.
    pub fn on_disk(max_frames: u64, store: Arc<Store>) -> Self {
        Ring { writer: Some(Writer::new(store)), ..Ring::new(max_frames) }
    }

    fn at(&self, index: u64) -> usize {
        self.frames.partition_point(|f| f.index < index)
    }

    /// The frames that are in the file now leave the RAM. Then the frames since the last keyframe go to the writer.
    fn to_disk(&mut self) {
        let Some(w) = &self.writer else { return };
        while let Ok((first, block)) = w.done.try_recv() {
            let i = self.at(first);
            let mut at = 0;
            // The buffer can have dropped them in the meantime.
            for (n, f) in self.frames.iter_mut().skip(i).enumerate() {
                if (n == 0 && f.index != first) || (n > 0 && f.key) {
                    break;
                }
                let len = f.data.len() as u32;
                f.data = Data::Disk(block.clone(), at, len);
                at += len;
                self.ram -= len as usize;
            }
        }
        if let Some(first) = self.keys.back().copied() {
            let ram = |f: &Frame| if let Data::Ram(d) = &f.data { d.clone() } else { unreachable!("new frames are in RAM") };
            w.todo.add((first, self.frames.iter().skip(self.at(first)).map(ram).collect()), self.keys[0]);
        }
    }

    pub fn push(&mut self, f: Frame) {
        // A clip must start with a keyframe. Thus drop frames before the first keyframe.
        if (self.keys.is_empty() && !f.key) || f.index < self.from {
            return;
        }
        if f.key {
            self.to_disk();
            self.keys.push_back(f.index);
        }
        let newest = f.index;
        self.bytes += f.data.len();
        self.ram += f.data.len();
        self.frames.push_back(f);
        // Keep the newest keyframe that is at or before the clip start. Drop all before it.
        let first_wanted = (newest + 1).saturating_sub(self.max_frames);
        while self.keys.len() >= 2 && self.keys[1] <= first_wanted {
            let stop = self.keys[1];
            while self.frames.front().map_or(false, |x| x.index < stop) {
                let old = self.frames.pop_front().unwrap();
                self.bytes -= old.data.len();
                if let Data::Ram(d) = &old.data {
                    self.ram -= d.len();
                }
            }
            self.keys.pop_front();
        }
    }

    /// Copy of the frame list from the last keyframe at or before frame `from`. The frame data is shared, not copied.
    pub fn snapshot(&self, from: u64) -> Vec<Frame> {
        let key = self.keys.iter().rev().find(|k| **k <= from).or(self.keys.front()).copied().unwrap_or(0);
        self.frames.iter().filter(|f| f.index >= key).cloned().collect()
    }

    /// The frame number of the newest keyframe.
    pub fn newest_key(&self) -> Option<u64> {
        self.keys.back().copied()
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Forget all frames before frame `n`, also those that the encoder gives later.
    pub fn begin(&mut self, n: u64) {
        self.frames.clear();
        self.keys.clear();
        (self.bytes, self.ram, self.from) = (0, 0, n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 30 seconds with 12 Mbit/s and a keyframe every two seconds: how much stays in RAM.
    #[test]
    fn disk_needs_little_ram() {
        let mut b = Ring::on_disk(1800, Store::new().unwrap());
        let mut most = 0;
        for i in 0..3600u64 {
            b.push(Frame { data: vec![i as u8; 25_000].into(), key: i % 120 == 0, index: i });
            if i % 120 == 0 {
                // 2 seconds in the program. A busy PC needs more than a few ms for 3 MB.
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            most = most.max(if i > 1800 { b.ram } else { 0 });
        }
        println!("{} MB of video, at most {} MB in RAM", b.bytes / 1_000_000, most / 1_000_000);
        assert!(most * 5 < b.bytes);
    }

    /// Parts that wait for a slow disk go away together with the replay.
    #[test]
    fn slow_disk() {
        let q = Queue::default();
        for i in 0..50u64 {
            q.add((i * 120, vec![]), (i * 120).saturating_sub(600));
        }
        assert_eq!(q.parts.lock().unwrap().0.iter().map(|p| p.0).collect::<Vec<_>>(), [5280, 5400, 5520, 5640, 5760, 5880]);
        assert_eq!(q.next().map(|p| p.0), Some(5280));
        q.parts.lock().unwrap().1 = true;
        assert!(q.next().is_none());
    }

    /// The ring on the disk gives the same bytes as the one in RAM, also for a clip that is saved while
    /// the ring goes on. The file does not grow for ever.
    #[test]
    fn disk_is_the_same_as_ram() {
        let store = Store::new().unwrap();
        let (mut a, mut b) = (Ring::new(600), Ring::on_disk(600, store.clone()));
        let mut r = 1u32;
        let (mut clip, mut clip_ram) = (vec![], vec![]);
        for i in 0..6000u64 {
            r = r.wrapping_mul(1664525).wrapping_add(1013904223);
            let key = i % 120 == 0;
            let d: Vec<u8> = (0..if key { 90_000 } else { 200 + r % 9000 }).map(|k| (k ^ r) as u8).collect();
            if i == 3240 {
                // The next keyframe asks what is on the disk. A busy PC needs more than the few ms below.
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            a.push(Frame { data: d.clone().into(), key, index: i });
            b.push(Frame { data: d.into(), key, index: i });
            if key {
                std::thread::sleep(std::time::Duration::from_millis(3));
            }
            assert_eq!(a.bytes, b.bytes);
            if i == 3333 {
                clip = b.snapshot(3000);
                assert!(clip.iter().any(|f| matches!(f.data, Data::Disk(..))));
                assert!(b.ram < b.bytes / 2, "{} of {} bytes in RAM", b.ram, b.bytes);
                clip_ram = a.snapshot(3000);
            }
        }
        let same = |a: &[Frame], b: &[Frame]| a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.index == b.index && a.data.read().unwrap() == b.data.read().unwrap());
        assert!(same(&a.snapshot(0), &b.snapshot(0)));
        // The old clip still has its own bytes, although the ring wrote much more since then.
        assert!(clip[0].index == 3000 && same(&clip_ram, &clip));
        let size = store.file.metadata().unwrap().len();
        println!("ring {} bytes, file {size} bytes, in RAM {}", b.bytes, b.ram);
        assert!(size < b.bytes as u64 * 3);
        // No frame needs the file: all of it is free.
        drop((b, clip));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(store.used.lock().unwrap().is_empty());
    }
}
