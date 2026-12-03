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
// it. Nothing here participates in peer collision, heartbeats, or reconnect;
// an entry lives for one connection and is dropped as soon as it is used or
// the connection ends. The handle is an independent `TcpStream` clone, so the
// reader thread exiting on EOF does not close it.

use std::collections::HashMap;
use std::net::TcpStream;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};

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
/// **Lifetime.** A connection's entry is removed when a reply uses it, and
/// when its reader reaches the end of the connection, so the map holds only
/// connections that are still open.
#[derive(Clone, Default)]
pub struct TransientReplies {
    inner: Arc<Mutex<Handles>>,
}

#[derive(Default)]
struct Handles {
    next_id: u64,
    /// Each handle with the framing its connection agreed (#562): a reply in
    /// the wrong framing is garbage to the reader waiting on the other end.
    conns: HashMap<u64, (TcpStream, Framing)>,
    /// Which connection each message arrived on, keyed by peer and message id.
    arrived_on: HashMap<(String, String), u64>,
}

impl Handles {
    fn close(&mut self, conn: u64) {
        self.conns.remove(&conn);
        self.arrived_on.retain(|_, c| *c != conn);
    }
}

impl TransientReplies {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep a reply handle for one connection, and return the sender its
    /// reader must write to. Every message passes through here on its way to
    /// `forward_to`, which records the connection it came on. When the reader
    /// stops, the handle is dropped.
    pub fn remember(
        &self,
        stream: TcpStream,
        framing: Framing,
        forward_to: Sender<(PeerId, RelayMessage)>,
    ) -> Sender<(PeerId, RelayMessage)> {
        let conn = match self.inner.lock() {
            Ok(mut h) => {
                h.next_id += 1;
                let id = h.next_id;
                h.conns.insert(id, (stream, framing));
                id
            }
            Err(_) => return forward_to,
        };
        let (tx, rx) = channel::<(PeerId, RelayMessage)>();
        let inner = Arc::clone(&self.inner);
        std::thread::spawn(move || {
            for (peer, msg) in rx {
                if let Ok(mut h) = inner.lock() {
                    h.arrived_on
                        .insert((peer.as_str().to_string(), msg.id.clone()), conn);
                }
                if forward_to.send((peer, msg)).is_err() {
                    break;
                }
            }
            if let Ok(mut h) = inner.lock() {
                h.close(conn);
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
        let Some((mut stream, framing)) = self.take(peer, request_id) else {
            return Err(format!("no open one-shot connection from {peer}"));
        };
        protocol::write_frame(&mut stream, msg, framing).map_err(|e| e.to_string())
    }

    fn take(&self, peer: &PeerId, request_id: &str) -> Option<(TcpStream, Framing)> {
        let mut h = self.inner.lock().ok()?;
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

    #[test]
    fn a_closed_connection_drops_its_handle() {
        let replies = TransientReplies::new();
        let (out, rx) = channel();
        let tx = replies.remember(a_socket(), Framing::Lines, out);
        assert_eq!(replies.len(), 1);
        drop(tx);
        drop(rx);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while replies.len() > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(replies.len(), 0);
    }
}
