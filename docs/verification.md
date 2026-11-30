# Verification and limits

## Repeatable checks

- `cargo test --workspace --locked` verifies policy and diff anchors, the GitHub HMAC test vector, concurrency, persistence, cancellation, budget admission, replay handling, head changes and guarded writes. The end-to-end suite runs against loopback fixtures over real HTTP.
- Run `cargo test --locked -p ship-store --test queue postgres_enforces_the_same_invariants -- --ignored` with `OPEN_SHIP_TEST_POSTGRES` set to a **fresh disposable** PostgreSQL database. CI provisions PostgreSQL 17.
- `cargo bench --locked -p ship-store --bench queue` measures SQLite enqueue, lease and finish throughput in one process.
- `npm --prefix dashboard run build` checks TypeScript and produces production assets.
- CI builds a container and runs the Rust suite on Linux and Windows. The tag workflow supplies downloadable native builds and dashboard assets.

## Baseline measured on Windows

- The Rust 1.90 suite passed with an isolated HTTP GitHub and model fixture, covering Observe and authorized mutations.
- The production dashboard was verified in Chromium at 1320 px and 390 px, including token rejection, filtering, opening the audit detail and alerting on new failures.
- The in-memory SQLite benchmark processed 2,000 enqueue, claim and finish cycles in 508 ms (about 3,936 jobs/s). It measures the queue on one workstation without network or inference.

## Operator validation

1. Install a reader App on a disposable repository and configure a provider and two independent service secrets.
2. Open a small PR and confirm its review appears as Observe in the dashboard. Redeliver the webhook and check that the queue remains unchanged.
3. Add a repository rule for a trusted exact-head CI check and request each operation in Observe. Repeat on a stale SHA and on a changed head.
4. Enable write roles individually on the disposable repository. Verify that the review and Check use the current head, a steward correction triggers a new CI run, a bot cannot substitute for required human approval, and Ship respects required checks and the repository's branch rules.
5. Test a rejected write (such as a SHA mismatch) and use GitHub and the audit API to reconcile its outcome.

## Limits

- The controller does not execute PR code. CI verifies the code after a steward commit, so isolate GitHub runners, keep controller credentials out of their environment and require checks on the new head before merge.
- Repair covers one regular UTF-8 source file at a time, with an 8 KB size cap and an 80-line replacement envelope. Binary, renamed, deleted, mixed protected-path and multiple-file conflicts require a human. Text conflict repair simulates a three-way merge and writes a regular guarded PR commit. GitHub remains authoritative for actual mergeability.
- By default, approval is command-driven. Trust-pinned check success can also trigger it when explicitly enabled. Human approvals and configured checks are evaluated at the current SHA.
- Self-hosted deployment supports one reader installation per controller. The operator token grants access to all jobs in that deployment. Use distinct installations/deployments for separate trust domains.
- Retention and backup are operator-owned. Reports and mutation records can contain private code findings. The dashboard shows the 100 most recently updated jobs.
- Large or incomplete GitHub responses fail closed. Unsupported diffs are excluded from model input and block automatic approval when coverage is incomplete. Secret-pattern filtering is conservative and cannot identify arbitrary sensitive text.
- GitHub App installation tokens and hosted provider keys are required for live verification. Fixtures validate the local contract and cannot attest to the behavior of a particular App installation or provider account.
