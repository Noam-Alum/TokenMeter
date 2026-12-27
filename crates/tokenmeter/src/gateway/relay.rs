//! The endpoint's answer on its way to the client.

use std::collections::VecDeque;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use axum::body::{Body, Bytes};
use hyper::body::{Body as HttpBody, Frame, SizeHint};

use crate::scheduler::Ticket;

/// Passes the endpoint's body on unchanged and gives the request's position
/// back when it ends. Dropping it earlier, because the client went away,
/// closes the endpoint's connection and thereby cancels the request.
pub(super) struct Relay {
    /// Read while waiting for the first token.
    held: VecDeque<Frame<Bytes>>,
    rest: Body,
    ticket: Option<Ticket>,
}

impl Relay {
    /// Without a `ticket` there is no position to give back.
    pub(super) fn new(held: VecDeque<Frame<Bytes>>, rest: Body, ticket: Option<Ticket>) -> Self {
        Self { held, rest, ticket }
    }

    fn complete(&mut self) {
        if let Some(ticket) = self.ticket.take() {
            ticket.complete();
        }
    }
}

impl HttpBody for Relay {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        if let Some(frame) = self.held.pop_front() {
            return Poll::Ready(Some(Ok(frame)));
        }
        let frame = ready!(Pin::new(&mut self.rest).poll_frame(cx));
        // Nobody asks again after the last byte of a body of known length.
        if frame.is_none() || (matches!(frame, Some(Ok(_))) && self.rest.is_end_stream()) {
            self.complete();
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.held.is_empty() && self.rest.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        if self.held.is_empty() {
            self.rest.size_hint()
        } else {
            SizeHint::default()
        }
    }
}
