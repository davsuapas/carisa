---
name: temporal-best-practices
description: Best-practices catalog for designing and coding Temporal Workflows and Activities in Rust, applicable to both self-hosted and Temporal Cloud. Covers determinism, replay, idempotency, concurrency, cancellation, hot versioning, testing, and observability.
metadata:
  opencode/autoinvoke: true
---

# Best-Practices Catalog: Temporal + Rust

## 1. DETERMINISM AND REPLAY (MANDATORY IN WORKFLOW)
- **Forbidden**: wall clock (`SystemTime`, `chrono::Utc::now`), random UUIDs, mutable global state, threads, locks, direct `tokio::spawn`.
- **Time**: use `ctx.workflow_time()`.
- **Concurrency**: use the SDK's `select!` and `join!`; never `tokio::select!` or `futures::join!`. Branch order must be fixed.
- **Replay**: same command sequence for the same history. Any incompatible change raises `NondeterminismError`.
- **Verification**: use the SDK `Replayer` against stored histories before deploying.

## 2. IDEMPOTENCY IN ACTIVITIES (CRITICAL)
- Activities run **at least once**. They must be idempotent.
- **Stable idempotency key**: Workflow ID + step identifier on every external effect (API, DB, queue).
- **Check-before-act**: read the external state before mutating; if already applied, return the result without repeating.

## 3. NON-INSTANT CANCELLATION AND HEARTBEATS
- Activity cancellation is **not immediate**: without heartbeats, it does not interrupt the in-flight attempt; it takes effect at the next attempt boundary. The previous attempt may still be working while a retry already runs on another Worker.
- For long-running Activities, **send periodic heartbeats** to detect cancellation, report progress, and resume from the last checkpoint.

## 4. WORKFLOW DESIGN
- **Single responsibility**: the Workflow orchestrates; domain logic lives in Activities.
- **Child Workflows** to decompose large processes; handle `ChildWorkflowFailure` by inspecting the cause (failure, cancellation, timeout).
- **Continue-as-New** mandatory for long-running Workflows or those with many events (aim ~10K events) to avoid unbounded history growth.
- On the new run, **re-register signal handlers immediately** so no signals are lost.

## 5. ERRORS AND RETRY
- **Classify failures**: transient (auto retry), intermittent (long backoff), permanent (do not retry).
- Mark permanent errors as **non-retryable** (in the Activity or in the RetryPolicy) to fail fast.
- **Preserve retryability** when wrapping errors; do not convert a retryable error into non-retryable without justification.
- Implement **Saga / compensation** for distributed transactions when a later step fails.

## 6. WORKER DEPLOYMENT AND VERSIONING (VALID FOR SELF-HOSTED AND CLOUD)
- **Do not trust defaults**: tune Worker options to code, runtime, and resources.
- **At least two Workers per Task Queue**, on separate hosts, to tolerate failures.
- **Worker Versioning** is the recommended mechanism to deploy code changes without breaking in-flight executions, on both self-hosted and Cloud. In Rust, configure it with `deployment_options` + `use_worker_versioning(true)` and `default_versioning_behavior` (`Pinned` or `AutoUpgrade`).
  - **Self-hosted**: check minimum server versions (Temporal Server ≥ v1.29.1, CLI ≥ v1.4.1, UI ≥ v2.38.0).
  - **Temporal Cloud**: the server layer is managed; no provisioning or upgrades needed, but `deployment_options` must still be set correctly on the Worker.
- For long-running Workflows with Continue-as-New, use **Upgrade on Continue-as-New** (auto-upgrade at the CaN boundary).
- Before deploying, **test against real histories** with the Replayer.

## 7. PRE-PRODUCTION TESTING
- **Kill all Workers and restart them**: validates at-least-once execution, idempotency, and clean replay.
- **Frequent restarts** (20–30% of the fleet every few minutes): simulates CPU/OOM failures and validates Sticky Queue invalidation.
- **Load testing with fault injection** before production.

## 8. OBSERVABILITY (MINIMUM ALERTS)
- **Non-determinism error**: Workflow code no longer matches the history.
- **All pollers disconnected**: Workers stopped polling.
- **High Workflow Task schedule-to-start latency**: tasks are piling up.
- **gRPC message too large**: executions ending and losing work.

## 9. NAMESPACES (VALID FOR SELF-HOSTED AND CLOUD)
- **Shared naming**: lowercase and hyphens only; pattern `use-case-domain-env` (e.g., `payments-checkout-prd`). Limit use-case and domain to 10 chars each, env to 3.
- **Environment differences**:
  - **Temporal Cloud**: Namespace names are **case-insensitive** and limited to **39 characters**.
  - **Self-hosted**: names are **case-sensitive**; still use lowercase to avoid surprises if migrating to Cloud.
- **Sizing**: start with **one Namespace per use case and environment**; split only when operational pressure (in Cloud, APS limits), security, or troubleshooting justify it.
- In Cloud, account for **capacity limits (APS)** and per-Namespace quotas when designing the split.

## 10. MANDATORY QUESTIONS TO THE USER
Stop implementation and ask if any cannot be met:
- Is the Activity idempotent? If not, how will it be deduplicated?
- Can the Activity send heartbeats? If not, how will non-instant cancellation be handled?
- Will the Workflow use Continue-as-New? With what threshold (events/time)?
- Is hot upgrade without patching required, or is version coexistence acceptable?
- Are Activity/Child Workflow signature changes compatible with in-flight executions?