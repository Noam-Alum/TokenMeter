//! What the gateway holds of a request it has submitted.

use std::sync::Arc;

use tokenmeter_allocator::RequestId;
use tokio::sync::watch;

use super::Broker;

/// A request asking for a position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submission {
    /// The user's identity.
    pub user: String,
    /// Answers it asks for; each is a sequence of its own in the engine.
    pub sequences: u32,
    /// Whether it shortens a conversation.
    pub compact: bool,
}

/// Where a started request goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    /// Data-parallel rank to send it to; `None` when there is only one.
    pub rank: Option<u32>,
}

/// Why a request is not served: its context is too large while memory is
/// short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refusal {
    /// Prompt size in tokens.
    pub tokens: u64,
    /// The largest size served now.
    pub limit: u64,
}

/// What a request's [`Ticket`] waits for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Progress {
    pub(super) placement: Option<Placement>,
    pub(super) first_token: bool,
    pub(super) refusal: Option<Refusal>,
}

/// A request's place in the queue and then in the engine.
///
/// Dropping it gives the place up. A waiting request leaves the queue at
/// once. A started one keeps its binding until the engine confirms that its
/// work has ended, unless [`complete`](Self::complete) was called.
#[derive(Debug)]
pub struct Ticket {
    broker: Arc<Broker>,
    id: RequestId,
    wire: String,
    progress: watch::Receiver<Progress>,
    completed: bool,
}

impl Ticket {
    pub(super) fn new(
        broker: Arc<Broker>,
        id: RequestId,
        wire: String,
        progress: watch::Receiver<Progress>,
    ) -> Self {
        Self {
            broker,
            id,
            wire,
            progress,
            completed: false,
        }
    }

    /// The id the engine must receive with the request.
    pub fn wire_id(&self) -> &str {
        &self.wire
    }

    /// Waits until the request may be sent to the engine. Cancel safe.
    pub async fn started(&self) -> Placement {
        self.wait(|progress| progress.placement).await
    }

    /// Waits until the engine reports the first output token. Cancel safe.
    pub async fn first_token(&self) {
        self.wait(|progress| progress.first_token.then_some(()))
            .await;
    }

    /// Waits until the request must be stopped because of its size; forever
    /// if that does not happen. Cancel safe.
    pub async fn refused(&self) -> Refusal {
        self.wait(|progress| progress.refusal).await
    }

    /// Reports a first token seen in the answer itself. From then on the
    /// request is not refused any more.
    pub fn saw_first_token(&self) {
        if let Some(entry) = self.broker.lock().entries.get(&self.id) {
            entry.saw_first_token();
        }
    }

    /// The engine's answer has ended, so nothing has to be cancelled.
    pub fn complete(mut self) {
        self.completed = true;
    }

    async fn wait<T>(&self, ready: impl Fn(&Progress) -> Option<T>) -> T {
        let mut progress = self.progress.clone();
        let found = progress
            .wait_for(|progress| ready(progress).is_some())
            .await
            .map(|progress| ready(&progress));
        match found {
            Ok(Some(value)) => value,
            // The entry is gone, so nothing more will happen to it.
            _ => std::future::pending().await,
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.broker
            .record(|core, now| core.close(now, self.id, self.completed));
    }
}
