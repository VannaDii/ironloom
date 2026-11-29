//! Native relay and viewer callbacks share one locked current enrollment transaction.
use super::*;
use ironloom_core::{BoxFuture, Counter};
use ironloom_native::relay::{Outbound, Payload, Peer, RelayStore, Resume};

impl RelayStore for NativeRuntime {
    fn peer(
        &self,
        client: ActorId,
        stream: Option<ActorId>,
        initialize: bool,
    ) -> BoxFuture<'_, Result<Peer, RelayError>> {
        Box::pin(async move {
            let mut tx = self.transaction().await?;
            let (revision, mut state) = self.state(&mut tx).await?;
            let peer = state.peer(client, stream, initialize)?;
            self.save(tx, revision, &state).await?;
            Ok(peer)
        })
    }
    fn inbound(&self, peer: Peer) -> BoxFuture<'_, Result<Option<Counter>, RelayError>> {
        Box::pin(async move {
            let mut tx = self.transaction().await?;
            let (_, mut state) = self.state(&mut tx).await?;
            let sequence = state.stream(&peer)?.inbound;
            tx.commit().await.map_err(database)?;
            Ok(sequence)
        })
    }
    fn consumed(
        &self,
        peer: Peer,
        sequence: Option<Counter>,
        cursor: Option<String>,
    ) -> BoxFuture<'_, Result<(), RelayError>> {
        Box::pin(async move {
            let mut tx = self.transaction().await?;
            let (revision, mut state) = self.state(&mut tx).await?;
            if state.stream(&peer)?.consumed(sequence) && cursor.is_some() {
                state.cursor = cursor;
            }
            self.save(tx, revision, &state).await
        })
    }
    fn enqueue(
        &self,
        peer: Peer,
        payload: Payload,
        conversations: Vec<ConversationId>,
    ) -> BoxFuture<'_, Result<Outbound, RelayError>> {
        Box::pin(async move {
            let mut tx = self.transaction().await?;
            self.authorize(&conversations).await?;
            let (revision, mut state) = self.state(&mut tx).await?;
            let output = state.stream(&peer)?.enqueue(payload, conversations)?;
            self.save(tx, revision, &state).await?;
            Ok(output)
        })
    }
    fn delivery<'a>(&'a self, outbound: &'a Outbound) -> BoxFuture<'a, Result<(), RelayError>> {
        Box::pin(async move {
            let mut tx = self.transaction().await?;
            let (_, mut state) = self.state(&mut tx).await?;
            let stored = state
                .stream(&outbound.peer)?
                .replay()
                .into_iter()
                .find(|message| message.sequence == outbound.sequence)
                .ok_or(RelayError::Authentication)?;
            if stored.conversations != outbound.conversations
                || serde_json::to_value(&stored.payload).map_err(|_| RelayError::Unavailable)?
                    != serde_json::to_value(&outbound.payload).map_err(|_| RelayError::Protocol)?
            {
                return Err(RelayError::Authentication);
            }
            self.authorize(&stored.conversations).await?;
            tx.commit().await.map_err(database)
        })
    }
    fn acknowledge(
        &self,
        peer: Peer,
        sequence: Counter,
        segment: Option<Counter>,
    ) -> BoxFuture<'_, Result<(), RelayError>> {
        Box::pin(async move {
            let mut tx = self.transaction().await?;
            let (revision, mut state) = self.state(&mut tx).await?;
            state.stream(&peer)?.acknowledge(sequence, segment)?;
            self.save(tx, revision, &state).await
        })
    }
    fn resume(&self) -> BoxFuture<'_, Result<Resume, RelayError>> {
        Box::pin(async move {
            let mut tx = self.transaction().await?;
            let (revision, mut state) = self.state(&mut tx).await?;
            let conversations = state
                .streams
                .iter()
                .flat_map(|stream| {
                    stream
                        .replay()
                        .into_iter()
                        .flat_map(|output| output.conversations)
                        .chain(
                            stream
                                .views
                                .iter()
                                .map(|view| view.cursor.conversation_id.clone()),
                        )
                })
                .collect::<std::collections::BTreeSet<_>>();
            let mut denied = Vec::new();
            for conversation in conversations {
                match self
                    .backend
                    .snapshot(self.session.clone(), conversation.clone())
                    .await
                {
                    Ok(_) => {}
                    Err(
                        ironloom_service::factory::ServiceError::Authentication(
                            ironloom_service::factory::AuthenticationError::Forbidden,
                        )
                        | ironloom_service::factory::ServiceError::ApprovalRequired,
                    ) => denied.push(conversation),
                    Err(error) => return Err(service_error(error)),
                }
            }
            for conversation in &denied {
                for stream in &mut state.streams {
                    stream.detach(conversation);
                }
            }
            let outbound = state
                .streams
                .iter()
                .flat_map(transport::Stream::replay)
                .collect();
            let cursor = state.cursor.clone();
            if denied.is_empty() {
                tx.commit().await.map_err(database)?;
            } else {
                self.save(tx, revision, &state).await?;
            }
            Ok(Resume { cursor, outbound })
        })
    }
    fn closed(&self, peer: Peer) -> BoxFuture<'_, Result<(), RelayError>> {
        Box::pin(async move {
            let mut tx = self.transaction().await?;
            let (revision, mut state) = self.state(&mut tx).await?;
            state.stream(&peer)?.views.clear();
            self.save(tx, revision, &state).await
        })
    }
}

