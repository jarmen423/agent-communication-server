//! The closed set of audit events and reasons. These are the `event` and
//! `reason` values of every audit line and the label values of
//! `nats_hub_security_events_total`, so a new one is an operator-visible
//! change: add it to `docs/AUDIT_LOG.md` too.

/// What happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Event {
    /// An identity or credential was not accepted.
    AuthFailure,
    /// A caller was over a budget.
    RateLimited,
    /// A known caller asked for something it may not do.
    AclDenied,
    /// The hub dropped a message instead of delivering or storing it.
    MessageDropped,
    /// An agent came online.
    AgentJoined,
    /// An agent went silent.
    AgentLeft,
}

impl Event {
    pub const COUNT: usize = 6;

    pub const fn as_str(self) -> &'static str {
        match self {
            Event::AuthFailure => "auth_failure",
            Event::RateLimited => "rate_limited",
            Event::AclDenied => "acl_denied",
            Event::MessageDropped => "message_dropped",
            Event::AgentJoined => "agent_joined",
            Event::AgentLeft => "agent_left",
        }
    }

    /// The `outcome` field of the line.
    pub const fn outcome(self) -> &'static str {
        match self {
            Event::AuthFailure | Event::RateLimited | Event::AclDenied => "denied",
            Event::MessageDropped => "dropped",
            Event::AgentJoined | Event::AgentLeft => "info",
        }
    }
}

/// Why it happened. Each reason belongs to exactly one [`Event`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reason {
    // ── auth_failure ──────────────────────────────────────────
    /// A send, registration or heartbeat on a legacy self-asserted subject
    /// while `--require-bound-identity` is on.
    LegacySubject,
    /// A query-API call on legacy `hub.api.<op>` while
    /// `--require-bound-identity` is on.
    LegacyApiSubject,
    /// A query-API subject whose identity token is not a valid identity.
    InvalidApiIdentity,
    /// A WebSocket upgrade with a missing or wrong `?token=`.
    WsToken,
    /// A WebSocket upgrade from an `Origin` that is not allowed.
    WsOrigin,

    // ── rate_limited ──────────────────────────────────────────
    /// A sender used up its budget of stored-reply lookups.
    ReplyLookup,
    /// A WebSocket bridge connection the bridge closed before answering it:
    /// a malformed or oversized request head, a missed deadline, or an
    /// unanswered connection closed because a new one needed its place.
    WsHandshake,

    // ── acl_denied ────────────────────────────────────────────
    /// A DM the recipient's accept policy refuses.
    AcceptPolicy,
    /// A DM to an identity the manifest does not know.
    UnknownTarget,
    /// A query-API write to a wave, session or backup the caller doesn't own.
    ApiWriteForbidden,
    /// A query-API write from a legacy caller on a hub with `--api-admin`.
    ApiAnonymousWrite,
    /// A query-API read of a record the caller may not see.
    ApiNotVisible,
    /// A manifest op the caller may not run.
    ManifestForbidden,
    /// A lock renew or release by someone who doesn't hold the lock.
    LockForbidden,
    /// A wave task result from an identity other than the task's worker.
    ForeignSender,

    // ── message_dropped ───────────────────────────────────────
    /// An envelope, registration or heartbeat that is not valid JSON.
    Undecodable,
    /// `meta.id` or `meta.reply_to` is not a valid message id.
    InvalidMessageId,
    /// A bound subject or a legacy payload names an invalid identity.
    InvalidIdentity,
    /// A legacy sender claiming a reserved hub identity.
    ReservedIdentity,
    /// `meta.to` is not a valid identity.
    InvalidRecipient,
    /// Over the NATS payload limit once stamped.
    Oversize,
    /// A replay of a stored message arriving at the durable router.
    Replay,
    /// A history write dropped because the storage mirror queue was full.
    MirrorOverflow,
    /// A history write the database refused.
    MirrorWriteFailed,
    /// Events a slow WebSocket bridge client did not get.
    WsLagged,

    // ── agent_joined ──────────────────────────────────────────
    /// An agent that was not online registered.
    Registered,
    /// An agent that was not online sent a heartbeat.
    Heartbeat,

    // ── agent_left ────────────────────────────────────────────
    /// No registration or heartbeat for the agent liveness TTL.
    PresenceTimeout,
}

