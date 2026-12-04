//! Application event-channel configuration.
use crate::BusinessParams;
use anyhow::Result;
use dog_core::DogAppBuilder;
use serde_json::Value;
pub fn configure(_builder: &mut DogAppBuilder<Value, BusinessParams>) -> Result<()> {
    // Durable workflow events use TypeDB outboxes and dog-queue, not ephemeral channels.
    Ok(())
}

// These are invalidations only. Invoice details always come from the authorized
// data service. One channel per subscribed workspace, with no stored history.
use axum::http::{HeaderMap, StatusCode};
use dog_transport::{realtime::SseSubscription, SseOptions};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};
use tokio::sync::broadcast;

static INVOICES: LazyLock<Mutex<HashMap<String, broadcast::Sender<Value>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn invoice_changed(tenant: &str) {
    if let Some(sender) = INVOICES.lock().unwrap().get(tenant) {
        let _ = sender.send(serde_json::json!({"type":"invoice_changed"}));
    }
}

pub(crate) fn has_invoice_subscribers() -> bool {
    INVOICES
        .lock()
        .unwrap()
        .values()
        .any(|sender| sender.receiver_count() != 0)
}

async fn authorize_invoice_stream(headers: HeaderMap) -> Result<SseSubscription, StatusCode> {
    // Only the trusted portal gateway can subscribe. It revalidates the user's
    // membership and binds the selected workspace before setting this header.
    let secret = std::env::var("BUSINESS_GATEWAY_SECRET").map_err(|_| StatusCode::UNAUTHORIZED)?;
    if !crate::admission::gateway_matches(&headers, &secret) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let tenant = headers
        .get("x-tenant-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| uuid::Uuid::parse_str(value).ok())
        .ok_or(StatusCode::BAD_REQUEST)?
        .to_string();
    subscribe_invoice_events(tenant)
}

fn subscribe_invoice_events(tenant: String) -> Result<SseSubscription, StatusCode> {
    let mut channels = INVOICES
        .lock()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    channels.retain(|_, sender| sender.receiver_count() != 0);
    let sender = channels
        .entry(tenant)
        .or_insert_with(|| broadcast::channel(16).0);
    Ok(SseSubscription::new(sender.subscribe()))
}

dog_transport::declare_sse_adapter!(
    axum,
    invoice_events,
    authorize = authorize_invoice_stream,
    options = SseOptions {
        max_session_secs: Some(90),
        max_event_bytes: Some(256),
        ..Default::default()
    }
);

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invoice_invalidations_are_workspace_scoped_and_contain_no_invoice_data() {
        let seller = uuid::Uuid::new_v4().to_string();
        let unrelated = uuid::Uuid::new_v4().to_string();
        let mut target = subscribe_invoice_events(seller.clone()).unwrap().events;
        let mut other = subscribe_invoice_events(unrelated).unwrap().events;
        invoice_changed(&seller);
        assert_eq!(
            target.try_recv().unwrap(),
            serde_json::json!({"type":"invoice_changed"})
        );
        assert!(matches!(
            other.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }
}
