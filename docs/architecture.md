# Architecture and delivery

Open Ship AI is a Rust-first, self-hosted GitHub App. Its default mode, Observe, reads the pull request and trusted policy, obtains a review, and records the decision locally.

## Research

| System | Design considered |
| --- | --- |
| [Claude Ship](https://claude.com/resources/articles/introducing-claude-ship) | Independent review, repair, and approval roles. Approval policy and GitHub branch protection remain separate controls. |
| [Pullfrog](https://pullfrog.com/docs) | GitHub-native commands, per-repository controls, runner deployment, and BYOK. The upstream repository is MIT licensed. |
| [ProPR](https://github.com/integry/propr) | Self-hosted orchestration, bounded repair loops, and GitHub-native status. |
| [MergeJudge](https://mergejudge.si/guide/how-it-works) | Deterministic path rules, risk escalation, and line-specific evidence. Its standalone runner has a separate MIT license. |
| [OpenHands](https://docs.openhands.dev/sdk/arch/overview) | Separate workspace and orchestrator lifecycles. Open Ship models receive limited context and produce typed data. |
| [Codex](https://developers.openai.com/cookbook/examples/codex/build_code_review_with_codex_sdk) | Separate analysis from publishing and keep provider and GitHub secrets out of analysis inputs. |
| [GitHub Copilot](https://docs.github.com/en/copilot/responsible-use/agents) | Scope repair to one repository and one branch. Require first-party controls before merge. |

Code and product assets are original. The external products are design references.

## Components

- A Cargo workspace separates domain rules, SQLx persistence, HTTP integrations, and the Axum/Tokio service and Clap CLI.
- GitHub signs webhook bodies. The service validates the signature before parsing and stores normalized events. Durable jobs are keyed by repository, PR, commit and intent. Workers claim leases atomically. SQLite supports a local instance. PostgreSQL supports a shared database.
- REST reads live PR state, contents, reviews and checks and creates commit-bound reviews. [GraphQL](https://docs.github.com/en/graphql/reference/commits) provides the expected-head compare-and-set on steward commits. REST merge supplies the expected head. App installation tokens are scoped by repository and job role. Direct HTTP with explicit schemas simplifies contract testing and endpoint-level token scoping. Octocrab was evaluated as the REST alternative.
- Policy is loaded at the verified base commit. Operator configuration bounds repository settings. Changed paths, file status, exact-SHA checks and human approvals are deterministic inputs. Natural-language criteria may escalate a decision. Provider output alone grants no permission.
- Independent review and verification providers return bounded, typed findings. A steward model may propose bounded replacement text for an explicitly allowed existing regular file. A separate publisher owns GitHub writes.
- OpenAI Responses (including compatible Codex models), Anthropic Messages, Gemini GenerateContent, OpenRouter Chat Completions, and Ollama Chat share a Rust adapter interface. Keys and endpoints are operator settings.
- A React/TypeScript dashboard reads the operator API. A CLI supports job inspection and GitHub Actions deployment.

## Decisions and state

A PR event can start review. A human with write or admin permission can request a specific role and SHA from GitHub. Each worker reloads the PR before doing work. A new head makes queued work for older heads stale. Cancellation stops pending work and is checked before writing. Jobs transition from queued to running to a terminal outcome, or return to queued with bounded backoff. An interrupted external write is held for reconciliation. Write intent precedes each remote mutation.

Approval and merge require positive independent evidence, a policy that enables each role, and eligible GitHub state. The merge path is explicitly authorized for a particular head, fetches fresh inputs, and leaves GitHub to evaluate branch protection. The base-side policy is rechecked immediately before an operation. GitHub supplies an atomic head precondition. Operators enforce current base and required checks through GitHub protection.

## Delivery sequence

1. Signed ingestion, durable queue, trusted policy, Observe review, multi-provider adapters, persistence tests.
2. Separate publishers, role checks, approvals and isolated repair proposals, authorization, and exact-SHA checks.
3. Operator dashboard, CLI, self-hosted and CI packaging, runbooks, benchmarks, and integration verification.
4. Exercise the platform against operator-provisioned GitHub Apps, hosted model accounts, PostgreSQL and deployment targets. Record the result of each external validation.
