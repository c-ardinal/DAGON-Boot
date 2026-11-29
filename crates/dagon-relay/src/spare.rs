//! A node's uplink with a spare beside it: the link of a ring that also
//! reaches the node from the coordinator's side (`[relay]
//! answers_on_spare` in its MCU definition). [`Spared`] is one
//! [`Link`] to [`serve`](crate::serve): a request arrives on either link
//! and its reply leaves on the link it came on, so the node's agent and
//! relay state are held once.

use dagon_port::{Link, LinkError, LinkKind, Reconnect};
use embassy_futures::select::{select, Either};

/// The link the last request arrived on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Up,
    Spare,
}

/// The uplink `up` and the spare link `spare`, read together. Its kind,
/// address and reconnect behaviour are the uplink's (the agent's events
/// name the uplink); its payload is the smaller of the two, so a reply
/// fits whichever link it leaves on. A read waits on both links and is
/// dropped on the one that did not complete, so each link's read must keep
/// a partial frame in the link (as the UART targets' readers do).
pub struct Spared<U, S> {
    up: U,
    spare: S,
    from: Side,
}

impl<U: Link, S: Link> Spared<U, S> {
    pub fn new(up: U, spare: S) -> Self {
        Spared {
            up,
            spare,
            from: Side::Up,
        }
    }

    /// The link the last request arrived on (the uplink before any).
    pub fn from(&self) -> Side {
        self.from
    }
}

impl<U: Link, S: Link> Link for Spared<U, S> {
    fn max_payload(&self) -> usize {
        self.up.max_payload().min(self.spare.max_payload())
    }

    fn reconnect(&self) -> Reconnect {
        self.up.reconnect()
    }

    fn kind(&self) -> LinkKind {
        self.up.kind()
    }

    fn addr(&self) -> u8 {
        self.up.addr()
    }

    /// The next frame of either link (the uplink's first when both have
    /// one); a link's timeout ends the read too.
    async fn read_frame(&mut self) -> Result<&[u8], LinkError> {
        let Spared { up, spare, from } = self;
        match select(up.read_frame(), spare.read_frame()).await {
            Either::First(r) => {
                *from = Side::Up;
                r
            }
            Either::Second(r) => {
                *from = Side::Spare;
                r
            }
        }
    }

    async fn write_frame(&mut self, frame: &[u8]) -> Result<(), LinkError> {
        match self.from {
            Side::Up => self.up.write_frame(frame).await,
            Side::Spare => self.spare.write_frame(frame).await,
        }
    }

    async fn no_reply(&mut self) -> Result<(), LinkError> {
        match self.from {
            Side::Up => self.up.no_reply().await,
            Side::Spare => self.spare.no_reply().await,
        }
    }

    async fn flush(&mut self) -> Result<(), LinkError> {
        match self.from {
            Side::Up => self.up.flush().await,
            Side::Spare => self.spare.flush().await,
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use core::future::Future;
    use core::pin::pin;
    use core::task::{Context, Poll, Waker};
    use std::vec::Vec;

    /// A link whose frames are queued in advance; an empty queue never
    /// completes a read (pending), so the other link answers.
    struct Queued {
        frames: Vec<Vec<u8>>,
        current: Vec<u8>,
        sent: Vec<Vec<u8>>,
        payload: usize,
    }

    impl Queued {
        fn new(frames: &[&[u8]], payload: usize) -> Self {
            Queued {
                frames: frames.iter().rev().map(|f| f.to_vec()).collect(),
                current: Vec::new(),
                sent: Vec::new(),
                payload,
            }
        }
    }

    impl Link for Queued {
        fn max_payload(&self) -> usize {
            self.payload
        }
        fn reconnect(&self) -> Reconnect {
            Reconnect::Persistent
        }
        fn kind(&self) -> LinkKind {
            LinkKind::Uart
        }
        async fn read_frame(&mut self) -> Result<&[u8], LinkError> {
            match self.frames.pop() {
                Some(f) => {
                    self.current = f;
                    Ok(&self.current)
                }
                None => core::future::pending().await,
            }
        }
        async fn write_frame(&mut self, frame: &[u8]) -> Result<(), LinkError> {
            self.sent.push(frame.to_vec());
            Ok(())
        }
    }

    fn now<F: Future>(f: F) -> F::Output {
        let mut f = pin!(f);
        match f.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("the read did not complete"),
        }
    }

    #[test]
    fn a_reply_leaves_on_the_link_its_request_came_on() {
        let mut l = Spared::new(Queued::new(&[b"u1"], 128), Queued::new(&[b"s1", b"s2"], 64));
        assert_eq!(l.max_payload(), 64);
        // Both have a frame: the uplink's is read first.
        assert_eq!(now(l.read_frame()), Ok(&b"u1"[..]));
        assert_eq!(l.from(), Side::Up);
        now(l.write_frame(b"r1")).unwrap();
        // The uplink has none left: the spare's are read, in order.
        assert_eq!(now(l.read_frame()), Ok(&b"s1"[..]));
        assert_eq!(l.from(), Side::Spare);
        now(l.write_frame(b"r2")).unwrap();
        assert_eq!(now(l.read_frame()), Ok(&b"s2"[..]));
        now(l.write_frame(b"r3")).unwrap();
        assert_eq!(l.up.sent, [b"r1".to_vec()]);
        assert_eq!(l.spare.sent, [b"r2".to_vec(), b"r3".to_vec()]);
    }
}
