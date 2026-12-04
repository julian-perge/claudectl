//! The bus between machines (#528).
//!
//! A bus address `role@peer` names a role on another machine. One peer, the
//! bus hub, passes such messages on. The hub is the peer named in
//! `[relay] lease_authority`: the always-on node that every machine is
//! already paired with for fleet leases.
//!
//! - The sender (`bus send`, or the MCP `publish`) has no relay link of its
//!   own. It dials the hub one-shot, sends `bus_forward`, and waits for one
//!   `bus_forward_result`, the way a fleet lease request does. The sender
//!   picks the forward id, so a retry after a lost answer finds the same row
//!   on the hub.
//! - The hub resolves the peer part, sends the message on at once when the
//!   target is connected and agreed `bus-forward`, and otherwise keeps it in
//!   the `forwards` table of its `bus.db`. A timer in `relay serve` sends
//!   what is queued when the target is connected. Rows older than 7 days are
//!   deleted.
//! - The target stores the message in its own `bus.db` with the hop count
//!   plus 1, and acknowledges it. The hub deletes a row only after that
//!   acknowledgement. A repeat of the same forward is stored once.
//! - When the target is connected, the hub holds its answer to the sender
//!   for up to `HUB_ACK_WAIT_MS` and passes on the target's acknowledgement,
//!   so the sender learns that the message is in the inbox and whether a role
//!   is bound to its name there (#13). Without an acknowledgement in that
//!   time, the hub answers `sent`. A queued message gets no later word.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::{Value, json};

use super::features::{self, Features};
use super::mesh::PeerRegistry;
use super::peer::PeerState;
use super::{MessageType, PeerId, RelayMessage, epoch_ms, gen_msg_id};
use crate::bus::forwards::{self, ForwardRow};
use crate::bus::policy::{self, DEFAULT_MAX_BODY_BYTES, DEFAULT_MAX_HOPS};

/// How long the hub keeps a message it could not deliver.
pub const QUEUE_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// How often `relay serve` on the hub looks at its queue.
pub const FLUSH_INTERVAL: Duration = Duration::from_secs(5);

/// How long the hub waits for an acknowledgement before it sends a row
/// again. A link can look connected for a while after it died, and a frame
/// written to it then is lost.
pub const RESEND_AFTER_MS: u64 = 60_000;

/// How long a sender waits for the hub's answer before it tries again.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the hub holds its answer to a sender for the target's
/// acknowledgement. The hub and the target each handle messages once a
/// second, so an acknowledgement usually comes back within 1 to 2 s. The hub
/// checks for a hold that ran out once a second too, so even without an
/// acknowledgement the sender gets its answer within about 3.5 s, inside its
/// 5 s `REQUEST_TIMEOUT`.
pub const HUB_ACK_WAIT_MS: u64 = 2_500;

/// How many times a sender sends one forward before it gives up.
pub const REQUEST_ATTEMPTS: u32 = 3;

const MAX_NAME_LEN: usize = 128;
const MAX_ID_LEN: usize = 96;
const MAX_SUBJECT_LEN: usize = 256;

// ── Addresses ───────────────────────────────────────────────────────────

/// A role on another machine. `peer` is what the sender wrote after the last
/// `@`: a peer id or the name a hive member joined with. The hub resolves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    pub role: String,
    pub peer: String,
}

impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}", self.role, self.peer)
    }
}

/// Split an address at its last `@`. `None` when there is no `@`, when
/// either side is empty, or when the peer part cannot be a peer name.
pub fn split_address(address: &str) -> Option<Address> {
    let (role, peer) = address.rsplit_once('@')?;
    if role.is_empty() || !is_peer_name(peer) {
        return None;
    }
    Some(Address {
        role: role.to_string(),
        peer: peer.to_string(),
    })
}

/// A peer id, or a name a hive member joined with: no spaces, no control
/// characters and no `@`, and at most 128 bytes.
fn is_peer_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_NAME_LEN
        && !s
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '@')
}

/// Where a message for an address goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// A role on this machine, under this name.
    Local(String),
    /// Ask the hub. If the hub knows no such peer, the message stays local
    /// under the full address, as it did before #528.
    Remote(Address),
}

/// Decide where a message for `address` goes, before anything is sent.
///
/// The address stays a local role when it has no peer part, when a role
/// with the full address is bound here, or when no hub is configured. That
/// keeps every local role that worked before #528 working. A peer part that
/// is this machine's own id names a local role. A reserved role is refused,
/// because the supervisor roles stay on their own machine.
pub fn plan(
    address: &str,
    me: &str,
    hub: Option<&str>,
    bound_locally: bool,
) -> Result<Plan, String> {
    let Some(addr) = split_address(address) else {
        return Ok(Plan::Local(address.to_string()));
    };
    if bound_locally || hub.is_none() {
        return Ok(Plan::Local(address.to_string()));
    }
    if addr.peer == me {
        return Ok(Plan::Local(addr.role));
    }
    check_role(&addr.role)?;
    Ok(Plan::Remote(addr))
}

fn check_role(role: &str) -> Result<(), String> {
    policy::check_not_session_address(role).map_err(|e| e.to_string())?;
    policy::validate_role_name(role)
        .map_err(|_| format!("reserved role '{role}' cannot be a cross-machine address"))?;
    if role.is_empty() || role.len() > MAX_NAME_LEN || role.chars().any(char::is_control) {
        return Err("invalid role".to_string());
    }
    Ok(())
}

// ── The message ─────────────────────────────────────────────────────────

/// One bus message on its way to another machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forward {
    /// Picked by the sender. With `origin_peer`, it names the message on
    /// every machine.
    pub forward_id: String,
    /// The peer the message came from. The hub sets it from the link it
    /// authenticated; a sender never sends it.
    pub origin_peer: Option<String>,
    pub to_role: String,
    pub to_peer: String,
    pub sender_role: Option<String>,
    pub subject: String,
    pub msg_type: String,
    pub body: String,
    pub priority: String,
    pub thread_id: Option<String>,
    /// The hop count of the message on the sending machine.
    pub hop: u32,
}

impl Forward {
    pub fn to_payload(&self) -> Value {
        let mut p = json!({
            "forward_id": self.forward_id,
            "to_role": self.to_role,
            "to_peer": self.to_peer,
            "subject": self.subject,
            "msg_type": self.msg_type,
            "body": self.body,
            "priority": self.priority,
            "hop": self.hop,
        });
        if let Some(v) = &self.origin_peer {
            p["origin_peer"] = json!(v);
        }
        if let Some(v) = &self.sender_role {
            p["sender_role"] = json!(v);
        }
        if let Some(v) = &self.thread_id {
            p["thread_id"] = json!(v);
        }
        p
    }

    /// Read and check a forward. It came from a peer, so every string is
    /// bounded, and the bus policy runs again here.
    pub fn from_payload(p: &Value) -> Result<Self, String> {
        let s = |key: &str| p.get(key).and_then(Value::as_str);
        let forward_id = forward_id(s("forward_id").unwrap_or(""))?;
        let to_role = s("to_role").unwrap_or("").to_string();
        check_role(&to_role)?;
        let to_peer = s("to_peer").unwrap_or("").to_string();
        if !is_peer_name(&to_peer) {
            return Err("invalid to_peer".to_string());
        }
        let origin_peer = match s("origin_peer") {
            Some(o) if super::is_valid_peer_id(o) => Some(o.to_string()),
            Some(_) => return Err("invalid origin_peer".to_string()),
            None => None,
        };
        let sender_role = optional_text(s("sender_role"), "sender_role")?;
        let thread_id = optional_text(s("thread_id"), "thread_id")?;
        let subject = s("subject").unwrap_or("").to_string();
        if subject.len() > MAX_SUBJECT_LEN {
            return Err("subject too long".to_string());
        }
        policy::validate_subject(&subject).map_err(|e| e.to_string())?;
        let msg_type = s("msg_type").unwrap_or("").to_string();
        policy::validate_type(&msg_type).map_err(|e| e.to_string())?;
        let body = s("body").ok_or("missing body")?.to_string();
        policy::validate_body(&body, DEFAULT_MAX_BODY_BYTES).map_err(|e| e.to_string())?;
        let priority = s("priority").unwrap_or("normal").to_string();
        if !matches!(priority.as_str(), "high" | "normal" | "low") {
            return Err("priority must be high, normal or low".to_string());
        }
        let hop = p.get("hop").and_then(Value::as_u64).ok_or("missing hop")?;
        let hop = u32::try_from(hop).map_err(|_| "hop out of range".to_string())?;
        check_hop(hop)?;
        Ok(Forward {
            forward_id,
            origin_peer,
            to_role,
            to_peer,
            sender_role,
            subject,
            msg_type,
            body,
            priority,
            thread_id,
            hop,
        })
    }
}

/// The target stores a forward one hop further on, so a forward is refused
/// wherever it is checked when that next hop would pass the cap.
fn check_hop(hop: u32) -> Result<(), String> {
    policy::validate_hop_count(hop.saturating_add(1), DEFAULT_MAX_HOPS).map_err(|e| e.to_string())
}

fn forward_id(raw: &str) -> Result<String, String> {
    let ok = !raw.is_empty()
        && raw.len() <= MAX_ID_LEN
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.');
    if ok {
        Ok(raw.to_string())
    } else {
        Err("invalid forward_id".to_string())
    }
}

