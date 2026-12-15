//! Durable routing (`hub-server --durable`): pull every agent send from the
//! shared `router` consumer on the ingress stream instead of a core
//! subscription, republish it, and ack only once the destination has it.
//!
//! - Destinations captured by a stream (inbox, task/session/wave channels)
//!   are republished with a JetStream publish carrying
//!   `Nats-Msg-Id = hub-router:<from>:<meta.id>`; the ingress message is acked
//!   after the store's ack. A redelivered ingress message (a router crashed
//!   between publish and ack) is dropped by the stream's duplicate window,
//!   and live subscribers dedupe by `meta.id`.
//! - Broadcast destinations (`channel.<name>`) stay core-NATS.
//! - Every hub-server pulls from the same durable consumer, so each
//!   envelope is routed by exactly one of them.
//! - Messages that are replays of stored envelopes are dropped
//!   ([`crate::delivery::ingress_rejection`]).

use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use async_nats::jetstream::{self, consumer::PullConsumer, AckKind};
use tracing::{debug, error, info, warn};

use super::ControlPlane;
use crate::audit::{self, Fields, Reason};
use crate::delivery::{self, setup, DeliveryConfig};

/// Back-off before a failed republish is retried (nak delay).
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// JetStream objects the durable router works on.
pub(super) struct DurableIngress {
    pub(super) js: jetstream::Context,
    pub(super) cfg: Arc<DeliveryConfig>,
    consumer: PullConsumer,
}

impl ControlPlane {
    /// Create/update the streams and the shared consumer, and start
    /// answering inbox attach requests.
    pub(super) async fn start_durable(&self, cfg: Arc<DeliveryConfig>) -> Result<DurableIngress> {
        let js = jetstream::new(self.nats.clone());
        setup::ensure_streams(&js, &cfg)
            .await
            .context("durable delivery: stream setup failed (is JetStream enabled?)")?;
        let consumer = setup::ensure_router_consumer(&js, &cfg).await?;
        let (nats, js2, cfg2) = (self.nats.clone(), js.clone(), cfg.clone());
        let stop = self.delivery_shutdown.clone();
        self.delivery_tasks.lock().await.spawn(async move {
            if let Err(e) = delivery::serve_attach_until(nats, js2, cfg2, stop).await {
                error!(error = %e, "inbox attach responder stopped");
            }
        });
        info!(
            ingress = %cfg.ingress.name,
            inbox = %cfg.inbox.name,
            tasks = %cfg.tasks.name,
            consumer = %cfg.router_consumer,
            "durable delivery on: routing from the ingress stream"
        );
        Ok(DurableIngress { js, cfg, consumer })
    }

    /// Open (or re-open) the pull stream on the shared ingress consumer.
    pub(super) async fn ingress_messages(
        &self,
        ingress: &DurableIngress,
    ) -> Result<jetstream::consumer::pull::Stream> {
        ingress
            .consumer
            .messages()
            .await
            .map_err(|e| anyhow!("ingress consumer: {e}"))
    }

    /// Route one pulled ingress message; ack, nak or term it.
    pub(super) async fn handle_durable(&self, ingress: &DurableIngress, msg: jetstream::Message) {
        let subject = msg.subject.as_str();
        if let Some(why) = delivery::ingress_rejection(subject, msg.headers.as_ref()) {
            warn!(%subject, why, "durable router: dropping replayed message");
            audit::emit(
                Reason::Replay,
                Fields {
                    subject: Some(subject),
                    detail: Some(why),
                    ..Default::default()
                },
            );
            ack(&msg, AckKind::Term).await;
            return;
        }
        let (dest, env, bytes) = match self.accept_send(subject, &msg.payload, Some(ingress)).await
        {
            Ok(super::policy::SendOutcome::Routed(dest, env, bytes)) => (dest, env, bytes),
            Ok(super::policy::SendOutcome::Dropped) => {
                ack(&msg, AckKind::Term).await;
                return;
            }
            Ok(super::policy::SendOutcome::Rejected) => {
                ack(&msg, AckKind::Ack).await;
                return;
            }
            Err(e) => {
                warn!(error = %e, "rejection publish failed");
                ack(&msg, AckKind::Nak(Some(RETRY_DELAY))).await;
                return;
            }
        };
        let stored = match ingress.cfg.stream_for(&dest) {
            Some(_) => {
                let mut headers = async_nats::HeaderMap::new();
                let Ok(value) = delivery::router_msg_id(&env.meta.from, &env.meta.id)
                    .parse::<async_nats::HeaderValue>()
                else {
                    self.core.count_dropped(subject);
                    ack(&msg, AckKind::Term).await;
                    return;
                };
                headers.insert(delivery::MSG_ID_HEADER, value);
                match ingress
                    .js
                    .publish_with_headers(dest.clone(), headers, bytes.into())
                    .await
                {
                    Ok(ack_fut) => ack_fut.await.map(|a| a.duplicate).map_err(|e| anyhow!(e)),
                    Err(e) => Err(anyhow!(e)),
                }
            }
            None => self
                .nats
                .publish(dest.clone(), bytes.into())
                .await
                .map(|()| false)
                .map_err(|e| anyhow!(e)),
        };
        match stored {
            Ok(duplicate) => {
                if duplicate {
                    debug!(%dest, id = %env.meta.id, "redelivered envelope already stored");
                } else {
                    self.core.emit_ws(&env);
                    self.core.replies.lock().unwrap().record(&env);
                    self.core.mirror_envelope(env);
                }
                ack(&msg, AckKind::Ack).await;
            }
            Err(e) => {
                error!(%dest, error = %e, "durable router: republish failed; will retry");
                ack(&msg, AckKind::Nak(Some(RETRY_DELAY))).await;
            }
        }
    }
}

async fn ack(msg: &jetstream::Message, kind: AckKind) {
    if let Err(e) = msg.ack_with(kind).await {
        debug!(error = %e, "ingress ack failed (message will be redelivered)");
    }
}
