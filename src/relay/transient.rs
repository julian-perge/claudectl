// Reply handles for one-shot connections (#511).
//
// A transient dial — `relay send-session`, `relay delegate` — is deliberately
// never put in `PeerRegistry` (#487): registering it under the sender's peer
// id put two connections under one id, and the collision rule closed one
// before its message was read. The listener therefore drops the
// `PeerConnection` and keeps only the reader thread, which is why frames still
// reach the serve loop.
//
// The cost was that nothing could write *back*. A transcript landed, was
// resumable, and the sender was never told: `reg.send_to(from_peer, &ack)`
// looked up a peer that had never been registered, and the ledger row stayed
// at `sent` forever — indistinguishable from a transfer that never arrived.
//
// So this is a map of write handles, kept beside the registry rather than in
// it. Nothing here participates in peer collision, heartbeats, or reconnect.
// An entry lives for one connection. It is dropped when a reply uses it, when
// the serve loop releases it because no reply will come, or by the periodic
// prune (see `TransientReplies`). The handle is an independent `TcpStream`
// clone, so the reader thread exiting on EOF does not close it.

use std::collections::HashMap;
use std::net::TcpStream;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::protocol::{self, Framing};
use super::{PeerId, RelayMessage};

/// Write handles for in-flight one-shot deliveries, one per connection.
/// Cloneable; every clone shares the one map.
///
/// A reply names the message it answers, by the peer it came from and its
/// message id, and goes back on the connection that message arrived on. Two
/// one-shot dials from one machine at the same time, such as a bus forward
/// and a lease request, therefore each get their own answer.
///
/// **Lifetime.** A connection's entry is removed when a reply uses it, or
/// when the serve loop calls `release` because no reply will come. A sender
/// may half-close its side and then wait for the answer, so the end of the
/// connection's reader does not remove the entry: the serve loop may not have
/// read the last message yet. `prune_stale`, which the serve loop calls every
/// tick, removes an entry whose reader ended more than `READER_DONE_GRACE`
/// ago, and any entry open longer than `MAX_OPEN`. A removed entry's socket is
/// shut down, so the sender sees the end of the connection at once.
#[derive(Clone, Default)]
pub struct TransientReplies {
    inner: Arc<Mutex<Handles>>,
}

/// How long a handle is kept after its connection's reader ended, so the
/// serve loop can still answer the last message. The serve loop reads its
/// messages once a second, so this leaves it many ticks.
const READER_DONE_GRACE: Duration = Duration::from_secs(30);

/// The longest a handle is kept at all. A one-shot sender that never closes
/// its side would otherwise hold one for the life of the process.
const MAX_OPEN: Duration = Duration::from_secs(10 * 60);

#[derive(Default)]
struct Handles {
    next_id: u64,
    conns: HashMap<u64, Handle>,
    /// Which connection each message arrived on, keyed by peer and message id.
    arrived_on: HashMap<(String, String), u64>,
}

struct Handle {
    stream: TcpStream,
    /// The framing its connection agreed (#562): a reply in the wrong framing
    /// is garbage to the reader waiting on the other end.
    framing: Framing,
    opened: Instant,
    /// When the connection's reader ended, if it has.
    reader_done: Option<Instant>,
}

impl Handles {
    fn close(&mut self, conn: u64) {
        if let Some(h) = self.conns.remove(&conn) {
            let _ = h.stream.shutdown(std::net::Shutdown::Both);
        }
        self.arrived_on.retain(|_, c| *c != conn);
    }

    fn prune(&mut self, now: Instant) {
        let stale: Vec<u64> = self
            .conns
            .iter()
            .filter(|(_, h)| {
                now.saturating_duration_since(h.opened) > MAX_OPEN
                    || h.reader_done
                        .is_some_and(|t| now.saturating_duration_since(t) > READER_DONE_GRACE)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            self.close(id);
        }
    }
}

impl TransientReplies {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep a reply handle for one connection, and return the sender its
    /// reader must write to. Each message the reader sends to it is recorded
    /// with this connection and then passed on to `forward_to`.
    pub fn remember(
        &self,
        stream: TcpStream,
        framing: Framing,
        forward_to: Sender<(PeerId, RelayMessage)>,
    ) -> Sender<(PeerId, RelayMessage)> {
        let conn = match self.inner.lock() {
            Ok(mut h) => {
                h.prune(Instant::now());
                h.next_id += 1;
                let id = h.next_id;
                h.conns.insert(
                    id,
                    Handle {
                        stream,
                        framing,
                        opened: Instant::now(),
                        reader_done: None,
                    },
                );
                id
            }
            Err(_) => return forward_to,
        };
        let (tx, rx) = channel::<(PeerId, RelayMessage)>();
        let inner = Arc::clone(&self.inner);
        std::thread::spawn(move || {
            for (peer, msg) in rx {
                if let Ok(mut h) = inner.lock() {
                    // A handle already released or pruned must not be found
                    // again through a later message.
                    if h.conns.contains_key(&conn) {
                        h.arrived_on
                            .insert((peer.as_str().to_string(), msg.id.clone()), conn);
                    }
                }
                if forward_to.send((peer, msg)).is_err() {
                    break;
                }
            }
            if let Ok(mut h) = inner.lock() {
                if let Some(handle) = h.conns.get_mut(&conn) {
                    handle.reader_done = Some(Instant::now());
                }
            }
        });
        tx
    }

