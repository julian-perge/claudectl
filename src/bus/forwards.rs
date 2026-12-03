//! Storage for the bus between machines (#528), in `bus.db`.
//!
//! The receiver stores a message that came from another machine with an
//! `origin_id`, so a resent forward reaches the inbox once. The bus hub keeps
//! messages it could not pass on yet in the `forwards` table. Both tables are
//! made by `store::migrate`. Only the relay reads or writes them, so this
//! module is built only with the `relay` feature.

use rusqlite::{Connection, OptionalExtension, params};

use super::store::gen_id;

/// Insert a message that came from another machine (#528). `origin_id`
/// names it across machines; a second insert with the same `origin_id` is
/// ignored and returns `None`, so a resent forward reaches the inbox once.
#[allow(clippy::too_many_arguments)]
pub fn insert_forwarded(
    conn: &Connection,
    origin_id: &str,
    subject: &str,
    msg_type: &str,
    sender_role: Option<&str>,
    addressed_to: &str,
    thread_id: Option<&str>,
    body: &str,
    priority: &str,
    hop_count: u32,
) -> Result<Option<String>, String> {
    let id = gen_id("msg");
    let now = crate::logger::timestamp_now();
    let n = conn
        .execute(
            "INSERT OR IGNORE INTO messages(id, subject, msg_type, sender_role, addressed_to,
                                            thread_id, body, priority, status, created_at,
                                            hop_count, origin_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9, ?10, ?11)",
            params![
                id,
                subject,
                msg_type,
                sender_role,
                addressed_to,
                thread_id,
                body,
                priority,
                now,
                hop_count,
                origin_id,
            ],
        )
        .map_err(|e| format!("insert forwarded message: {e}"))?;
    Ok((n > 0).then_some(id))
}

// ---------------- Forwards (the hub's queue, #528) ---------------------------

/// One message the bus hub holds for a role on another machine. The row
/// stays until the target peer acknowledges it or it expires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardRow {
    /// The peer that sent the message, as the relay authenticated it.
    pub origin_peer: String,
    /// Picked by the sender, so a retry finds the same row.
    pub forward_id: String,
    pub target_peer: String,
    pub target_role: String,
    pub sender_role: Option<String>,
    pub subject: String,
    pub msg_type: String,
    pub thread_id: Option<String>,
    pub body: String,
    pub priority: String,
    pub hop_count: u32,
    pub created_ms: u64,
    /// When the hub last sent it to the target. `None` while it waits for
    /// the target to connect.
    pub last_sent_ms: Option<u64>,
}

const FORWARD_COLUMNS: &str = "origin_peer, forward_id, target_peer, target_role, sender_role,
     subject, msg_type, thread_id, body, priority, hop_count, created_ms, last_sent_ms";

fn row_to_forward(row: &rusqlite::Row<'_>) -> rusqlite::Result<ForwardRow> {
    Ok(ForwardRow {
        origin_peer: row.get(0)?,
        forward_id: row.get(1)?,
        target_peer: row.get(2)?,
        target_role: row.get(3)?,
        sender_role: row.get(4)?,
        subject: row.get(5)?,
        msg_type: row.get(6)?,
        thread_id: row.get(7)?,
        body: row.get(8)?,
        priority: row.get(9)?,
        hop_count: row.get::<_, i64>(10)? as u32,
        created_ms: row.get::<_, i64>(11)? as u64,
        last_sent_ms: row.get::<_, Option<i64>>(12)?.map(|v| v as u64),
    })
}

/// Queue a forward. Returns `false` when a row with the same origin and
/// forward id is already there; that row is left as it is.
pub fn enqueue_forward(conn: &Connection, row: &ForwardRow) -> Result<bool, String> {
    let n = conn
        .execute(
            &format!(
                "INSERT OR IGNORE INTO forwards({FORWARD_COLUMNS})
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)"
            ),
            params![
                row.origin_peer,
                row.forward_id,
                row.target_peer,
                row.target_role,
                row.sender_role,
                row.subject,
                row.msg_type,
                row.thread_id,
                row.body,
                row.priority,
                row.hop_count,
                row.created_ms as i64,
                row.last_sent_ms.map(|v| v as i64),
            ],
        )
        .map_err(|e| format!("queue forward: {e}"))?;
    Ok(n > 0)
}

pub fn get_forward(
    conn: &Connection,
    origin_peer: &str,
    forward_id: &str,
) -> Result<Option<ForwardRow>, String> {
    conn.query_row(
        &format!(
            "SELECT {FORWARD_COLUMNS} FROM forwards WHERE origin_peer = ?1 AND forward_id = ?2"
        ),
        params![origin_peer, forward_id],
        row_to_forward,
    )
    .optional()
    .map_err(|e| format!("get forward: {e}"))
}

/// Forwards to send now: never sent, or sent at or before `resend_before_ms`
/// with no acknowledgement yet. Oldest first.
pub fn forwards_due(conn: &Connection, resend_before_ms: u64) -> Result<Vec<ForwardRow>, String> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {FORWARD_COLUMNS} FROM forwards
             WHERE last_sent_ms IS NULL OR last_sent_ms <= ?1
             ORDER BY created_ms"
        ))
        .map_err(|e| format!("prepare forwards: {e}"))?;
    let rows = stmt
        .query_map(
            params![resend_before_ms.min(i64::MAX as u64) as i64],
            row_to_forward,
        )
        .map_err(|e| format!("query forwards: {e}"))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| format!("row: {e}"))?);
    }
    Ok(out)
}

