# Architecture

Runtime owns composition and side effects; supervisor owns routing; policy owns current authorization contracts; storage owns persistence. Generic graph validation, worker dispatch, gate command success/failure/timeout checks and signing primitives remain. The retired Discord-to-gate bridge is removed.

Discord control, thread bindings, the local setup form and static app generation are retired. There is no `/setup` route or encrypted setup-file fallback. The service rejects missing required infrastructure settings.

Complete command execution, resource admission, final gates and delivery remain in progress. Scripted checks do not qualify native platforms or real inference.