    /// Answer the message `request_id` from `peer` on the connection it came
    /// on, and drop that connection's handle, whether or not the write worked.
    ///
    /// Taking the handle out first means a dead socket is removed rather than
    /// retried: an `EPIPE` from a stale handle reads exactly like "the peer is
    /// gone".
    pub fn reply(&self, peer: &PeerId, request_id: &str, msg: &RelayMessage) -> Result<(), String> {
        let Some(mut handle) = self.take(peer, request_id) else {
            return Err(format!("no open one-shot connection from {peer}"));
        };
        let written = protocol::write_frame(&mut handle.stream, msg, handle.framing)
            .map_err(|e| e.to_string());
        // Nothing else is written on a one-shot connection, so the sender may
        // see the end of it right after the answer.
        let _ = handle.stream.shutdown(std::net::Shutdown::Write);
        written
    }

    /// Drop the handle of the connection the message `request_id` from `peer`
    /// came on, because no reply will come. Its socket is shut down, so a
    /// sender waiting for an answer sees the end of the connection at once.
    pub fn release(&self, peer: &PeerId, request_id: &str) {
        if let Some(h) = self.take(peer, request_id) {
            let _ = h.stream.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Drop the handles `Lifetime` above describes as stale.
    pub fn prune_stale(&self) {
        self.prune_stale_at(Instant::now());
    }

    fn prune_stale_at(&self, now: Instant) {
        if let Ok(mut h) = self.inner.lock() {
            h.prune(now);
        }
    }

    fn take(&self, peer: &PeerId, request_id: &str) -> Option<Handle> {
        let mut h = self.inner.lock().ok()?;
        h.prune(Instant::now());
        let key = (peer.as_str().to_string(), request_id.to_string());
        let conn = h.arrived_on.get(&key).copied()?;
        let handle = h.conns.remove(&conn);
        h.close(conn);
        handle
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner.lock().map(|h| h.conns.len()).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream as Stream};

    fn a_socket() -> Stream {
        // A real connected socket, so `remember` holds the same kind of handle
        // it does in production. The listener is dropped immediately; nothing
        // here writes.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let client = Stream::connect(addr).expect("connect");
        let _ = listener.accept();
        client
    }

    fn delivered(
        replies: &TransientReplies,
        peer: &PeerId,
        id: &str,
    ) -> std::sync::mpsc::Receiver<(PeerId, RelayMessage)> {
        let (out, rx) = channel();
        let tx = replies.remember(a_socket(), Framing::Lines, out);
        tx.send((peer.clone(), message(id))).unwrap();
        // Keep the reader's side open, as a live connection would.
        std::mem::forget(tx);
        rx.recv().unwrap();
        rx
    }

    fn message(id: &str) -> RelayMessage {
        let mut m = super::super::transfer::build_received_message(
            "sess-1",
            std::path::Path::new("/tmp/sess-1.jsonl"),
            "/tmp",
            "receiver",
        );
        m.id = id.to_string();
        m
    }

    #[test]
    fn a_remembered_handle_is_taken_once() {
        let replies = TransientReplies::new();
        let peer = PeerId("sender-1".into());
        let _rx = delivered(&replies, &peer, "m1");
        assert_eq!(replies.len(), 1);

        // The first reply consumes the handle; a second has nothing to use,
        // which is what stops a stale socket being retried.
        let _ = replies.reply(&peer, "m1", &message("r"));
        assert_eq!(replies.len(), 0);
        let err = replies
            .reply(&peer, "m1", &message("r"))
            .expect_err("nothing left to use");
        assert!(err.contains("no open one-shot connection"), "got: {err}");
    }

    /// Two one-shot dials from one peer at once: each keeps its own handle,
    /// and a reply goes to the connection its request came on.
    #[test]
    fn two_deliveries_from_one_peer_each_get_their_own_handle() {
        let replies = TransientReplies::new();
        let peer = PeerId("sender-3".into());
        let _a = delivered(&replies, &peer, "lease-req");
        let _b = delivered(&replies, &peer, "bus-fwd");
        assert_eq!(replies.len(), 2);
        replies.reply(&peer, "bus-fwd", &message("r1")).unwrap();
        replies.reply(&peer, "lease-req", &message("r2")).unwrap();
        assert_eq!(replies.len(), 0);
    }

    /// A real socket pair whose receiving side `remember` holds. The
    /// receiver's own handle is dropped, so the held one is the last.
    fn half_closed_delivery(
        replies: &TransientReplies,
        peer: &PeerId,
        id: &str,
    ) -> std::io::BufReader<Stream> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let sender = Stream::connect(listener.local_addr().unwrap()).unwrap();
        let (receiver, _) = listener.accept().unwrap();
        let (out, rx) = channel();
        let tx = replies.remember(receiver.try_clone().unwrap(), Framing::Lines, out);
        drop(receiver);
        tx.send((peer.clone(), message(id))).unwrap();
        rx.recv().unwrap();
        sender.shutdown(std::net::Shutdown::Write).unwrap();
        // The reader reached the end of the connection.
        drop(tx);
        let deadline = Instant::now() + Duration::from_secs(5);
        while replies
            .inner
            .lock()
            .unwrap()
            .conns
            .values()
            .any(|h| h.reader_done.is_none())
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        sender
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        std::io::BufReader::new(sender)
    }

    /// A session transfer half-closes its side and then waits for the ack, so
    /// the receiver's reader ends before the serve loop answers. The answer
    /// must still reach the sender, followed by the end of the connection.
    #[test]
    fn a_reply_after_the_sender_half_closed_still_arrives() {
        let replies = TransientReplies::new();
        let peer = PeerId("sender-4".into());
        let mut read = half_closed_delivery(&replies, &peer, "last-chunk");
        replies.reply(&peer, "last-chunk", &message("ack")).unwrap();
        let got = protocol::read_message(&mut read).unwrap().unwrap();
        assert_eq!(got.id, "ack");
        assert!(protocol::read_message(&mut read).unwrap().is_none());
    }

    #[test]
    fn a_released_handle_ends_the_connection_at_once() {
        let replies = TransientReplies::new();
        let peer = PeerId("sender-5".into());
        let mut read = half_closed_delivery(&replies, &peer, "bad-chunk");
        replies.release(&peer, "bad-chunk");
        assert_eq!(replies.len(), 0);
        assert!(protocol::read_message(&mut read).unwrap().is_none());
    }

    #[test]
    fn prune_stale_drops_old_handles_whatever_the_reader_does() {
        let replies = TransientReplies::new();
        let (out, _rx) = channel();
        let _done = replies.remember(a_socket(), Framing::Lines, out.clone());
        let _open = replies.remember(a_socket(), Framing::Lines, out);
        let now = Instant::now();
        {
            let mut h = replies.inner.lock().unwrap();
            for (id, handle) in h.conns.iter_mut() {
                handle.opened = now;
                if *id == 1 {
                    handle.reader_done = Some(now);
                }
            }
        }
        replies.prune_stale_at(now + READER_DONE_GRACE);
        assert_eq!(replies.len(), 2, "both kept within the grace period");
        replies.prune_stale_at(now + READER_DONE_GRACE + Duration::from_secs(1));
        assert_eq!(replies.len(), 1, "the one whose reader ended is gone");
        replies.prune_stale_at(now + MAX_OPEN + Duration::from_secs(1));
        assert_eq!(replies.len(), 0, "a connection that never ends is gone too");
    }

    #[test]
    fn a_message_on_a_released_connection_is_not_recorded() {
        let replies = TransientReplies::new();
        let (out, rx) = channel();
        let tx = replies.remember(a_socket(), Framing::Lines, out);
        replies.inner.lock().unwrap().close(1);
        tx.send((PeerId("p".into()), message("late"))).unwrap();
        rx.recv().unwrap();
        assert!(replies.inner.lock().unwrap().arrived_on.is_empty());
    }
}