fn optional_text(v: Option<&str>, what: &str) -> Result<Option<String>, String> {
    match v {
        None => Ok(None),
        Some(t) if t.len() <= MAX_NAME_LEN && !t.chars().any(char::is_control) => {
            Ok(Some(t.to_string()))
        }
        Some(_) => Err(format!("invalid {what}")),
    }
}

/// The name a forwarded message has in the target's `bus.db`. The forward
/// id alone is picked by a sender, so it is unique only per origin.
fn origin_id(origin_peer: &str, forward_id: &str) -> String {
    format!("{origin_peer}/{forward_id}")
}

// ── Outcomes ────────────────────────────────────────────────────────────

/// The answer in a `bus_forward_result`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The hub sent the message to the target. No acknowledgement yet.
    Sent,
    /// The target is not connected. The hub keeps the message for 7 days.
    Queued,
    /// The message is in the target's inbox.
    Delivered,
    /// The message is in the target's inbox, but no role is bound to its
    /// name there, so no session gets it by itself. `bus inbox --role <name>`
    /// on the target reads it (#13). On the wire this is `delivered` with
    /// `role_bound: false`, so an older hub or sender reads it as
    /// `delivered`.
    DeliveredUnbound,
    /// The target already had this message.
    Duplicate,
    /// The target is connected, but its claudectl has no `bus-forward`. The
    /// hub keeps the message, so an upgrade within 7 days still gets it.
    Unsupported(String),
    /// The hub knows no peer by this name.
    UnknownPeer,
    /// Not delivered, and never will be. The reason says why.
    Refused(String),
    /// The peer that answered does not take bus messages from the peer that
    /// sent this one: its `lease_authority` names another peer or none. The
    /// hub keeps the message and sends it again, so a fixed config within 7
    /// days still gets it.
    WrongHub(String),
}

impl Outcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Sent => "sent",
            Outcome::Queued => "queued",
            Outcome::Delivered => "delivered",
            Outcome::DeliveredUnbound => "delivered_unbound",
            Outcome::Duplicate => "duplicate",
            Outcome::Unsupported(_) => "unsupported",
            Outcome::UnknownPeer => "unknown_peer",
            Outcome::Refused(_) => "refused",
            Outcome::WrongHub(_) => "wrong_hub",
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Outcome::Unsupported(r) | Outcome::Refused(r) | Outcome::WrongHub(r) => Some(r),
            _ => None,
        }
    }

    /// Whether the receiver is done with the message, so the hub can delete
    /// its row.
    fn is_final(&self) -> bool {
        matches!(
            self,
            Outcome::Delivered
                | Outcome::DeliveredUnbound
                | Outcome::Duplicate
                | Outcome::Refused(_)
        )
    }

    fn to_payload(&self, forward_id: &str, origin_peer: Option<&str>) -> Value {
        let mut p = match self {
            Outcome::DeliveredUnbound => {
                json!({"forward_id": forward_id, "outcome": "delivered", "role_bound": false})
            }
            _ => json!({"forward_id": forward_id, "outcome": self.as_str()}),
        };
        if let Some(o) = origin_peer {
            p["origin_peer"] = json!(o);
        }
        if let Some(r) = self.reason() {
            p["reason"] = json!(r);
        }
        p
    }

    pub fn from_payload(p: &Value) -> Option<Outcome> {
        let reason = || {
            p.get("reason")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .filter(|c| !c.is_control())
                .take(512)
                .collect::<String>()
        };
        Some(match p.get("outcome")?.as_str()? {
            "sent" => Outcome::Sent,
            "queued" => Outcome::Queued,
            "delivered" if p.get("role_bound").and_then(Value::as_bool) == Some(false) => {
                Outcome::DeliveredUnbound
            }
            "delivered" => Outcome::Delivered,
            "duplicate" => Outcome::Duplicate,
            "unsupported" => Outcome::Unsupported(reason()),
            "unknown_peer" => Outcome::UnknownPeer,
            "refused" => Outcome::Refused(reason()),
            "wrong_hub" => Outcome::WrongHub(reason()),
            _ => return None,
        })
    }
}

fn message(me: &str, msg_type: MessageType, payload: Value) -> RelayMessage {
    RelayMessage {
        id: gen_msg_id(),
        msg_type,
        from_peer: me.to_string(),
        timestamp: epoch_ms(),
        payload,
    }
}

// ── What the hub knows ──────────────────────────────────────────────────

/// The state of the hub's link to a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    Down,
    /// Connected, but the link did not agree `bus-forward`.
    NoFeature,
    Up,
}

/// The hub's view of its links. The registry in production, a map in tests.
pub trait Links {
    fn link(&self, peer: &str) -> Link;
}

impl Links for PeerRegistry {
    fn link(&self, peer: &str) -> Link {
        match self.get_peer(peer) {
            Some(c) if c.state == PeerState::Connected => {
                if c.features.has(features::BUS_FORWARD) {
                    Link::Up
                } else {
                    Link::NoFeature
                }
            }
            _ => Link::Down,
        }
    }
}

/// A process with no registry, such as `bus send` on the hub itself. Every
/// message is queued, and `relay serve` sends it.
pub struct NoLinks;

impl Links for NoLinks {
    fn link(&self, _peer: &str) -> Link {
        Link::Down
    }
}

/// Who the hub knows. The files under `~/.claudectl` in production.
pub trait Directory {
    /// The peer id for a peer id or a hive member's name. `Ok(None)` when no
    /// such peer is paired with this machine, and an error when the name
    /// belongs to more than one member.
    fn resolve(&self, name: &str) -> Result<Option<String>, String>;
    /// Whether this peer is a hive member that may only read (`hive.read`).
    fn is_reader(&self, peer: &str) -> bool;
}

/// The real directory: paired peers have a PSK file, and hive members and
/// their names are in the hive roster.
pub struct LocalDirectory {
    me: String,
    #[cfg(feature = "hive")]
    roster: crate::hive::membership::Roster,
    has_psk: fn(&str) -> bool,
}

impl LocalDirectory {
    pub fn new(me: &str) -> Self {
        LocalDirectory {
            me: me.to_string(),
            #[cfg(feature = "hive")]
            roster: crate::hive::membership::Roster::local(),
            has_psk: |peer| super::load_peer_psk(peer).is_some(),
        }
    }

    #[cfg(all(test, feature = "hive"))]
    fn with_roster(
        me: &str,
        roster: crate::hive::membership::Roster,
        has_psk: fn(&str) -> bool,
    ) -> Self {
        LocalDirectory {
            me: me.to_string(),
            roster,
            has_psk,
        }
    }

    fn is_paired(&self, peer: &str) -> bool {
        peer == self.me || (self.has_psk)(peer)
    }
}

impl Directory for LocalDirectory {
    fn resolve(&self, name: &str) -> Result<Option<String>, String> {
        if super::is_valid_peer_id(name) && self.is_paired(name) {
            return Ok(Some(name.to_string()));
        }
        #[cfg(feature = "hive")]
        {
            // A member's name is the label of its latest join request. A
            // member that asked again under another name has that name now.
            let mut latest = std::collections::BTreeMap::new();
            for r in self.roster.list_requests() {
                latest.insert(r.peer_id, r.peer_label);
            }
            let found: Vec<String> = latest
                .into_iter()
                .filter(|(_, label)| label.as_deref() == Some(name))
                .map(|(peer, _)| peer)
                .filter(|p| self.roster.is_member(p) && self.is_paired(p))
                .collect();
            match found.as_slice() {
                [] => {}
                [one] => return Ok(Some(one.clone())),
                many => {
                    return Err(format!(
                        "the name '{name}' belongs to more than one hive member ({}); address one by its peer id",
                        many.join(", ")
                    ));
                }
            }
        }
        Ok(None)
    }

    fn is_reader(&self, _peer: &str) -> bool {
        #[cfg(feature = "hive")]
        {
            self.roster.role(_peer) == Some(crate::hive::membership::Role::Reader)
        }
        #[cfg(not(feature = "hive"))]
        {
            false
        }
    }
}

// ── The hub ─────────────────────────────────────────────────────────────

/// Take a forward from `origin` on the hub. Returns the answer for the
/// sender and, when the target is connected, the message to send it.
pub fn hub_intake(
    conn: &Connection,
    me: &str,
    origin: &str,
    payload: &Value,
    links: &dyn Links,
    dir: &dyn Directory,
    now_ms: u64,
) -> (Outcome, Option<(PeerId, RelayMessage)>) {
    if origin != me && dir.is_reader(origin) {
        return (
            Outcome::Refused(format!(
                "{origin} is a hive member with read access only and cannot send bus messages"
            )),
            None,
        );
    }
    let f = match Forward::from_payload(payload) {
        Ok(f) => f,
        Err(e) => return (Outcome::Refused(e), None),
    };
    let target = match dir.resolve(&f.to_peer) {
        Ok(Some(target)) => target,
        Ok(None) => return (Outcome::UnknownPeer, None),
        Err(e) => return (Outcome::Refused(e), None),
    };
    if target == me {
        let delivered = deliver(conn, origin, &f).unwrap_or_else(Outcome::Refused);
        return (delivered, None);
    }

    let row = ForwardRow {
        origin_peer: origin.to_string(),
        forward_id: f.forward_id.clone(),
        target_peer: target.clone(),
        target_role: f.to_role,
        sender_role: f.sender_role,
        subject: f.subject,
        msg_type: f.msg_type,
        thread_id: f.thread_id,
        body: f.body,
        priority: f.priority,
        hop_count: f.hop,
        created_ms: now_ms,
        last_sent_ms: None,
    };
    let stored = match forwards::enqueue_forward(conn, &row)
        .and_then(|_| forwards::get_forward(conn, origin, &row.forward_id))
    {
        Ok(Some(stored)) => stored,
        Ok(None) => return (Outcome::Refused("the hub lost the message".into()), None),
        Err(e) => return (Outcome::Refused(format!("the hub cannot queue: {e}")), None),
    };
    match links.link(&stored.target_peer) {
        Link::Down => (Outcome::Queued, None),
        Link::NoFeature => (Outcome::Unsupported(no_feature(&stored.target_peer)), None),
        Link::Up if stored.last_sent_ms.is_some() => (Outcome::Sent, None),
        Link::Up => {
            let out = send_row(conn, me, &stored, now_ms);
            (Outcome::Sent, Some(out))
        }
    }
}

