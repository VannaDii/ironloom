# Storage API

Only `ironloom-storage` accesses `.ironloom/` paths. Domain artifacts retain checksum, work-item and correlation identities and are indexed by work item; no thread identity or binding index is created. PostgreSQL owns current service records, sessions, command replay, history and fences. Private credential encryption and managed dependency storage remain separate from writable project/model roots. Removing the retired setup reader does not delete existing files.

Discord control, thread bindings, the local setup form and static app generation are retired. There is no `/setup` route or encrypted setup-file fallback. The service rejects missing required infrastructure settings.

Complete command execution, resource admission, final gates and delivery remain in progress. Scripted checks do not qualify native platforms or real inference.
