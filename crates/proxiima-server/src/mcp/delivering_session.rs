//! Ending a session ends every call that session is serving. A response that
//! has already finished is written within the session's idle timeout, and
//! then the worker stops.
//!
//! The session owns that ending. The wait for a response that is still being
//! written, and every wait that follows it in the same task, are one wait
//! bounded by the session's idle timeout or by shutdown. The idle timeout is
//! measured from when the request was received. Both bounds are the ones the
//! session already runs on.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::Stream;
use rmcp::RoleServer;
use rmcp::model::{
    ClientJsonRpcMessage, ClientNotification, GetExtensions, RequestId, ServerJsonRpcMessage,
};

use super::session_calls::SessionEnd;
use rmcp::service::{RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::Transport;
use rmcp::transport::streamable_http_server::session::local::{
    LocalSessionHandle, LocalSessionManager, LocalSessionManagerError, SessionError,
};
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
    gates: Arc<Mutex<HashMap<SessionId, Arc<ResponseGate>>>>,
    shutdown: CancellationToken,
    close_entered: Arc<Notify>,
    /// Drops the binding across the store removal. Empty until the binding
    /// table is built around this store.
    binding_release: Mutex<Option<Arc<dyn BindingRelease>>>,
}

/// Removes one session from the store. The worker is still running.
pub(crate) struct RemovedSession {
    id: SessionId,
    handle: Option<LocalSessionHandle>,
    gate: Option<Arc<ResponseGate>>,
}

/// The binding table's half of a close: drop its entry across the store removal.
#[async_trait::async_trait]
pub(crate) trait BindingRelease: std::fmt::Debug + Send + Sync {
    async fn release(
        &self,
        manager: &DeliveringSessionManager,
        id: &SessionId,
    ) -> Result<(), LocalSessionManagerError>;
}

#[derive(Debug)]
struct ResponseGate {
    /// Request ids that still owe a response, each with the instant the
    /// session idle timeout passes for that request. `None` is a session
    /// whose idle timeout is off.
    pending: Mutex<HashMap<RequestId, Option<Instant>>>,
    /// Ends every call this session is serving. One signal, cancelled once.
    calls: CancellationToken,
    bound: Option<Duration>,
    changed: Notify,
    /// Fired once when a close finds a response still outstanding.
    close_entered: Arc<Notify>,
}

/// How long a close still waits for the requests in one gate.
#[derive(Clone, Copy)]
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
    fn new(bound: Option<Duration>, close_entered: Arc<Notify>) -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            calls: CancellationToken::new(),
            bound,
            changed: Notify::new(),
            close_entered,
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
}

/// Wait until every owed response has been written or is past its idle
/// timeout. The session's deadline is the caller's, so this wait has none
/// of its own.
async fn deliver_outstanding(gate: &ResponseGate) -> Result<(), LocalSessionManagerError> {
    let mut announced = false;
    loop {
        let changed = gate.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if matches!(close_bound(&gate.pending), CloseBound::Done) {
            return Ok(());
        }
        if !announced {
            announced = true;
            gate.close_entered.notify_waiters();
        }
        changed.await;
    }
}

async fn finish_drain(
    removed: RemovedSession,
    shutdown: CancellationToken,
    gates: Arc<Mutex<HashMap<SessionId, Arc<ResponseGate>>>>,
) -> Result<(), LocalSessionManagerError> {
    let RemovedSession { id, handle, gate } = removed;
    if let Some(gate) = gate.as_ref() {
        gate.calls.cancel();
    }
    // One budget for every wait in this task, taken once: the response still
    // being written, then the worker close. A budget that has already passed
    // is ready, so neither wait can outlast it.
    let bound = gate
        .as_ref()
        .map_or(CloseBound::Done, |gate| close_bound(&gate.pending));
    let ending = async move {
        let delivered = if let Some(gate) = gate.as_ref() {
            deliver_outstanding(gate).await
        } else {
            Ok(())
        };
        let closed = if let Some(handle) = handle.as_ref() {
            match handle.close().await {
                Ok(()) | Err(SessionError::SessionServiceTerminated) => Ok(()),
                Err(error) => Err(LocalSessionManagerError::from(error)),
            }
        } else {
            Ok(())
        };
        delivered?;
        closed
    };
    let outcome = {
        let budget = drain_budget(bound, &shutdown);
        tokio::pin!(ending);
        tokio::pin!(budget);
        tokio::select! {
            biased;
            result = &mut ending => result,
            () = &mut budget => Ok(()),
        }
    };
    gates.lock().expect("pending response gates").remove(&id);
    outcome
}