pub fn mark_forward_sent(
    conn: &Connection,
    origin_peer: &str,
    forward_id: &str,
    now_ms: u64,
) -> Result<(), String> {
    conn.execute(
        "UPDATE forwards SET last_sent_ms = ?1 WHERE origin_peer = ?2 AND forward_id = ?3",
        params![now_ms as i64, origin_peer, forward_id],
    )
    .map_err(|e| format!("mark forward sent: {e}"))?;
    Ok(())
}

/// Remove a forward the target acknowledged. Only the target the row names
/// can remove it. Returns whether a row was removed.
pub fn delete_forward(
    conn: &Connection,
    origin_peer: &str,
    forward_id: &str,
    target_peer: &str,
) -> Result<bool, String> {
    let n = conn
        .execute(
            "DELETE FROM forwards WHERE origin_peer = ?1 AND forward_id = ?2 AND target_peer = ?3",
            params![origin_peer, forward_id, target_peer],
        )
        .map_err(|e| format!("delete forward: {e}"))?;
    Ok(n > 0)
}

/// Delete forwards created more than `ttl_ms` before `now_ms`. Returns the
/// count deleted.
pub fn expire_forwards(conn: &Connection, now_ms: u64, ttl_ms: u64) -> Result<u64, String> {
    let cutoff = now_ms.saturating_sub(ttl_ms);
    let n = conn
        .execute(
            "DELETE FROM forwards WHERE created_ms < ?1",
            params![cutoff as i64],
        )
        .map_err(|e| format!("expire forwards: {e}"))?;
    Ok(n as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::store::{drain_inbox, insert_message, open_memory};

    fn forward(id: &str, created_ms: u64) -> ForwardRow {
        ForwardRow {
            origin_peer: "pc-1".into(),
            forward_id: id.into(),
            target_peer: "mac-1".into(),
            target_role: "builder".into(),
            sender_role: Some("planner".into()),
            subject: "task.created".into(),
            msg_type: "task".into(),
            thread_id: None,
            body: "hi".into(),
            priority: "normal".into(),
            hop_count: 1,
            created_ms,
            last_sent_ms: None,
        }
    }

    #[test]
    fn a_forwarded_message_with_a_known_origin_id_is_stored_once() {
        let mut conn = open_memory();
        let ins = |conn: &Connection| {
            insert_forwarded(
                conn,
                "pc-1/fwd_1",
                "task.created",
                "task",
                Some("planner@pc-1"),
                "builder",
                None,
                "body",
                "normal",
                2,
            )
            .unwrap()
        };
        assert!(ins(&conn).is_some());
        assert!(ins(&conn).is_none());
        let drained = drain_inbox(&mut conn, "builder", None).unwrap();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].hop_count, 2);
        // Local messages have no origin id, and any number of them coexist.
        for _ in 0..2 {
            insert_message(&conn, "s", "task", None, Some("b"), None, "x", "normal", 1).unwrap();
        }
        assert_eq!(drain_inbox(&mut conn, "b", None).unwrap().len(), 2);
    }

    #[test]
    fn a_forward_is_queued_once_per_origin_and_id() {
        let conn = open_memory();
        assert!(enqueue_forward(&conn, &forward("f1", 10)).unwrap());
        assert!(!enqueue_forward(&conn, &forward("f1", 99)).unwrap());
        let mut other = forward("f1", 10);
        other.origin_peer = "laptop-2".into();
        assert!(enqueue_forward(&conn, &other).unwrap());
        assert_eq!(
            get_forward(&conn, "pc-1", "f1")
                .unwrap()
                .unwrap()
                .created_ms,
            10
        );
    }

    #[test]
    fn forwards_due_skips_rows_sent_recently() {
        let conn = open_memory();
        enqueue_forward(&conn, &forward("f1", 10)).unwrap();
        enqueue_forward(&conn, &forward("f2", 20)).unwrap();
        mark_forward_sent(&conn, "pc-1", "f2", 1_000).unwrap();
        let due: Vec<_> = forwards_due(&conn, 999)
            .unwrap()
            .into_iter()
            .map(|r| r.forward_id)
            .collect();
        assert_eq!(due, vec!["f1"]);
        assert_eq!(forwards_due(&conn, 1_000).unwrap().len(), 2);
    }

    #[test]
    fn only_the_named_target_removes_a_forward() {
        let conn = open_memory();
        enqueue_forward(&conn, &forward("f1", 10)).unwrap();
        assert!(!delete_forward(&conn, "pc-1", "f1", "someone-else").unwrap());
        assert!(delete_forward(&conn, "pc-1", "f1", "mac-1").unwrap());
        assert!(get_forward(&conn, "pc-1", "f1").unwrap().is_none());
    }

    #[test]
    fn forwards_expire_after_their_ttl() {
        let conn = open_memory();
        let ttl = 7 * 86_400_000;
        let now = 100 * 86_400_000;
        enqueue_forward(&conn, &forward("old", now - ttl - 1)).unwrap();
        enqueue_forward(&conn, &forward("edge", now - ttl)).unwrap();
        enqueue_forward(&conn, &forward("young", now - ttl + 1)).unwrap();
        assert_eq!(expire_forwards(&conn, now, ttl).unwrap(), 1);
        assert!(get_forward(&conn, "pc-1", "old").unwrap().is_none());
        assert!(get_forward(&conn, "pc-1", "edge").unwrap().is_some());
        assert!(get_forward(&conn, "pc-1", "young").unwrap().is_some());
    }
}
