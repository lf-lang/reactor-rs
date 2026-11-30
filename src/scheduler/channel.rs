//! An unbounded channel whose receiver can create new senders,
//! even after all previous senders have been dropped.

use std::collections::VecDeque;
use std::sync::mpsc::{RecvError, RecvTimeoutError, SendError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

struct State<T> {
    queue: VecDeque<T>,
    senders: usize,
    receiver_alive: bool,
}

struct Shared<T> {
    state: Mutex<State<T>>,
    /// Notified when an event is pushed, or the last sender is dropped.
    changed: Condvar,
}

pub(super) struct Receiver<T>(Arc<Shared<T>>);

pub(super) struct Sender<T>(Arc<Shared<T>>);

impl<T> Receiver<T> {
    pub fn new() -> Self {
        let state = State {
            queue: VecDeque::new(),
            senders: 0,
            receiver_alive: true,
        };
        Self(Arc::new(Shared { state: Mutex::new(state), changed: Condvar::new() }))
    }

    pub fn new_sender(&self) -> Sender<T> {
        self.0.state.lock().unwrap().senders += 1;
        Sender(self.0.clone())
    }

    /// Take all events that are ready, without waiting.
    pub fn try_iter(&self) -> impl Iterator<Item = T> + '_ {
        std::iter::from_fn(move || self.0.state.lock().unwrap().queue.pop_front())
    }

    /// Wait for an event. Fails when the queue is empty and there are no senders.
    pub fn recv(&self) -> Result<T, RecvError> {
        let state = self.0.state.lock().unwrap();
        let mut state = self
            .0
            .changed
            .wait_while(state, |s| s.queue.is_empty() && s.senders > 0)
            .unwrap();
        state.queue.pop_front().ok_or(RecvError)
    }

    /// Like [Self::recv], but waits for at most `timeout`.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<T, RecvTimeoutError> {
        let state = self.0.state.lock().unwrap();
        let (mut state, _) = self
            .0
            .changed
            .wait_timeout_while(state, timeout, |s| s.queue.is_empty() && s.senders > 0)
            .unwrap();
        match state.queue.pop_front() {
            Some(t) => Ok(t),
            None if state.senders == 0 => Err(RecvTimeoutError::Disconnected),
            None => Err(RecvTimeoutError::Timeout),
        }
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.receiver_alive = false;
        state.queue.clear();
    }
}

impl<T> Sender<T> {
    /// Fails if the receiver was dropped.
    pub fn send(&self, t: T) -> Result<(), SendError<T>> {
        let mut state = self.0.state.lock().unwrap();
        if !state.receiver_alive {
            return Err(SendError(t));
        }
        state.queue.push_back(t);
        self.0.changed.notify_one();
        Ok(())
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        self.0.state.lock().unwrap().senders += 1;
        Self(self.0.clone())
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.senders -= 1;
        if state.senders == 0 {
            self.0.changed.notify_one();
        }
    }
}

#[cfg(test)]
mod test {
    use std::thread;
    use std::time::Instant;

    use super::*;

    const SHORT: Duration = Duration::from_millis(20);

    #[test]
    fn reconnects_after_all_senders_are_gone() {
        let rx = Receiver::new();
        assert_eq!(rx.recv(), Err(RecvError));
        for i in 0..3 {
            let tx = rx.new_sender();
            tx.clone().send(i).unwrap();
            drop(tx);
            assert_eq!(rx.recv(), Ok(i)); // queued events survive disconnection
            assert_eq!(rx.recv(), Err(RecvError));
            assert_eq!(rx.recv_timeout(SHORT), Err(RecvTimeoutError::Disconnected));
        }
    }

    #[test]
    fn times_out_with_live_sender() {
        let rx = Receiver::<u32>::new();
        let _tx = rx.new_sender();
        let start = Instant::now();
        assert_eq!(rx.recv_timeout(SHORT), Err(RecvTimeoutError::Timeout));
        assert!(start.elapsed() >= SHORT);
    }

    #[test]
    fn send_wakes_recv_timeout() {
        let rx = Receiver::new();
        let tx = rx.new_sender();
        let thread = thread::spawn(move || {
            thread::sleep(SHORT);
            tx.send(7).unwrap();
            thread::sleep(SHORT);
        });
        assert_eq!(rx.recv_timeout(Duration::MAX), Ok(7));
        thread.join().unwrap();
    }

    #[test]
    fn last_sender_drop_wakes_recv() {
        let rx = Receiver::<u32>::new();
        let tx = rx.new_sender();
        let thread = thread::spawn(move || {
            thread::sleep(SHORT);
            drop(tx)
        });
        assert_eq!(rx.recv(), Err(RecvError));
        thread.join().unwrap();
    }

    #[test]
    fn send_fails_without_receiver() {
        let rx = Receiver::new();
        let tx = rx.new_sender();
        drop(rx);
        assert_eq!(tx.send(1), Err(SendError(1)));
    }

    #[test]
    fn try_iter_takes_ready_events_in_order() {
        let rx = Receiver::new();
        let tx = rx.new_sender();
        (0..3).for_each(|i| tx.send(i).unwrap());
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(rx.try_iter().next(), None);
    }

    #[test]
    fn many_producers() {
        let rx = Receiver::new();
        for _ in 0..8 {
            let tx = rx.new_sender();
            thread::spawn(move || (0..10_000).for_each(|i| tx.send(i).unwrap()));
        }
        let received = std::iter::from_fn(|| rx.recv().ok()).count();
        assert_eq!(received, 80_000);
    }
}