fn no_feature(peer: &str) -> String {
    format!(
        "peer '{peer}' runs a claudectl without bus-forward; upgrade it. The hub keeps the message for 7 days"
    )
}

/// The `bus_forward` for one queued row, marked as sent now.
fn send_row(conn: &Connection, me: &str, row: &ForwardRow, now_ms: u64) -> (PeerId, RelayMessage) {
    let _ = forwards::mark_forward_sent(conn, &row.origin_peer, &row.forward_id, now_ms);
    let f = Forward {
        forward_id: row.forward_id.clone(),
        origin_peer: Some(row.origin_peer.clone()),
        to_role: row.target_role.clone(),
        to_peer: row.target_peer.clone(),
        sender_role: row.sender_role.clone(),
        subject: row.subject.clone(),
        msg_type: row.msg_type.clone(),
        body: row.body.clone(),
        priority: row.priority.clone(),
        thread_id: row.thread_id.clone(),
        hop: row.hop_count,
    };
    (
        PeerId(row.target_peer.clone()),
        message(me, MessageType::BusForward, f.to_payload()),
    )
}

/// Delete expired rows, then return the `bus_forward` for every row whose
/// target is connected with the feature and that was not sent in the last
/// `RESEND_AFTER_MS`.
pub fn flush(
    conn: &Connection,
    me: &str,
    links: &dyn Links,
    now_ms: u64,
) -> Result<Vec<(PeerId, RelayMessage)>, String> {
    let expired = forwards::expire_forwards(conn, now_ms, QUEUE_TTL_MS)?;
    if expired > 0 {
        println!(
            "[{}] bus hub: {expired} queued message(s) expired after 7 days",
            crate::logger::timestamp_now()
        );
    }
    let due = forwards::forwards_due(conn, now_ms.saturating_sub(RESEND_AFTER_MS))?;
    Ok(due
        .iter()
        .filter(|row| links.link(&row.target_peer) == Link::Up)
        .map(|row| send_row(conn, me, row, now_ms))
        .collect())
}

/// A target's acknowledgement. The row goes only when the peer that sent the
/// acknowledgement is the row's target and the outcome is final. Returns
/// whether a row was deleted. `warned` holds the rows a `wrong_hub` answer
/// was already logged for, so a row resent every minute is logged once.
pub fn hub_ack(
    conn: &Connection,
    from: &str,
    payload: &Value,
    warned: &mut std::collections::HashSet<String>,
) -> bool {
    let Some(outcome) = Outcome::from_payload(payload) else {
        return false;
    };
    let fid = payload.get("forward_id").and_then(Value::as_str);
    let origin = payload.get("origin_peer").and_then(Value::as_str);
    let (Some(fid), Some(origin)) = (fid, origin) else {
        return false;
    };
    let key = origin_id(origin, fid);
    if let Outcome::WrongHub(reason) = &outcome {
        let is_target = forwards::get_forward(conn, origin, fid)
            .ok()
            .flatten()
            .is_some_and(|row| row.target_peer == from);
        if is_target && warned.insert(key.clone()) {
            println!(
                "[{}] bus hub: {from} did not take {origin}/{fid}; the hub sends it again every minute until it expires: {reason}",
                crate::logger::timestamp_now()
            );
        }
    }
    if !outcome.is_final() {
        return false;
    }
    let deleted = forwards::delete_forward(conn, origin, fid, from).unwrap_or(false);
    if deleted {
        warned.remove(&key);
        if let Outcome::Refused(reason) = &outcome {
            println!(
                "[{}] bus hub: {from} refused {origin}/{fid}: {reason}",
                crate::logger::timestamp_now()
            );
        }
    }
    deleted
}

// ── The receiver ────────────────────────────────────────────────────────

fn wrong_hub(from: &str, me: &str, hub: Option<&str>) -> Outcome {
    Outcome::WrongHub(format!(
        "{from} is not the bus hub of {me}; {me}'s hub is {}",
        hub.unwrap_or("none")
    ))
}

/// Take a forward from `from` on the target machine. `None` when the local
/// store failed: no answer goes back, so the hub keeps the row and sends it
/// again.
pub fn accept_delivery(
    conn: &Connection,
    me: &str,
    hub: Option<&str>,
    from: &str,
    payload: &Value,
) -> Option<Outcome> {
    if hub != Some(from) {
        return Some(wrong_hub(from, me, hub));
    }
    let f = match Forward::from_payload(payload) {
        Ok(f) => f,
        Err(e) => return Some(Outcome::Refused(e)),
    };
    if f.to_peer != me {
        return Some(Outcome::Refused(format!(
            "the message is for {}, not {me}",
            f.to_peer
        )));
    }
    let Some(origin) = f.origin_peer.clone() else {
        return Some(Outcome::Refused("missing origin_peer".into()));
    };
    deliver(conn, &origin, &f).ok()
}

/// Put a forward in this machine's inbox, one hop further on.
fn deliver(conn: &Connection, origin: &str, f: &Forward) -> Result<Outcome, String> {
    let hop = f.hop.saturating_add(1);
    if let Err(e) = policy::validate_hop_count(hop, DEFAULT_MAX_HOPS) {
        return Ok(Outcome::Refused(e.to_string()));
    }
    let body = policy::sanitize_body(&f.body);
    // The sender is written as `role@peer`, so a reply to it crosses back. A
    // message with no sender role still shows the machine it came from.
    let sender = format!(
        "{}@{origin}",
        f.sender_role.as_deref().unwrap_or("anonymous")
    );
    let stored = forwards::insert_forwarded(
        conn,
        &origin_id(origin, &f.forward_id),
        &f.subject,
        &f.msg_type,
        Some(&sender),
        &f.to_role,
        f.thread_id.as_deref(),
        &body,
        &f.priority,
        hop,
    )?;
    if stored.is_none() {
        return Ok(Outcome::Duplicate);
    }
    let bound = crate::bus::store::get_role(conn, &f.to_role)?.is_some();
    Ok(if bound {
        Outcome::Delivered
    } else {
        Outcome::DeliveredUnbound
    })
}

// ── Both relay loops ────────────────────────────────────────────────────

/// A message for the relay loop to send.
#[derive(Debug)]
pub enum Out {
    /// An answer to the message with this id. Try the one-shot link that
    /// message came on first, and the registry after it.
    Reply(PeerId, String, RelayMessage),
    /// A message for a lasting link in the registry.
    Link(PeerId, RelayMessage),
}

/// The bus side of a relay loop: `relay serve` and `relay connect` both
/// call it, as they call `hivesync`.
pub struct Bridge {
    me: String,
    hub: Option<String>,
    conn: Option<Connection>,
    last_flush: Option<Instant>,
    wrong_hub_warned: std::collections::HashSet<String>,
    /// On the hub: senders whose answer waits for the target's
    /// acknowledgement, by `origin_id`.
    held: std::collections::HashMap<String, Held>,
}

/// A sender's answer that the hub holds until the target acknowledges the
/// forward or `HUB_ACK_WAIT_MS` passes.
#[derive(Debug)]
struct Held {
    sender: PeerId,
    request: String,
    forward_id: String,
    target: String,
    until_ms: u64,
}

impl Bridge {
    /// `hub` is `[relay] lease_authority`.
    pub fn new(me: &str, hub: Option<&str>) -> Self {
        Bridge {
            me: me.to_string(),
            hub: hub.map(str::to_string),
            conn: None,
            last_flush: None,
            wrong_hub_warned: std::collections::HashSet::new(),
            held: std::collections::HashMap::new(),
        }
    }

    #[cfg(test)]
    fn with_conn(me: &str, hub: Option<&str>, conn: Connection) -> Self {
        let mut b = Bridge::new(me, hub);
        b.conn = Some(conn);
        b
    }

    pub fn is_hub(&self) -> bool {
        self.hub.as_deref() == Some(self.me.as_str())
    }

    /// The bus database, opened on first use and kept open.
    fn conn(&mut self) -> Option<&Connection> {
        if self.conn.is_none() {
            match crate::bus::store::open() {
                Ok(c) => self.conn = Some(c),
                Err(e) => {
                    eprintln!(
                        "[{}] bus bridge: cannot open bus.db: {e}",
                        crate::logger::timestamp_now()
                    );
                    return None;
                }
            }
        }
        self.conn.as_ref()
    }

