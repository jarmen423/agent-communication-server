//! Security audit events of hub-server: one JSON object per line, and one
//! Prometheus counter per (event, reason).
//!
//! Every refusal and drop the hub makes goes through [`emit`]: a credential
//! or identity that was not accepted, a request the caller may not make, a
//! message the router dropped, and an agent coming online or going silent.
//! `docs/AUDIT_LOG.md` has the schema, which the remote MCP endpoint shares.
//!
//! - **Counters** are always on and exact: `nats_hub_security_events_total`
//!   has one series per [`Reason`], exported from zero.
//! - **Lines** go to the sink hub-server installs (`--audit-log`: stderr by
//!   default, a file, or `off`). They are rate limited per event, so a flood
//!   of refusals can't fill a disk; the next line of that event carries the
//!   number left out as `suppressed`. A library user that installs no sink
//!   gets the counters only.
//!
//! What a line can hold is fixed by [`Fields`]: identities, a subject, a
//! channel, a message id, a query-API op, a client address and a short
//! detail. There is no free-form map, and nothing here ever sees a payload,
//! a token or a credential. Strings are truncated and JSON-escaped, so a
//! value can't break out of its line.
//!
//! Emitting never blocks routing: the line is handed to a writer thread
//! through a bounded queue, and dropped (and counted) when that is full.

mod catalog;
mod sink;
#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

pub use catalog::{Event, Reason};
pub use sink::Destination;

/// `audit` field of every line: the schema version.
pub const SCHEMA_VERSION: u32 = 1;
/// Lines per second written for one event before the rest are suppressed.
const LINES_PER_SEC: f64 = 20.0;
/// Lines one event may write at once after a quiet period.
const LINE_BURST: f64 = 100.0;
/// Longest string written for one field.
const MAX_FIELD_CHARS: usize = 256;

/// Who and what an event is about. Every field is optional; unset fields are
/// left out of the line.
#[derive(Debug, Default, Clone, Copy)]
pub struct Fields<'a> {
    /// The identity that acted: the sender, the API caller, the agent.
    pub identity: Option<&'a str>,
    /// The identity acted on: the DM recipient, the lock holder.
    pub target: Option<&'a str>,
    /// The NATS subject the message or request arrived on.
    pub subject: Option<&'a str>,
    /// The hub channel.
    pub channel: Option<&'a str>,
    /// `meta.id` of the message.
    pub message_id: Option<&'a str>,
    /// The query-API op.
    pub op: Option<&'a str>,
    /// The peer address of a WebSocket bridge client.
    pub client_ip: Option<&'a str>,
    /// A short, hub-written explanation. Never a payload or a credential.
    pub detail: Option<&'a str>,
    /// How many things the event covers (events skipped, bytes over a limit).
    pub count: Option<u64>,
}

#[derive(Clone, Copy)]
struct Flood {
    tokens: f64,
    at: Instant,
    suppressed: u64,
}

/// The counters, the flood limiter and the installed sink. hub-server uses
/// the process-wide [`global`]; tests build their own.
pub struct Audit {
    counts: [AtomicU64; Reason::COUNT],
    suppressed: AtomicU64,
    dropped: AtomicU64,
    flood: Mutex<[Flood; Event::COUNT]>,
    sink: RwLock<Option<sink::Sink>>,
    tenant: OnceLock<String>,
}

impl Default for Audit {
    fn default() -> Self {
        Self::new()
    }
}

impl Audit {
    pub fn new() -> Self {
        let full = Flood {
            tokens: LINE_BURST,
            at: Instant::now(),
            suppressed: 0,
        };
        Self {
            counts: std::array::from_fn(|_| AtomicU64::new(0)),
            suppressed: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            flood: Mutex::new([full; Event::COUNT]),
            sink: RwLock::new(None),
            tenant: OnceLock::new(),
        }
    }

    /// Start writing lines to `dest`. An unwritable file is an error here,
    /// at startup, not a silently missing audit log later. Replaces (and
    /// flushes) a sink installed before.
    pub fn install(&self, dest: &Destination) -> std::io::Result<()> {
        let new = sink::Sink::open(dest)?;
        let old = std::mem::replace(&mut *self.sink.write().unwrap(), new);
        if let Some(old) = old {
            old.flush(Duration::from_secs(2));
        }
        Ok(())
    }

    /// The `--tenant` label, written on every line. First call wins.
    pub fn set_tenant(&self, tenant: &str) {
        let _ = self.tenant.set(tenant.to_string());
    }

    /// Wait until every line handed over so far is written, at most
    /// `timeout`. Returns false when the writer did not get there in time.
    pub fn flush(&self, timeout: Duration) -> bool {
        match self.sink.read().unwrap().as_ref() {
            Some(sink) => sink.flush(timeout),
            None => true,
        }
    }

