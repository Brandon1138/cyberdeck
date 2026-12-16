pub mod commands;
pub mod dispatch_adapter;
pub mod input;
pub mod mcp_hosting;
pub mod mcp_isolation;
pub mod run_everything;
pub mod session_adapter;
pub mod stream_codec;
pub mod workspace_state;
pub use session_adapter::CursorProviderAdapter;
pub const PROVIDER_DESCRIPTOR: (&str, &str) = ("cursor", "Cursor Agent");
#[cfg(test)]
mod parity;