    /// Handle one inbound message. `None` when it is not a bus message.
    pub fn handle_inbound(
        &mut self,
        from: &PeerId,
        msg: &RelayMessage,
        links: &dyn Links,
        dir: &dyn Directory,
        now_ms: u64,
    ) -> Option<Vec<Out>> {
        let is_hub = self.is_hub();
        let me = self.me.clone();
        let hub = self.hub.clone();
        match msg.msg_type {
            MessageType::BusForward => {
                let fid = msg
                    .payload
                    .get("forward_id")
                    .and_then(Value::as_str)
                    .and_then(|f| forward_id(f).ok())
                    .unwrap_or_default();
                let origin = msg
                    .payload
                    .get("origin_peer")
                    .and_then(Value::as_str)
                    .filter(|o| super::is_valid_peer_id(o))
                    .map(str::to_string);
                // A forward that names its origin comes from a hub to its
                // target. This machine is a hub itself, so the sender is not
                // its hub. The answer names the row, so that hub keeps it.
                // It needs no bus.db, so it is sent even when that cannot open.
                if is_hub && origin.is_some() {
                    let ack = message(
                        &me,
                        MessageType::BusForwardResult,
                        wrong_hub(from.as_str(), &me, Some(&me))
                            .to_payload(&fid, origin.as_deref()),
                    );
                    return Some(vec![Out::Reply(from.clone(), msg.id.clone(), ack)]);
                }
                let Some(conn) = self.conn() else {
                    return Some(Vec::new());
                };
                if is_hub {
                    let (outcome, onward) =
                        hub_intake(conn, &me, from.as_str(), &msg.payload, links, dir, now_ms);
                    let key = origin_id(from.as_str(), &fid);
                    // A retry from the sender gets its answer at once. The
                    // first connection is likely gone, so its hold is dropped.
                    self.held.remove(&key);
                    let Some((target, fwd)) = onward else {
                        let reply = message(
                            &me,
                            MessageType::BusForwardResult,
                            outcome.to_payload(&fid, None),
                        );
                        return Some(vec![Out::Reply(from.clone(), msg.id.clone(), reply)]);
                    };
                    self.held.insert(
                        key,
                        Held {
                            sender: from.clone(),
                            request: msg.id.clone(),
                            forward_id: fid,
                            target: target.as_str().to_string(),
                            until_ms: now_ms.saturating_add(HUB_ACK_WAIT_MS),
                        },
                    );
                    Some(vec![Out::Link(target, fwd)])
                } else {
                    let Some(outcome) =
                        accept_delivery(conn, &me, hub.as_deref(), from.as_str(), &msg.payload)
                    else {
                        return Some(Vec::new());
                    };
                    let ack = message(
                        &me,
                        MessageType::BusForwardResult,
                        outcome.to_payload(&fid, origin.as_deref()),
                    );
                    Some(vec![Out::Reply(from.clone(), msg.id.clone(), ack)])
                }
            }
            MessageType::BusForwardResult => {
                // Only the hub reads acknowledgements. Anywhere else this is
                // the hub's answer to a sender that came back over the lasting
                // link instead of the one-shot one, and the sender has already
                // given up on it or will retry.
                if is_hub {
                    let mut warned = std::mem::take(&mut self.wrong_hub_warned);
                    if let Some(conn) = self.conn() {
                        hub_ack(conn, from.as_str(), &msg.payload, &mut warned);
                    }
                    // Rows that expire never get a final answer, so their
                    // keys are dropped in bulk rather than one by one.
                    if warned.len() > 10_000 {
                        warned.clear();
                    }
                    self.wrong_hub_warned = warned;
                    return Some(
                        self.answer_held(from.as_str(), &msg.payload)
                            .into_iter()
                            .collect(),
                    );
                }
                Some(Vec::new())
            }
            _ => None,
        }
    }

    /// The held answer for the forward that `from` acknowledged, when `from`
    /// is its target. A final outcome goes to the sender as the target gave
    /// it. Any other outcome means the hub keeps the row and sends it again,
    /// so the sender gets `sent`.
    fn answer_held(&mut self, from: &str, payload: &Value) -> Option<Out> {
        let outcome = Outcome::from_payload(payload)?;
        let fid = payload.get("forward_id").and_then(Value::as_str)?;
        let origin = payload.get("origin_peer").and_then(Value::as_str)?;
        let key = origin_id(origin, fid);
        if self.held.get(&key)?.target != from {
            return None;
        }
        let held = self.held.remove(&key)?;
        let outcome = if outcome.is_final() {
            outcome
        } else {
            Outcome::Sent
        };
        Some(self.held_reply(held, &outcome))
    }

    fn held_reply(&self, held: Held, outcome: &Outcome) -> Out {
        let reply = message(
            &self.me,
            MessageType::BusForwardResult,
            outcome.to_payload(&held.forward_id, None),
        );
        Out::Reply(held.sender, held.request, reply)
    }

    /// Answer `sent` to every sender whose hold ran out at `now_ms`.
    fn expire_held(&mut self, now_ms: u64) -> Vec<Out> {
        let due: Vec<String> = self
            .held
            .iter()
            .filter(|(_, h)| h.until_ms <= now_ms)
            .map(|(k, _)| k.clone())
            .collect();
        let expired: Vec<Held> = due.iter().filter_map(|k| self.held.remove(k)).collect();
        expired
            .into_iter()
            .map(|h| self.held_reply(h, &Outcome::Sent))
            .collect()
    }

    /// On the hub: answer the senders whose hold ran out, and every
    /// `FLUSH_INTERVAL` expire old rows and send the rows whose target is
    /// connected. Anywhere else, nothing.
    pub fn flush_if_due(&mut self, now: Instant, links: &dyn Links) -> Vec<Out> {
        if !self.is_hub() {
            return Vec::new();
        }
        let mut out = self.expire_held(epoch_ms());
        out.extend(self.flush_queue(now, links));
        out
    }

    fn flush_queue(&mut self, now: Instant, links: &dyn Links) -> Vec<Out> {
        if self
            .last_flush
            .is_some_and(|t| now.duration_since(t) < FLUSH_INTERVAL)
        {
            return Vec::new();
        }
        self.last_flush = Some(now);
        let me = self.me.clone();
        let Some(conn) = self.conn() else {
            return Vec::new();
        };
        match flush(conn, &me, links, epoch_ms()) {
            Ok(out) => out.into_iter().map(|(p, m)| Out::Link(p, m)).collect(),
            Err(e) => {
                eprintln!(
                    "[{}] bus hub: cannot read the queue: {e}",
                    crate::logger::timestamp_now()
                );
                Vec::new()
            }
        }
    }
}

// ── The sender ──────────────────────────────────────────────────────────

/// Refuse to send a forward to a hub that never agreed `bus-forward`.
pub fn check_supported(hub: &str, agreed: &Features) -> Result<(), String> {
    if agreed.has(features::BUS_FORWARD) {
        Ok(())
    } else {
        Err(format!(
            "bus hub '{hub}' runs a claudectl without bus-forward; upgrade it"
        ))
    }
}

/// The message a sender gives the bus, before it knows the destination.
#[derive(Debug, Clone)]
pub struct Outgoing<'a> {
    pub subject: &'a str,
    pub msg_type: &'a str,
    pub body: &'a str,
    pub priority: &'a str,
    pub sender_role: Option<&'a str>,
    pub thread_id: Option<&'a str>,
    pub hop: u32,
}

/// `[relay] lease_authority`, which is also the bus hub.
pub fn configured_hub() -> Option<String> {
    crate::config::Config::load()
        .relay
        .and_then(|r| r.lease_authority)
        .filter(|h| !h.is_empty())
}

/// Decide where a message for `address` goes on this machine, from the
/// config, the relay identity and the roles bound in `conn`.
pub fn plan_for(conn: &Connection, address: &str) -> Result<Plan, String> {
    if split_address(address).is_none() {
        return Ok(Plan::Local(address.to_string()));
    }
    let Some(hub) = configured_hub() else {
        return Ok(Plan::Local(address.to_string()));
    };
    let bound = crate::bus::store::get_role(conn, address)?.is_some();
    let me = super::load_or_create_identity();
    plan(address, me.as_str(), Some(&hub), bound)
}

/// What happened to a message given to the hub.
#[derive(Debug, Clone)]
pub struct Handed {
    pub hub: String,
    pub forward_id: String,
    pub outcome: Outcome,
    /// This machine is the hub, so the message went straight into its queue.
    pub on_hub: bool,
}

impl Handed {
    /// One line for the sender. `None` when the message is on its way and
    /// there is nothing to warn about.
    pub fn warning(&self, to: &Address) -> Option<String> {
        match &self.outcome {
            Outcome::Queued if self.on_hub => Some(format!(
                "queued on this machine, the bus hub; relay serve sends it to {} within 5 s once {} is connected, for up to 7 days",
                to.peer, to.peer
            )),
            Outcome::Queued => Some(format!(
                "{} is not connected; the bus hub {} keeps the message for 7 days",
                to.peer, self.hub
            )),
            Outcome::Unsupported(r) => Some(r.clone()),
            Outcome::DeliveredUnbound => Some(format!(
                "no role '{}' is bound on {}; the message waits in that mailbox. Read it there with `claudectl bus inbox --role {}`, or bind the role there",
                to.role, to.peer, to.role
            )),
            Outcome::UnknownPeer => Some(format!(
                "the bus hub {} knows no peer '{}'; the message is queued here for the local role '{to}'",
                self.hub, to.peer
            )),
            _ => None,
        }
    }
}

/// Why `send` did not get an answer from the hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendError {
    /// Nothing reached the hub: it is not paired, has no address, cannot be
    /// reached, or runs a claudectl without `bus-forward`. The caller may
    /// keep the message here as a local role, as before #528.
    NotSent(String),
    /// The message was refused before it was sent, or it was sent and no
    /// answer came.
    Failed(String),
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SendError::NotSent(e) | SendError::Failed(e) => f.write_str(e),
        }
    }
}

