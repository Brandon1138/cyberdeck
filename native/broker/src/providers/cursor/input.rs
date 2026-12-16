use super::super::Result;
use std::time::Duration;

// P2-MERGE(rt-spine): adapt to the runtime terminal; snapshots are byte offsets.
pub trait ProviderSessionTerminal: Send {
    fn snapshot(&self) -> &[u8];
    fn write(&mut self, bytes: &[u8]) -> Result<()>;
    fn wait(&mut self, duration: Duration) -> impl Future<Output = Result<()>> + Send;
}
pub async fn submit_pasted_input(
    terminal: &mut impl ProviderSessionTerminal,
    message: &str,
    delay: Option<Duration>,
) -> Result<()> {
    terminal.write(crate::jsjson::node_utf8(message).as_bytes())?;
    terminal.write(b"\r")?;
    terminal
        .wait(delay.unwrap_or(Duration::from_secs(1)))
        .await?;
    terminal.write(b"\r")
}
