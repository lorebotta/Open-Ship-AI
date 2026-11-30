# Deploy Open Ship AI

## GitHub Apps

Create one GitHub App for the service in Observe. Restrict the installation to specific repositories. Make the callback reachable over HTTPS and set the webhook URL to `https://your-service.example/webhooks/github`. Set the same webhook secret in the service environment and subscribe to **Pull request**, **Issue comment**, and **Check run**. Only the reader needs webhook delivery. Metadata read access is implicit for GitHub Apps.

| App | Repository permissions | Use |
| --- | --- | --- |
| Reader | Contents read, Pull requests read, Checks read, Issues read | All modes. Optional Actions read if forwarding job diagnostics to a model. |
| Reviewer | Pull requests write, Checks write | Publishes COMMENT reviews and a neutral Check |
| Steward | Contents write | Commits a verified repair to an unprotected PR head |
| Approver | Pull requests write | Publishes an approval at the exact head |
| Shipper | Contents write | Requests a squash merge at the exact head |

Use different App IDs, bot logins and RSA key files for configured roles. Set each installation ID to the ID for this installation, rather than the App ID. The reader installation owns the configured scope. Install each write App on the selected repositories and keep it off all bypass lists. Create separate deployments for multiple reader installations.

Get repository IDs with an authenticated GitHub REST client using `GET /repos/{owner}/{repo}`. App and installation IDs are also shown in their GitHub settings. GitHub's documentation covers the [App registration](https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/registering-a-github-app), [repository selection](https://docs.github.com/en/apps/using-github-apps/installing-your-own-github-app) and [installation tokens](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/generating-an-installation-access-token-for-a-github-app).

## Configuration

Copy `examples/open-ship.toml` to `open-ship.local.toml`. Set the trusted `base_branches` for each listed repository. Set the following in the service environment or the secret manager. Give both service secrets independent random values of at least 32 bytes. The dashboard token must use visible ASCII with no spaces.

| Setting | Typical value |
| --- | --- |
| `OPEN_SHIP_DATABASE_URL` | `sqlite:open-ship.db?mode=rwc` for one instance or a PostgreSQL connection URL |
| `OPEN_SHIP_WEBHOOK_SECRET` | GitHub App webhook secret |
| `OPEN_SHIP_DASHBOARD_TOKEN` | Independent operator bearer token |
| Model API key | Environment variable named in each provider configuration |

For an absolute SQLite path, use `sqlite:C:/data/open-ship.db?mode=rwc` on Windows or `sqlite:/var/lib/open-ship/open-ship.db?mode=rwc` on Linux. Create the containing directory first. For PostgreSQL, provision a dedicated database with backups, an application role with schema creation rights for initialization, and TLS as appropriate. All replicas of one deployment must share the same PostgreSQL database and config. Use synchronized clocks.

A hosted provider needs `api_key_env` and a conservative positive `reserve_microdollars`. Set the actual model ID supported by your account and endpoint. Review, verification and repair can use different providers. Verification must use a different provider or model ID from both other roles.

| `kind` | API family | Notes |
| --- | --- | --- |
| `open_ai` | Responses | Use an available Responses model with JSON output, including compatible Codex model IDs |
| `anthropic` | Messages | Use an available Claude model ID |
| `gemini` | GenerateContent | Use the short API model ID |
| `open_router` | Chat Completions | Use the catalog ID and a backend that supports JSON output |
| `ollama` | Chat | Fetch the model first and use its local model ID, for example `qwen2.5-coder:7b` |

Adapters accept an operator-owned `endpoint` override. HTTPS is required for hosted providers. Ollama also accepts HTTP loopback. A separate local runtime may be exposed through an operator-managed TLS endpoint. Review the provider's data handling before sending private diffs. GitHub Actions logs are excluded by default. Enabling them requires `send_actions_log = true` and Actions read permission on the reader.

