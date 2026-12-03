//! Retained original command facts and continuously drained bounded output.
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod capture;
use crate::sandbox::SandboxError;
use ironloom_core::CommandExecutionFacts;
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};

const CHANNEL_CHUNKS: usize = 32;
/// One bounded optional display chunk; durable facts retain the original byte prefix separately.
pub struct Chunk {
    /// True for stderr, false for stdout.
    pub stderr: bool,
    /// Lossily decoded display text, never trusted control data.
    pub text: String,
}
/// Once-only request to the same original owner, never a retryable external launch.
pub struct ReleaseHandle {
    pub(crate) request: Option<mpsc::Sender<oneshot::Sender<bool>>>,
}
impl ReleaseHandle {
    /// Requests release once. False means the owner refused before sending; an error
    /// is not proof of an unsent request and never permits a replacement or resend.
    pub async fn release(&mut self) -> Result<bool, SandboxError> {
        let request = self.request.take().ok_or(SandboxError)?;
        let (answer, response) = oneshot::channel();
        request.send(answer).await.map_err(|_| SandboxError)?;
        response.await.map_err(|_| SandboxError)
    }
}
/// Latest monotonic original facts and the same retained physical owner's final join.
/// Dropping this handle never aborts its original task or releases execution resources.
pub struct Execution {
    /// Cumulative facts plus wakeups, independent of lossy display delivery.
    pub facts: watch::Receiver<CommandExecutionFacts>,
    /// Final joined report; collection failures never erase known physical facts.
    pub finished: JoinHandle<CommandExecutionFacts>,
    /// Stop causes go to the original physical owner independently from database acceptance.
    pub stop: watch::Sender<Option<ironloom_core::CommandStopCause>>,
    /// Original once-only release, serialized against that same owner stop latch.
    pub release: ReleaseHandle,
}
/// Creates a bounded optional display stream; a slow viewer cannot block original pipe drains.
pub fn channel() -> (mpsc::Sender<Chunk>, mpsc::Receiver<Chunk>) {
    mpsc::channel(CHANNEL_CHUNKS)
}
#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(target_os = "linux")]
pub use linux::monitor;

#[cfg(target_os = "macos")]
pub(crate) mod macos;
#[cfg(target_os = "macos")]
pub use macos::monitor;
