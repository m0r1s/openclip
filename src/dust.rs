//! A deleted clip turns to dust. Its picture is cut into grains, and the wind takes them away
//! from the right side to the left. The grains are drawn into one bitmap by the CPU: that is
//! much less work than thousands of draw calls.

use crate::gfx::{Canvas, R};
use crate::num::Within;

/// At most this many grains. For more pixels, one grain is a square of 2, 3... pixels.
const MOST: f32 = 420_000.0;
/// Seconds from the first grain that leaves until the last one leaves, and the life of a grain.
const FRONT: f32 = 0.70;
const LIFE: f32 = 0.70;
/// The picture is complete for a moment, until the question is gone from the screen.
const WAIT: f32 = 0.10;
const END: f32 = WAIT + FRONT + 0.05 + LIFE;
const SOFT: f32 = 0.15;

/// A picture on the window: BGRA with multiplied alpha, and its place in pixels.
pub struct Piece {
    pub px: Vec<u8>,
    pub w: usize,
    pub h: usize,
    pub x: f32,
    pub y: f32,
}

struct Grain {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    at: f32,
    life: f32,
    col: [u8; 4],
}

pub struct Dust {
    grains: Vec<Grain>,
    buf: Vec<u8>,
    w: usize,
    h: usize,
    /// Place of the bitmap on the window in pixels, and pixels per grain.
    x: f32,
    y: f32,
    cell: f32,
    scale: f32,
    pub t: f32,
}

fn random(x: i32, y: i32, seed: u32) -> f32 {
    let mut h = (x as u32).wrapping_mul(0x9e37_79b1) ^ (y as u32).wrapping_mul(0x85eb_ca77) ^ seed.wrapping_mul(0xc2b2_ae3d);
    h = (h ^ (h >> 15)).wrapping_mul(0x2c1b_3c6d);
    h = (h ^ (h >> 12)).wrapping_mul(0x297a_2d39);
    (h ^ (h >> 15)) as f32 / u32::MAX as f32
}

/// Soft noise from 0 to 1. Neighbours get nearly the same value, so grains fly in clouds.
fn noise(x: f32, y: f32, seed: u32) -> f32 {
    let (i, j) = (x.floor(), y.floor());
    let s = |t: f32| t * t * (3.0 - 2.0 * t);
    let (u, v, i, j) = (s(x - i), s(y - j), i as i32, j as i32);
    let row = |j: i32| random(i, j, seed) * (1.0 - u) + random(i + 1, j, seed) * u;
    row(j) * (1.0 - v) + row(j + 1) * v
}

impl Dust {
    /// `win` is the size of the window, and `keep` the part of it where the pictures are visible, all in pixels.
    pub fn new(pieces: Vec<Piece>, win: (f32, f32), keep: R, scale: f32) -> Option<Dust> {
        let all: f32 = pieces.iter().map(|p| (p.w * p.h) as f32).sum();
        if all <= 0.0 {
            return None;
        }
        let cell = (all / MOST).sqrt().ceil().max(1.0);
        // The grains need room around the pictures, most of it where the wind goes.
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in &pieces {
            (x0, y0) = (x0.min(p.x), y0.min(p.y));
            (x1, y1) = (x1.max(p.x + p.w as f32), y1.max(p.y + p.h as f32));
        }
        let x0 = (x0 - 60.0 * scale).max(0.0).floor();
        let y0 = (y0 - 220.0 * scale).max(0.0).floor();
        let x1 = (x1 + 330.0 * scale).min(win.0);
        let y1 = (y1 + 90.0 * scale).min(win.1);
        let (w, h) = (((x1 - x0) / cell).ceil().max(1.0) as usize, ((y1 - y0) / cell).ceil().max(1.0) as usize);
        let mut grains = Vec::with_capacity((all / (cell * cell)) as usize);
        let step = cell as usize;
        for (n, p) in pieces.iter().enumerate() {
            let seed = n as u32 * 7 + 1;
            for j in (0..p.h).step_by(step) {
                for i in (0..p.w).step_by(step) {
                    // The middle of the square gives the colour.
                    let at = ((j + step / 2).min(p.h - 1) * p.w + (i + step / 2).min(p.w - 1)) * 4;
                    let col = [p.px[at], p.px[at + 1], p.px[at + 2], p.px[at + 3]];
                    let (x, y) = (p.x + i as f32, p.y + j as f32);
                    if col[3] > 0 && keep.has(x, y) {
                        let (a, b) = (i as f32 / scale, j as f32 / scale);
                        let r = random(i as i32, j as i32, seed);
                        let q = random(i as i32, j as i32, seed + 1);
                        // Large and small holes: the edge of the picture is torn, not straight.
                        let torn = 0.65 * noise(a / 34.0, b / 34.0, seed + 2) + 0.35 * noise(a / 9.0, b / 9.0, seed + 3);
                        let way = 0.82 * (1.0 - i as f32 / p.w as f32) + 0.18 * (j as f32 / p.h as f32);
                        let turn = -0.42 + 1.9 * (noise(a / 46.0, b / 46.0, seed + 4) - 0.5) + 0.5 * (r - 0.5);
                        let fast = (70.0 + 210.0 * q * q + 90.0 * noise(a / 20.0, b / 20.0, seed + 5)) * scale / cell;
                        grains.push(Grain {
                            x: (x - x0) / cell,
                            y: (y - y0) / cell,
                            vx: turn.cos() * fast,
                            vy: turn.sin() * fast,
                            at: WAIT + FRONT * (0.70 * way + 0.30 * torn) + 0.05 * r,
                            life: LIFE * (0.55 + 0.45 * q),
                            col,
                        });
                    }
                }
            }
        }
        (!grains.is_empty()).then(|| Dust { grains, buf: vec![0; w * h * 4], w, h, x: x0, y: y0, cell, scale, t: 0.0 })
    }