    /// Count one event and, when a sink is installed and the event's line
    /// budget allows, write its line. Non-blocking.
    pub fn emit(&self, reason: Reason, fields: Fields<'_>) {
        self.counts[reason as usize].fetch_add(1, Ordering::Relaxed);
        let sink = self.sink.read().unwrap();
        let Some(sink) = sink.as_ref() else {
            return;
        };
        let Some(suppressed) = self.take_line(reason.event()) else {
            self.suppressed.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let line = self.render(reason, &fields, suppressed);
        if !sink.send(line) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// `Some(n)` when a line may be written (n = lines of this event left out
    /// since the last one), `None` when it must be suppressed.
    fn take_line(&self, event: Event) -> Option<u64> {
        let mut flood = self.flood.lock().unwrap();
        let slot = &mut flood[event as usize];
        let now = Instant::now();
        slot.tokens = (slot.tokens + now.duration_since(slot.at).as_secs_f64() * LINES_PER_SEC)
            .min(LINE_BURST);
        slot.at = now;
        if slot.tokens < 1.0 {
            slot.suppressed += 1;
            return None;
        }
        slot.tokens -= 1.0;
        Some(std::mem::take(&mut slot.suppressed))
    }

    fn render(&self, reason: Reason, fields: &Fields<'_>, suppressed: u64) -> String {
        let event = reason.event();
        let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut line = format!(
            "{{\"ts\":\"{ts}\",\"audit\":{SCHEMA_VERSION},\"component\":\"hub-server\",\
             \"event\":\"{}\",\"reason\":\"{}\",\"outcome\":\"{}\"",
            event.as_str(),
            reason.as_str(),
            event.outcome()
        );
        let strings = [
            ("tenant", self.tenant.get().map(String::as_str)),
            ("identity", fields.identity),
            ("target", fields.target),
            ("subject", fields.subject),
            ("channel", fields.channel),
            ("message_id", fields.message_id),
            ("op", fields.op),
            ("client_ip", fields.client_ip),
            ("detail", fields.detail),
        ];
        for (key, value) in strings {
            if let Some(value) = value {
                line.push_str(&format!(",\"{key}\":{}", json_string(value)));
            }
        }
        if let Some(count) = fields.count {
            line.push_str(&format!(",\"count\":{count}"));
        }
        if suppressed > 0 {
            line.push_str(&format!(",\"suppressed\":{suppressed}"));
        }
        line.push('}');
        line
    }

    /// Events counted for `reason` so far.
    pub fn count(&self, reason: Reason) -> u64 {
        self.counts[reason as usize].load(Ordering::Relaxed)
    }

    /// Lines left out by the per-event flood limit.
    pub fn suppressed(&self) -> u64 {
        self.suppressed.load(Ordering::Relaxed)
    }

    /// Lines lost because the writer's queue was full.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed) + self.write_errors()
    }

    fn write_errors(&self) -> u64 {
        self.sink
            .read()
            .unwrap()
            .as_ref()
            .map_or(0, sink::Sink::write_errors)
    }

    /// The audit counters in the Prometheus text exposition format.
    pub fn render_prometheus(&self) -> String {
        let mut out = String::from(
            "# HELP nats_hub_security_events_total Security audit events, by event and reason (docs/AUDIT_LOG.md).\n\
             # TYPE nats_hub_security_events_total counter\n",
        );
        for reason in Reason::ALL {
            out.push_str(&format!(
                "nats_hub_security_events_total{{event=\"{}\",reason=\"{}\"}} {}\n",
                reason.event().as_str(),
                reason.as_str(),
                self.count(reason)
            ));
        }
        out.push_str(&format!(
            "# HELP nats_hub_audit_suppressed_total Audit lines left out by the per-event flood limit (still counted above).\n\
             # TYPE nats_hub_audit_suppressed_total counter\n\
             nats_hub_audit_suppressed_total {}\n\
             # HELP nats_hub_audit_dropped_total Audit lines lost because the sink was full or failed.\n\
             # TYPE nats_hub_audit_dropped_total counter\n\
             nats_hub_audit_dropped_total {}\n",
            self.suppressed(),
            self.dropped()
        ));
        out
    }
}

/// `value` as a JSON string, cut to [`MAX_FIELD_CHARS`] characters.
fn json_string(value: &str) -> String {
    let cut = value
        .char_indices()
        .nth(MAX_FIELD_CHARS)
        .map_or(value, |(end, _)| &value[..end]);
    serde_json::to_string(cut).unwrap_or_else(|_| "\"\"".to_string())
}

/// The process-wide audit log hub-server's components emit to.
pub fn global() -> &'static Audit {
    static GLOBAL: OnceLock<Audit> = OnceLock::new();
    GLOBAL.get_or_init(Audit::new)
}

/// Record one event on the process-wide audit log.
pub fn emit(reason: Reason, fields: Fields<'_>) {
    global().emit(reason, fields);
}
