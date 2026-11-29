# Threat model

| Boundary | Failure | Enforcement |
| --- | --- | --- |
| Public webhook | Forged or repeated event | Constant-time HMAC on raw bytes, body limit, installation allowlist, durable replay suppression, live API rereads |
| PR and model data | Prompt injection, hostile text, fabricated findings | Fixed prompts and schemas, typed model outputs, bounded requests, changed-line anchors and independent verification |
| CI | Forged or outdated evidence | Exact head SHA, configured GitHub App IDs for required checks, success required, model access constrained to explicitly allowed source files |
| Repository policy | Self-authorizing changes | Trusted base ref and immutable base SHA, protected paths, independent operator mode and repository scope |
| Steward | Secret exfiltration, broad writes, self-approval | No server-side checkout or shell execution, narrow replacement proposals, protected paths, separate installation credential, commit attribution and history gate |
| Approver / shipper | Unauthorized action or bypass | Separate GitHub Apps, live permission and SHA checks, protected GitHub rules, separate merge authorization, durable write claims |
| Persistence | Duplicate, concurrent, or lost jobs | Transactions, per-PR lease, bounded crash recovery, write claims recorded before remote calls |
| Dashboard | Source or state exposure | Loopback by default, operator bearer token for job APIs, TLS at reverse proxy, metadata-only job listings |
| Service runtime | Key leakage | Operator-owned file and environment references, repository-scoped installation tokens, bounded response sizes, sanitized errors |

The operator must isolate the service and store, protect GitHub App keys and webhook secrets, restrict model endpoint egress, and configure branch rules with zero bypass access for any Open Ship App. Approved providers are data processors. Observe is the initial mode.

PR code executes in isolated, ephemeral CI runners without controller credentials. Changes proposed by the steward go through normal CI on the new head.