    pub fn ends(&self) -> bool {
        self.t >= END
    }

    /// One step back in time, for "Undo": the grains fly together again. False when the picture is complete.
    pub fn back(&mut self, dt: f32) -> bool {
        self.t = self.t.min(END) - 1.5 * dt;
        self.t > -SOFT
    }

    /// The complete picture goes softly over to the real one below.
    pub fn shown(&self) -> f32 {
        (1.0 + self.t / SOFT).within(0.0, 1.0)
    }

    /// Until "Undo" the grains wait. They need no bitmap.
    pub fn rest(&mut self) {
        self.buf = Vec::new();
    }

    /// The dust `t` seconds after its start.
    fn fill(&mut self) {
        self.buf.clear();
        self.buf.resize(self.w * self.h * 4, 0);
        let (w, h, t) = (self.w, self.h, self.t);
        // First what is still complete, then what flies over it.
        for g in self.grains.iter().filter(|g| g.at >= t) {
            let (x, y) = (g.x as usize, g.y as usize);
            if x < w && y < h {
                let i = (y * w + x) * 4;
                self.buf[i..i + 4].copy_from_slice(&g.col);
            }
        }
        for g in &self.grains {
            let u = (t - g.at) / g.life;
            if u <= 0.0 || u >= 1.0 {
                continue;
            }
            // Slowly away from its place, then faster with the wind.
            let go = u * (0.25 + 0.75 * u);
            let (x, y) = (g.x + g.vx * go, g.y + g.vy * go);
            if x < 0.0 || y < 0.0 || x >= w as f32 || y >= h as f32 {
                continue;
            }
            let k = ((1.0 - u * u) * 256.0) as u32;
            let i = (y as usize * w + x as usize) * 4;
            let under = 255 - (g.col[3] as u32 * k >> 8);
            for (b, c) in self.buf[i..i + 4].iter_mut().zip(g.col) {
                *b = ((c as u32 * k >> 8) + *b as u32 * under / 255).min(255) as u8;
            }
        }
    }

    pub unsafe fn draw(&mut self, c: &Canvas) {
        self.fill();
        let k = self.cell / self.scale;
        let b = R { x: self.x / self.scale, y: self.y / self.scale, w: self.w as f32 * k, h: self.h as f32 * k };
        c.pixels(&self.buf, self.w, self.h, b);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All grains are at their place at the start, and none is left at the end.
    #[test]
    fn complete_then_gone() {
        let p = Piece { px: vec![200; 60 * 40 * 4], w: 60, h: 40, x: 100.0, y: 80.0 };
        let win = (800.0, 600.0);
        let mut d = Dust::new(vec![p], win, R { x: 0.0, y: 0.0, w: 800.0, h: 600.0 }, 1.0).unwrap();
        let sum = |d: &mut Dust, t: f32| {
            d.t = t;
            d.fill();
            d.buf.chunks_exact(4).filter(|p| p[3] > 0).count()
        };
        assert_eq!(sum(&mut d, 0.0), 60 * 40);
        assert!((100..2400).contains(&sum(&mut d, 0.6)));
        assert_eq!(sum(&mut d, END), 0);
        assert!(d.ends());
        // And back again.
        d.rest();
        while d.back(0.01) {}
        let t = d.t;
        assert_eq!((sum(&mut d, t), d.shown()), (60 * 40, 0.0));
    }
}