impl Reason {
    pub const COUNT: usize = 28;

    /// Every reason, in declaration order (`ALL[r as usize] == r`).
    pub const ALL: [Reason; Reason::COUNT] = [
        Reason::LegacySubject,
        Reason::LegacyApiSubject,
        Reason::InvalidApiIdentity,
        Reason::WsToken,
        Reason::WsOrigin,
        Reason::ReplyLookup,
        Reason::WsHandshake,
        Reason::AcceptPolicy,
        Reason::UnknownTarget,
        Reason::ApiWriteForbidden,
        Reason::ApiAnonymousWrite,
        Reason::ApiNotVisible,
        Reason::ManifestForbidden,
        Reason::LockForbidden,
        Reason::ForeignSender,
        Reason::Undecodable,
        Reason::InvalidMessageId,
        Reason::InvalidIdentity,
        Reason::ReservedIdentity,
        Reason::InvalidRecipient,
        Reason::Oversize,
        Reason::Replay,
        Reason::MirrorOverflow,
        Reason::MirrorWriteFailed,
        Reason::WsLagged,
        Reason::Registered,
        Reason::Heartbeat,
        Reason::PresenceTimeout,
    ];

    pub const fn event(self) -> Event {
        match self {
            Reason::LegacySubject
            | Reason::LegacyApiSubject
            | Reason::InvalidApiIdentity
            | Reason::WsToken
            | Reason::WsOrigin => Event::AuthFailure,
            Reason::ReplyLookup | Reason::WsHandshake => Event::RateLimited,
            Reason::AcceptPolicy
            | Reason::UnknownTarget
            | Reason::ApiWriteForbidden
            | Reason::ApiAnonymousWrite
            | Reason::ApiNotVisible
            | Reason::ManifestForbidden
            | Reason::LockForbidden
            | Reason::ForeignSender => Event::AclDenied,
            Reason::Undecodable
            | Reason::InvalidMessageId
            | Reason::InvalidIdentity
            | Reason::ReservedIdentity
            | Reason::InvalidRecipient
            | Reason::Oversize
            | Reason::Replay
            | Reason::MirrorOverflow
            | Reason::MirrorWriteFailed
            | Reason::WsLagged => Event::MessageDropped,
            Reason::Registered | Reason::Heartbeat => Event::AgentJoined,
            Reason::PresenceTimeout => Event::AgentLeft,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Reason::LegacySubject => "legacy_subject",
            Reason::LegacyApiSubject => "legacy_api_subject",
            Reason::InvalidApiIdentity => "invalid_api_identity",
            Reason::WsToken => "ws_token",
            Reason::WsOrigin => "ws_origin",
            Reason::ReplyLookup => "reply_lookup",
            Reason::WsHandshake => "ws_handshake",
            Reason::AcceptPolicy => "accept_policy",
            Reason::UnknownTarget => "unknown_target",
            Reason::ApiWriteForbidden => "api_write_forbidden",
            Reason::ApiAnonymousWrite => "api_anonymous_write",
            Reason::ApiNotVisible => "api_not_visible",
            Reason::ManifestForbidden => "manifest_forbidden",
            Reason::LockForbidden => "lock_forbidden",
            Reason::ForeignSender => "foreign_sender",
            Reason::Undecodable => "undecodable",
            Reason::InvalidMessageId => "invalid_message_id",
            Reason::InvalidIdentity => "invalid_identity",
            Reason::ReservedIdentity => "reserved_identity",
            Reason::InvalidRecipient => "invalid_recipient",
            Reason::Oversize => "oversize",
            Reason::Replay => "replay",
            Reason::MirrorOverflow => "mirror_overflow",
            Reason::MirrorWriteFailed => "mirror_write_failed",
            Reason::WsLagged => "ws_lagged",
            Reason::Registered => "registered",
            Reason::Heartbeat => "heartbeat",
            Reason::PresenceTimeout => "presence_timeout",
        }
    }
}
