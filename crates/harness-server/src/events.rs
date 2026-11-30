//! Per-user event channel (`GET /v1/events`).
//!
//! Every signed-in client of one account holds this stream open to learn
//! about things that happened elsewhere: a conversation changed, a run started
//! or ended (attach to it through `/v1/runs/{id}/events`), an approval is
//! waiting, a CLI agent went online or offline. Events are not replayed; a
//! client that reconnects gets a fresh `hello` snapshot instead.

use std::{collections::HashMap, sync::Mutex};

use futures::Stream;
use serde_json::Value;
use tokio::sync::broadcast;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct UserEvent {
    pub kind: &'static str,
    pub data: Value,
}

#[derive(Default)]
pub struct Hub {
    users: Mutex<HashMap<Uuid, broadcast::Sender<UserEvent>>>,
}

impl Hub {
    /// Send an event to every open `/v1/events` stream of `owner`.
    pub fn publish(&self, owner: Uuid, kind: &'static str, data: Value) {
        let mut users = self.users.lock().unwrap();
        if let Some(tx) = users.get(&owner) {
            if tx.send(UserEvent { kind, data }).is_err() {
                // Nobody listening any more.
                users.remove(&owner);
            }
        }
    }

    pub fn subscribe(&self, owner: Uuid) -> broadcast::Receiver<UserEvent> {
        self.users.lock().unwrap().entry(owner).or_insert_with(|| broadcast::channel(256).0).subscribe()
    }

    /// Live events for `owner`, starting with `first` (the hello snapshot).
    /// A client that falls behind gets `resync` and should refetch its lists.
    pub fn stream(&self, owner: Uuid, first: UserEvent) -> impl Stream<Item = UserEvent> + Send + 'static {
        let mut rx = self.subscribe(owner);
        async_stream::stream! {
            yield first;
            loop {
                match rx.recv().await {
                    Ok(ev) => yield ev,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        yield UserEvent { kind: "resync", data: serde_json::json!({}) };
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn events_reach_only_their_owner() {
        let hub = Hub::default();
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        let mut sa = Box::pin(hub.stream(a, UserEvent { kind: "hello", data: json!({}) }));
        let mut sb = Box::pin(hub.stream(b, UserEvent { kind: "hello", data: json!({}) }));
        assert_eq!(sa.next().await.unwrap().kind, "hello");
        assert_eq!(sb.next().await.unwrap().kind, "hello");
        hub.publish(a, "conversation.updated", json!({ "conversation_id": 1 }));
        hub.publish(b, "run.started", json!({}));
        assert_eq!(sa.next().await.unwrap().kind, "conversation.updated");
        assert_eq!(sb.next().await.unwrap().kind, "run.started");
    }

    #[test]
    fn publish_without_listeners_is_harmless() {
        let hub = Hub::default();
        hub.publish(Uuid::now_v7(), "run.ended", json!({}));
    }
}
