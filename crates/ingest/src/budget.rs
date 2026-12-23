//! A queue between two stages of the sync that holds at most a number of
//! bytes, besides its length (#60).
//!
//! A block enters while it fits the budget, and always when nothing is
//! held, so one block of any size still moves. The bytes are given back
//! when the [`Ticket`] that came with a block is dropped, so a stage that
//! keeps blocks in a batch keeps their bytes counted until it lets them go.
//! The flow goes one way and no stage waits on one further back, so a
//! full budget never blocks the line for good.

use std::sync::{Arc, Condvar, Mutex};

use crossbeam_channel::{Receiver, RecvError, SendError, Sender, TryIter, bounded};

#[derive(Debug)]
struct Shared {
    /// Bytes held: queued, or in a stage's hands.
    held: Mutex<Held>,
    freed: Condvar,
    budget: u64,
}

#[derive(Debug, Default)]
struct Held {
    bytes: u64,
    /// The receiving side is gone: nothing will be given back.
    closed: bool,
}

impl Shared {
    fn give_back(&self, bytes: u64) {
        let mut held = self
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        held.bytes -= bytes;
        self.freed.notify_all();
    }
}

/// The sending side.
#[derive(Debug)]
pub struct BudgetSender<T> {
    items: Sender<(T, Ticket)>,
    shared: Arc<Shared>,
}

/// The receiving side.
#[derive(Debug)]
pub struct BudgetReceiver<T> {
    items: Receiver<(T, Ticket)>,
    shared: Arc<Shared>,
}

/// The bytes of one item, given back when dropped.
#[derive(Debug)]
pub struct Ticket {
    bytes: u64,
    shared: Arc<Shared>,
}

impl Ticket {
    /// The bytes it holds.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.shared.give_back(self.bytes);
    }
}

/// A queue of at most `len` items and `budget` bytes.
#[must_use]
pub fn channel<T>(len: usize, budget: u64) -> (BudgetSender<T>, BudgetReceiver<T>) {
    let (items_tx, items_rx) = bounded(len);
    let shared = Arc::new(Shared {
        held: Mutex::new(Held::default()),
        freed: Condvar::new(),
        budget,
    });

    (
        BudgetSender {
            items: items_tx,
            shared: Arc::clone(&shared),
        },
        BudgetReceiver {
            items: items_rx,
            shared,
        },
    )
}

impl<T> BudgetSender<T> {
    /// Waits until `bytes` fit the budget, or nothing is held, then sends.
    ///
    /// # Errors
    ///
    /// Returns the item if the receiving side is gone.
    pub fn send(&self, item: T, bytes: u64) -> Result<(), SendError<T>> {
        {
            let mut held = self
                .shared
                .held
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !held.closed
                && held.bytes > 0
                && held.bytes.saturating_add(bytes) > self.shared.budget
            {
                held = self
                    .shared
                    .freed
                    .wait(held)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            if held.closed {
                return Err(SendError(item));
            }
            held.bytes += bytes;
        }
        let ticket = Ticket {
            bytes,
            shared: Arc::clone(&self.shared),
        };

        self.items
            .send((item, ticket))
            .map_err(|SendError((item, _))| SendError(item))
    }
}

impl<T> BudgetReceiver<T> {
    /// Waits for the next item.
    ///
    /// # Errors
    ///
    /// Returns an error once the sending side is gone and nothing is left.
    pub fn recv(&self) -> Result<(T, Ticket), RecvError> {
        self.items.recv()
    }

    /// The items already waiting, without waiting for more.
    #[must_use]
    pub fn try_iter(&self) -> TryIter<'_, (T, Ticket)> {
        self.items.try_iter()
    }
}

impl<T> Drop for BudgetReceiver<T> {
    fn drop(&mut self) {
        let mut held = self
            .shared
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        held.closed = true;
        self.shared.freed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::Duration;

    use super::*;

    #[test]
    fn one_item_of_any_size_enters_an_empty_queue() {
        let (tx, rx) = channel(4, 10);
        tx.send(1, 1_000).unwrap();
        let (item, ticket) = rx.recv().unwrap();
        assert_eq!(item, 1);
        drop(ticket);
        tx.send(2, 1_000).unwrap();
        assert_eq!(rx.recv().unwrap().0, 2);
    }

    #[test]
    fn an_item_waits_until_the_bytes_held_are_given_back() {
        let (tx, rx) = channel(4, 10);
        tx.send(1, 6).unwrap();
        let (_, ticket) = rx.recv().unwrap();
        thread::scope(|scope| {
            let sender = scope.spawn(|| tx.send(2, 6));
            thread::sleep(Duration::from_millis(50));
            assert!(!sender.is_finished(), "6 more do not fit while 6 are held");
            assert!(rx.try_iter().next().is_none());
            drop(ticket);
            sender.join().unwrap().unwrap();
        });
        assert_eq!(rx.recv().unwrap().0, 2);
    }

    #[test]
    fn a_waiting_sender_is_released_when_the_receiver_goes() {
        let (tx, rx) = channel(4, 10);
        tx.send(1, 10).unwrap();
        thread::scope(|scope| {
            let sender = scope.spawn(|| tx.send(2, 1));
            thread::sleep(Duration::from_millis(50));
            drop(rx);
            assert_eq!(sender.join().unwrap(), Err(SendError(2)));
        });
    }
}