/// Give one message to the hub and return its answer. On the hub itself the
/// message goes straight into the queue, and `relay serve` sends it.
/// Otherwise this blocks while it dials: for each of `REQUEST_ATTEMPTS`
/// attempts, the connect and handshake to each known address of the hub,
/// and then up to `REQUEST_TIMEOUT` for the answer.
pub fn send(to: &Address, msg: &Outgoing<'_>) -> Result<Handed, SendError> {
    check_hop(msg.hop).map_err(SendError::Failed)?;
    let hub = configured_hub().ok_or_else(|| {
        SendError::NotSent("cross-machine addresses need [relay] lease_authority".into())
    })?;
    let me = super::load_or_create_identity();
    let forward = Forward {
        forward_id: crate::bus::store::gen_id("fwd"),
        origin_peer: None,
        to_role: to.role.clone(),
        to_peer: to.peer.clone(),
        sender_role: msg.sender_role.map(str::to_string),
        subject: msg.subject.to_string(),
        msg_type: msg.msg_type.to_string(),
        body: msg.body.to_string(),
        priority: msg.priority.to_string(),
        thread_id: msg.thread_id.map(str::to_string),
        hop: msg.hop,
    };
    let on_hub = hub == me.as_str();
    let outcome = if on_hub {
        let conn = crate::bus::store::open().map_err(SendError::Failed)?;
        let dir = LocalDirectory::new(me.as_str());
        hub_intake(
            &conn,
            me.as_str(),
            me.as_str(),
            &forward.to_payload(),
            &NoLinks,
            &dir,
            epoch_ms(),
        )
        .0
    } else {
        request(
            &hub,
            &me,
            &forward,
            REQUEST_ATTEMPTS,
            REQUEST_TIMEOUT,
            &AtomicBool::new(false),
        )?
    };
    Ok(Handed {
        hub,
        forward_id: forward.forward_id,
        outcome,
        on_hub,
    })
}

/// What the sender does with a message for `role@peer` after asking the hub.
#[derive(Debug, Clone)]
pub enum Delivery {
    /// The hub took it. `warning` is for the sender, when there is one.
    Handed {
        handed: Handed,
        warning: Option<String>,
    },
    /// Keep it here for the local role of the full address, as before #528:
    /// the hub knows no such peer, or nothing reached the hub.
    KeepLocal { warning: String },
}

/// `send`, and the decision the CLI and the MCP `publish` share. A refusal
/// is an error. A hub that knows no such peer, or one that cannot be reached
/// before anything was sent, leaves the message local with a warning.
pub fn send_or_keep(to: &Address, msg: &Outgoing<'_>) -> Result<Delivery, String> {
    let handed = match send(to, msg) {
        Ok(h) => h,
        Err(SendError::NotSent(e)) => {
            return Ok(Delivery::KeepLocal {
                warning: format!(
                    "the message did not reach the bus hub ({e}); it is queued here for the local role '{to}'"
                ),
            });
        }
        Err(SendError::Failed(e)) => return Err(e),
    };
    let warning = handed.warning(to);
    match &handed.outcome {
        Outcome::UnknownPeer => Ok(Delivery::KeepLocal {
            warning: warning.unwrap_or_default(),
        }),
        Outcome::Refused(r) | Outcome::WrongHub(r) => Err(format!(
            "the bus hub {} refused the message: {r}",
            handed.hub
        )),
        _ => Ok(Delivery::Handed { handed, warning }),
    }
}

/// Dial the hub one-shot, send the forward and wait for the answer that
/// names its forward id. Mirrors `lease::request_with`: up to `attempts`
/// rounds over the hub's known addresses, each send waiting
/// `answer_timeout`. A retry is safe because the hub keys its queue on the
/// forward id.
pub fn request(
    hub: &str,
    identity: &PeerId,
    forward: &Forward,
    attempts: u32,
    answer_timeout: Duration,
    sent: &AtomicBool,
) -> Result<Outcome, SendError> {
    let psk = super::load_peer_psk(hub).ok_or_else(|| {
        SendError::NotSent(format!("bus hub '{hub}' is not paired with this machine"))
    })?;
    let candidates = super::cli::dial_candidates(hub);
    if candidates.is_empty() {
        return Err(SendError::NotSent(format!(
            "no address on record for bus hub '{hub}'"
        )));
    }
    let payload = forward.to_payload();
    let mut last_err = String::new();
    for _ in 0..attempts.max(1) {
        for addr in &candidates {
            let (remote, registry) = match super::cli::try_connect_with(
                *addr,
                &psk,
                identity,
                &super::protocol::DialIntent::one_shot(),
            ) {
                Ok(v) => v,
                Err(e) => {
                    last_err = e;
                    continue;
                }
            };
            if remote != hub {
                last_err = format!("{addr} is {remote}, not the bus hub {hub}");
                continue;
            }
            let agreed = registry
                .lock()
                .ok()
                .and_then(|r| r.get_peer(&remote).map(|c| c.features.clone()))
                .unwrap_or_default();
            if let Err(e) = check_supported(hub, &agreed) {
                last_err = e;
                continue;
            }
            let msg = message(identity.as_str(), MessageType::BusForward, payload.clone());
            let wrote = registry
                .lock()
                .map_err(|_| "registry lock poisoned".to_string())
                .and_then(|r| r.send_to(&remote, &msg));
            if let Err(e) = wrote {
                last_err = e;
                continue;
            }
            sent.store(true, Ordering::SeqCst);
            match await_result(&registry, &forward.forward_id, answer_timeout) {
                Some(outcome) => return Ok(outcome),
                None => {
                    last_err = format!("no answer from bus hub '{hub}'");
                    break;
                }
            }
        }
    }
    if sent.load(Ordering::SeqCst) {
        return Err(SendError::Failed(format!(
            "no answer from bus hub '{hub}'; forward {} may be queued there",
            forward.forward_id
        )));
    }
    Err(SendError::NotSent(last_err))
}

