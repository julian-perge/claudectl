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
- `busfwd.rs`: the bus between machines (#528). The address `role@peer` names a role on another machine. The bus hub is the peer named in `[relay] lease_authority`. The sender dials the hub one-shot with `bus_forward` and waits for one `bus_forward_result`; the sender picks the forward id, so a retry finds the same row. The hub sends the message on at once when the target is connected and agreed the `bus-forward` feature. Otherwise it queues the row in `forwards` (`src/bus/forwards.rs`), a `relay serve` timer flushes the queue, and rows expire after 7 days. The target stores the message with the hop count plus 1 and acknowledges it, with `role_bound: false` when no role is bound to the name there, and the hub deletes the row only after that. When the target is connected, the hub holds the sender's answer (`Bridge::held`) for up to `HUB_ACK_WAIT_MS` and passes on the target's outcome, so the sender sees `delivered` or `delivered_unbound` (#13). Without an acknowledgement in that time, the sender gets `sent`. A queued message gets no later word
- `agent.rs`: keeps `relay serve` running across logout and reboot (#438), as a service managed from the CLI (launchd on macOS, systemd on Linux, Task Scheduler on Windows). `relay serve` never reads stdin, so it runs headless. There is no graceful shutdown, because every relay file is written atomically
- `capabilities.rs`: what a peer can run, probed and not declared (#536). A peer advertises on the heartbeat whether `claude` is present and logged in, and the delegator checks that before it sends a task
- `features.rs`: protocol version and feature negotiation (#559). The dialler sends its `proto` and features, and the acceptor answers with the features both sides have. A new message type goes only over a link that agreed its feature. `proto` changes only for a change an older peer cannot survive. A peer with no `proto` key gets proto 0 and no features
- `hivejoin.rs`: the hive join handshake (#434), `HiveJoinRequest` and `HiveJoinResult`. Only the host can enforce `join_policy`, so admission is a decision the host records. `decide_join` holds the whole policy and is tested without a socket
- `hivesync.rs`: the gossip half of both relay loops (#455): inbound handling, the membership gates and a periodic sync tick. `cmd_serve` and `run_connect_loop` both call it, so the two loops cannot drift apart. The tick is safe to run often, because `GossipEngine::generate_sync_messages` sends only what a peer has not had
- `lease.rs`: fleet-wide leases (#569). The `[relay] lease_authority` peer keeps every fleet lease in its own coord store, as a lease row whose owner is `<session>@<peer>`. A requester sends `lease_claim`, `lease_release` or `lease_list` over a one-shot dial, only on a link that agreed `lease-fleet`. `--wait` polls with a waiter id. The authority renews a lease while the owner's heartbeat lists the session as running, and it uses only its own clock for expiry. The requester picks the lease id, so a retry finds its own lease
- `netif.rs`: the addresses this machine can be reached at (#541), from `getifaddrs`. A pure filter picks the ones worth advertising, so a peer can learn a second route when the first one stops working
- `outcome.rs`: the cost and result of a delegated `claude --print` run (#493), read from `--output-format json`. It uses Claude Code's own numbers, not `monitor.rs` and the pricing table. `parse` returns `None` when the output is not that JSON, and the caller then falls back to the exit status. `SUMMARY_CAP` limits the result text that crosses the wire
- `transfer.rs`: moves a conversation to another machine (#478). The payload is the one transcript file, placed at the path that `claude --resume` derives from the cwd; the sidecar folder is not needed. It is sent in chunks under the 1 MiB frame cap, not compressed, and refused above `MAX_TRANSCRIPT_BYTES`
- `transient.rs`: reply handles for one-shot connections (#511), such as `relay send-session`, `relay delegate`, a fleet lease request or a bus forward. These connections are never put in `PeerRegistry` (#487), so this map of write handles is how the serve loop answers them. An entry lasts for one connection: a reply uses it, the serve loop releases it, or the periodic prune drops it
