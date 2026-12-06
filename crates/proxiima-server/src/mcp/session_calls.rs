//! Each call a session serves ends when the session ends.
//!
//! The session owns that signal. A call joins it where the call enters,
//! before the handler runs, so ending the session ends every call the
//! session is serving, and a result the call has not finished is not written.

#![allow(
    deprecated,
    reason = "the handler trait still serves these methods, so the session ends them too"
)]

use std::borrow::Cow;
use std::future::Future;

use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CancelTaskParams, CancelledNotificationParam,
    CompleteRequestParams, CompleteResult, CustomNotification, CustomRequest, CustomResult,
    DiscoverResult, ErrorData, GetPromptRequestParams, GetPromptResponse, GetSkillRequestParams,
    GetSkillResult, GetTaskParams, GetTaskResult, InitializeRequestParams, InitializeResult,
    ListPromptsResult, ListResourceTemplatesResult, ListResourcesResult, ListSkillsResult,
    ListToolsResult, PaginatedRequestParams, ProgressNotificationParam, ProtocolVersion,
    ReadResourceDirectoryRequestParams, ReadResourceDirectoryResult, ReadResourceRequestParams,
    ReadResourceResponse, ServerConfig, SetLevelRequestParams, SubscribeRequestParams,
    SubscriptionFilter, Tool, UnsubscribeRequestParams, UpdateTaskParams,
};
use rmcp::service::{NotificationContext, RequestContext, RoleServer, SubscriptionContext};
use tokio_util::sync::CancellationToken;

/// The session's one signal that its calls have ended.
#[derive(Clone, Debug)]
pub(crate) struct SessionEnd(CancellationToken);

impl SessionEnd {
    pub(crate) const fn new(calls: CancellationToken) -> Self {
        Self(calls)
    }
}

/// A host handler whose calls end with the session that is serving them.
#[derive(Debug)]
pub(crate) struct SessionCalls<H> {
    inner: H,
}

impl<H> SessionCalls<H> {
    #[must_use]
    pub(crate) const fn new(inner: H) -> Self {
        Self { inner }
    }
}

/// A session that has already ended. The call does not start.
fn ended_call(session: Option<&SessionEnd>, ct: &CancellationToken) -> Option<ErrorData> {
    if !session.is_some_and(|session| session.0.is_cancelled()) {
        return None;
    }
    ct.cancel();
    Some(ErrorData::internal_error("cancelled", None))
}

async fn until_session_end<T>(
    session: Option<SessionEnd>,
    ct: CancellationToken,
    call: impl Future<Output = Result<T, ErrorData>> + Send,
) -> Result<T, ErrorData> {
    let Some(session) = session else {
        return call.await;
    };
    let call = std::pin::pin!(call);
    tokio::select! {
        biased;
        () = session.0.cancelled() => {
            ct.cancel();
            Err(ErrorData::internal_error("cancelled", None))
        }
        result = call => result,
    }
}

async fn with_session<T>(
    context: &RequestContext<RoleServer>,
    call: impl Future<Output = Result<T, ErrorData>> + Send,
) -> Result<T, ErrorData> {
    until_session_end(
        context.extensions.get::<SessionEnd>().cloned(),
        context.ct.clone(),
        call,
    )
    .await
}

macro_rules! bound_method {
    ($name:ident($($arg:ident: $ty:ty),* $(,)?) -> $out:ty) => {
        async fn $name(
            &self,
            $($arg: $ty,)*
            context: RequestContext<RoleServer>,
        ) -> Result<$out, ErrorData> {
            if let Some(ended) = ended_call(context.extensions.get::<SessionEnd>(), &context.ct) {
                return Err(ended);
            }
            let call = self.inner.$name($($arg,)* context.clone());
            with_session(&context, call).await
        }
    };
}

