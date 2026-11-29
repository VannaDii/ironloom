# Introduction

Ironloom is a Rust service for authorized engineering workflows through the web operator and native remote-host adapters. GitHub remains the source of truth; SonarCloud supplies quality checks. Transport adapters do not own business rules.

Discord control, thread bindings, the local setup form and static app generation are retired. There is no `/setup` route or encrypted setup-file fallback. The service rejects missing required infrastructure settings.

[HTTP API](api/runtime-http.md) · [Architecture](developers/architecture.md)

Complete command execution, resource admission, final gates and delivery remain in progress. Scripted checks do not qualify native platforms or real inference.