/// The one deadline for a drain: the latest idle instant already recorded,
/// or shutdown when a request has no idle timeout.
async fn drain_budget(bound: CloseBound, shutdown: &CancellationToken) {
    match bound {
        CloseBound::After(remaining) => {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => {}
                () = tokio::time::sleep(remaining) => {}
            }
        }
        CloseBound::Open => shutdown.cancelled().await,
        CloseBound::Done => {}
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
            gates: Arc::new(Mutex::new(HashMap::new())),
            shutdown,
            close_entered: Arc::new(Notify::new()),
            binding_release: Mutex::new(None),
        }
    }

    pub(crate) fn install_binding_release(&self, release: Arc<dyn BindingRelease>) {
        let mut installed = self.binding_release.lock().expect("binding release");
        assert!(installed.is_none(), "a session store has one binding table");
        *installed = Some(release);
    }

    /// Take the session out of the store. No response is awaited.
    pub(crate) async fn remove_session(&self, id: &SessionId) -> RemovedSession {
        let handle = {
            let mut sessions = self.inner.sessions.write().await;
            sessions.remove(id)
        };
        let gate = self
            .gates
            .lock()
            .expect("pending response gates")
            .get(id)
            .cloned();
        RemovedSession {
            id: id.clone(),
            handle,
            gate,
        }
    }

    /// End the session's calls, write a response that has already finished
    /// within the session's idle timeout, and close the worker.
    ///
    /// The detached session lives in a task the server owns. This request
    /// only waits for that task to finish, so ending the request leaves the
    /// delivery running until the session's own deadline.
    pub(crate) async fn drain_session(
        &self,
        removed: RemovedSession,
    ) -> Result<(), LocalSessionManagerError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let shutdown = self.shutdown.clone();
        let gates = Arc::clone(&self.gates);
        let task = tokio::spawn(async move {
            let result = finish_drain(removed, shutdown, gates).await;
            let _ = tx.send(result);
        });
        drop(task);
        match rx.await {
            Ok(result) => result,
            Err(_) => Err(SessionError::Io(std::io::Error::other("session drain ended")).into()),
        }
    }

    /// Remove the session from the store and deliver what it still owes.
    /// The binding table is left as it is.
    pub(crate) async fn close_store(&self, id: &SessionId) -> Result<(), LocalSessionManagerError> {
        let removed = self.remove_session(id).await;
        self.drain_session(removed).await
    }

    /// Fired when a close finds a response still outstanding.
    #[cfg(test)]
    pub(crate) fn close_entered(&self) -> Arc<Notify> {
        Arc::clone(&self.close_entered)
    }

    /// The store the binding table's tests count sessions in.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn local(&self) -> &LocalSessionManager {
        &self.inner
    }

    fn open_gate(&self, id: SessionId) -> Arc<ResponseGate> {
        let gate = Arc::new(ResponseGate::new(
            self.inner.session_config.keep_alive,
            Arc::clone(&self.close_entered),
        ));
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
        let mut message = self.inner.receive().await?;
        if let ClientJsonRpcMessage::Request(request) = &mut message {
            request
                .request
                .extensions_mut()
                .insert(SessionEnd::new(self.gate.calls.clone()));
        }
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
        let release = self
            .binding_release
            .lock()
            .expect("binding release")
            .clone();
        if let Some(release) = release {
            return release.release(self, id).await;
        }
        self.close_store(id).await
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use rmcp::model::{
        ClientJsonRpcMessage, ClientNotification, Extensions, InitializedNotification,
        InitializedNotificationMethod, NumberOrString,
    };
    use rmcp::transport::streamable_http_server::session::SessionId;
    use rmcp::transport::streamable_http_server::session::local::{
        LocalSessionManager, LocalSessionWorker, SessionConfig, SessionError, create_local_session,
    };
    use tokio::sync::Notify;
    use tokio::time::Instant;
    use tokio_util::sync::CancellationToken;

    use super::DeliveringSessionManager;

    fn initialized_notice() -> ClientJsonRpcMessage {
        ClientJsonRpcMessage::notification(ClientNotification::InitializedNotification(
            InitializedNotification {
                method: InitializedNotificationMethod,
                extensions: Extensions::default(),
            },
        ))
    }

    const PATIENCE: Duration = Duration::from_secs(5);

    struct FullChannel {
        manager: DeliveringSessionManager,
        id: SessionId,
        blocked: tokio::task::JoinHandle<Result<(), SessionError>>,
        gate: Arc<super::ResponseGate>,
        /// Keeps the worker's receiver open, so a full channel blocks a send.
        worker: LocalSessionWorker,
    }

    #[must_use]
    async fn fill_worker_channel(
        keep_alive: Option<Duration>,
        shutdown: CancellationToken,
    ) -> FullChannel {
        let mut config = SessionConfig::default();
        config.channel_capacity = 1;
        config.keep_alive = keep_alive;
        let mut local = LocalSessionManager::default();
        local.session_config = config.clone();
        let manager = DeliveringSessionManager::new(local, shutdown);
        let id: SessionId = Arc::<str>::from("full-channel");
        let (handle, worker) = create_local_session(id.clone(), config);
        {
            let mut sessions = manager.local().sessions.write().await;
            sessions.insert(id.clone(), handle.clone());
        }
        let gate = manager.open_gate(id.clone());
        handle
            .push_message(initialized_notice(), None)
            .await
            .expect("the first message fills the channel");

        let sender = handle.clone();
        let started = Arc::new(Notify::new());
        let started_in_task = Arc::clone(&started);
        let waiting = started.notified();
        tokio::pin!(waiting);
        waiting.as_mut().enable();
        let blocked = tokio::spawn(async move {
            started_in_task.notify_waiters();
            sender.push_message(initialized_notice(), None).await
        });
        tokio::time::timeout(PATIENCE, waiting)
            .await
            .expect("the blocked send started");
        tokio::task::yield_now().await;
        assert!(
            !blocked.is_finished(),
            "the worker channel accepted another message"
        );
        FullChannel {
            manager,
            id,
            blocked,
            gate,
            worker,
        }
    }

    /// A worker channel that already holds its one message does not hold the
    /// drain: the close returns, and the message waiting for a slot is still waiting.
    #[tokio::test(flavor = "current_thread")]
    async fn a_full_worker_channel_does_not_hold_the_drain() {
        let FullChannel {
            manager,
            id,
            blocked,
            gate: _,
            worker,
        } = fill_worker_channel(Some(Duration::from_secs(300)), CancellationToken::new()).await;
        let _worker = worker;
        tokio::time::timeout(PATIENCE, manager.close_store(&id))
            .await
            .expect("session close did not return while the worker channel stayed full")
            .expect("session close");
        assert!(
            !blocked.is_finished(),
            "session close waited for the full worker channel"
        );
        blocked.abort();
    }

    /// A request already has its idle deadline, and the worker channel is full
    /// before that deadline. Close reaches the worker while that deadline is
    /// still ahead, returns once it has passed, and the send waiting for a
    /// slot is still waiting.
    #[tokio::test(flavor = "current_thread")]
    async fn a_full_worker_channel_does_not_hold_the_drain_past_a_recorded_deadline() {
        let FullChannel {
            manager,
            id,
            blocked,
            gate,
            worker,
        } = fill_worker_channel(Some(Duration::from_secs(30)), CancellationToken::new()).await;
        let _worker = worker;
        let pending = NumberOrString::String(Arc::<str>::from("pending-1"));
        gate.pending.lock().expect("pending responses").insert(
            pending.clone(),
            Some(Instant::now() + Duration::from_secs(2)),
        );
        let entered = manager.close_entered();
        let close_entered = entered.notified();
        tokio::pin!(close_entered);
        close_entered.as_mut().enable();
        let closing = tokio::spawn(async move { manager.close_store(&id).await });
        tokio::time::timeout(PATIENCE, close_entered)
            .await
            .expect("close found the outstanding response");
        gate.finish(&pending);
        tokio::task::yield_now().await;
        assert!(
            !closing.is_finished(),
            "close returned before the worker close"
        );
        tokio::time::timeout(PATIENCE, closing)
            .await
            .expect("the recorded deadline ends the close")
            .expect("the close task")
            .expect("session close");
        assert!(
            !blocked.is_finished(),
            "session close waited for the full worker channel"
        );
        blocked.abort();
    }

    /// A request with no idle deadline, and a full worker channel, ends when
    /// the server shuts down. The send waiting for a slot is still waiting.
    #[tokio::test(flavor = "current_thread")]
    async fn shutdown_ends_a_drain_a_full_worker_channel_is_holding() {
        let shutdown = CancellationToken::new();
        let FullChannel {
            manager,
            id,
            blocked,
            gate,
            worker,
        } = fill_worker_channel(Some(Duration::from_secs(30)), shutdown.clone()).await;
        let _worker = worker;
        gate.pending
            .lock()
            .expect("pending responses")
            .insert(NumberOrString::String(Arc::<str>::from("pending-1")), None);
        let entered = manager.close_entered();
        let close_entered = entered.notified();
        tokio::pin!(close_entered);
        close_entered.as_mut().enable();
        let closing = tokio::spawn(async move { manager.close_store(&id).await });
        tokio::time::timeout(PATIENCE, close_entered)
            .await
            .expect("close found the outstanding response");
        assert!(
            !closing.is_finished(),
            "close waits while the server is still up"
        );
        shutdown.cancel();
        tokio::time::timeout(PATIENCE, closing)
            .await
            .expect("shutdown ends the close")
            .expect("the close task")
            .expect("session close");
        assert!(
            !blocked.is_finished(),
            "session close waited for the full worker channel"
        );
        blocked.abort();
    }
}