macro_rules! forward_note {
    ($name:ident($($arg:ident: $ty:ty),* $(,)?)) => {
        async fn $name(&self, $($arg: $ty,)*) {
            self.inner.$name($($arg,)*).await;
        }
    };
}

impl<H> ServerHandler for SessionCalls<H>
where
    H: ServerHandler,
{
    bound_method!(ping() -> ());
    bound_method!(initialize(request: InitializeRequestParams) -> InitializeResult);
    bound_method!(discover() -> DiscoverResult);
    bound_method!(complete(request: CompleteRequestParams) -> CompleteResult);
    bound_method!(set_level(request: SetLevelRequestParams) -> ());
    bound_method!(get_prompt(request: GetPromptRequestParams) -> GetPromptResponse);
    bound_method!(list_prompts(request: Option<PaginatedRequestParams>) -> ListPromptsResult);
    bound_method!(list_resources(request: Option<PaginatedRequestParams>) -> ListResourcesResult);
    bound_method!(
        list_resource_templates(
            request: Option<PaginatedRequestParams>,
        ) -> ListResourceTemplatesResult
    );
    bound_method!(read_resource(request: ReadResourceRequestParams) -> ReadResourceResponse);
    bound_method!(subscribe(request: SubscribeRequestParams) -> ());
    bound_method!(unsubscribe(request: UnsubscribeRequestParams) -> ());
    bound_method!(call_tool(request: CallToolRequestParams) -> CallToolResponse);
    bound_method!(list_tools(request: Option<PaginatedRequestParams>) -> ListToolsResult);
    bound_method!(on_custom_request(request: CustomRequest) -> CustomResult);
    bound_method!(get_task(request: GetTaskParams) -> GetTaskResult);
    bound_method!(update_task(request: UpdateTaskParams) -> ());
    bound_method!(cancel_task(request: CancelTaskParams) -> ());
    bound_method!(list_skills(request: Option<PaginatedRequestParams>) -> ListSkillsResult);
    bound_method!(get_skill(request: GetSkillRequestParams) -> GetSkillResult);
    bound_method!(
        read_resource_directory(
            request: ReadResourceDirectoryRequestParams,
        ) -> ReadResourceDirectoryResult
    );

    async fn listen(&self, context: SubscriptionContext) -> Result<(), ErrorData> {
        let session = context
            .request_context()
            .extensions
            .get::<SessionEnd>()
            .cloned();
        let ct = context.request_context().ct.clone();
        if let Some(ended) = ended_call(session.as_ref(), &ct) {
            return Err(ended);
        }
        let call = self.inner.listen(context);
        until_session_end(session, ct, call).await
    }

    fn negotiate_initialize(
        &self,
        request: &InitializeRequestParams,
    ) -> Result<InitializeResult, ErrorData> {
        self.inner.negotiate_initialize(request)
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        self.inner.supported_protocol_versions()
    }

    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        self.inner.accepted_subscription_filter(requested)
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.inner.get_tool(name)
    }

    fn get_info(&self) -> ServerConfig {
        self.inner.get_info()
    }

    forward_note!(
        on_cancelled(
            notification: CancelledNotificationParam,
            context: NotificationContext<RoleServer>,
        )
    );
    forward_note!(
        on_progress(
            notification: ProgressNotificationParam,
            context: NotificationContext<RoleServer>,
        )
    );
    forward_note!(on_initialized(context: NotificationContext<RoleServer>));
    forward_note!(on_roots_list_changed(context: NotificationContext<RoleServer>));
    forward_note!(
        on_custom_notification(
            notification: CustomNotification,
            context: NotificationContext<RoleServer>,
        )
    );
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use std::time::Duration;

    use rmcp::ServerHandler;
    use rmcp::model::{CallToolRequestParams, ErrorData, NumberOrString};
    use rmcp::service::{RequestContext, RoleServer};
    use tokio_util::sync::CancellationToken;

    use super::{SessionCalls, SessionEnd, until_session_end};

    /// Handler setup that runs when `call_tool` is entered, before its future.
    struct CountsSetup(Arc<AtomicUsize>);

    impl ServerHandler for CountsSetup {
        fn call_tool(
            &self,
            _request: CallToolRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<rmcp::model::CallToolResponse, ErrorData>>
        + rmcp::service::MaybeSendFuture
        + '_ {
            self.0.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Err(ErrorData::internal_error("setup", None)))
        }
    }

    struct PeerOnly;

    impl ServerHandler for PeerOnly {}

    const PATIENCE: Duration = Duration::from_secs(5);

    struct CountPolls(Arc<AtomicUsize>);

    impl Future for CountPolls {
        type Output = Result<(), ErrorData>;

        fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Poll::Pending
        }
    }

    #[tokio::test]
    async fn a_call_queued_after_the_session_ended_is_not_polled() {
        let calls = CancellationToken::new();
        calls.cancel();
        let request = CancellationToken::new();
        let polls = Arc::new(AtomicUsize::new(0));
        let result = tokio::time::timeout(
            PATIENCE,
            until_session_end(
                Some(SessionEnd::new(calls)),
                request.clone(),
                CountPolls(Arc::clone(&polls)),
            ),
        )
        .await
        .expect("an ended session finishes a queued call");
        assert_eq!(result.expect_err("ended").message.as_ref(), "cancelled");
        assert_eq!(polls.load(Ordering::SeqCst), 0);
        assert!(request.is_cancelled());
    }

    /// A call queued after the session ended does not enter the handler.
    #[tokio::test]
    async fn an_ended_session_does_not_set_up_its_handler() {
        let setups = Arc::new(AtomicUsize::new(0));
        let calls = SessionCalls::new(CountsSetup(Arc::clone(&setups)));
        let (transport, _remote) = tokio::io::duplex(64);
        let running =
            rmcp::service::serve_directly::<RoleServer, _, _, _, _>(PeerOnly, transport, None);
        let session = CancellationToken::new();
        session.cancel();
        let mut context = RequestContext::new(NumberOrString::Number(1), running.peer().clone());
        context.extensions.insert(SessionEnd::new(session));
        let request = context.ct.clone();
        let result = tokio::time::timeout(
            PATIENCE,
            calls.call_tool(CallToolRequestParams::new("unused"), context),
        )
        .await
        .expect("an ended session finishes a queued call");
        assert_eq!(result.expect_err("ended").message.as_ref(), "cancelled");
        assert_eq!(setups.load(Ordering::SeqCst), 0);
        assert!(request.is_cancelled());
    }

    #[tokio::test]
    async fn a_running_call_does_not_finish_after_the_session_ends() {
        let calls = CancellationToken::new();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let continued = Arc::new(AtomicBool::new(false));
        let (entered_for_call, release_for_call, continued_for_call) = (
            Arc::clone(&entered),
            Arc::clone(&release),
            Arc::clone(&continued),
        );
        let call = async move {
            entered_for_call.notify_waiters();
            release_for_call.notified().await;
            continued_for_call.store(true, Ordering::SeqCst);
            Ok(())
        };
        let entered_wait = entered.notified();
        tokio::pin!(entered_wait);
        entered_wait.as_mut().enable();
        let running = tokio::spawn(until_session_end(
            Some(SessionEnd::new(calls.clone())),
            CancellationToken::new(),
            call,
        ));
        tokio::time::timeout(PATIENCE, entered_wait)
            .await
            .expect("the call is running");
        calls.cancel();
        let result = tokio::time::timeout(PATIENCE, running)
            .await
            .expect("the call ends with the session")
            .expect("the call task");
        assert_eq!(result.expect_err("ended").message.as_ref(), "cancelled");
        release.notify_waiters();
        tokio::task::yield_now().await;
        assert!(
            !continued.load(Ordering::SeqCst),
            "the call kept running after the session ended"
        );
    }
}
