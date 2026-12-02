# Ironloom Execution Corrective Plan

Status: corrective plan recorded and implementation authorized by Vanna on 2026-12-01. Shared correction proceeds after contract alignment; dependent Mac execution remains held until its conforming execution boundary is decided. This document does not authorize the original delivery plan's step 5, real inference, or an unapproved platform substitution.

This plan refines the execution architecture in [the Software Factory Plan](ironloom-software-factory.md). [PLATFORM.md](../../PLATFORM.md) remains the authoritative foundation-scope document. Current implementation work is preserved; statements below are requirements, not claims of implemented behavior.

## Governing requirement

For work Ironloom admits, ownership and termination must be designed into the execution path. An orphaned process is a failed implementation, not an acceptable lifecycle endpoint. A process started must finish naturally or be terminated through its owned lifecycle.

**Must** means an implementation requirement. Changing one of these rules requires an explicit architectural decision; passing tests for a weaker behavior does not qualify it.

## 1. Establish the execution contract

Every admitted execution must have:

- A stable operation identity and immutable launch request.
- One lifecycle owner.
- An execution boundary established before any untrusted instruction runs.
- Automatically inherited membership for descendants.
- A defined way to stop the entire execution boundary.
- An authoritative completion signal.
- A defined owner-death behavior.
- Resource ownership retained until execution has actually ended.

An execution may finish naturally or be terminated. Neither caller disconnection nor assignment-lease expiry may abandon it.

For internal asynchronous tasks, the lifecycle owner retains task handles and joins them. For subprocesses, the operating system must enforce inherited membership. Ordinary compilers and build tools cannot be required to register each fork with Ironloom, and membership must not be inferred afterward by scanning the machine.

Owner death is part of the launch contract. Before release, the implementation must establish what closes admission and terminates that same execution scope if Ironloom is forcibly killed. A Rust destructor or best-effort shutdown handler is insufficient for that case.

## 2. Keep facts separate without competing lifecycle managers

Use the existing operation and process records. Represent these concerns independently:

| Concern | Required information | What it controls |
| --- | --- | --- |
| Launch | Request identity, original owner, scope identity, release progress | Whether this exact execution may start |
| Payload result | Actual exit code or signal, when observed | What the command itself did |
| Output | Captured bytes, truncation, collection completion or error | What output can accurately be reported |
| Execution scope | Active, stopping, confirmed closed | Whether any owned execution can still act |
| Assignment authority | Current owner, fence and confirmed lease deadline | Whether new effects may be admitted |
| Workflow disposition | Success, command failure, cancellation, timeout or interruption | How the assignment proceeds |

These are facts and responsibilities, not necessarily six new enums or tables. Choose the smallest representation that preserves them and prevents invalid combinations.

Mandatory consequences:

- Cleanup failure must not discard a known exit status.
- Output failure must not discard a known exit status or confirmed scope closure.
- Lease loss must not rewrite historical facts.
- A successful payload exit must not imply that descendants have stopped.
- A failed command must not automatically release its paths while descendants remain active.
- Recording completion must not implicitly authorize the next operation.

## 3. Define launch as an owned sequence

The launch path must follow this order:

1. Validate the operation, current authority, working directory, environment and permitted paths.
2. Reserve conflicting resources under the existing transaction rules.
3. Persist the launch intent and its operation identity.
4. Create the execution scope with the payload blocked.
5. Establish inherited restrictions, owner-death behavior, completion observation and control handles.
6. Persist the actual execution identity and its binding to the original operation.
7. Recheck authority immediately before release.
8. Release that payload once.
9. Retain ownership until scope closure and durable settlement.

Each failure point has a specified consequence:

| Failure point | Required behavior |
| --- | --- |
| Before creating the scope | Record that execution did not start; release reservations transactionally. |
| After scope creation, before release | Tear down that same scope and confirm closure before releasing resources. |
| Release fails or acknowledgement is lost | Treat release as potentially delivered; stop the same scope. Never launch a replacement to resolve the ambiguity. |
| Persistence fails after execution starts | Keep physical ownership and stop according to the failure policy. Do not depend on database availability to initiate termination. |
| Caller disappears | Continue under the lifecycle owner and existing assignment policy. The caller does not own the process. |

The create-before-persist window must be covered by the boundary's owner-death behavior. Otherwise a crash between those steps can leave an unrecorded process, and the launch design is incomplete.

## 4. Specify completion, cancellation and timeout

Normal completion consists of:

- Observe and preserve the actual payload result.
- Close admission to additional work in that execution scope.
- Terminate any remaining descendants according to the command contract.
- Await authoritative scope closure.
- Finish output collection or record its specific failure.
- Persist the resulting facts and workflow disposition.
- Release resources through the existing serialized transaction.

