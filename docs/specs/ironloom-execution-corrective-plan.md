# Ironloom Execution Corrective Plan

Status: implementation authorized by Vanna on 2026-12-01. On 2026-12-02 Vanna accepted the proposed Linux delegated cgroup v2 boundary with OS-managed owner-death cleanup, and explicitly accepted Mac cleanup as best effort for now. Implementation proceeds under those platform contracts after shared interface alignment. This document does not authorize the original delivery plan's step 5, real inference, or an unapproved platform substitution.

This plan refines the execution architecture in [the Software Factory Plan](ironloom-software-factory.md). [PLATFORM.md](../../PLATFORM.md) remains the authoritative foundation-scope document. Current implementation work is preserved; statements below are requirements, not claims of implemented behavior.

## Governing requirement

For work Ironloom admits, ownership and termination must be designed into the execution path. Linux must prevent abandoned execution through an inherited OS boundary. Mac must retain and clean up its original child, process group and discovered descendants on a best-effort basis, with the limitations below explicitly represented. The Mac exception permits missed or escaped descendants and loss of cleanup on supervisor death; it does not permit deliberately dropping known live children, discarding known results, or claiming authoritative containment.

**Must** means an implementation requirement. Changing one of these rules requires an explicit architectural decision; passing tests for a weaker behavior does not qualify it.

## 1. Establish the execution contract

Every admitted execution must have the following contract. Requirements for complete inherited membership, authoritative closure and owner-death enforcement apply strictly to Linux; section 9 defines the approved Mac best-effort counterpart:

- A stable operation identity and immutable launch request.
- One lifecycle owner.
- An execution boundary established before any untrusted instruction runs.
- Automatically inherited membership for descendants.
- A defined way to stop the entire execution boundary.
- An authoritative completion signal.
- A defined owner-death behavior.
- Resource ownership retained until the platform-specific cleanup condition in section 9 is established: actual Linux scope closure, or completed Mac cleanup of known tracked execution.

An execution may finish naturally or be terminated. Neither caller disconnection nor assignment-lease expiry may abandon it.

For internal asynchronous tasks, the lifecycle owner retains task handles and joins them. For Linux subprocesses, the operating system must enforce inherited membership. Mac tracks its original process group and discovered descendants as described in section 9. Ordinary compilers and build tools cannot be required to register each fork with Ironloom. A machine scan must not be presented as authoritative membership or closure.

Owner death is part of the launch contract. Linux must establish OS-managed termination of the execution boundary before release; a Rust destructor or best-effort shutdown handler is insufficient. Mac must perform cleanup when its surviving owner observes loss of its caller or control connection, while documenting that death of the cleanup supervisor can leave descendants running.

## 2. Keep facts separate without competing lifecycle managers

Use the existing operation and process records. Represent these concerns independently:

| Concern | Required information | What it controls |
| --- | --- | --- |
| Launch | Request identity, original owner, scope identity, release progress | Whether this exact execution may start |
| Payload result | Actual exit code or signal, when observed | What the command itself did |
| Output | Captured bytes, truncation, collection completion or error | What output can accurately be reported |
| Execution scope | Active, stopping, Linux confirmed closure or Mac best-effort cleanup observation | What cleanup was established and whether the platform policy permits resource release |
| Assignment authority | Current owner, fence and confirmed lease deadline | Whether new effects may be admitted |
| Workflow disposition | Success, command failure, cancellation, timeout or interruption | How the assignment proceeds |

These are facts and responsibilities, not necessarily six new enums or tables. Choose the smallest representation that preserves them and prevents invalid combinations.

Mandatory consequences:

- Cleanup failure must not discard a known exit status.
- Output failure must not discard a known exit status or confirmed scope closure.
- Lease loss must not rewrite historical facts.
- A successful payload exit must not imply that descendants have stopped. A Mac cleanup observation must not be promoted to proof that all descendants were discovered or stopped.
- A failed command must not automatically release its paths while Linux execution remains active or known tracked Mac descendants remain active. Mac release otherwise follows the explicitly limited criterion in section 9.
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

