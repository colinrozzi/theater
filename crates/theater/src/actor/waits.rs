//! Which actor is waiting on which, so that a wait that can never end is
//! refused instead of begun.
//!
//! An actor runs one call at a time, so while a host function has it waiting on
//! another actor it does nothing else, and it waits on one actor at most. If
//! following the waits from the actor it would wait on leads back to itself,
//! none of them can ever move.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::{sleep, Instant};

use crate::id::TheaterId;

/// How long a cycle has to last to be a deadlock. An actor's wait is over when it
/// is answered, but is recorded until the actor's task next runs, and the one that
/// answered may begin a wait of its own in between. That is a cycle only until
/// then; a deadlock is one for good.
const LASTING: Duration = Duration::from_millis(100);

/// The waits going on now, shared by every actor in a runtime. Only waits are
/// recorded: a message that a mailbox has room for isn't one.
#[derive(Debug, Clone, Default)]
pub struct Waits(Arc<Mutex<HashMap<TheaterId, TheaterId>>>);

impl Waits {
    /// `from` is about to wait on `to`, with nothing to end the wait but `to`.
    /// Refused, with the cycle, if `to` is itself waiting on `from`, directly
    /// or through others. The wait lasts until the returned guard drops.
    pub async fn begin(&self, from: TheaterId, to: TheaterId) -> Result<Waiting, Deadlock> {
        let start = Instant::now();
        loop {
            match self.try_begin(from, to) {
                Err(_) if start.elapsed() < LASTING => sleep(LASTING / 20).await,
                result => return result,
            }
        }
    }

    fn try_begin(&self, from: TheaterId, to: TheaterId) -> Result<Waiting, Deadlock> {
        let mut waits = self.0.lock().unwrap();
        let mut chain = vec![from, to];
        while chain[chain.len() - 1] != from {
            match waits.get(&chain[chain.len() - 1]) {
                // Going round a cycle that `from` isn't in: a `begin_bounded`
                // made it, and its limit will end it.
                Some(next) if chain[1..].contains(next) => break,
                Some(next) => chain.push(*next),
                None => break,
            }
        }
        if chain[chain.len() - 1] == from {
            return Err(Deadlock(chain));
        }
        waits.insert(from, to);
        Ok(self.waiting(from))
    }

    /// `from` is about to wait on `to`, but not for longer than some time
    /// limit. So it may complete a cycle: the limit ends it.
    pub fn begin_bounded(&self, from: TheaterId, to: TheaterId) -> Waiting {
        self.0.lock().unwrap().insert(from, to);
        self.waiting(from)
    }

    fn waiting(&self, from: TheaterId) -> Waiting {
        Waiting {
            waits: self.clone(),
            from,
        }
    }
}

/// A wait going on. It ends when this drops, which must be before the waiting
/// actor can begin another.
#[derive(Debug)]
#[must_use = "the wait ends when this drops"]
pub struct Waiting {
    waits: Waits,
    from: TheaterId,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.waits.0.lock().unwrap().remove(&self.from);
    }
}

/// A wait that could never end: the actors in the cycle, from the one that
/// would have waited back to itself.
#[derive(Debug, thiserror::Error)]
#[error("deadlock: this would wait forever ({})", .0.iter().map(|id| id.to_string()).collect::<Vec<_>>().join(" waits on "))]
pub struct Deadlock(pub Vec<TheaterId>);

#[cfg(test)]
mod tests {
    use super::*;

    fn ids<const N: usize>() -> [TheaterId; N] {
        std::array::from_fn(|_| TheaterId::generate())
    }

    #[tokio::test]
    async fn a_wait_that_closes_a_cycle_is_refused() {
        let [a, b, c] = ids();
        let waits = Waits::default();
        let _ab = waits.begin(a, b).await.unwrap();
        let bc = waits.begin(b, c).await.unwrap();
        let refused = waits.begin(c, a).await.unwrap_err();
        assert_eq!(refused.0, [c, a, b, c]);
        assert_eq!(waits.begin(c, c).await.unwrap_err().0, [c, c]);
        // Without b's wait there is no cycle.
        drop(bc);
        let _ca = waits.begin(c, a).await.unwrap();
    }

    #[tokio::test]
    async fn waits_that_meet_without_a_cycle_are_fine() {
        let [a, b, c] = ids();
        let waits = Waits::default();
        let _ac = waits.begin(a, c).await.unwrap();
        let _bc = waits.begin(b, c).await.unwrap();
    }

    #[tokio::test]
    async fn a_bounded_wait_may_close_a_cycle_and_others_may_wait_on_it() {
        let [a, b, c, d] = ids();
        let waits = Waits::default();
        let _ab = waits.begin(a, b).await.unwrap();
        let _ba = waits.begin_bounded(b, a);
        let _ca = waits.begin(c, a).await.unwrap();
        let _dc = waits.begin(d, c).await.unwrap();
    }

    /// The other actor has been answered, and is about to end its wait.
    #[tokio::test]
    async fn a_cycle_that_is_about_to_end_is_not_a_deadlock() {
        let [a, b] = ids();
        let waits = Waits::default();
        let ab = waits.begin(a, b).await.unwrap();
        let (ba, ()) = tokio::join!(waits.begin(b, a), async {
            sleep(LASTING / 4).await;
            drop(ab);
        });
        assert!(ba.is_ok());
    }
}
