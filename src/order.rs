//! Put lists in order. The sort of the standard library is 4 KB in the program for each kind of list, this one is there once.

/// The places of `n` things in order. Things that are equal keep their order.
#[inline(never)]
pub fn places(n: usize, less: &dyn Fn(usize, usize) -> bool) -> Vec<usize> {
    let mut v: Vec<usize> = (0..n).collect();
    let mut step = 1;
    // Join parts that are in order already: 1 and 1, 2 and 2, 4 and 4.
    while step < n {
        let mut out = Vec::with_capacity(n);
        for part in v.chunks(2 * step) {
            let (mut a, mut b) = part.split_at(step.min(part.len()));
            while let (Some(x), Some(y)) = (a.first(), b.first()) {
                let from = if less(*y, *x) { &mut b } else { &mut a };
                out.push(from[0]);
                *from = &from[1..];
            }
            out.extend(a);
            out.extend(b);
        }
        v = out;
        step *= 2;
    }
    v
}

/// Bring the things to their new places.
pub fn apply<T>(v: &mut [T], places: &[usize]) {
    let mut places = places.to_vec();
    for i in 0..places.len() {
        // Each one that moves makes the place free for the next one, until the circle is closed.
        let mut at = i;
        while places[at] != i {
            let from = std::mem::replace(&mut places[at], at);
            v.swap(at, from);
            at = from;
        }
        places[at] = at;
    }
}

pub fn sort<T>(v: &mut [T], less: impl Fn(&T, &T) -> bool) {
    let p = places(v.len(), &|a, b| less(&v[a], &v[b]));
    apply(v, &p);
}

#[cfg(test)]
mod tests {
    /// The pictures of a long recording. With one long circle of places this took minutes.
    #[test]
    fn many_things() {
        let n = 1_000_000;
        let places: Vec<usize> = (1..n).chain([0]).collect();
        let mut v: Vec<usize> = (0..n).collect();
        let t = std::time::Instant::now();
        super::apply(&mut v, &places);
        assert!(v == places && t.elapsed().as_secs() < 5);
    }

    #[test]
    fn same_as_the_library() {
        let mut x = 7u64;
        for n in (0..70).chain([1000, 4097]) {
            // Few different values: equal ones must keep their order.
            let mut a: Vec<(u64, usize)> = (0..n).map(|_| { x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); (x >> 33) % (n as u64 / 3 + 1) }).zip(0..).collect();
            let mut b = a.clone();
            super::sort(&mut a, |p, q| p.0 < q.0);
            b.sort_by_key(|p| p.0);
            assert_eq!(a, b, "{n}");
            super::sort(&mut a, |p, q| p.0 > q.0);
            b.sort_by(|p, q| q.0.cmp(&p.0));
            assert_eq!(a, b, "{n}");
        }
    }
}
