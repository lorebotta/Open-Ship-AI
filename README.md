# Open Ship AI

**Review. Fix. Approve. Ship.**

Open Ship AI is a self-hosted GitHub pull request controller written in Rust. It starts in **Observe**, which reads GitHub and records its decisions in the operator dashboard without writing to the PR.

| Role | What it does |
| --- | --- |
| Review | Analyzes the exact PR diff for bugs, regressions, security and performance issues. It can publish line-specific findings and a neutral GitHub Check. |
| Steward | Proposes a bounded source repair from trusted CI evidence, a code finding or collaborator feedback. It can also reconcile a supported single-file text conflict. Every candidate needs independent verification before a commit. |
| Approvals | Combines trusted repository policy, exact-SHA GitHub checks, human review, an independent risk assessment and optional natural-language restrictions. |
| Guard | Verifies signed events, scopes credentials per role and repo, protects sensitive paths and records each GitHub write intent. |
| Observe | Records reviews, repair proposals and eligibility for each requested operation without changing GitHub. |
| Ship | Requires a current collaborator command for the full SHA, human approval and successful checks. GitHub enforces the protected branch rules. |

## Start in Observe

1. Create a read-only GitHub App and install it on a test repository.
2. Build the dashboard and backend using Rust 1.90+ and Node.js 22.
3. Copy the operator example, set the GitHub IDs and key file, and choose a model. Set the database URL, webhook secret, dashboard token and model key in the service environment.
4. Start the service and point the App webhook at its HTTPS endpoint.

```sh
npm --prefix dashboard ci --ignore-scripts
npm --prefix dashboard run build
cargo build --locked -p open-ship
cargo run --locked -p open-ship -- check-policy examples/repository-policy.toml
cargo run --locked -p open-ship -- serve --config open-ship.local.toml
```

The dashboard defaults to `http://127.0.0.1:7934/`. See the [setup guide](docs/setup.md) for App permission tables, configuration, SQLite and PostgreSQL URLs, Docker Compose and Actions. The [example operator configuration](examples/open-ship.toml) and [repository policy](examples/repository-policy.toml) start in Observe.

## Operate on GitHub

Use an exact 40-character head SHA. The CLI formats any command, for example `open-ship comment review <sha>`. Post the output as a standalone PR conversation comment.

| Command | Purpose |
| --- | --- |
| `/open-ship review <sha>` | Request a review |
| `/open-ship fix <sha>` | Request a bounded repair or supported conflict resolution |
| `/open-ship approve <sha>` | Request an approval assessment |
| `/open-ship ship <sha>` | Authorize assessment and merge of that head |
| `/open-ship cancel <sha>` | Cancel outstanding work for that head |

Automatic reviews can also start on PR updates. Trusted check success can trigger approval when the repository opts in. The dashboard shows retries, cancellation, operation outcomes and mutation records, and alerts connected operators to new failures and writes that need reconciliation. Metrics are available at `/metrics` with the operator token.

## Development

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo bench --locked -p ship-store --bench queue
npm --prefix dashboard run build
```

See the [architecture and research](docs/architecture.md), [threat model](docs/threat-model.md), [verification and limitations](docs/verification.md) and [security policy](SECURITY.md). Licensed under [Apache 2.0](LICENSE).
