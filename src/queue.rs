//! A queue from threads to one thread. The one of the standard library is made for very many threads and needs 40 KB in the program.
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

struct State<T> {
    list: VecDeque<T>,
    senders: usize,
    receiver: bool,
}

struct Shared<T> {
    state: Mutex<State<T>>,
    /// Rings for each change: something came, something was taken, or one side is gone.
    bell: Condvar,
    most: usize,
}

impl<T> Shared<T> {
    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct Sender<T>(Arc<Shared<T>>);
pub struct Receiver<T>(Arc<Shared<T>>);

/// Why nothing came.
#[derive(Debug, PartialEq)]
pub enum RecvError {
    Empty,
    /// All senders are gone, and nothing is left.
    Disconnected,
}

pub enum TrySendError<T> {
    Full(T),
    Disconnected,
}

/// A queue without a limit.
pub fn channel<T>() -> (Sender<T>, Receiver<T>) {
    make(0, usize::MAX)
}

/// A queue for at most `most` things. It has the room from the start: a send takes no memory, so also a crash can use it.
pub fn sync_channel<T>(most: usize) -> (Sender<T>, Receiver<T>) {
    make(most, most)
}

fn make<T>(room: usize, most: usize) -> (Sender<T>, Receiver<T>) {
    let s = Arc::new(Shared { state: Mutex::new(State { list: VecDeque::with_capacity(room), senders: 1, receiver: true }), bell: Condvar::new(), most });
    (Sender(s.clone()), Receiver(s))
}

impl<T> Sender<T> {
    /// Never waits.
    pub fn try_send(&self, t: T) -> Result<(), TrySendError<T>> {
        let mut s = self.0.lock();
        if !s.receiver {
            return Err(TrySendError::Disconnected);
        }
        if s.list.len() >= self.0.most {
            return Err(TrySendError::Full(t));
        }
        s.list.push_back(t);
        drop(s);
        self.0.bell.notify_all();
        Ok(())
    }

    /// Waits while the queue is full. An error: nobody takes it any more.
    pub fn send(&self, mut t: T) -> Result<(), ()> {
        loop {
            t = match self.try_send(t) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Disconnected) => return Err(()),
                Err(TrySendError::Full(t)) => t,
            };
            let s = self.0.lock();
            drop(self.0.bell.wait_while(s, |s| s.receiver && s.list.len() >= self.0.most));
        }
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        self.0.lock().senders += 1;
        Sender(self.0.clone())
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        self.0.lock().senders -= 1;
        self.0.bell.notify_all();
    }
}

impl<T> Receiver<T> {
    /// Waits until `end`, or for ever.
    fn wait(&self, end: Option<Instant>) -> Result<T, RecvError> {
        let mut s = self.0.lock();
        loop {
            if let Some(t) = s.list.pop_front() {
                drop(s);
                self.0.bell.notify_all();
                return Ok(t);
            }
            if s.senders == 0 {
                return Err(RecvError::Disconnected);
            }
            // Without an end, look again from time to time. That costs nothing.
            let left = end.map_or(Duration::from_secs(3600), |e| e.saturating_duration_since(Instant::now()));
            if left.is_zero() {
                return Err(RecvError::Empty);
            }
            s = self.0.bell.wait_timeout(s, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    pub fn try_recv(&self) -> Result<T, RecvError> {
        self.recv_timeout(Duration::ZERO)
    }

    pub fn recv_timeout(&self, most: Duration) -> Result<T, RecvError> {
        self.wait(Some(Instant::now() + most))
    }
}

/// Each thing that comes, until all senders are gone.
impl<T> Iterator for Receiver<T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        self.wait(None).ok()
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        let mut s = self.0.lock();
        s.receiver = false;
        // What waits here can hold a sender of another queue. So it goes now, and outside of the lock.
        let rest = std::mem::take(&mut s.list);
        drop(s);
        self.0.bell.notify_all();
        drop(rest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_ends_and_limits() {
        let (tx, rx) = channel();
        assert_eq!(rx.try_recv(), Err::<i32, _>(RecvError::Empty));
        let t = Instant::now();
        assert_eq!(rx.recv_timeout(Duration::from_millis(50)), Err(RecvError::Empty));
        assert!(t.elapsed() >= Duration::from_millis(50));
        let two = tx.clone();
        tx.send(1).unwrap();
        two.send(2).unwrap();
        drop(tx);
        // What is left comes before the end.
        assert_eq!((rx.try_recv(), rx.try_recv(), rx.try_recv()), (Ok(1), Ok(2), Err(RecvError::Empty)));
        drop(two);
        assert_eq!(rx.recv_timeout(Duration::from_secs(9)), Err(RecvError::Disconnected));

        let (tx, rx) = sync_channel(1);
        assert!(tx.try_send(1).is_ok() && matches!(tx.try_send(2), Err(TrySendError::Full(2))));
        // What nobody takes any more is gone at once: the one who waits for an answer hears it.
        let (ask, answer) = channel::<()>();
        let (jobs, taker) = channel();
        jobs.send(ask).unwrap();
        drop(taker);
        assert_eq!(answer.recv_timeout(Duration::from_secs(9)), Err(RecvError::Disconnected));
        drop(rx);
        assert!(tx.send(3).is_err() && matches!(tx.try_send(3), Err(TrySendError::Disconnected)));
    }

    #[test]
    fn nothing_is_lost() {
        for most in [1, 3, usize::MAX] {
            let (tx, rx) = make(0, most);
            for who in 0..4u32 {
                let tx = tx.clone();
                std::thread::spawn(move || (0..20_000u32).for_each(|i| tx.send((who, i)).unwrap()));
            }
            drop(tx);
            let mut next = [0; 4];
            for (who, i) in rx {
                assert_eq!(next[who as usize], i);
                next[who as usize] += 1;
            }
            assert_eq!(next, [20_000; 4], "{most}");
        }
    }

    /// The end of the last sender, or of the receiver, wakes the other side that waits.
    #[test]
    fn the_end_wakes() {
        for _ in 0..200 {
            let (tx, rx) = channel::<u8>();
            let t = std::thread::spawn(move || rx.recv_timeout(Duration::from_secs(20)));
            drop(tx);
            assert_eq!(t.join().unwrap(), Err(RecvError::Disconnected));
            let (tx, rx) = sync_channel(1);
            tx.send(1).unwrap();
            let t = std::thread::spawn(move || tx.send(2));
            drop(rx);
            assert!(t.join().unwrap().is_err());
        }
    }
}
