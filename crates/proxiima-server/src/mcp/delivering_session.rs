//! A session close waits until every request this session has received has
//! its response written onto the HTTP stream.
//!
//! The session worker ends on close and drops that stream, so a response
//! still inside the handler never reaches it. The wait ends earlier when
//! the session's idle timeout, measured from when the request was received,
//! has passed, or when the server is shutting down. Both bounds are the
//! ones the session already runs on.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::Stream;
use rmcp::RoleServer;
use rmcp::model::{ClientJsonRpcMessage, ClientNotification, RequestId, ServerJsonRpcMessage};
use rmcp::service::{RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::Transport;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::session::{
    RestoreOutcome, ServerSseMessage, SessionId, SessionManager,
};
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// The rmcp session store, plus one gate per session that [`SessionManager::close_session`]
/// waits on.
#[derive(Debug)]
pub(crate) struct DeliveringSessionManager {
    inner: LocalSessionManager,
    gates: Mutex<HashMap<SessionId, Arc<ResponseGate>>>,
    shutdown: CancellationToken,
}

#[derive(Debug)]
struct ResponseGate {
    /// Request ids that still owe a response, each with the instant the
    /// session idle timeout passes for that request. `None` is a session
    /// whose idle timeout is off.
    pending: Mutex<HashMap<RequestId, Option<Instant>>>,
    bound: Option<Duration>,
    changed: Notify,
}

/// How long a close still waits for the requests in one gate.
enum CloseBound {
    /// Every owed response has been written, or every one of them is past
    /// its idle timeout.
    Done,
    /// At least one request has no idle timeout. Only its response or
    /// shutdown ends the wait.
    Open,
    /// Sleep this long, then every remaining request is past its timeout.
    After(Duration),
}

impl ResponseGate {
    fn new(bound: Option<Duration>) -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            bound,
            changed: Notify::new(),
        }
    }

    fn begin(&self, id: RequestId) {
        let deadline = self
            .bound
            .and_then(|bound| Instant::now().checked_add(bound));
        self.pending
            .lock()
            .expect("pending responses")
            .insert(id, deadline);
    }

    fn finish(&self, id: &RequestId) {
        let mut pending = self.pending.lock().expect("pending responses");
        pending.remove(id);
        let idle = pending.is_empty();
        drop(pending);
        if idle {
            self.changed.notify_waiters();
        }
    }

    async fn wait_until_idle(&self, shutdown: &CancellationToken) {
        loop {
            if shutdown.is_cancelled() {
                return;
            }
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let bound = close_bound(&self.pending);
            if matches!(bound, CloseBound::Done) {
                return;
            }
            tokio::select! {
                biased;
                () = &mut notified => {}
                () = shutdown.cancelled() => return,
                () = async {
                    match bound {
                        CloseBound::After(remaining) => tokio::time::sleep(remaining).await,
                        CloseBound::Done | CloseBound::Open => std::future::pending().await,
                    }
                } => return,
            }
        }
    }
}

fn close_bound(pending: &Mutex<HashMap<RequestId, Option<Instant>>>) -> CloseBound {
    let pending = pending.lock().expect("pending responses");
    if pending.is_empty() {
        return CloseBound::Done;
    }
    let mut latest = None;
    for deadline in pending.values() {
        let Some(deadline) = deadline else {
            return CloseBound::Open;
        };
        latest = Some(latest.map_or(*deadline, |latest: Instant| latest.max(*deadline)));
    }
    let Some(latest) = latest else {
        return CloseBound::Done;
    };
    let now = Instant::now();
    if latest <= now {
        CloseBound::Done
    } else {
        CloseBound::After(latest.saturating_duration_since(now))
    }
}

impl Default for DeliveringSessionManager {
    fn default() -> Self {
        Self::new(LocalSessionManager::default(), CancellationToken::new())
    }
}

impl DeliveringSessionManager {
    #[must_use]
    pub(crate) fn new(inner: LocalSessionManager, shutdown: CancellationToken) -> Self {
        Self {
            inner,
            gates: Mutex::new(HashMap::new()),
            shutdown,
        }
    }

    /// The store the binding table's tests count sessions in.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn local(&self) -> &LocalSessionManager {
        &self.inner
    }

    fn open_gate(&self, id: SessionId) -> Arc<ResponseGate> {
        let gate = Arc::new(ResponseGate::new(self.inner.session_config.keep_alive));
        self.gates
            .lock()
            .expect("pending response gates")
            .insert(id, Arc::clone(&gate));
        gate
    }
}

