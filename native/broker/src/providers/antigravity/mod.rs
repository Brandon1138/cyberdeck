pub mod capabilities;
pub mod commands;
pub mod dispatch_adapter;
pub mod mcp_hosting;
pub mod session_adapter;
pub mod text_output;
pub mod workspace_trust;
pub use session_adapter::AntigravityProviderAdapter;
pub const PROVIDER_DESCRIPTOR: (&str, &str) = ("antigravity", "Antigravity");