A shell exiting while a background child remains is not completed execution. Commands must not create unmanaged services. Any future support for long-lived services would require an explicit owned lifecycle.

Cancellation and timeout use the same termination path:

1. Latch the stop reason.
2. Prevent further admission.
3. Request graceful termination.
4. Allow the configured grace interval.
5. Issue forced termination if necessary.
6. Await actual scope closure.
7. Settle the operation with its recorded reason and actual observations.

The grace interval bounds when escalation occurs. It does not allow a timeout to manufacture a successful termination result. If the host or kernel stops responding, the operation remains owned, nonterminal work; Ironloom must neither abandon it nor reuse its resources. That is an exceptional infrastructure failure, not a normal endpoint named "uncertain."

## 5. Define the races explicitly

Use the original operation's serialization and durable event ordering. Do not rely on whichever `select!` branch happens to run first.

| Race | Required result |
| --- | --- |
| Natural exit and cancellation | Preserve the actual exit status and separately record whether cancellation was accepted before settlement. |
| Cancellation after terminal settlement | Return the settled result; do not rewrite it as cancelled. |
| Natural exit while stopping descendants | Preserve the exit; continue scope termination. |
| Lease loss during completion | Stop admission; permit authenticated observations from the original execution; do not advance the workflow under the expired lease. |
| Duplicate completion event | Idempotent no-op when it agrees with the original fact. |
| Conflicting completion event | Reject it as an integrity error; preserve the established fact. |
| Lost release response | Stop the original scope; never redispatch the same launch. |
| Unrelated process starts or exits | No effect on this operation's result, ownership or cleanup. |

Signals must target retained, identity-safe handles or the established execution scope. A PID check followed by a signal to a reusable numeric PID is not sufficient.

## 6. Preserve the approved lease design and correct its responsibilities

Keep the approved policy:

- One shared manager per actual assignment owner.
- A 90-second lease.
- Begin renewal with 45 seconds remaining.
- Require confirmation with 30 seconds remaining.
- Use deadline-derived timers and durable events.
- A late response cannot restore ownership after it has been lost.

The manager controls admission and stop requests. It does not prove physical termination.

On loss of authority:

- Reject new command releases and other new effects.
- Signal existing owned executions to stop.
- Keep their lifecycle owners alive through termination.
- Accept idempotent historical observations only from the authenticated original execution.
- Allow a replacement owner only after the required physical and durable settlement.

The current Mac-specific rule that requires a live lease to record cleanup must be replaced with the correct observation-authority check. This must not become permission for stale workers to perform new mutations.

Database fencing cannot revoke an existing file descriptor. Physical execution closure remains a separate prerequisite for resource reuse.

## 7. Keep resource release atomic with its justifying facts

The existing storage layer remains responsible for process records, path ownership and transactions.

Release must:

- Refer to the exact original operation and execution scope.
- Require that scope's confirmed closure.
- Serialize with conflicting admission.
- Persist the relevant state change and durable event together.
- Be idempotent.
- Preserve the assignment's other active resource owners.

Assignment completion must still wait for its relevant command, inference and external-mutation records to settle. Closing one command does not complete the assignment.

An output collection error may make a command result unusable for a gate, while confirmed process closure can still permit releasing its paths. These decisions must not be collapsed.

## 8. Retain the existing event architecture

This correction does not justify introducing a broker, another event store or another coordinator.

Keep:

- PostgreSQL-backed durable state and scoped event sequences.
- State changes and their events in the same transaction.
- Notifications as wake hints.
- Listener registration before snapshot/replay.
- Replay from the last delivered cursor.
- Idempotent consumers.
- Authorization checks before exposing data or admitting actions.

No recurring internal status polling may be introduced to compensate for incomplete ownership. Process exit, task completion and lifecycle events must come from their actual owners.

The existing exception for one shared, durable poller per external system remains limited to that approved scope.

## 9. Resolve the platform boundary before claiming native completion

The shared contract must be the same on each supported platform. Platform adapters may implement it differently.

### Linux

Retain the existing namespace approach and validate its complete lifetime behavior, including owner death, detached children, namespace closure and safe resource release. Do not replace working enforcement merely to make implementations look alike.

### Mac

Retain the useful filesystem confinement and identity work, but reject the current process-group-plus-machine-snapshot approach as satisfying the lifetime contract.

Specifically:

- Remove whole-machine ancestry inference from completion decisions.
- Do not treat "no survivor observed" as equivalent to confirmed scope closure.
- Do not admit arbitrary native commands under a claim of complete descendant ownership until the implementation establishes it.
- Do not silently weaken the requirement, forbid ordinary builds, introduce privileged tracking, or substitute a VM.

