# Getting Started

Configure the selected PostgreSQL and OpenFGA services, then run explicit fresh initialization before serving. Existing installations are never reset or upgraded automatically. Register the first operator with the installer token, then configure projects, credentials and the editable team through authenticated factory APIs.

Discord control, thread bindings, the local setup form and static app generation are retired. There is no `/setup` route or encrypted setup-file fallback. The service rejects missing required infrastructure settings.

```sh
cargo run -p ironloom-runtime --bin ironloom -- initialize
cargo run -p ironloom-runtime --bin ironloom -- serve
```

[Configuration](../api/configuration.md) · [HTTP API](../api/runtime-http.md)

Complete command execution, resource admission, final gates and delivery remain in progress. Scripted checks do not qualify native platforms or real inference.
