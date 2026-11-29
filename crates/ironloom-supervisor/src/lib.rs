#![forbid(unsafe_code)]

/// Software factory contracts for the unreleased application.
pub mod factory;

/// Pure configured-team routing, without choosing a replacement role/model.
pub mod routing;

/// Pure exact-approval and configured-role workflow checks.
pub mod workflow;

/// Pure normalized response validation before any workflow/tool dispatch.
pub mod response;

/// Typed model workflow proposals checked before service-side authority and effects.
pub mod tools;

/// Validated bounded workspace file proposals, independent from transport and execution authority.
pub mod workspace_tools;

/// Validated proposals for owned contained command execution.
pub mod commands;

/// Pure exact local-model requests from configured bindings and verified service facts.
pub mod local_models;
