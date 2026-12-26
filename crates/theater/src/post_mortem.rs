//! What is kept of an actor that panicked, to look at afterwards
//! (t-16fae9b3fdd8).
//!
//! An actor that traps never runs again, and its supervisor starts another
//! from init. This is what the dead one leaves: why it died, the end of its
//! chain, and its memory as the trap left it. All of it is data, with nothing
//! in it that could be started again.
//!
//! The runtime keeps the last few ([`PostMortems`]), in memory only, and
//! answers for them with
//! [`TheaterCommand::GetPostMortem`](crate::messages::TheaterCommand::GetPostMortem).

use std::collections::VecDeque;

use crate::events::lifecycle::TerminationCause;
use crate::{ChainEvent, TheaterId};

/// The most dead actors remembered. The oldest goes first.
const KEPT: usize = 8;

/// The most memory kept for all of them together. The newest is kept whole
/// even if it alone is over.
const KEPT_BYTES: usize = 64 * 1024 * 1024;

/// What an actor that panicked left behind.
#[derive(Debug, Clone, PartialEq)]
pub struct PostMortem {
    pub actor_id: TheaterId,
    pub name: String,
    /// Why it died, as in its terminal event.
    pub cause: TerminationCause,
    /// The end of its chain, oldest first: the last is its terminal event, and
    /// the last hash is the chain's head (see [`crate::StateChain::recent`]).
    pub events: Vec<ChainEvent>,
    /// Its linear memory as the trap left it. `None` for an actor that ended
    /// itself with `self.panic`, whose state wasn't cut short. Wasm globals
    /// aren't in it: the engine gives no way to read them.
    pub memory: Option<Vec<u8>>,
}

/// The last few actors that panicked, oldest first.
#[derive(Debug, Default)]
pub(crate) struct PostMortems(VecDeque<PostMortem>);

impl PostMortems {
    pub(crate) fn keep(&mut self, dead: PostMortem) {
        self.0.push_back(dead);
        while self.0.len() > KEPT || (self.0.len() > 1 && self.bytes() > KEPT_BYTES) {
            self.0.pop_front();
        }
    }

    pub(crate) fn get(&self, actor_id: &TheaterId) -> Option<&PostMortem> {
        self.0.iter().find(|dead| dead.actor_id == *actor_id)
    }

    fn bytes(&self) -> usize {
        self.0
            .iter()
            .filter_map(|dead| dead.memory.as_ref())
            .map(Vec::len)
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dead(memory: usize) -> PostMortem {
        PostMortem {
            actor_id: TheaterId::generate(),
            name: "dead".to_string(),
            cause: TerminationCause::Panicked {
                error: "trap".to_string(),
            },
            events: vec![],
            memory: Some(vec![0; memory]),
        }
    }

    #[test]
    fn only_the_last_few_are_kept() {
        let mut kept = PostMortems::default();
        let all: Vec<_> = (0..KEPT + 2).map(|_| dead(1)).collect();
        for d in &all {
            kept.keep(d.clone());
        }
        let found = |d: &PostMortem| kept.get(&d.actor_id).is_some();
        assert!(!all[..2].iter().any(found));
        assert!(all[2..].iter().all(found));
    }

    #[test]
    fn their_memory_is_bounded_but_the_newest_is_whole() {
        let mut kept = PostMortems::default();
        let (small, big) = (dead(1), dead(KEPT_BYTES + 1));
        kept.keep(small.clone());
        kept.keep(big.clone());
        assert!(kept.get(&small.actor_id).is_none());
        assert_eq!(kept.get(&big.actor_id), Some(&big));
    }
}