Each failure point has a specified consequence, using the explicit platform cleanup criteria in section 9:

| Failure point | Required behavior |
| --- | --- |
| Before creating the scope | Record that execution did not start; release reservations transactionally. |
| After scope creation, before release | Tear down that same scope and confirm closure before releasing resources. |
| Release fails or acknowledgement is lost | Treat release as potentially delivered; stop the same scope. Never launch a replacement to resolve the ambiguity. |
| Persistence fails after execution starts | Keep physical ownership and stop according to the failure policy. Do not depend on database availability to initiate termination. |
| Caller disappears | Continue under the lifecycle owner and existing assignment policy. The caller does not own the process. |

On Linux, the create-before-persist window must be covered by OS-managed owner-death cleanup, including the interval before helper enrollment in its per-command cgroup. On Mac, record and retain the original execution as early as the existing launch protocol permits; the approved best-effort contract explicitly does not guarantee complete cleanup after supervisor death.

## 4. Specify completion, cancellation and timeout

Normal completion consists of the following steps. For Mac, references to scope closure mean the explicitly limited cleanup observation in section 9, not an assertion of complete descendant containment:

- Observe and preserve the actual payload result.
- Close admission to additional work in that execution scope.
- Terminate any remaining descendants according to the command contract.
- Await authoritative scope closure.
- Finish output collection or record its specific failure.
- Persist the resulting facts and workflow disposition.
- Release resources through the existing serialized transaction.

A shell exiting while a background child remains does not establish Linux completion, or Mac completion while that child is known and tracked. The Mac exception does not claim that undiscovered descendants are absent. Commands must not create unmanaged services. Any future support for long-lived services would require an explicit owned lifecycle.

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

Linux signals must target retained, identity-safe handles or the established execution scope; a PID check followed by a signal to a reusable numeric PID is insufficient for that guarantee. Mac must retain original child/group ownership where available and validate the identities of discovered descendants before acting. It must reject stale or mismatched identities and document the limitations of its best-effort discovery and signaling. Unrelated host processes are never cleanup targets.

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

Database fencing cannot revoke an existing file descriptor. Resource reuse requires the platform-specific cleanup condition in section 9, independently of lease expiry; the Mac condition carries the accepted risk of undiscovered surviving descendants.

## 7. Keep resource release atomic with its justifying facts

The existing storage layer remains responsible for process records, path ownership and transactions.

Release must:

- Refer to the exact original operation and execution scope.
- Require Linux confirmed scope closure, or the original operation's explicitly typed Mac best-effort cleanup observation under section 9.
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

Shared result, output, authority, event and transaction semantics remain the same. The cleanup guarantee differs explicitly by platform under Vanna's 2026-12-02 decision; adapters and storage must preserve that distinction.

### Linux

Retain bubblewrap, namespaces and seccomp, and add one delegated cgroup v2 scope per command. Persist its original-operation binding before creating and enrolling the blocked helper. Untrusted execution must not run before enrollment and must not have access to cgroup management or migration controls.

Linux delivery targets container services and workers, including k3s; a native Linux node is not required. The container runtime must enforce cleanup when Ironloom dies, including the pre-enrollment startup window, through an explicitly supported, narrowly delegated runtime boundary. A cgroup alone does not terminate its members on manager death. Current read-only cgroup mounts and Docker init alone do not qualify that route. The supported container route uses stock Tini as PID 1 directly supervising Ironloom in a private PID namespace, with the container runtime enforcing termination. Local startup checks are prerequisites, not physical owner-death qualification; historical recovery still requires exact original owner/scope facts, not a replacement namespace or lease expiry. Native macOS supports multiple local workers and optional remote workers; web and desktop clients connect to container services.

Stop only the selected command scope during ordinary cancellation. On service death or service restart, the service manager may stop all execution in that service boundary. Persistent dependencies intended to survive must remain outside it. Align graceful-stop deadlines with the external manager; a deadline or accepted kill request must never stand in for observed closure.

