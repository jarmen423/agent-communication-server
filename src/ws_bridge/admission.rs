//! Admission: what a bridge connection may hold before it has been answered.
//!
//! A connection is *unfinished* from the moment it is accepted until it is a
//! WebSocket session or its static response has been written. Nothing has
//! been checked about its client yet (the token is checked inside the
//! upgrade), so an unfinished connection is bounded three ways:
//!
//! - **One deadline, counted from the accept.** The request head and the
//!   upgrade must be done [`WsBridgeLimits::handshake_timeout`] after the
//!   connection was accepted, a static response
//!   [`WsBridgeLimits::response_timeout`] after it. The clock never restarts:
//!   not for a new byte, not for a new phase.
//! - **A request head is refused at its first wrong byte** (see [`head`]),
//!   so garbage is answered and closed when it arrives.
//! - **Only so many at once.** When [`WsBridgeLimits::max_unfinished`] are
//!   unfinished and another connection arrives, one is closed for it: the
//!   oldest of a peer address that holds more than a quarter of them, else
//!   the oldest of all. Idle sockets can therefore occupy `max_unfinished`
//!   of the bridge's connections and no more, a client that completes its
//!   request promptly always gets in, and one address flooding the bridge
//!   evicts its own connections, not other clients'.
//!
//! Each connection carries a [`Ticket`] from accept to session. Dropping it,
//! on any path, takes the connection off the books.
//!
//! What this does not bound: sessions (they passed the token check), and
//! the rate of complete, valid requests.

mod head;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::http;

/// How long after an eviction the accept loop waits for that connection's
/// task to end before it accepts the next connection anyway. The task only
/// has to be scheduled once more, so this is long; it is also the longest
/// one starved task can keep everybody else waiting.
const UNWIND_WAIT: Duration = Duration::from_millis(100);
/// A peer address with more than `max_unfinished / PEER_SHARE` unfinished
/// connections is evicted from first.
const PEER_SHARE: usize = 4;

/// Limits on connections the bridge has not answered yet. hub-server uses
/// the defaults; [`serve_ws_bridge_with_limits`](super::serve_ws_bridge_with_limits)
/// takes others.
#[derive(Debug, Clone)]
pub struct WsBridgeLimits {
    /// From accept to the end of the WebSocket upgrade (or its refusal), and
    /// to a complete request head for a static file. Default 10 s.
    pub handshake_timeout: Duration,
    /// From accept to the last byte of a static response. Default 60 s.
    pub response_timeout: Duration,
    /// Connections that may be unfinished at once; one more closes another.
    /// At least 1. Default 64.
    pub max_unfinished: usize,
    /// Largest request head, in bytes. At least 1. Default 16 KiB.
    pub max_head_bytes: usize,
}

impl Default for WsBridgeLimits {
    fn default() -> Self {
        Self {
            handshake_timeout: Duration::from_secs(10),
            response_timeout: Duration::from_secs(60),
            max_unfinished: 64,
            max_head_bytes: 16 * 1024,
        }
    }
}

/// Why the bridge closed a connection it had not answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    /// The request head has a byte no request head can have.
    Malformed(&'static str),
    /// The request head is larger than the limit.
    TooLarge,
    /// Its deadline passed.
    Deadline,
    /// Another connection needed its place.
    Evicted,
}

impl Refusal {
    /// The `detail` of the audit line.
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Refusal::Malformed(_) => "malformed",
            Refusal::TooLarge => "too_large",
            Refusal::Deadline => "deadline",
            Refusal::Evicted => "evicted",
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Malformed(what) => write!(f, "malformed request head: {what}"),
            Refusal::TooLarge => f.write_str("request head over the size limit"),
            Refusal::Deadline => f.write_str("not finished by its deadline"),
            Refusal::Evicted => f.write_str("closed to make room for a newer connection"),
        }
    }
}

impl std::error::Error for Refusal {}

/// The bridge's unfinished connections.
pub(super) struct Admission {
    limits: WsBridgeLimits,
    books: Mutex<Books>,
    /// Notified when the task of an evicted connection has ended.
    unwound: Notify,
    /// [`UNWIND_WAIT`], except in tests.
    unwind_wait: Duration,
}

