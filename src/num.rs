//! Decimal numbers. The standard library can read and print each number exactly, and needs 35 KB in the program for it.
//! That code comes back with one use of `parse::<f32>()`, `{:.1}` on a plain f32 or f64, or `clamp` on them.
use std::fmt::{Display, Formatter, Result, Write};

/// Read a number such as "12", "-1.5" or ".25".
pub fn read(t: &str) -> Option<f64> {
    let (sign, t) = match t.strip_prefix('-') {
        Some(t) => (-1.0, t),
        None => (1.0, t.strip_prefix('+').unwrap_or(t)),
    };
    let (mut n, mut parts, mut dot, mut any) = (0f64, 1f64, false, false);
    for b in t.bytes() {
        match b {
            b'.' if !dot => dot = true,
            b'0'..=b'9' => {
                any = true;
                // More places than that change nothing.
                if !dot || parts < 1e15 {
                    n = n * 10.0 + (b - b'0') as f64;
                    parts *= if dot { 10.0 } else { 1.0 };
                }
            }
            _ => return None,
        }
    }
    any.then_some(sign * n / parts)
}

/// Prints a number with the places that the format asks for: `{:.1}`. Without a wish it has none.
pub struct F(pub f64);

impl Display for F {
    fn fmt(&self, f: &mut Formatter) -> Result {
        let places = f.precision().unwrap_or(0);
        let parts = 10u64.pow(places as u32);
        let v = (self.0.abs() * parts as f64).round() as u64;
        if self.0 < 0.0 && v > 0 {
            f.write_char('-')?;
        }
        write!(f, "{}", v / parts)?;
        if places > 0 {
            write!(f, ".{:0places$}", v % parts)?;
        }
        Ok(())
    }
}

/// `clamp` for f32 and f64. The one of the standard library has an error text that prints the numbers.
pub trait Within {
    fn within(self, least: Self, most: Self) -> Self;
}

impl Within for f32 {
    fn within(self, least: f32, most: f32) -> f32 {
        self.max(least).min(most)
    }
}

impl Within for f64 {
    fn within(self, least: f64, most: f64) -> f64 {
        self.max(least).min(most)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_as_the_library() {
        // Each number in the drawings of the icons.
        let mut n = 0;
        for w in include_str!("icons.rs").split(|c: char| !matches!(c, '0'..='9' | '.' | '-')) {
            if let Ok(v) = w.parse::<f32>() {
                assert_eq!(read(w).unwrap() as f32, v, "{w}");
                n += 1;
            }
        }
        assert!(n > 2000, "{n}");
        for w in ["0", "+5", "5.", ".5", "-0.125", "123456789012"] {
            assert_eq!(read(w), w.parse().ok(), "{w}");
        }
        assert!((read("0.33333333333333333333333333").unwrap() - 1.0 / 3.0).abs() < 1e-14);
        for w in ["", ".", "-", "1.2.3", "a", "1a", "1e5", "--1", "1 "] {
            assert_eq!(read(w), None, "{w}");
        }
        for i in 0..100_000u64 {
            let v = (i * 7919 % 1_000_003) as f64 / 997.0 - 300.0;
            let zero = |t: String| if t.trim_start_matches(['-', '0', '.']).is_empty() { t.replace('-', "") } else { t };
            assert_eq!(format!("{:.0} {:.1}", F(v), F(v)), format!("{} {}", zero(format!("{v:.0}")), zero(format!("{v:.1}"))));
            assert_eq!(format!("{:.2}", F(v)), zero(format!("{v:.2}")));
        }
    }
}
