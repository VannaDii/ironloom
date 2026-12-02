//! macOS custom-Seatbelt command containment.
//! Root exit and process-group cleanup never establish detached descendant absence.
pub use crate::launch::{Launch, SandboxError};
mod profile;
pub use profile::Profile;
