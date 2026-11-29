# Crate API

Ironloom keeps crate responsibilities strict so runtime orchestration stays separate from domain logic.

| Crate | Responsibility |
| --- | --- |
| `ironloom-core` | Typed IDs, repository and branch primitives, shared errors. |
| `ironloom-service` | Validated service/authentication/native contracts and injected ports, independent of runtime composition. |
| `ironloom-config` | Infrastructure and editable factory configuration; explicit external probes. |
| `ironloom-artifacts` | Immutable artifact envelopes and schema contracts. |
| `ironloom-storage` | Durable records, private encryption, managed dependencies and work-item artifact indexes. |
| `ironloom-policy` | Fail-closed policy decisions. |
| `ironloom-process-graph` | Typed process graph validation and routing. |
| `ironloom-queue` | Durable work item lifecycle contracts. |
| `ironloom-observability` | Audit and telemetry records. |
| `ironloom-worktrees` | Local git worktree safety. |
| `ironloom-gates` | Gate contracts plus allow-listed command execution with timeouts, working directories, environment controls, and captured streams. |
| `ironloom-workers` | Worker request/response envelopes and the in-process worker registry. |
| `ironloom-supervisor` | Pure configured-role routing and worker dispatch rules. |
| `ironloom-github` | GitHub source-of-truth API requests, HTTP transport, and repository, pull request, and check-run projections. |
| `ironloom-sonarcloud` | SonarCloud bootstrap, HTTP transport, quality gate polling, and issue normalization. |
| `ironloom-runtime` | Authenticated service composition, HTTP/SSE and adapter lifetimes. |
