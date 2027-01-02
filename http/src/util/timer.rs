use core::{
    pin::Pin,
    task::{Context, Poll, ready},
};
use std::{io, time::Instant};

use pin_project_lite::pin_project;

use crate::{
    error::{HttpServiceError, TimeoutError},
    runtime::Timer,
};

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum TimeoutState {
    Expired,
    Cancel,
}

impl<S, B> From<TimeoutState> for HttpServiceError<S, B> {
    fn from(state: TimeoutState) -> Self {
        Self::Timeout(match state {
            TimeoutState::Expired => TimeoutError::TlsAccept,
            TimeoutState::Cancel => TimeoutError::Cancel,
        })
    }
}

impl From<TimeoutState> for io::Error {
    fn from(state: TimeoutState) -> Self {
        match state {
            TimeoutState::Expired => io::ErrorKind::TimedOut.into(),
            TimeoutState::Cancel => io::ErrorKind::ConnectionAborted.into(),
        }
    }
}

pub(crate) trait Timeout<T>: Sized {
    fn timeout(self, timer: Pin<&mut KeepAlive<T>>) -> TimeoutFuture<'_, Self, T>;
}

impl<F: Future, T: Timer> Timeout<T> for F {
    fn timeout(self, timer: Pin<&mut KeepAlive<T>>) -> TimeoutFuture<'_, Self, T> {
        TimeoutFuture { fut: self, timer }
    }
}

pin_project! {
    pub(crate) struct TimeoutFuture<'a, F, T> {
        #[pin]
        fut: F,
        timer: Pin<&'a mut KeepAlive<T>>,
    }
}

impl<F: Future, T: Timer> Future for TimeoutFuture<'_, F, T> {
    type Output = Result<F::Output, TimeoutState>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        if this.timer.as_mut().poll_cancel(cx).is_ready() {
            return Poll::Ready(Err(TimeoutState::Cancel));
        }
        match this.fut.poll(cx) {
            Poll::Ready(res) => Poll::Ready(Ok(res)),
            Poll::Pending => this.timer.as_mut().poll_expire(cx).map(|_| Err(TimeoutState::Expired)),
        }
    }
}

pin_project! {
    /// A timer lazily reset the deadline after each successful poll(previous deadline met).
    pub(crate) struct KeepAlive<T> {
        #[pin]
        timer: T,
        deadline: Instant,
    }
}

impl<T: Timer> KeepAlive<T> {
    #[inline]
    pub(crate) fn new(timer: T) -> Self {
        let deadline = timer.deadline();
        Self { timer, deadline }
    }

    #[cfg(any(test, feature = "http1", feature = "http2"))]
    #[inline]
    pub(crate) fn update(self: Pin<&mut Self>, deadline: Instant) {
        *self.project().deadline = deadline;
    }

    #[inline]
    pub(crate) fn reset(self: Pin<&mut Self>) {
        let this = self.project();
        this.timer.reset(*this.deadline);
    }

    #[inline]
    fn is_expired(&self) -> bool {
        self.timer.deadline() >= self.deadline
    }

    #[inline]
    fn poll_cancel(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        self.project().timer.poll_cancel(cx)
    }

    fn poll_expire(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        loop {
            ready!(self.as_mut().project().timer.poll_expire(cx));

            if self.is_expired() {
                return Poll::Ready(());
            }

            self.as_mut().reset();
        }
    }
}

impl<T: Timer> Future for KeepAlive<T> {
    type Output = TimeoutState;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.as_mut().poll_cancel(cx).is_ready() {
            Poll::Ready(TimeoutState::Cancel)
        } else {
            self.poll_expire(cx).map(|_| TimeoutState::Expired)
        }
    }
}

#[cfg(test)]
mod tests;