use ironloom_native::views::{View, ViewStore};
use serde_json::{Value, json};

impl NativeRuntime {
    async fn authorize_view(&self, view: &View) -> Result<(), RelayError> {
        let snapshot = self
            .backend
            .snapshot(self.session.clone(), view.cursor.conversation_id.clone())
            .await
            .map_err(service_error)?;
        if view.cursor.sequence > snapshot.cursor.sequence
            || view.snapshot_cursor.sequence > snapshot.cursor.sequence
            || view.snapshot_revision > snapshot.revision
        {
            return Err(RelayError::Protocol);
        }
        Ok(())
    }
}
fn view_value(view: &View) -> Value {
    json!({"client":view.peer.client,"stream":view.peer.stream,"cursor":view.cursor,"snapshot_cursor":view.snapshot_cursor,"snapshot_revision":view.snapshot_revision,"active_turn_id":view.active_turn_id})
}
impl ViewStore for NativeRuntime {
    fn watch(&self, view: View) -> BoxFuture<'_, Result<(), RelayError>> {
        Box::pin(async move {
            let mut tx = self.transaction().await?;
            self.authorize_view(&view).await?;
            let (revision, mut state) = self.state(&mut tx).await?;
            let stream = state.stream(&view.peer)?;
            let next = projection::Projection::new(&view)?;
            if let Some(existing) = stream
                .views
                .iter_mut()
                .find(|stored| stored.cursor.conversation_id == view.cursor.conversation_id)
            {
                if view.cursor.sequence < existing.cursor.sequence
                    || view.snapshot_cursor.sequence < existing.snapshot_cursor.sequence
                    || view.snapshot_revision < existing.snapshot_revision
                {
                    return Err(RelayError::Protocol);
                }
                // Keep request identities already delivered to this peer across an explicit resume.
                let mut next = next;
                next.prompts = existing.prompts.clone();
                next.seen_prompts = existing.seen_prompts.clone();
                *existing = next;
            } else {
                stream.views.push(next);
            }
            self.save(tx, revision, &state).await
        })
    }
    fn views(&self, peer: Peer) -> BoxFuture<'_, Result<Vec<View>, RelayError>> {
        Box::pin(async move {
            let mut tx = self.transaction().await?;
            let (_, mut state) = self.state(&mut tx).await?;
            let views = state
                .stream(&peer)?
                .views
                .iter()
                .map(|view| view.view(peer.clone()))
                .collect::<Vec<_>>();
            for view in &views {
                self.authorize(std::slice::from_ref(&view.cursor.conversation_id))
                    .await?;
            }
            tx.commit().await.map_err(database)?;
            Ok(views)
        })
    }
    fn commit(
        &self,
        view: View,
        after: View,
        mut messages: Vec<Value>,
        prompts: Option<Vec<Value>>,
    ) -> BoxFuture<'_, Result<(), RelayError>> {
        Box::pin(async move {
            if view.peer != after.peer
                || view.cursor.conversation_id != after.cursor.conversation_id
                || after.cursor.sequence < view.cursor.sequence
                || after.snapshot_cursor.conversation_id != after.cursor.conversation_id
                || after.snapshot_cursor.sequence < view.snapshot_cursor.sequence
                || after.snapshot_revision < view.snapshot_revision
            {
                return Err(RelayError::Protocol);
            }
            if prompts.is_some() && after.cursor != after.snapshot_cursor {
                return Err(RelayError::Protocol);
            }
            let mut tx = self.transaction().await?;
            let conversation = view.cursor.conversation_id.clone();
            self.authorize_view(&after).await?;
            let (revision, mut state) = self.state(&mut tx).await?;
            let stream = state.stream(&view.peer)?;
            let index = stream
                .views
                .iter()
                .position(|stored| stored.cursor.conversation_id == conversation)
                .ok_or(RelayError::Protocol)?;
            let stored = &stream.views[index];
            let receipt = json!({"before":view_value(&view),"after":view_value(&after),"messages":messages,"prompts":prompts});
            if stored.last_commit.as_ref() == Some(&receipt) {
                tx.commit().await.map_err(database)?;
                return Ok(());
            }
            if !stored.matches(&view) {
                return Err(RelayError::Protocol);
            }
            let mut next = projection::Projection::new(&after)?;
            next.prompts = stored.prompts.clone();
            next.seen_prompts = stored.seen_prompts.clone();
            if let Some(prompts) = prompts {
                let (current, notifications) = stored.reconcile(&conversation, prompts)?;
                next.seen_prompts.extend(current.clone());
                next.prompts = current;
                messages.extend(notifications);
            }
            for message in messages {
                stream.enqueue(
                    Payload::ServerMessage { message },
                    vec![conversation.clone()],
                )?;
            }
            next.last_commit = Some(receipt);
            stream.views[index] = next;
            self.save(tx, revision, &state).await
        })
    }
    fn remove(
        &self,
        peer: Peer,
        conversation: Option<ConversationId>,
    ) -> BoxFuture<'_, Result<(), RelayError>> {
        Box::pin(async move {
            let mut tx = self.transaction().await?;
            let (revision, mut state) = self.state(&mut tx).await?;
            state.stream(&peer)?.views.retain(|view| {
                conversation
                    .as_ref()
                    .is_some_and(|conversation| conversation != &view.cursor.conversation_id)
            });
            self.save(tx, revision, &state).await
        })
    }
}
