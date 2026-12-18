//! The delegated agents running right now (dsh port plan 4.2).
//!
//! A child's conversation is durable ([`crate::subagent::ChildSessions`]);
//! that it is *running* is not, and this is where that is known: who holds
//! a place, how to stop them, and the messages waiting for their next step.
//! Process state only. After a restart nobody is running, and a message
//! resumes an agent from its log.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

/// Agents one session may have running at once. dsh allows 8; a local
/// server usually has one slot, so more would only take turns evicting each
/// other's prompt cache.
pub const MAX_RUNNING: usize = 2;

struct Member {
    serial:     u64,
    name:       String,
    session_id: u64,
    cancel:     CancellationToken,
    pending:    Vec<String>,
    /// It has given its final answer and is being written down: too late
    /// for another message, too early to resume.
    closing:    bool,
}

#[derive(Default)]
pub struct Crew {
    by_parent: Mutex<HashMap<u64, Vec<Member>>>,
    next:      AtomicU64,
    left:      tokio::sync::Notify,
}

/// How a message to a named agent was taken.
#[derive(Debug, PartialEq, Eq)]
pub enum Posted {
    /// It is running and reads the message at its next step.
    Delivered,
    /// It is not running.
    Idle,
}

/// One running agent's place. Dropping it frees the place.
pub struct Seat {
    crew:   Arc<Crew>,
    parent: u64,
    serial: u64,
}

impl Crew {
    /// Take a place for an agent of `parent`, before anything is written
    /// for it. `cancel` is what stops it.
    pub fn reserve(
        self: &Arc<Self>,
        parent: u64,
        cancel: CancellationToken,
    ) -> Result<Seat, String> {
        let mut g = self.by_parent.lock().expect("crew mutex");
        let members = g.entry(parent).or_default();
        let limit = crate::limits::get().agents_running as usize;
        if members.len() >= limit {
            let names: Vec<String> = members.iter().map(|m| format!("`{}`", m.name)).collect();
            return Err(format!(
                "{} agents are already running ({}; limit {limit}) — do this part yourself, \
                 or end your turn and delegate it once one has reported",
                members.len(),
                names.join(", ")
            ));
        }
        let serial = self.next.fetch_add(1, Ordering::Relaxed);
        members.push(Member {
            serial,
            name: String::new(),
            session_id: 0,
            cancel,
            pending: Vec::new(),
            closing: false,
        });
        Ok(Seat { crew: self.clone(), parent, serial })
    }

    /// Hand `text` to the agent called `name` if it is running. Waits out
    /// the moment between an agent's last answer and its turn being closed.
    pub async fn post(&self, parent: u64, name: &str, text: &str) -> Posted {
        loop {
            let left = self.left.notified();
            {
                let mut g = self.by_parent.lock().expect("crew mutex");
                let member = g
                    .get_mut(&parent)
                    .and_then(|v| v.iter_mut().find(|m| m.name == name));
                match member {
                    None => return Posted::Idle,
                    Some(m) if !m.closing => {
                        m.pending.push(text.to_string());
                        return Posted::Delivered;
                    }
                    Some(_) => {}
                }
            }
            // The timeout covers a notification sent between the check and
            // the wait.
            let _ = tokio::time::timeout(Duration::from_millis(100), left).await;
        }
    }

    /// Names of the agents of `parent` that are running.
    pub fn running(&self, parent: u64) -> Vec<String> {
        let g = self.by_parent.lock().expect("crew mutex");
        g.get(&parent).map(|v| v.iter().map(|m| m.name.clone()).collect()).unwrap_or_default()
    }

    /// Stop the agent whose own session is `session_id`.
    pub fn stop(&self, session_id: u64) -> bool {
        let g = self.by_parent.lock().expect("crew mutex");
        let found = g.values().flatten().find(|m| session_id != 0 && m.session_id == session_id);
        if let Some(m) = found {
            m.cancel.cancel();
        }
        found.is_some()
    }

    /// Stop every agent of `parent`.
    pub fn stop_all(&self, parent: u64) {
        let g = self.by_parent.lock().expect("crew mutex");
        for m in g.get(&parent).into_iter().flatten() {
            m.cancel.cancel();
        }
    }
}

impl Seat {
    /// Say who sits here, once the agent has its name and session.
    pub fn assign(&self, name: &str, session_id: u64) {
        self.with(|m| {
            m.name = name.to_string();
            m.session_id = session_id;
        });
    }

    /// Messages that arrived since the last step.
    pub fn take(&self) -> Vec<String> {
        self.with(|m| std::mem::take(&mut m.pending)).unwrap_or_default()
    }

    /// The agent is about to finish: the messages it has not read, or, with
    /// none, no more are accepted.
    pub fn take_or_close(&self) -> Vec<String> {
        self.with(|m| {
            m.closing = m.pending.is_empty();
            std::mem::take(&mut m.pending)
        })
        .unwrap_or_default()
    }

    fn with<T>(&self, f: impl FnOnce(&mut Member) -> T) -> Option<T> {
        let mut g = self.crew.by_parent.lock().expect("crew mutex");
        let m = g.get_mut(&self.parent)?.iter_mut().find(|m| m.serial == self.serial)?;
        Some(f(m))
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        {
            let mut g = self.crew.by_parent.lock().expect("crew mutex");
            if let Some(members) = g.get_mut(&self.parent) {
                members.retain(|m| m.serial != self.serial);
                if members.is_empty() {
                    g.remove(&self.parent);
                }
            }
        }
        self.crew.left.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn places_are_limited_per_parent_and_freed_on_drop() {
        let crew = Arc::new(Crew::default());
        let a = crew.reserve(1, CancellationToken::new()).unwrap();
        a.assign("a", 10);
        let token = CancellationToken::new();
        let b = crew.reserve(1, token.clone()).unwrap();
        b.assign("b", 11);
        let refused = crew.reserve(1, CancellationToken::new()).err().unwrap();
        assert!(refused.contains("`a`, `b`"), "{refused}");
        assert!(crew.reserve(2, CancellationToken::new()).is_ok(), "another session has its own");
        drop(a);
        assert_eq!(crew.running(1), ["b"]);
        assert!(crew.stop(11) && token.is_cancelled());
        assert!(!crew.stop(10), "it left");
    }

    /// A message is never lost between an agent's last answer and its end:
    /// before the close it is read, after it the sender waits and resumes.
    #[tokio::test]
    async fn a_message_at_the_end_is_read_or_finds_the_agent_idle() {
        let crew = Arc::new(Crew::default());
        let seat = crew.reserve(1, CancellationToken::new()).unwrap();
        seat.assign("a", 10);
        assert_eq!(crew.post(1, "a", "one").await, Posted::Delivered);
        assert_eq!(seat.take_or_close(), ["one"]);
        assert!(seat.take_or_close().is_empty());
        let waiting = {
            let crew = crew.clone();
            tokio::spawn(async move { crew.post(1, "a", "two").await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiting.is_finished());
        drop(seat);
        assert_eq!(waiting.await.unwrap(), Posted::Idle);
    }
}
