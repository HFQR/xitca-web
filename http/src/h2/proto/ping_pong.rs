use core::{pin::Pin, time::Duration};

use std::io;

use crate::{
    date::{DateTime, DateTimeHandle},
    runtime::Timer,
    util::timer::{KeepAlive, TimeoutState},
};

use super::{
    flow::{Error, FlowControlLock},
    frame::reason::Reason,
};

pub(crate) struct PingPong<'a, T> {
    timer: Pin<&'a mut KeepAlive<T>>,
    flow: &'a FlowControlLock,
    date: &'a DateTimeHandle,
    ka_dur: Duration,
}

impl<'a, T: Timer> PingPong<'a, T> {
    pub(crate) fn new(
        mut timer: Pin<&'a mut KeepAlive<T>>,
        flow: &'a FlowControlLock,
        date: &'a DateTimeHandle,
        ka_dur: Duration,
    ) -> Self {
        timer.as_mut().update(date.now() + ka_dur);
        Self {
            timer,
            flow,
            date,
            ka_dur,
        }
    }

    pub(crate) async fn tick(&mut self) -> io::Result<()> {
        match self.timer.as_mut().await {
            TimeoutState::Expired => {
                self.flow.borrow_mut().try_set_pending_ping()?;
                self.timer.as_mut().update(self.date.now() + self.ka_dur);
            }
            TimeoutState::Cancel => {
                self.flow.borrow_mut().go_away(Error::GoAway(Reason::NO_ERROR));
            }
        }

        Ok(())
    }
}
