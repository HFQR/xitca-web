//! Runtime and timer abstractions for driving HTTP services.

use core::{
    pin::Pin,
    task::{Context, Poll},
};

use std::time::Instant;

/// Resettable deadline timer driving connection keep-alive, handshake timeouts,
/// and optional graceful cancellation.
pub trait Timer {
    /// Return the deadline currently armed on this timer.
    fn deadline(&self) -> Instant;

    /// Rearm the timer to expire at `deadline`.
    fn reset(self: Pin<&mut Self>, deadline: Instant);

    /// Poll whether `deadline` has been reached.
    fn poll_expire(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()>;

    /// Poll for an external graceful-shutdown cancellation signal.
    ///
    /// Implementations that support cancellation should resolve `Poll::Ready(())`
    /// once per cancellation event and return `Poll::Pending` afterwards so the
    /// timer remains usable for post-cancel drain timeouts.
    #[inline]
    fn poll_cancel(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        Poll::Pending
    }
}

/// Handle to a runtime-spawned local background task.
pub trait TaskHandle {
    /// Abort the spawned local task.
    fn abort(&self);
}

/// Per-worker async runtime abstraction for timers and `!Send` local task spawning.
pub trait Runtime {
    type Timer: Timer + 'static;
    type TaskHandle: TaskHandle;

    /// Create a timer initially armed at `deadline`.
    fn timer(&self, deadline: Instant) -> Self::Timer;

    /// Spawn a `!Send` task onto the current worker's local executor.
    fn spawn_local<F>(&self, fut: F) -> Self::TaskHandle
    where
        F: Future<Output = ()> + 'static;
}

#[cfg(feature = "runtime")]
pub mod tokio {
    use core::{
        convert::Infallible,
        pin::Pin,
        task::{Context, Poll},
    };
    use std::time::Instant;

    use pin_project_lite::pin_project;
    use xitca_service::Service;

    #[doc(hidden)]
    #[derive(Copy, Clone, Debug, Default)]
    pub struct NoCancel;

    /// Tokio timer factory with optional graceful-shutdown cancellation future.
    #[derive(Copy, Clone, Debug, Default)]
    pub struct Timer<F = NoCancel> {
        cancel: F,
    }

    impl Timer {
        #[inline]
        pub const fn new() -> Self {
            Self { cancel: NoCancel }
        }
    }

    impl<F> Timer<F> {
        /// Attach a factory producing a cancellation future for each connection timer.
        #[inline]
        pub fn with_cancel_handler<F2, Fut>(self, handler: F2) -> Timer<F2>
        where
            F2: Fn() -> Fut,
            Fut: Future + 'static,
        {
            Timer { cancel: handler }
        }
    }

    impl<F: Clone> Service for Timer<F> {
        type Response = Self;
        type Error = Infallible;

        async fn call(&self, _: ()) -> Result<Self::Response, Self::Error> {
            Ok(self.clone())
        }
    }

    pin_project! {
        #[doc(hidden)]
        pub struct CancelSleep<F> {
            #[pin]
            sleep: ::tokio::time::Sleep,
            #[pin]
            cancel: Option<F>,
        }
    }

    impl<F: Future> super::Timer for CancelSleep<F> {
        #[inline]
        fn deadline(&self) -> Instant {
            self.sleep.deadline().into_std()
        }

        #[inline]
        fn reset(self: Pin<&mut Self>, deadline: Instant) {
            self.project().sleep.reset(::tokio::time::Instant::from_std(deadline));
        }

        #[inline]
        fn poll_expire(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            self.project().sleep.poll(cx)
        }

        fn poll_cancel(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            let mut this = self.project();
            if this.cancel.as_mut().as_pin_mut().is_some_and(|c| c.poll(cx).is_ready()) {
                this.cancel.set(None);
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }
    }

    #[doc(hidden)]
    pub trait MakeTimer {
        type Timer: super::Timer + 'static;

        fn timer(&self, deadline: Instant) -> Self::Timer;
    }

    impl MakeTimer for Timer<NoCancel> {
        type Timer = ::tokio::time::Sleep;

        #[inline]
        fn timer(&self, deadline: Instant) -> Self::Timer {
            ::tokio::time::sleep_until(::tokio::time::Instant::from_std(deadline))
        }
    }

    impl<F, Fut> MakeTimer for Timer<F>
    where
        F: Fn() -> Fut,
        Fut: Future + 'static,
    {
        type Timer = CancelSleep<Fut>;

        #[inline]
        fn timer(&self, deadline: Instant) -> Self::Timer {
            CancelSleep {
                sleep: ::tokio::time::sleep_until(::tokio::time::Instant::from_std(deadline)),
                cancel: Some((self.cancel)()),
            }
        }
    }

    /// Tokio local runtime adapter implementing [`Runtime`](super::Runtime).
    #[derive(Copy, Clone, Debug, Default)]
    pub struct Runtime<T = Timer> {
        timer: T,
    }

    impl Runtime {
        #[inline]
        pub const fn new() -> Self {
            Self { timer: Timer::new() }
        }
    }

    impl<T> Runtime<T> {
        /// Replace the timer factory used by this runtime.
        #[inline]
        pub fn with_timer<T2>(self, timer: T2) -> Runtime<T2> {
            Runtime { timer }
        }
    }

    impl<T: Service> Service for Runtime<T> {
        type Response = Runtime<T::Response>;
        type Error = T::Error;

        async fn call(&self, _: ()) -> Result<Self::Response, Self::Error> {
            Ok(Runtime {
                timer: self.timer.call(()).await?,
            })
        }
    }

    impl super::Timer for ::tokio::time::Sleep {
        #[inline]
        fn deadline(&self) -> Instant {
            ::tokio::time::Sleep::deadline(self).into_std()
        }

        #[inline]
        fn reset(self: Pin<&mut Self>, deadline: Instant) {
            ::tokio::time::Sleep::reset(self, ::tokio::time::Instant::from_std(deadline));
        }

        #[inline]
        fn poll_expire(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            Future::poll(self, cx)
        }
    }

    impl super::TaskHandle for ::tokio::task::JoinHandle<()> {
        #[inline]
        fn abort(&self) {
            ::tokio::task::JoinHandle::abort(self);
        }
    }

    impl<T: MakeTimer> super::Runtime for Runtime<T> {
        type Timer = T::Timer;
        type TaskHandle = ::tokio::task::JoinHandle<()>;

        #[inline]
        fn timer(&self, deadline: Instant) -> Self::Timer {
            self.timer.timer(deadline)
        }

        #[inline]
        fn spawn_local<F>(&self, fut: F) -> Self::TaskHandle
        where
            F: Future<Output = ()> + 'static,
        {
            ::tokio::task::spawn_local(fut)
        }
    }
}

#[cfg(feature = "runtime")]
pub use self::tokio::{Runtime as TokioRuntime, Timer as TokioTimer};

#[cfg(all(test, any(feature = "http1", feature = "http2")))]
mod tests;