fn await_result(
    registry: &std::sync::Arc<std::sync::Mutex<PeerRegistry>>,
    forward_id: &str,
    budget: Duration,
) -> Option<Outcome> {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        let next = registry.lock().ok().and_then(|r| r.try_recv_message());
        let Some((_, msg)) = next else {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        };
        if msg.msg_type == MessageType::BusForwardResult
            && msg.payload.get("forward_id").and_then(Value::as_str) == Some(forward_id)
        {
            return Outcome::from_payload(&msg.payload);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    use crate::bus::store::{drain_inbox, open_memory};

    const HUB: &str = "node-1";
    const PC: &str = "pc-1";
    const MAC: &str = "mac-1";

    struct FakeLinks(HashMap<String, Link>);

    impl FakeLinks {
        fn with(pairs: &[(&str, Link)]) -> Self {
            FakeLinks(pairs.iter().map(|(p, l)| (p.to_string(), *l)).collect())
        }
    }

    impl Links for FakeLinks {
        fn link(&self, peer: &str) -> Link {
            self.0.get(peer).copied().unwrap_or(Link::Down)
        }
    }

    #[derive(Default)]
    struct FakeDir {
        peers: HashSet<String>,
        names: HashMap<String, String>,
        readers: HashSet<String>,
    }

    impl FakeDir {
        fn standard() -> Self {
            let mut d = FakeDir::default();
            for p in [HUB, PC, MAC] {
                d.peers.insert(p.into());
            }
            d.names.insert("macbook".into(), MAC.into());
            d
        }
    }

    impl Directory for FakeDir {
        fn resolve(&self, name: &str) -> Result<Option<String>, String> {
            if self.peers.contains(name) {
                return Ok(Some(name.into()));
            }
            Ok(self.names.get(name).cloned())
        }
        fn is_reader(&self, peer: &str) -> bool {
            self.readers.contains(peer)
        }
    }

    fn fwd(id: &str, to_peer: &str, hop: u32) -> Forward {
        Forward {
            forward_id: id.into(),
            origin_peer: None,
            to_role: "builder".into(),
            to_peer: to_peer.into(),
            sender_role: Some("planner".into()),
            subject: "task.created".into(),
            msg_type: "task".into(),
            body: "/build it".into(),
            priority: "normal".into(),
            thread_id: Some("t1".into()),
            hop,
        }
    }

    fn intake(
        conn: &Connection,
        f: &Forward,
        links: &dyn Links,
        dir: &dyn Directory,
        now: u64,
    ) -> (Outcome, Option<(PeerId, RelayMessage)>) {
        hub_intake(conn, HUB, PC, &f.to_payload(), links, dir, now)
    }

    fn queued(conn: &Connection) -> usize {
        forwards::forwards_due(conn, u64::MAX).unwrap().len()
    }

    // ── Addresses ──

    #[test]
    fn an_address_splits_at_its_last_at_sign() {
        assert_eq!(
            split_address("a@b@mac-1"),
            Some(Address {
                role: "a@b".into(),
                peer: "mac-1".into()
            })
        );
        assert_eq!(split_address("builder"), None);
        assert_eq!(split_address("@mac-1"), None);
        assert_eq!(split_address("builder@"), None);
        assert_eq!(split_address("builder@has space"), None);
        assert_eq!(split_address(&format!("b@{}", "x".repeat(129))), None);
    }

    #[test]
    fn plan_keeps_local_roles_local() {
        // No hub: nothing crosses, even with a peer part.
        assert_eq!(
            plan("builder@mac-1", PC, None, false).unwrap(),
            Plan::Local("builder@mac-1".into())
        );
        // A role bound here under the full name stays here.
        assert_eq!(
            plan("builder@mac-1", PC, Some(HUB), true).unwrap(),
            Plan::Local("builder@mac-1".into())
        );
        // No peer part.
        assert_eq!(
            plan("builder", PC, Some(HUB), false).unwrap(),
            Plan::Local("builder".into())
        );
        // This machine's own id names a local role, and the role part can
        // contain `@` itself.
        assert_eq!(
            plan("a@b@pc-1", PC, Some(HUB), false).unwrap(),
            Plan::Local("a@b".into())
        );
        assert_eq!(
            plan("a@b@mac-1", PC, Some(HUB), false).unwrap(),
            Plan::Remote(Address {
                role: "a@b".into(),
                peer: "mac-1".into()
            })
        );
    }

    #[test]
    fn reserved_roles_cannot_cross_machines() {
        for role in ["supervisor", "Operator", "SUPERVISOR"] {
            let err = plan(&format!("{role}@mac-1"), PC, Some(HUB), false).unwrap_err();
            assert!(err.contains("reserved"), "{err}");
        }
        // The hub checks it again.
        let conn = open_memory();
        let mut f = fwd("f1", MAC, 1);
        f.to_role = "supervisor".into();
        let (outcome, out) = intake(&conn, &f, &FakeLinks::with(&[]), &FakeDir::standard(), 1);
        assert!(matches!(outcome, Outcome::Refused(r) if r.contains("reserved")));
        assert!(out.is_none());
    }

    // ── The hub ──

    #[test]
    fn the_hub_refuses_an_unknown_peer_and_keeps_nothing() {
        let conn = open_memory();
        let (outcome, out) = intake(
            &conn,
            &fwd("f1", "nobody", 1),
            &FakeLinks::with(&[]),
            &FakeDir::standard(),
            1,
        );
        assert_eq!(outcome, Outcome::UnknownPeer);
        assert!(out.is_none());
        assert_eq!(queued(&conn), 0);
    }

    #[test]
    fn the_hub_refuses_a_hive_reader() {
        let conn = open_memory();
        let mut dir = FakeDir::standard();
        dir.readers.insert(PC.into());
        let (outcome, _) = intake(
            &conn,
            &fwd("f1", MAC, 1),
            &FakeLinks::with(&[(MAC, Link::Up)]),
            &dir,
            1,
        );
        assert!(matches!(outcome, Outcome::Refused(r) if r.contains("read access")));
        assert_eq!(queued(&conn), 0);
    }

    #[cfg(feature = "hive")]
    #[test]
    fn a_hive_read_member_is_a_reader_in_the_real_directory() {
        use crate::hive::membership::{Admission, Role, Roster};
        let tmp = tempfile::tempdir().unwrap();
        let roster = Roster::at(tmp.path());
        roster
            .admit_as(
                PC,
                "hive-1",
                Admission::Grant,
                Role::Reader,
                Some("g1".into()),
            )
            .unwrap();
        roster.admit(MAC, "hive-1", Admission::Approved).unwrap();
        let dir = LocalDirectory::with_roster(HUB, roster, |_| true);
        assert!(dir.is_reader(PC));
        assert!(!dir.is_reader(MAC));
        assert!(!dir.is_reader("stranger"));
    }

    #[cfg(feature = "hive")]
    #[test]
    fn a_member_name_two_members_share_is_refused() {
        use crate::hive::membership::{Admission, Roster};
        let tmp = tempfile::tempdir().unwrap();
        let roster = Roster::at(tmp.path());
        for (peer, label) in [(MAC, "macbook"), ("intruder-1", "macbook"), (PC, "old-pc")] {
            roster
                .record_request(peer, "hive-1", Some(label.into()))
                .unwrap();
            roster.admit(peer, "hive-1", Admission::Approved).unwrap();
        }
        // The PC asked again under a new name, so the old one is no longer
        // its name.
        roster
            .record_request(PC, "hive-1", Some("windows-pc".into()))
            .unwrap();
        let dir =
            LocalDirectory::with_roster(HUB, roster, |p| matches!(p, MAC | PC | "intruder-1"));
        let err = dir.resolve("macbook").unwrap_err();
        assert!(err.contains("more than one hive member"), "{err}");
        assert_eq!(dir.resolve("windows-pc").unwrap().as_deref(), Some(PC));
        assert_eq!(dir.resolve("old-pc").unwrap(), None);

        let conn = open_memory();
        let (outcome, _) = intake(&conn, &fwd("f1", "macbook", 1), &NoLinks, &dir, 1);
        assert!(matches!(outcome, Outcome::Refused(r) if r.contains("more than one")));
        assert_eq!(queued(&conn), 0);
    }

    #[test]
    fn the_hub_queues_for_a_target_that_is_not_connected() {
        let conn = open_memory();
        let (outcome, out) = intake(
            &conn,
            &fwd("f1", MAC, 1),
            &FakeLinks::with(&[]),
            &FakeDir::standard(),
            1,
        );
        assert_eq!(outcome, Outcome::Queued);
        assert!(out.is_none());
        assert_eq!(queued(&conn), 1);
    }

    #[test]
    fn the_hub_resolves_a_member_name() {
        let conn = open_memory();
        let (outcome, out) = intake(
            &conn,
            &fwd("f1", "macbook", 1),
            &FakeLinks::with(&[(MAC, Link::Up)]),
            &FakeDir::standard(),
            1,
        );
        assert_eq!(outcome, Outcome::Sent);
        let (target, msg) = out.unwrap();
        assert_eq!(target.as_str(), MAC);
        assert_eq!(msg.payload["to_peer"], MAC);
        assert_eq!(msg.payload["origin_peer"], PC);
    }

    #[test]
    fn the_hub_holds_a_message_for_a_peer_without_the_feature() {
        let conn = open_memory();
        let links = FakeLinks::with(&[(MAC, Link::NoFeature)]);
        let (outcome, out) = intake(&conn, &fwd("f1", MAC, 1), &links, &FakeDir::standard(), 1);
        assert!(matches!(&outcome, Outcome::Unsupported(r) if r.contains("upgrade")));
        assert!(out.is_none());
        // The flush does not send it either, and the row stays.
        assert!(flush(&conn, HUB, &links, 2).unwrap().is_empty());
        assert_eq!(queued(&conn), 1);
    }

    #[test]
    fn a_sender_without_a_hub_that_has_the_feature_is_told_to_upgrade() {
        let err = check_supported(HUB, &Features::default()).unwrap_err();
        assert!(err.contains("without bus-forward; upgrade it"), "{err}");
        assert!(check_supported(HUB, &Features::local()).is_ok());
    }

    #[test]
    fn a_retry_with_the_same_forward_id_makes_one_row_and_one_send() {
        let conn = open_memory();
        let links = FakeLinks::with(&[(MAC, Link::Up)]);
        let dir = FakeDir::standard();
        let (first, out1) = intake(&conn, &fwd("f1", MAC, 1), &links, &dir, 1);
        let (second, out2) = intake(&conn, &fwd("f1", MAC, 1), &links, &dir, 2);
        assert_eq!(first, Outcome::Sent);
        assert_eq!(second, Outcome::Sent);
        assert!(out1.is_some());
        assert!(out2.is_none(), "a retry must not send the message twice");
        assert_eq!(queued(&conn), 1);
    }

    #[test]
    fn a_message_for_the_hub_itself_is_delivered_there() {
        let mut conn = open_memory();
        let (outcome, out) = intake(
            &conn,
            &fwd("f1", HUB, 1),
            &FakeLinks::with(&[]),
            &FakeDir::standard(),
            1,
        );
        assert_eq!(outcome, Outcome::DeliveredUnbound);
        assert!(out.is_none());
        let inbox = drain_inbox(&mut conn, "builder", None).unwrap();
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].sender_role.as_deref(), Some("planner@pc-1"));
    }

    #[test]
    fn queued_rows_expire_after_seven_days_and_are_not_sent() {
        let conn = open_memory();
        let dir = FakeDir::standard();
        let down = FakeLinks::with(&[]);
        let t0 = 1_000_000_000;
        intake(&conn, &fwd("old", MAC, 1), &down, &dir, t0);
        intake(&conn, &fwd("young", MAC, 1), &down, &dir, t0 + 2);
        let up = FakeLinks::with(&[(MAC, Link::Up)]);
        let out = flush(&conn, HUB, &up, t0 + QUEUE_TTL_MS + 1).unwrap();
        let sent: Vec<_> = out
            .iter()
            .map(|(_, m)| m.payload["forward_id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(sent, vec!["young"]);
        assert!(forwards::get_forward(&conn, PC, "old").unwrap().is_none());
    }

    #[test]
    fn queued_rows_go_out_when_the_target_connects_and_go_after_the_ack() {
        let hub_db = open_memory();
        let mut mac_db = open_memory();
        let dir = FakeDir::standard();
        let t0 = 1_000;
        // The target is away: the message is queued, and a flush sends
        // nothing.
        intake(&hub_db, &fwd("f1", MAC, 1), &FakeLinks::with(&[]), &dir, t0);
        assert!(
            flush(&hub_db, HUB, &FakeLinks::with(&[]), t0 + 1)
                .unwrap()
                .is_empty()
        );

        // It connects: the next flush sends it, and the one after that does
        // not send it again before `RESEND_AFTER_MS`.
        let up = FakeLinks::with(&[(MAC, Link::Up)]);
        let out = flush(&hub_db, HUB, &up, t0 + 10).unwrap();
        assert_eq!(out.len(), 1);
        assert!(flush(&hub_db, HUB, &up, t0 + 20).unwrap().is_empty());
        // Still no ack, so it is sent again later.
        let again = flush(&hub_db, HUB, &up, t0 + 10 + RESEND_AFTER_MS).unwrap();
        assert_eq!(again.len(), 1);

        // The target takes it twice and stores it once.
        let (_, msg) = &out[0];
        let first = accept_delivery(&mac_db, MAC, Some(HUB), HUB, &msg.payload).unwrap();
        let second = accept_delivery(&mac_db, MAC, Some(HUB), HUB, &again[0].1.payload).unwrap();
        assert_eq!(first, Outcome::DeliveredUnbound);
        assert_eq!(second, Outcome::Duplicate);
        let inbox = drain_inbox(&mut mac_db, "builder", None).unwrap();
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].hop_count, 2);
        assert_eq!(inbox[0].thread_id.as_deref(), Some("t1"));
        // The leading `/` is changed into a space, as on a local publish.
        assert_eq!(inbox[0].body, " build it");

        // The ack removes the row. An ack from another peer does not.
        let ack = first.to_payload("f1", Some(PC));
        assert!(!hub_ack(&hub_db, "someone-else", &ack, &mut HashSet::new()));
        assert!(hub_ack(&hub_db, MAC, &ack, &mut HashSet::new()));
        assert_eq!(queued(&hub_db), 0);
    }

    #[test]
    fn a_non_final_answer_does_not_remove_the_row() {
        let conn = open_memory();
        intake(
            &conn,
            &fwd("f1", MAC, 1),
            &FakeLinks::with(&[]),
            &FakeDir::standard(),
            1,
        );
        assert!(!hub_ack(
            &conn,
            MAC,
            &Outcome::Queued.to_payload("f1", Some(PC)),
            &mut HashSet::new()
        ));
        // A target that names another hub, or none, leaves the row on the
        // hub, so it is sent again until it expires.
        let wrong = Outcome::WrongHub("x".into()).to_payload("f1", Some(PC));
        assert!(!hub_ack(&conn, MAC, &wrong, &mut HashSet::new()));
        assert_eq!(queued(&conn), 1);
    }

    #[test]
    fn only_the_rows_target_can_mark_a_wrong_hub_warning() {
        let conn = open_memory();
        intake(&conn, &fwd("f1", MAC, 1), &NoLinks, &FakeDir::standard(), 1);
        let wrong = Outcome::WrongHub("x".into()).to_payload("f1", Some(PC));
        let mut warned = HashSet::new();
        hub_ack(&conn, "someone-else", &wrong, &mut warned);
        let unknown = Outcome::WrongHub("x".into()).to_payload("no-such-row", Some(PC));
        hub_ack(&conn, MAC, &unknown, &mut warned);
        assert!(warned.is_empty());
        hub_ack(&conn, MAC, &wrong, &mut warned);
        assert_eq!(warned.len(), 1);
        // The final ack removes the row and the warning together.
        hub_ack(
            &conn,
            MAC,
            &Outcome::Delivered.to_payload("f1", Some(PC)),
            &mut warned,
        );
        assert!(warned.is_empty());
    }

    #[test]
    fn a_hub_answers_wrong_hub_without_its_bus_db() {
        let mut other = Bridge::new(MAC, Some(MAC));
        // A store that cannot open: the bridge must not need it here.
        other.conn = None;
        let mut f = fwd("f1", MAC, 1);
        f.origin_peer = Some(PC.into());
        let delivery = message(HUB, MessageType::BusForward, f.to_payload());
        let out = other
            .handle_inbound(
                &PeerId(HUB.into()),
                &delivery,
                &NoLinks,
                &FakeDir::standard(),
                1,
            )
            .unwrap();
        let [Out::Reply(_, _, ack)] = out.as_slice() else {
            panic!("one answer")
        };
        assert_eq!(ack.payload["outcome"], "wrong_hub");
        assert!(other.conn.is_none(), "bus.db was not opened");
    }

    // ── The receiver ──

    fn from_hub(f: &Forward) -> Value {
        let mut f = f.clone();
        f.origin_peer = Some(PC.into());
        f.to_payload()
    }

    #[test]
    fn the_hop_cap_holds_across_the_bridge() {
        let mut conn = open_memory();
        // Hop 7 arrives as 8, which is allowed.
        let ok = accept_delivery(&conn, MAC, Some(HUB), HUB, &from_hub(&fwd("f7", MAC, 7)));
        assert_eq!(ok, Some(Outcome::DeliveredUnbound));
        assert_eq!(
            drain_inbox(&mut conn, "builder", None).unwrap()[0].hop_count,
            8
        );
        // Hop 8 would arrive as 9, which is refused at the receiver.
        let refused = accept_delivery(&conn, MAC, Some(HUB), HUB, &from_hub(&fwd("f8", MAC, 8)));
        assert!(matches!(refused, Some(Outcome::Refused(r)) if r.contains("hop limit")));
        // The hub refuses hop 8 when the sender hands it over, and queues
        // nothing, so the sender hears it at once.
        let (outcome, _) = intake(
            &conn,
            &fwd("f8", MAC, 8),
            &FakeLinks::with(&[]),
            &FakeDir::standard(),
            1,
        );
        assert!(matches!(outcome, Outcome::Refused(r) if r.contains("hop limit")));
        assert_eq!(queued(&conn), 0);
        assert!(drain_inbox(&mut conn, "builder", None).unwrap().is_empty());
    }

    #[test]
    fn the_sender_refuses_hop_8_before_it_dials() {
        let msg = Outgoing {
            subject: "task.created",
            msg_type: "task",
            body: "b",
            priority: "normal",
            sender_role: None,
            thread_id: None,
            hop: 8,
        };
        let to = Address {
            role: "builder".into(),
            peer: MAC.into(),
        };
        let err = send(&to, &msg).unwrap_err();
        assert!(
            matches!(&err, SendError::Failed(e) if e.contains("hop limit")),
            "{err:?}"
        );
    }

    #[test]
    fn an_anonymous_forward_shows_the_machine_it_came_from() {
        let mut conn = open_memory();
        let mut f = fwd("f1", MAC, 1);
        f.sender_role = None;
        accept_delivery(&conn, MAC, Some(HUB), HUB, &from_hub(&f));
        let inbox = drain_inbox(&mut conn, "builder", None).unwrap();
        assert_eq!(inbox[0].sender_role.as_deref(), Some("anonymous@pc-1"));
    }

    #[test]
    fn the_receiver_takes_forwards_only_from_its_hub() {
        let conn = open_memory();
        let p = from_hub(&fwd("f1", MAC, 1));
        for (hub, from, named) in [(Some(HUB), "stranger", HUB), (None, HUB, "none")] {
            let got = accept_delivery(&conn, MAC, hub, from, &p);
            let want = format!("{from} is not the bus hub of {MAC}; {MAC}'s hub is {named}");
            assert_eq!(got, Some(Outcome::WrongHub(want)));
        }
        let wrong_target = from_hub(&fwd("f2", "other-9", 1));
        assert!(matches!(
            accept_delivery(&conn, MAC, Some(HUB), HUB, &wrong_target),
            Some(Outcome::Refused(_))
        ));
    }

    #[test]
    fn the_body_limit_holds_across_the_bridge() {
        let mut f = fwd("f1", MAC, 1);
        f.body = "x".repeat(DEFAULT_MAX_BODY_BYTES + 1);
        assert!(Forward::from_payload(&f.to_payload()).is_err());
    }

    #[test]
    fn a_forward_round_trips_through_its_payload() {
        let f = fwd("f1", MAC, 3);
        assert_eq!(Forward::from_payload(&f.to_payload()).unwrap(), f);
        for o in [
            Outcome::Sent,
            Outcome::Queued,
            Outcome::Delivered,
            Outcome::DeliveredUnbound,
            Outcome::Duplicate,
            Outcome::Unsupported("u".into()),
            Outcome::UnknownPeer,
            Outcome::Refused("r".into()),
            Outcome::WrongHub("w".into()),
        ] {
            assert_eq!(Outcome::from_payload(&o.to_payload("f1", None)), Some(o));
        }
    }

    // ── Both loops ──

    #[test]
    fn the_bridge_answers_on_the_hub_and_acks_on_the_target() {
        let dir = FakeDir::standard();
        let up = FakeLinks::with(&[(MAC, Link::Up)]);
        let mut hub = Bridge::with_conn(HUB, Some(HUB), open_memory());
        let mut mac = Bridge::with_conn(MAC, Some(HUB), open_memory());

        let from_pc = message(PC, MessageType::BusForward, fwd("f1", MAC, 1).to_payload());
        crate::bus::store::upsert_role(mac.conn.as_ref().unwrap(), "builder", "/x", None, None)
            .unwrap();
        let out = hub
            .handle_inbound(&PeerId(PC.into()), &from_pc, &up, &dir, 1)
            .unwrap();
        // The sender's answer waits for the target's acknowledgement.
        let [Out::Link(target, onward)] = out.as_slice() else {
            panic!("only the onward message, over the registry: {out:?}")
        };
        assert_eq!(target.as_str(), MAC);

        let acks = mac
            .handle_inbound(&PeerId(HUB.into()), onward, &up, &dir, 2)
            .unwrap();
        let [Out::Reply(to, request, ack)] = acks.as_slice() else {
            panic!("one ack to the hub")
        };
        assert_eq!(request, &onward.id);
        assert_eq!(to.as_str(), HUB);
        assert_eq!(ack.payload["outcome"], "delivered");
        assert!(ack.payload.get("role_bound").is_none());

        let answer = hub
            .handle_inbound(&PeerId(MAC.into()), ack, &up, &dir, 3)
            .unwrap();
        let [Out::Reply(to, request, reply)] = answer.as_slice() else {
            panic!("the held answer goes to the sender: {answer:?}")
        };
        assert_eq!(to.as_str(), PC);
        assert_eq!(request, &from_pc.id);
        assert_eq!(
            Outcome::from_payload(&reply.payload),
            Some(Outcome::Delivered)
        );
        assert_eq!(reply.payload["forward_id"], "f1");
        assert_eq!(queued(hub.conn.as_ref().unwrap()), 0);
        assert!(hub.held.is_empty());

        // Other message types are not the bridge's.
        let hb = message(PC, MessageType::Heartbeat, json!({}));
        assert!(
            hub.handle_inbound(&PeerId(PC.into()), &hb, &up, &dir, 4)
                .is_none()
        );
    }

    /// #13: the target has no role bound to the name, so the sender is told
    /// `delivered_unbound` and the message waits in that mailbox.
    #[test]
    fn the_sender_learns_that_no_role_is_bound_on_the_target() {
        let dir = FakeDir::standard();
        let up = FakeLinks::with(&[(MAC, Link::Up)]);
        let mut hub = Bridge::with_conn(HUB, Some(HUB), open_memory());
        let mut mac = Bridge::with_conn(MAC, Some(HUB), open_memory());

        let from_pc = message(PC, MessageType::BusForward, fwd("f1", MAC, 1).to_payload());
        let out = hub
            .handle_inbound(&PeerId(PC.into()), &from_pc, &up, &dir, 1)
            .unwrap();
        let [Out::Link(_, onward)] = out.as_slice() else {
            panic!("only the onward message: {out:?}")
        };
        let acks = mac
            .handle_inbound(&PeerId(HUB.into()), onward, &up, &dir, 2)
            .unwrap();
        let [Out::Reply(_, _, ack)] = acks.as_slice() else {
            panic!("one ack to the hub")
        };
        // An older hub reads this as a plain `delivered`.
        assert_eq!(ack.payload["outcome"], "delivered");
        assert_eq!(ack.payload["role_bound"], false);

        let answer = hub
            .handle_inbound(&PeerId(MAC.into()), ack, &up, &dir, 3)
            .unwrap();
        let [Out::Reply(to, _, reply)] = answer.as_slice() else {
            panic!("the held answer goes to the sender: {answer:?}")
        };
        assert_eq!(to.as_str(), PC);
        let outcome = Outcome::from_payload(&reply.payload).unwrap();
        assert_eq!(outcome, Outcome::DeliveredUnbound);
        assert_eq!(outcome.as_str(), "delivered_unbound");
        assert_eq!(queued(hub.conn.as_ref().unwrap()), 0);

        let mut conn = mac.conn.take().unwrap();
        let inbox = drain_inbox(&mut conn, "builder", None).unwrap();
        assert_eq!(inbox.len(), 1);

        let handed = Handed {
            hub: HUB.into(),
            forward_id: "f1".into(),
            outcome,
            on_hub: false,
        };
        let to = Address {
            role: "builder".into(),
            peer: MAC.into(),
        };
        let warning = handed.warning(&to).unwrap();
        assert!(
            warning.contains("no role 'builder' is bound on mac-1"),
            "{warning}"
        );
        assert!(
            warning.contains("claudectl bus inbox --role builder"),
            "{warning}"
        );
    }

    /// A message for a role on the hub itself is stored there at once, and
    /// the answer says whether the role is bound.
    #[test]
    fn a_message_for_the_hub_itself_says_whether_the_role_is_bound() {
        let conn = open_memory();
        let dir = FakeDir::standard();
        let to_hub = fwd("f1", HUB, 1);
        let (outcome, onward) = intake(&conn, &to_hub, &NoLinks, &dir, 1);
        assert_eq!(outcome, Outcome::DeliveredUnbound);
        assert!(onward.is_none());
        crate::bus::store::upsert_role(&conn, "builder", "/x", None, None).unwrap();
        let (outcome, _) = intake(&conn, &fwd("f2", HUB, 1), &NoLinks, &dir, 2);
        assert_eq!(outcome, Outcome::Delivered);
    }

    /// Without an acknowledgement in `HUB_ACK_WAIT_MS`, the sender gets
    /// `sent`, as before #13. A retry is answered at once.
    #[test]
    fn a_held_answer_runs_out_as_sent() {
        let dir = FakeDir::standard();
        let up = FakeLinks::with(&[(MAC, Link::Up)]);
        let mut hub = Bridge::with_conn(HUB, Some(HUB), open_memory());
        let from_pc = message(PC, MessageType::BusForward, fwd("f1", MAC, 1).to_payload());
        hub.handle_inbound(&PeerId(PC.into()), &from_pc, &up, &dir, 1_000)
            .unwrap();
        assert!(hub.expire_held(1_000 + HUB_ACK_WAIT_MS - 1).is_empty());
        let out = hub.expire_held(1_000 + HUB_ACK_WAIT_MS);
        let [Out::Reply(to, request, reply)] = out.as_slice() else {
            panic!("one answer to the sender: {out:?}")
        };
        assert_eq!(to.as_str(), PC);
        assert_eq!(request, &from_pc.id);
        assert_eq!(reply.payload["outcome"], "sent");
        assert!(hub.held.is_empty());

        let retry = message(PC, MessageType::BusForward, fwd("f1", MAC, 1).to_payload());
        let out = hub
            .handle_inbound(&PeerId(PC.into()), &retry, &up, &dir, 5_000)
            .unwrap();
        let [Out::Reply(_, _, reply)] = out.as_slice() else {
            panic!("the retry is answered at once: {out:?}")
        };
        assert_eq!(reply.payload["outcome"], "sent");
        assert!(hub.held.is_empty());
    }

    /// An acknowledgement from a peer that is not the target does not
    /// answer the sender.
    #[test]
    fn only_the_target_releases_a_held_answer() {
        let dir = FakeDir::standard();
        let up = FakeLinks::with(&[(MAC, Link::Up)]);
        let mut hub = Bridge::with_conn(HUB, Some(HUB), open_memory());
        let from_pc = message(PC, MessageType::BusForward, fwd("f1", MAC, 1).to_payload());
        hub.handle_inbound(&PeerId(PC.into()), &from_pc, &up, &dir, 1)
            .unwrap();
        let fake = message(
            "other-9",
            MessageType::BusForwardResult,
            Outcome::Delivered.to_payload("f1", Some(PC)),
        );
        let out = hub
            .handle_inbound(&PeerId("other-9".into()), &fake, &up, &dir, 2)
            .unwrap();
        assert!(out.is_empty());
        assert_eq!(hub.held.len(), 1);
    }

    #[test]
    fn a_claude_code_session_address_is_refused_before_the_hub() {
        let err = plan("cc-msg-ba8da2effa2d7f98@mac-1", PC, Some(HUB), false).unwrap_err();
        assert!(err.contains("bus role bind"), "{err}");
    }

    /// Two machines that each think they are the hub: a delivery from one
    /// gets `wrong_hub` from the other, naming the row, so the first keeps
    /// the row and logs the problem once.
    #[test]
    fn a_hub_that_gets_a_delivery_answers_wrong_hub() {
        let dir = FakeDir::standard();
        let up = FakeLinks::with(&[(MAC, Link::Up)]);
        let mut hub = Bridge::with_conn(HUB, Some(HUB), open_memory());
        let mut other = Bridge::with_conn(MAC, Some(MAC), open_memory());

        let from_pc = message(PC, MessageType::BusForward, fwd("f1", MAC, 1).to_payload());
        let out = hub
            .handle_inbound(&PeerId(PC.into()), &from_pc, &up, &dir, 1)
            .unwrap();
        let Out::Link(_, onward) = &out[0] else {
            panic!("the onward message goes over the registry")
        };
        let answer = other
            .handle_inbound(&PeerId(HUB.into()), onward, &up, &dir, 2)
            .unwrap();
        let [Out::Reply(_, _, ack)] = answer.as_slice() else {
            panic!("one answer to the first hub")
        };
        assert_eq!(ack.payload["outcome"], "wrong_hub");
        assert_eq!(ack.payload["origin_peer"], PC);
        assert_eq!(ack.payload["forward_id"], "f1");
        assert!(other.conn.as_ref().map(queued).unwrap_or(0) == 0);

        for t in 3..5 {
            hub.handle_inbound(&PeerId(MAC.into()), ack, &up, &dir, t)
                .unwrap();
        }
        assert_eq!(queued(hub.conn.as_ref().unwrap()), 1);
        assert_eq!(hub.wrong_hub_warned.len(), 1);
    }

    #[test]
    fn only_the_hub_flushes() {
        let mut mac = Bridge::with_conn(MAC, Some(HUB), open_memory());
        assert!(mac.flush_if_due(Instant::now(), &NoLinks).is_empty());
        let mut hub = Bridge::with_conn(HUB, Some(HUB), open_memory());
        let now = Instant::now();
        assert!(hub.flush_if_due(now, &NoLinks).is_empty());
        assert!(hub.last_flush.is_some());
    }
}