The unresolved decision is precise: which supported mechanism establishes inherited descendant membership, owner-death termination and authoritative closure on Mac?

That requires a bounded feasibility decision before dependent implementation. Its result must be either:

- A concrete mechanism with those semantics and its operational requirements; or
- A clear statement that the current native execution choice cannot meet the contract, followed by a specific architecture proposal for Vanna's decision.

Another observational heuristic is not an acceptable result. Native Mac support remains a required deliverable; holding its admission during correction is not permission to drop it.

## 10. Replace tests that certify the wrong behavior

Tests must derive from the contract above.

| Test | Required assertion |
| --- | --- |
| Ordinary successful command | Correct result, closed execution scope, resources released once. |
| Nonzero exit | Failure result preserved; complete scope termination still required. |
| Background or detached child | Cannot escape ownership; execution cannot settle while it remains capable of acting. |
| Unrelated host activity | Cannot alter the command result or completion decision. |
| Cancellation ignored by payload | Graceful deadline triggers forced termination; closure is confirmed. |
| Parent or service forcibly killed | Boundary behavior prevents abandoned owned execution. |
| Lease expires during completion | Facts remain recordable; new effects remain prohibited. |
| Viewer disconnects or stalls | Execution ownership and output consumption continue. |
| Output drain fails | Known process facts survive; output failure is explicit. |
| Database becomes unavailable | Physical termination does not wait for database recovery; resources are not reassigned prematurely. |
| Crash around each launch transition | No duplicate release, unowned execution or premature reuse. |
| Duplicate or reordered notifications | No duplicate effects and no invalid state regression. |

Use synchronization barriers and controlled events to exercise races. Repeated runs and arbitrary sleeps must not be the primary argument for correctness.

The current paired test asserting that an unrelated orphan invalidates another command must be replaced with a regression requiring independence.

A startup capability check may establish specific prerequisites. It must not claim to qualify every lifecycle guarantee through one successful command.

## 11. Preserve package boundaries and assign the work precisely

| Owner | Responsibility |
| --- | --- |
| Orchestrator | Own the corrected contract, scope decisions, sequencing and integration assessment. Prevent implementation details from silently redefining requirements. |
| Lynx | Shared domain types, process/operation persistence, lease-observation distinction, atomic release, runtime composition, schemas and corresponding tests. |
| Lover | Execution ownership, platform boundary adapters, output preservation, graceful/forced termination and physical lifecycle tests. |
| Dedicated reviewer | Review contract consistency first; then review implementation and meaningful tests against it. Resolve feedback only when satisfied. |

Lynx and Lover remain on GPT-6.1 Sol Medium; the reviewer remains on GPT-6.1 Sol extra-high unless Vanna changes that.

The runtime orchestrates. Workers own execution mechanisms. Storage owns persistence and `.ironloom/` access. Shared domain types belong in core. Transport adapters must not acquire business logic.

No new lifecycle framework, custom incorporated service fork, migration support, compatibility layer or persistent development repository is part of this correction.

## 12. Deliver the correction in controlled stages

### Contract stage

Refine the existing specification and platform documentation around these rules. Review the transition semantics and the Mac boundary decision before dependent implementation. Keep this as product architecture documentation, not a separate evidence package.

### Shared correction stage

Align domain types, storage and worker interfaces first. Then implement the shared result/cleanup/authority separation. Preserve existing valid Linux behavior.

### Platform stage

Implement and test each adapter against the settled contract. The Mac work proceeds only once its boundary is concrete. Parallel work may continue where it does not depend on that choice.

### Integration stage

Exercise the actual public workflow, including approval, command execution, cancellation, lease loss, events and completion. Use deterministic model/provider fixtures.

### Review stage

Review the combined integration branch against the architecture, not merely the latest diff. Run the applicable existing checks and resolve review findings before merge. Source changes after validation invalidate the affected results.

These are corrective work stages, not authorization to enter the original delivery plan's prohibited step 5. Real inference remains separately controlled. Disabled workflows and deferred Sonar/GitHub checks are not silently re-enabled.

## Completion and current hold

Completion means the implementation demonstrates the contract end to end. A known command result survives ancillary failures; every admitted execution retains ownership through closure; resources are released only on authoritative facts; unrelated activity cannot affect settlement; and no routine path ends by abandoning a live process.

Implementation of the shared correction is authorized, with contract review before dependent changes. The unresolved Mac execution boundary remains a specific hold. Current source and useful tests are preserved. Nothing in this plan authorizes a cosmetic state rename or another fallback that leaves the ownership gap intact.
