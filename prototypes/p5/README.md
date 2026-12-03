# P5 — Shared service and resource lifecycle proof

Status: proof complete. No production service wired into the bar yet.

## Question

Can two consumers share one service instance, and does the service stop when
the last active consumer suspends or is removed?

## Model

- `SharedService`: cloneable handle; cloning does not start work.
- `Lease`: one active use of the service. Dropping it releases the use.
- `Consumer`: feature state (`Active`, `Suspended`, `Disabled`) that holds a
  lease only while active.

Counters record how many times the service started from zero leases and
stopped when the last lease disappeared.

## Proof

```sh
cd prototypes/p5
cargo test
```

Six tests:

1. First consumer starts once; second shares the same instance.
2. Removing one consumer does not stop the other.
3. Suspending the last consumer stops; resuming starts again.
4. Disable is idempotent and releases the lease.
5. Dropping an active consumer releases its lease.
6. 100 activate/suspend cycles leave zero active leases and equal
   start/stop counts.

## Result

- One shared instance for concurrent consumers.
- Start on first lease, stop on last release.
- Suspend and disable release automatically through `Drop`.
- Repeated cycles do not accumulate leases.

## Limitations

- The proof is single-threaded and uses `Rc<RefCell<...>>`. A real service
  shared across worker threads needs `Arc` plus a lock or message channel.
- It counts starts and stops but does not model reconnection, slow startup, or
  failed startup.
- It does not own timers, subscriptions, or threads yet. Those must drop with
  the lease in the production version.
- Suspending one consumer currently releases its lease even if it may resume
  immediately. A production policy may keep a service warm for a short grace
  period; that needs measurement.

## Decision

Keep the lease model for the first production service slice. The next step is
to move one real collector behind it, probably Bluetooth or notifications, and
prove cleanup with a real subscription and worker thread.

## Cleanup verified

- No changes to `src/main.rs` or the running service.
- Prototype is isolated with no dependencies.