```toml
[review_model]
kind = "ollama"
model = "qwen2.5-coder:7b"
reserve_microdollars = 0

[verification_model]
kind = "anthropic"
model = "claude-sonnet-4-6"
api_key_env = "ANTHROPIC_API_KEY"
reserve_microdollars = 120000

[repair_model]
kind = "open_ai"
model = "gpt-5.4-mini"
api_key_env = "OPENAI_API_KEY"
reserve_microdollars = 60000
```

Reservations cap submitted calls and a per-repository budget in UTC days. Adjust each reserve for your provider's maximum billable inputs and outputs. Provider billing stays authoritative. Deploy a separate API key with a provider-side spending limit if you need a hard monetary cap.

## Enable writes

After observing a few PRs, add `.github/open-ship.toml` to the configured trusted base branch. Both the operator and repository modes must permit an operation. The narrower setting wins. `review` can publish comments and a neutral Check. `active` also permits explicitly enabled fix, approve and ship operations when the corresponding App is configured.

```toml
# Operator configuration. Add only the roles you use.
mode = "active"

[reviewer]
app_id = 100002
installation_id = 200002
private_key_file = "keys/reviewer.pem"
bot_login = "example-open-ship-reviewer[bot]"
```

Repeat the App block with separate values for `[steward]`, `[approver]` and `[shipper]` when needed. In repository policy, make `approval_paths` and `repair_paths` small positive allowlists. Pin check names to a trusted source App ID. Require exact-commit checks and independent human review in GitHub branch rules with no App bypass. Configure the repository to allow squash merges if enabling Ship. For GitHub Actions, make the required CI checks run on the PR head commit. Checks that report on a synthetic merge SHA cannot satisfy this controller's policy. For automatic repair, use a failed Check Run whose GitHub payload identifies one PR at that head. A collaborator can request a fix when that association is unavailable.

Set `approve_on_check_success = true` to let a successful, policy-pinned Check Run trigger approval assessment. All existing approval gates still apply. Ship always requires its own human command.

Set `resolve_text_conflicts = true` to allow slash-command repairs for supported textual conflicts. Observe records the proposed decision. Active writes the verified source change to the PR head. A subsequent clean review and GitHub checks are still required. If GitHub reports that it is computing mergeability, rerun after it finishes.

## Run and monitor

- **Native**. Build the dashboard, then run `cargo run --locked -p open-ship -- serve --config open-ship.local.toml` or use a native build artifact. Set `dashboard_dir` to the production dist directory.
- **Container**. Use `examples/compose.yml`. Set the operator config to listen on `0.0.0.0:7934` inside the container and use `dashboard_dir = "/opt/open-ship/dashboard"`. The Compose port binds to loopback on the host. Give container UID 10001 read access to the mounted configuration and key files. For PostgreSQL or another provider, set the appropriate connection settings and pass only the required environment variables.
- **GitHub Actions**. The [Observe workflow](../examples/observe-workflow.yml) runs trusted code from the base and uploads a JSON report with read-only GitHub credentials. It is suitable for an Open Ship AI checkout. When adapting it to another repository, build the CLI and use the model configuration from a separate checkout pinned to a trusted Open Ship AI commit. Keep that checkout independent of the PR head. On repositories that allow the event, use protected rules for access to the model secret. Use the GitHub App service for durable orchestration and write roles. [GitHub's pull_request_target guidance](https://docs.github.com/en/actions/reference/security/securely-using-pull_request_target) describes the trust boundary.

Expose only `/webhooks/github` publicly where practical. Keep operator endpoints private or protected by network ACLs and HTTPS. `GET /healthz` reports database readiness. `GET /api/jobs` and `GET /api/jobs/{id}` expose job states, decisions and recorded mutations to the operator bearer token. Prometheus can scrape `/metrics` with that token. While connected, the dashboard notifies operators when new jobs fail or require reconciliation. GitHub delivers review and PR lifecycle notifications according to each recipient's repository settings.

If a job reaches `needs_attention`, inspect the PR and compare the job's recorded write intent to GitHub before arranging a manual re-run. The controller does not automatically retry potentially completed writes. Use the dashboard or `open-ship jobs` to identify affected PRs. Keep database backups and use an operator-owned retention schedule that preserves active leases, pending mutations and replay records as long as needed.