Use kernel events to observe emptiness after closing admission, and retain the exact operation/scope identity through durable settlement and safe removal. An initially empty cgroup cannot settle while original helper creation or enrollment is still in flight. Close enrollment, resolve or abort that exact launch, and join the original helper before accepting emptiness as the final cleanup observation. Validate actual delegation, cleanup and restart behavior before admitting commands. Missing prerequisites leave configuration and administration usable while command admission is unavailable.

This approval does not authorize privileged containers, a writable mount of the entire host cgroup tree, unrelated host configuration changes, or a custom service fork. Implement and review narrow deployment configuration; qualify it in an explicitly suitable environment.

### Mac

Vanna explicitly accepts native Mac process cleanup as best effort for now. Retain Seatbelt filesystem confinement and the existing process identity work. Implement tracking and cleanup of the original process group and discovered descendants without requiring an Apple entitlement, privileged tracker, VM or modified incorporated service.

- Establish the original owner, blocked launch, group identity and event observation before payload release. Retain the owner through normal completion, cancellation and lease loss.
- Use process events and bounded discovery tied to that execution. Do not introduce recurring internal status polling or let unrelated machine activity determine completion.
- After parent completion or an accepted stop, terminate the original group and known surviving descendants, allow the configured grace period, force termination where needed, and await the actual exits and output drains that the owner can observe. Preserve independent payload, output and cleanup errors.
- Record a distinct best-effort cleanup observation bound to the original operation. It must identify the limited assurance and must not be interchangeable with Linux authoritative closure.
- The observation may permit transactional release of that operation's paths after the original child has been reaped, known tracked execution has been cleaned up, and collection has finished or recorded its specific failure. This explicitly accepts the residual risk of missed or escaped descendants. Known live tracked execution or failed cleanup must not be relabeled successful merely to release resources.
- Preserve the identity of each process targeted for cleanup; do not signal a stale or mismatched identity. Use retained child/group ownership where available and accurately document remaining signaling limitations.
- A surviving cleanup owner must react to control loss. Complete cleanup after death of the supervisor itself is not guaranteed by this approved Mac policy.

The implementation and operator documentation must make the limitations clear: descendant discovery may miss fast forks or detached processes, and supervisor death may leave survivors. These are accepted platform limitations, not proof of authoritative closure. Native Mac command execution remains required under this policy; administration-only unavailability is no longer the completed Mac deliverable.

## 10. Replace tests that certify the wrong behavior

Tests must derive from the contract above. The complete-containment assertions below apply to Linux. Mac tests must verify the actual best-effort tracking, cleanup, identity checks, output preservation and resource-release policy, and must preserve explicit limitations instead of asserting complete containment. The Mac exception changes that guarantee only; it does not waive tests or the remaining shared contract.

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

Implement and test each adapter against the settled contract. Mac work proceeds under the approved best-effort contract after its interfaces and cleanup criteria are aligned. Linux proceeds under its approved delegated cgroup and OS-managed cleanup contract. Parallel work may continue where interfaces are settled.

### Integration stage

Exercise the actual public workflow, including approval, command execution, cancellation, lease loss, events and completion. Use deterministic model/provider fixtures.

### Review stage

Review the combined integration branch against the architecture, not merely the latest diff. Run the applicable existing checks and resolve review findings before merge. Source changes after validation invalidate the affected results.

These are corrective work stages, not authorization to enter the original delivery plan's prohibited step 5. Real inference remains separately controlled. Disabled workflows and deferred Sonar/GitHub checks are not silently re-enabled.

## Completion under the approved platform contracts

Completion means the implementation demonstrates the shared contract and each approved platform guarantee end to end. Known results survive ancillary failures; original lifecycle owners retain their handles and facts through cleanup; storage releases only the original operation's resources under the correct platform policy; unrelated activity does not determine settlement. Linux must demonstrate inherited containment and OS-managed owner-death cleanup. Mac must demonstrate its best-effort cleanup and accurately expose its limitations.

The previous architecture-decision holds are resolved by Vanna's 2026-12-02 acceptance. Implementation, meaningful functional tests and cohesive review remain required before integration or main approval. There is no authorization for a cosmetic state rename, a fabricated closure fact, real inference or step 5.
