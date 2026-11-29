# Security

Use GitHub's private vulnerability reporting on this repository if it is enabled. Otherwise contact a maintainer privately and request a disclosure channel before sharing technical details. Include the affected commit, impact and relevant configuration with secrets removed.

Open Ship AI starts in Observe. The model has no shell, filesystem, GitHub credentials, or tool interface. The server never checks out or executes PR code. Repository content, CI logs and model outputs are untrusted data. Policy is loaded as a regular Git blob from the configured base branch. Sensitive-path rules and bounded content filters reduce exposure. Audit data can still contain private repository information. Treat the dashboard token and database as sensitive.

Deploy separate Apps for reader, reviewer, steward, approver and shipper. Install them on selected repositories, keep bypass lists empty for these Apps and enforce required checks and current review rules on GitHub. Use branch rules to protect workflow files and require CODEOWNER review for policy changes. Keep the service behind TLS, restrict ingress to the webhook and authorized operator endpoints, and keep operator secrets outside the repo. Ship requires a fresh human command and approval on the exact head.

Read the [threat model](docs/threat-model.md) and [deployment guide](docs/setup.md) before enabling write modes.
