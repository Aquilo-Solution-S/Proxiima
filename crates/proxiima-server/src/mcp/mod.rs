//! The MCP transport: the rmcp handler, Streamable HTTP serving, session
//! bindings and the tool-list notifier.

mod delivering_session;
pub(crate) mod handler;
pub(crate) mod session;
mod session_calls;
pub(crate) mod tool_list;
pub(crate) mod transport;

pub(crate) use delivering_session::{BindingRelease, DeliveringSessionManager};
pub(crate) use session_calls::SessionCalls;
