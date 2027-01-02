use core::{
    cell::Cell,
    future::{pending, ready},
    pin::pin,
    task::{Context, Poll, Waker},
    time::Duration,
};

use super::*;

struct MockTimer<'a> {
    now: &'a Cell<Instant>,
    deadline: &'a Cell<Instant>,
    resets: &'a Cell<usize>,
    expire_polls: &'a Cell<usize>,
    cancelled: &'a Cell<bool>,
}

impl Timer for MockTimer<'_> {
    fn deadline(&self) -> Instant {
        self.deadline.get()
    }

    fn reset(self: Pin<&mut Self>, deadline: Instant) {
        self.resets.set(self.resets.get() + 1);
        self.deadline.set(deadline);
    }

    fn poll_expire(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
        self.expire_polls.set(self.expire_polls.get() + 1);
        if self.now.get() >= self.deadline.get() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }

    fn poll_cancel(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
        if self.cancelled.replace(false) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

#[test]
fn keep_alive_lazy_update_cancel_and_reuse() {
    let t0 = Instant::now();
    let (d1, d2, d3) = (
        t0 + Duration::from_secs(1),
        t0 + Duration::from_secs(5),
        t0 + Duration::from_secs(10),
    );
    let (now, deadline, resets, expire_polls, cancelled) = (
        Cell::new(t0),
        Cell::new(d1),
        Cell::new(0),
        Cell::new(0),
        Cell::new(false),
    );
    let mut ka = pin!(KeepAlive::new(MockTimer {
        now: &now,
        deadline: &deadline,
        resets: &resets,
        expire_polls: &expire_polls,
        cancelled: &cancelled,
    }));
    let mut cx = Context::from_waker(Waker::noop());

    // Ready future skips poll_expire completely when not cancelled.
    let mut ready_fut = pin!(ready(42usize).timeout(ka.as_mut()));
    assert_eq!(
        (ready_fut.as_mut().poll(&mut cx), expire_polls.get()),
        (Poll::Ready(Ok(42)), 0)
    );

    // Cancel is polled BEFORE the inner future (even if inner future is immediately ready),
    // and only fires once.
    cancelled.set(true);
    let mut ready_fut = pin!(ready(42usize).timeout(ka.as_mut()));
    assert_eq!(
        (ready_fut.as_mut().poll(&mut cx), expire_polls.get()),
        (Poll::Ready(Err(TimeoutState::Cancel)), 0)
    );
    let mut ready_fut = pin!(ready(42usize).timeout(ka.as_mut()));
    assert_eq!(ready_fut.as_mut().poll(&mut cx), Poll::Ready(Ok(42)));

    // Lazy deadline update on pending future.
    ka.as_mut().update(d2);
    let mut pend_fut = pin!(pending::<()>().timeout(ka.as_mut()));
    assert_eq!((pend_fut.as_mut().poll(&mut cx), resets.get()), (Poll::Pending, 0));

    now.set(d1);
    assert_eq!(
        (ka.as_mut().poll(&mut cx), resets.get(), deadline.get()),
        (Poll::Pending, 1, d2)
    );

    // Cancel via KeepAlive::poll yields Cancel once, leaving timer reusable for d2 / d3.
    cancelled.set(true);
    assert_eq!(ka.as_mut().poll(&mut cx), Poll::Ready(TimeoutState::Cancel));
    assert_eq!(ka.as_mut().poll(&mut cx), Poll::Pending);

    now.set(d2);
    assert_eq!(ka.as_mut().poll(&mut cx), Poll::Ready(TimeoutState::Expired));

    ka.as_mut().update(d3);
    ka.as_mut().reset();
    assert_eq!((ka.as_mut().poll(&mut cx), deadline.get()), (Poll::Pending, d3));
    now.set(d3);
    assert_eq!(ka.as_mut().poll(&mut cx), Poll::Ready(TimeoutState::Expired));

    assert!(matches!(
        HttpServiceError::<(), ()>::from(TimeoutState::Expired),
        HttpServiceError::Timeout(TimeoutError::TlsAccept)
    ));
    let cancel_err = HttpServiceError::<(), ()>::from(TimeoutState::Cancel);
    assert!(matches!(cancel_err, HttpServiceError::Timeout(TimeoutError::Cancel)));
    assert_eq!(format!("{cancel_err:?}"), "Timer is cancelled");
    assert_eq!(io::Error::from(TimeoutState::Expired).kind(), io::ErrorKind::TimedOut);
    assert_eq!(
        io::Error::from(TimeoutState::Cancel).kind(),
        io::ErrorKind::ConnectionAborted
    );
}
