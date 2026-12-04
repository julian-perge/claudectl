---
paths:
  - "src/relay/**"
---

Moved from CLAUDE.md on 2026-12-03. Claude Code loads this file when a session reads a file under the paths above.

**Relay** (`src/relay/`): Cross-machine TCP transport (feature-gated behind `relay`).
- `mod.rs` — PeerId, RelayMessage, MessageType, identity persistence, peer PSK storage
- `headroom.rs` — A peer's advertised headroom and `[relay] tags` (#571), carried on the heartbeat only over links that agreed the `headroom` feature, kept at `peers/<id>.headroom` stamped with *our* receive time so a quiet peer can be judged stale
- `advertise.rs` — Collects this machine's sessions for the heartbeat (throttled to 5s) and publishes the fleet snapshot peers report; `relay fleet` and the TUI read it
- `crypto.rs` — Inline SHA-256 + HMAC-SHA256, PSK generation/formatting
- `protocol.rs` — NDJSON framing over TCP, HMAC challenge-response auth
- `peer.rs` — PeerConnection: connect, send, reader thread, heartbeat, reconnect
- `listener.rs` — TcpListener accept loop with auth rate limiting, max peers
- `mesh.rs` — PeerRegistry: broadcast, send_to, message dedup, heartbeat tick
- `delegation.rs` — DelegationContext, message builders for DelegateTask/TaskStatus/TaskHandoff/TaskInterrupt
- `worker.rs` — RemoteWorker: accepts delegated tasks, spawns claude sessions, reports status
- `invite.rs` — Invite codes (base32), word phrases (256-word list), invite links (cctl://), QR rendering
- `lan.rs` — UDP broadcast LAN discovery: announcer and scanner threads
- `cli.rs` — CLI dispatch for all relay subcommands (serve, invite, join, discover, delegate, etc.)
- `busfwd.rs`: the bus between machines (#528). The address `role@peer` names a role on another machine. The bus hub is the peer named in `[relay] lease_authority`. The sender dials the hub one-shot with `bus_forward` and waits for one `bus_forward_result`; the sender picks the forward id, so a retry finds the same row. The hub sends the message on at once when the target is connected and agreed the `bus-forward` feature. Otherwise it queues the row in `forwards` (`src/bus/forwards.rs`), a `relay serve` timer flushes the queue, and rows expire after 7 days. The target stores the message with the hop count plus 1 and acknowledges it, and the hub deletes the row only after that. The original sender gets no word of the final delivery