/// Forwards one session's transport and records which request ids still owe a response.
pub(crate) struct DeliveringTransport<T> {
    inner: T,
    gate: Arc<ResponseGate>,
}

impl DeliveringSessionManager {
    fn wrap(
        &self,
        id: SessionId,
        transport: <LocalSessionManager as SessionManager>::Transport,
    ) -> DeliveringTransport<<LocalSessionManager as SessionManager>::Transport> {
        DeliveringTransport {
            inner: transport,
            gate: self.open_gate(id),
        }
    }
}

fn outbound_id(message: &ServerJsonRpcMessage) -> Option<RequestId> {
    match message {
        ServerJsonRpcMessage::Response(response) => Some(response.id.clone()),
        ServerJsonRpcMessage::Error(error) => error.id.clone(),
        ServerJsonRpcMessage::Request(_) | ServerJsonRpcMessage::Notification(_) => None,
    }
}

fn observe_inbound(gate: &ResponseGate, message: &ClientJsonRpcMessage) {
    match message {
        ClientJsonRpcMessage::Request(request) => gate.begin(request.id.clone()),
        ClientJsonRpcMessage::Notification(notification) => {
            if let ClientNotification::CancelledNotification(cancelled) = &notification.notification
                && let Some(id) = cancelled.params.request_id.as_ref()
            {
                gate.finish(id);
            }
        }
        ClientJsonRpcMessage::Response(_) | ClientJsonRpcMessage::Error(_) => {}
    }
}

impl<T> Transport<RoleServer> for DeliveringTransport<T>
where
    T: Transport<RoleServer> + Send + 'static,
{
    type Error = T::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleServer>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let id = outbound_id(&item);
        let gate = Arc::clone(&self.gate);
        let sending = self.inner.send(item);
        async move {
            let result = sending.await;
            // A failed write cannot be retried onto a stream the client dropped,
            // and close must not wait on it.
            if let Some(id) = id.as_ref() {
                gate.finish(id);
            }
            result
        }
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleServer>> {
        let message = self.inner.receive().await?;
        observe_inbound(&self.gate, &message);
        Some(message)
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

impl SessionManager for DeliveringSessionManager {
    type Error = <LocalSessionManager as SessionManager>::Error;
    type Transport = DeliveringTransport<<LocalSessionManager as SessionManager>::Transport>;

    async fn create_session(&self) -> Result<(SessionId, Self::Transport), Self::Error> {
        let (id, transport) = self.inner.create_session().await?;
        Ok((id.clone(), self.wrap(id, transport)))
    }

    fn initialize_session(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> impl Future<Output = Result<ServerJsonRpcMessage, Self::Error>> + Send {
        self.inner.initialize_session(id, message)
    }

    fn has_session(
        &self,
        id: &SessionId,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
        self.inner.has_session(id)
    }

    async fn close_session(&self, id: &SessionId) -> Result<(), Self::Error> {
        let gate = self
            .gates
            .lock()
            .expect("pending response gates")
            .get(id)
            .cloned();
        if let Some(gate) = gate {
            gate.wait_until_idle(&self.shutdown).await;
        }
        self.inner.close_session(id).await?;
        self.gates
            .lock()
            .expect("pending response gates")
            .remove(id);
        Ok(())
    }

    fn create_stream(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> impl Future<
        Output = Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error>,
    > + Send {
        self.inner.create_stream(id, message)
    }

    fn accept_message(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.accept_message(id, message)
    }

    fn create_standalone_stream(
        &self,
        id: &SessionId,
    ) -> impl Future<
        Output = Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error>,
    > + Send {
        self.inner.create_standalone_stream(id)
    }

    fn resume(
        &self,
        id: &SessionId,
        last_event_id: String,
    ) -> impl Future<
        Output = Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error>,
    > + Send {
        self.inner.resume(id, last_event_id)
    }

    async fn restore_session(
        &self,
        id: SessionId,
    ) -> Result<RestoreOutcome<Self::Transport>, Self::Error> {
        // `RestoreOutcome` can grow; a variant this manager does not
        // wrap is one it does not restore.
        Ok(match self.inner.restore_session(id.clone()).await? {
            RestoreOutcome::Restored(transport) => {
                RestoreOutcome::Restored(self.wrap(id, transport))
            }
            RestoreOutcome::AlreadyPresent => RestoreOutcome::AlreadyPresent,
            _ => RestoreOutcome::NotSupported,
        })
    }

    fn event_store(
        &self,
    ) -> Option<Arc<dyn rmcp::transport::streamable_http_server::session::EventStore>> {
        self.inner.event_store()
    }
}