#[derive(Default)]
struct Books {
    next_id: u64,
    /// Unfinished connections by ticket id, so the first is the oldest.
    unfinished: BTreeMap<u64, Unfinished>,
    /// Evicted connections whose task has not ended yet, and when each was
    /// evicted.
    unwinding: HashMap<u64, Instant>,
}

struct Unfinished {
    peer: IpAddr,
    evicted: CancellationToken,
}

impl Books {
    /// The connection to close for a newcomer: the oldest of the peer with
    /// the most unfinished connections if that is more than `share`, else
    /// the oldest of all.
    ///
    /// One address holding or flooding the bridge thus loses its own
    /// connections, and a slow client elsewhere keeps its place. Behind a
    /// reverse proxy, or on loopback, every client has the same address and
    /// this is plain oldest-first.
    fn to_evict(&self, share: usize) -> Option<u64> {
        let mut per_peer: HashMap<IpAddr, usize> = HashMap::new();
        for held in self.unfinished.values() {
            *per_peer.entry(held.peer).or_default() += 1;
        }
        let most = per_peer.values().copied().max().filter(|n| *n > share);
        self.unfinished
            .iter()
            .find(|(_, held)| match most {
                Some(n) => per_peer[&held.peer] == n,
                None => true,
            })
            .map(|(id, _)| *id)
    }
}

impl Admission {
    pub(super) fn new(mut limits: WsBridgeLimits) -> Arc<Self> {
        limits.max_unfinished = limits.max_unfinished.max(1);
        limits.max_head_bytes = limits.max_head_bytes.max(1);
        Arc::new(Self {
            limits,
            books: Mutex::default(),
            unwound: Notify::new(),
            unwind_wait: UNWIND_WAIT,
        })
    }

    /// The lock is never held across an await, and nothing done under it can
    /// panic halfway through a change, so a poisoned lock is still usable.
    fn books(&self) -> MutexGuard<'_, Books> {
        self.books.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Put a connection accepted just now from `peer` on the books. If that
    /// is one too many, another is told to end.
    fn admit(self: &Arc<Self>, peer: IpAddr) -> Ticket {
        let evicted = CancellationToken::new();
        let now = Instant::now();
        let mut books = self.books();
        if books.unfinished.len() >= self.limits.max_unfinished {
            let share = self.limits.max_unfinished / PEER_SHARE;
            let out = books.to_evict(share);
            if let Some((id, held)) = out.and_then(|id| books.unfinished.remove_entry(&id)) {
                held.evicted.cancel();
                books.unwinding.insert(id, now);
            }
        }
        let id = books.next_id;
        books.next_id += 1;
        books.unfinished.insert(
            id,
            Unfinished {
                peer,
                evicted: evicted.clone(),
            },
        );
        Ticket {
            id,
            accepted_at: now,
            evicted,
            admission: self.clone(),
            session: false,
        }
    }

    /// Wait until every evicted connection's task has ended.
    ///
    /// An evicted connection keeps its socket, and its place among the
    /// bridge's connections, until its task runs again. Without this wait a
    /// burst could be accepted faster than those tasks end, and the bridge
    /// would be full of connections that are already on their way out.
    ///
    /// The wait for one eviction ends [`UNWIND_WAIT`] after it at the
    /// latest, however often this is called or cancelled in between: a task
    /// that does not end when told to must not stop the bridge from
    /// accepting. (Its ticket still comes off the books when it is dropped.)
    ///
    /// The task releases its place just after its ticket, so for an instant
    /// the place can still be taken. That only shows when sessions fill the
    /// bridge to within a few places of its cap.
    async fn unwound(&self) {
        loop {
            let woken = self.unwound.notified();
            tokio::pin!(woken);
            // Registered before the check, so no notification is missed.
            woken.as_mut().enable();
            let oldest = self.books().unwinding.values().min().copied();
            let Some(oldest) = oldest else {
                return;
            };
            let wait = self.unwind_wait;
            if tokio::time::timeout_at(oldest + wait, woken).await.is_err() {
                let now = Instant::now();
                self.books()
                    .unwinding
                    .retain(|_, since| *since + wait > now);
            }
        }
    }

