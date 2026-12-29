//! Motion for the window. Each moving value has a key. `draw` asks for the value with its
//! target, and the value runs to the target over the next frames. A new target in the middle
//! of a movement needs no special code. When all values are at rest, nothing is drawn.
//!
//! Each value is a spring without overshoot: it starts softly, is fast in the middle and stops
//! softly. A movement is complete after about 6 times its `ms`.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::time::Instant;

pub struct Motion {
    /// Value, speed, last frame.
    vals: HashMap<u64, (f32, f32, u64)>,
    /// When a thing came in, and its last frame.
    born: HashMap<u64, (f32, u64)>,
    clock: f32,
    frame: u64,
    last: Instant,
    dt: f32,
    /// Something still moves after this frame.
    pub busy: bool,
    /// No motion: the review pictures, and when animations are off in Windows.
    pub still: bool,
    /// Places jump in this frame, for example while the user changes the window size.
    pub snap: bool,
    /// New things are at their place at once in this frame: the view only changed its size, for example after full screen.
    pub calm: bool,
    /// Seconds for each frame, for review pictures of a movement.
    pub fixed: Option<f32>,
}

impl Motion {
    pub fn new(still: bool) -> Motion {
        Motion { vals: HashMap::new(), born: HashMap::new(), clock: 0.0, frame: 0, last: Instant::now(), dt: 0.0, busy: false, still, snap: false, calm: false, fixed: None }
    }

    /// Start a frame.
    pub fn frame(&mut self) {
        // After a rest the time since the last frame says nothing.
        self.dt = self.fixed.unwrap_or(if self.busy { self.last.elapsed().as_secs_f32().min(0.04) } else { 0.008 });
        self.last = Instant::now();
        self.clock += self.dt;
        self.busy = false;
        self.frame += 1;
        if self.frame % 600 == 0 {
            let f = self.frame;
            self.vals.retain(|_, v| v.2 + 2 > f);
            self.born.retain(|_, v| v.1 + 2 > f);
        }
    }

    /// Seconds since the last frame.
    pub fn step(&self) -> f32 {
        self.dt
    }

    pub fn number(&self) -> u64 {
        self.frame
    }

    fn run(&mut self, key: u64, first: f32, target: f32, ms: f32, near: f32, jump: bool) -> f32 {
        // What was not in the last frame is new: it starts at `first`.
        let (old, speed) = match self.vals.get(&key) {
            Some(v) if v.2 + 1 >= self.frame => (v.0, v.1),
            _ if self.frame <= 1 || self.calm => (target, 0.0),
            _ => (first, 0.0),
        };
        let (mut v, mut s) = (target, 0.0);
        if !self.still && !jump && ms > 0.0 {
            // The exact solution for this time step, so the frame rate does not change the movement.
            let w = 1000.0 / ms;
            let (d, e) = (old - target, (-w * self.dt).exp());
            let b = speed + w * d;
            v = target + (d + b * self.dt) * e;
            s = (speed - w * b * self.dt) * e;
            if (target - v).abs() < near && s.abs() < near * w {
                (v, s) = (target, 0.0);
            } else {
                self.busy = true;
            }
        }
        self.vals.insert(key, (v, s, self.frame));
        v
    }

    #[cfg(test)]
    pub fn hash(&self, key: impl Hash) -> u64 {
        id(key)
    }

    /// The value now, for tests.
    #[cfg(test)]
    pub fn value(&self, key: impl Hash) -> f32 {
        self.vals.get(&id(key)).map_or(0.0, |v| v.0)
    }

    /// A share from 0 to 1: opacity, hover. `ms` is the time for about two thirds of the way.
    pub fn to(&mut self, key: impl Hash, first: f32, target: f32, ms: f32) -> f32 {
        self.run(id(key), first, target, ms, 0.004, false)
    }

    /// A thing comes in: 0 to 1, after `wait` ms. Things in a row come one after the other.
    /// Less than 0: it is there at once.
    pub fn enter(&mut self, key: impl Hash, wait: f32, ms: f32) -> f32 {
        self.come(id(key), wait, ms)
    }

    fn come(&mut self, key: u64, wait: f32, ms: f32) -> f32 {
        if self.still {
            return 1.0;
        }
        let at = self.born.get(&key).filter(|b| b.1 + 1 >= self.frame).map_or(if self.calm || wait < 0.0 { self.clock - 99.0 } else { self.clock }, |b| b.0);
        self.born.insert(key, (at, self.frame));
        let go = (self.clock - at) * 1000.0 >= wait;
        self.busy |= !go;
        self.run(id((key, "enter")), if wait < 0.0 { 1.0 } else { 0.0 }, go as u32 as f32, ms, 0.004, false)
    }

    pub fn on(&mut self, key: impl Hash, on: bool, ms: f32) -> f32 {
        self.to(key, 0.0, on as u32 as f32, ms)
    }

    /// A place or size in pixels. New things start at their place.
    pub fn px(&mut self, key: impl Hash, target: f32, ms: f32) -> f32 {
        self.run(id(key), target, target, ms, 0.2, self.snap)
    }
}

/// A small hash (FNV) for the keys.
struct Small(u64);

impl Hasher for Small {
    #[inline(never)]
    fn write(&mut self, b: &[u8]) {
        for x in b {
            self.0 = (self.0 ^ *x as u64).wrapping_mul(0x100000001b3);
        }
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

fn id(key: impl Hash) -> u64 {
    let mut h = Small(0xcbf29ce484222325);
    key.hash(&mut h);
    h.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_and_stops() {
        let mut m = Motion::new(false);
        m.fixed = Some(0.016);
        m.frame();
        assert_eq!(m.on("a", false, 50.0), 0.0);
        let (mut last, mut n) = (0.0, 0);
        loop {
            m.frame();
            let v = m.on("a", true, 50.0);
            assert!(v > last || v == 1.0);
            (last, n) = (v, n + 1);
            if !m.busy {
                break;
            }
        }
        assert!(last == 1.0 && n > 5 && n < 50, "{n} frames");
        // Soft start: the second step is larger than the first one.
        let mut m2 = Motion::new(false);
        m2.fixed = Some(0.008);
        m2.frame();
        m2.on("b", false, 80.0);
        let v: Vec<f32> = (0..3).map(|_| { m2.frame(); m2.on("b", true, 80.0) }).collect();
        assert!(v[1] - v[0] > v[0], "{v:?}");
        m2.frame();
        assert_eq!(m2.enter("c", 20.0, 80.0), 0.0);
        m2.frame();
        assert!(m2.enter("c", 20.0, 80.0) == 0.0 && m2.busy);
        for _ in 0..3 {
            m2.frame();
            m2.enter("c", 20.0, 80.0);
        }
        assert!(m2.enter("c", 20.0, 80.0) > 0.0);
        m.still = true;
        m.frame();
        assert!(m.on("a", false, 50.0) == 0.0 && !m.busy);
    }
}