    #[cfg(test)]
    fn unfinished(&self) -> usize {
        self.books().unfinished.len()
    }
}

/// A connection the bridge has just accepted.
pub(super) struct Accepted {
    stream: TcpStream,
    ticket: Ticket,
}

/// Accept the next connection and put it on the books. Cancel safe: it holds
/// no connection across an await.
pub(super) async fn accept(
    listener: &TcpListener,
    admission: &Arc<Admission>,
) -> std::io::Result<(Accepted, SocketAddr)> {
    admission.unwound().await;
    let (stream, peer) = listener.accept().await?;
    let ticket = admission.admit(peer.ip());
    Ok((Accepted { stream, ticket }, peer))
}

impl Accepted {
    /// Wait for the request head.
    ///
    /// Returns the connection with one complete, well-formed head waiting
    /// unread in the socket. A head that is malformed or too large is
    /// answered (400, 431) and refused; so is one that is not complete by
    /// the handshake deadline, or whose connection was evicted, without an
    /// answer. The error is a [`Refusal`] unless the client just went away.
    pub(super) async fn request_head(self) -> anyhow::Result<(TcpStream, Ticket)> {
        let Accepted { mut stream, ticket } = self;
        let max = ticket.limits().max_head_bytes;
        let bad = match ticket.handshake(head::wait(&stream, max)).await? {
            Ok(()) => return Ok((stream, ticket)),
            Err(bad) => bad,
        };
        let (refusal, status, reason) = match bad {
            head::BadHead::Closed => anyhow::bail!("closed before a complete request head"),
            head::BadHead::Malformed(what) => (Refusal::Malformed(what), 400, "Bad Request"),
            head::BadHead::TooLarge => (Refusal::TooLarge, 431, "Request Header Fields Too Large"),
        };
        // Best effort, and under the same deadline: the client may not read.
        let _ = ticket
            .handshake(http::refuse(&mut stream, status, reason))
            .await;
        Err(refusal.into())
    }
}

/// An unfinished connection's entry on the books: its deadline, and the
/// signal that it was evicted. Dropping it takes the connection off the
/// books.
pub(super) struct Ticket {
    id: u64,
    accepted_at: Instant,
    evicted: CancellationToken,
    admission: Arc<Admission>,
    /// The connection became a session; it is off the books already.
    session: bool,
}

impl Ticket {
    pub(super) fn limits(&self) -> &WsBridgeLimits {
        &self.admission.limits
    }

    /// Run `work` for the request head or the upgrade: until it ends, the
    /// handshake deadline passes or the connection is evicted.
    pub(super) async fn handshake<T>(&self, work: impl Future<Output = T>) -> Result<T, Refusal> {
        self.bound(self.limits().handshake_timeout, work).await
    }

    /// Run `work` for a static response: until it ends, the response
    /// deadline passes or the connection is evicted.
    pub(super) async fn response<T>(&self, work: impl Future<Output = T>) -> Result<T, Refusal> {
        self.bound(self.limits().response_timeout, work).await
    }

    /// `limit` counts from the accept, whatever was done since.
    async fn bound<T>(&self, limit: Duration, work: impl Future<Output = T>) -> Result<T, Refusal> {
        tokio::select! {
            biased;
            _ = self.evicted.cancelled() => Err(Refusal::Evicted),
            done = tokio::time::timeout_at(self.accepted_at + limit, work) => {
                done.map_err(|_| Refusal::Deadline)
            }
        }
    }

    /// The upgrade is done: the connection is a session, and no longer
    /// counted, timed or evictable. Fails if it was evicted just before.
    pub(super) fn into_session(mut self) -> Result<(), Refusal> {
        let on_the_books = self.admission.books().unfinished.remove(&self.id);
        if on_the_books.is_none() {
            return Err(Refusal::Evicted);
        }
        self.session = true;
        Ok(())
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if self.session {
            return;
        }
        let mut books = self.admission.books();
        if books.unfinished.remove(&self.id).is_none() {
            // Evicted: this is the end the accept loop waits for.
            books.unwinding.remove(&self.id);
            drop(books);
            self.admission.unwound.notify_waiters();
        }
    }
}
