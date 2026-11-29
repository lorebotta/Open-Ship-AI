use crate::{
    analysis,
    config::{Apps, Config, Models},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use ship_core::{
    ChangedFile, EffectivePolicy, Intent, Mode, POLICY_PATH, Replacement, Severity, Verification,
    safe_text,
};
use ship_integrations::github::{self, App, GitHub, Pull, Session};
use ship_integrations::model::Provider;
use ship_store::{Lease, Store};
use std::{sync::Arc, time::Duration};
use tokio::sync::{Notify, watch};

pub struct Service {
    pub config: Config,
    pub apps: Apps,
    pub models: Models,
    pub github: GitHub,
    pub store: Store,
    pub wake: Arc<Notify>,
}

type Decision = (&'static str, &'static str);

fn skip(reason: &'static str) -> Decision {
    ("skipped", reason)
}
fn success(reason: &'static str) -> Decision {
    ("succeeded", reason)
}

impl Service {
    pub async fn worker(self: Arc<Self>, control: bool, mut stop: watch::Receiver<bool>) {
        loop {
            if *stop.borrow_and_update() {
                break;
            }
            match self.store.claim(control).await {
                Ok(Some(job)) => {
                    let result =
                        tokio::time::timeout(Duration::from_secs(175), self.run(&job)).await;
                    let outcome = match result {
                        Ok(Ok((state, reason))) => self.store.finish(&job, state, reason).await,
                        Ok(Err(error)) => {
                            tracing::warn!(job = %job.id, %error, "job did not finish");
                            self.store
                                .retry(&job, "Upstream or validation error. Check the service log.")
                                .await
                        }
                        Err(_) => self.store.retry(&job, "Job reached its time limit.").await,
                    };
                    if outcome.is_err() {
                        tracing::error!(job = %job.id, "could not save job outcome");
                    }
                }
                Ok(None) => {
                    tokio::select! {
                        _ = stop.changed() => {},
                        _ = self.wake.notified() => {},
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {},
                    }
                }
                Err(_) => {
                    tracing::error!("could not claim queued work");
                    tokio::select! {
                        _ = stop.changed() => {},
                        _ = tokio::time::sleep(Duration::from_secs(3)) => {},
                    }
                }
            }
        }
    }

    async fn run(&self, job: &Lease) -> Result<Decision> {
        let t = &job.spec.target;
        let Some(repo) = self
            .config
            .repositories
            .iter()
            .find(|repo| repo.id == t.repository_id)
        else {
            return Ok(skip("Repository is outside operator scope."));
        };
        if t.installation_id != self.apps.reader.config.installation_id {
            return Ok(skip("Installation is outside operator scope."));
        }
        let reader = self
            .github
            .token(
                &self.apps.reader,
                t,
                json!({
                    "contents": "read", "pull_requests": "read", "checks": "read", "issues": "read"
                }),
            )
            .await?;
        if !Self::authorize(&reader, job).await? {
            return Ok(skip("The current command or its author is unauthorized."));
        }
        if job.spec.intent == Intent::Cancel {
            self.store.cancel_target(job).await?;
            return Ok(success(
                "Cancellation applied to outstanding jobs for this commit.",
            ));
        }
        let pull = reader.pull(t).await?;
        if !pull.current(t) || pull.draft || !repo.base_branches.contains(&pull.base.branch) {
            return Ok(skip(
                "PR is outdated, closed, in draft, or targets an untrusted branch.",
            ));
        }
        let raw = reader.text_at(t, POLICY_PATH, &pull.base.sha).await?;
        let policy = match EffectivePolicy::parse(raw.as_deref()) {
            Ok(policy) => policy,
            Err(_) => return Ok(skip("Trusted policy is invalid.")),
        };
        let mode = self.config.mode.min(policy.rules.mode);
        let same_repository = pull.same_repository(t);
        if !same_repository && (!policy.rules.allow_forks || job.spec.intent != Intent::Review) {
            return Ok(skip("Policy blocks this operation on a fork."));
        }
        if job.spec.intent == Intent::Review
            && job.spec.actor.is_none()
            && !policy.rules.review_on_push
        {
            return Ok(skip("Automatic review is disabled."));
        }
        if pull.changed_files > policy.rules.max_files
            || pull.additions.saturating_add(pull.deletions) > policy.rules.max_changed_lines
        {
            return Ok(skip("PR exceeds the trusted change limits."));
        }
        let files = reader.files(t, &pull).await?;
        let context = ContextForJob {
            job,
            reader: &reader,
            pull: &pull,
            policy: &policy,
            mode,
            files: &files,
        };
        if self.store.cancelled(job).await? {
            return Ok(("cancelled", "Cancelled before analysis."));
        }
        match job.spec.intent {
            Intent::Review => self.review(context).await,
            Intent::Fix => self.repair(context, &repo.base_branches).await,
            Intent::Approve | Intent::Ship => self.decide(context).await,
            Intent::Cancel => unreachable!("handled before loading PR context"),
        }
    }

    async fn authorize(reader: &Session, job: &Lease) -> Result<bool> {
        let spec = &job.spec;
        match (&spec.actor, spec.actor_id, spec.comment_id) {
            (Some(actor), Some(user), Some(comment)) => {
                let (allowed, live) = tokio::try_join!(
                    reader.authorized(&spec.target, actor, user),
                    reader.command_is_live(&spec.target, comment, user, spec.intent)
                )?;
                Ok(allowed && live)
            }
            (None, None, None) => Ok(matches!(spec.intent, Intent::Review)
                || spec.intent == Intent::Fix
                    && spec.failed_check.is_some()
                    && spec.check_app_id.is_some()
                || spec.intent == Intent::Approve
                    && spec.passed_check.is_some()
                    && spec.check_app_id.is_some()),
            _ => Ok(false),
        }
    }

    async fn reserve(&self, job: &Lease, provider: &Provider) -> Result<bool> {
        if self.store.cancelled(job).await? {
            return Ok(false);
        }
        self.store
            .reserve(
                job.spec.target.repository_id,
                provider.reserve(),
                self.config.daily_microdollars,
                self.config.daily_calls,
            )
            .await
    }

    async fn review(&self, c: ContextForJob<'_>) -> Result<Decision> {
        let input = analysis::review_input(c.policy, c.files);
        if !input.files.is_empty() && !self.reserve(c.job, &self.models.review).await? {
            return Ok(skip("Model budget reached or job cancelled."));
        }
        let review = analysis::review(&self.models.review, &input).await?;
        let mut report = json!({"review": review, "omitted_files": input.omitted});
        if c.policy.rules.verify_reviews && !input.files.is_empty() {
            let Some(verifier) = &self.models.verification else {
                return Ok(skip("Independent verification model is required."));
            };
            if !self.reserve(c.job, verifier).await? {
                return Ok(skip("Model budget reached or job cancelled."));
            }
            let result = Self::verify(
                verifier,
                analysis::VERIFY,
                analysis::verification_input(&input, &review, &c.policy.rules.criteria),
            )
            .await?;
            report["verification"] = json!(result);
        }
        self.store.report(c.job, &report).await?;
        if c.mode == Mode::Observe {
            return Ok(success("Observe recorded the review."));
        }
        let (Some(app), true) = (&self.apps.reviewer, !input.files.is_empty()) else {
            return Ok(success("Recorded a local review report."));
        };
        let publisher = self
            .github
            .token(
                app,
                &c.job.spec.target,
                json!({
                    "pull_requests": "write", "checks": "write"
                }),
            )
            .await?;
        if !self.before_write(&c, "review").await? {
            return Ok(skip("Review already published or job state changed."));
        }
        publisher
            .publish_review(&c.job.spec.target, &review)
            .await?;
        self.store.complete_write(c.job, "review", None).await?;
        if self.before_write(&c, "check").await? {
            publisher.check_report(&c.job.spec.target, &review).await?;
            self.store.complete_write(c.job, "check", None).await?;
        }
        Ok(success("Published an inline review for the exact commit."))
    }

    async fn decide(&self, c: ContextForJob<'_>) -> Result<Decision> {
        let shipping = c.job.spec.intent == Intent::Ship;
        let rules = &c.policy.rules;
        let allowed = if shipping {
            rules.allow_ship
        } else {
            rules.allow_approval
        };
        let t = &c.job.spec.target;
        if !allowed || !c.policy.approval_allowed(c.files) || c.pull.user.kind != "User" {
            return Ok(skip(
                "Deterministic approval policy withheld the operation.",
            ));
        }
        if shipping
            && (c.pull.mergeable != Some(true)
                || c.pull.mergeable_state.as_deref() != Some("clean"))
        {
            return Ok(skip("GitHub does not report a clean and mergeable PR."));
        }
        if let Some(name) = &c.job.spec.passed_check
            && (!rules.approve_on_check_success
                || !rules.checks.iter().any(|check| {
                    &check.name == name && Some(check.app_id) == c.job.spec.check_app_id
                }))
        {
            return Ok(skip(
                "Automatic approval is disabled or the check source is outside policy.",
            ));
        }
        let Some(verifier) = &self.models.verification else {
            return Ok(skip("Independent verification model is required."));
        };
        let (tree, passed) = tokio::try_join!(
            c.reader.tree(t, &t.head),
            self.eligible_checks(&c, shipping)
        )?;
        if !passed || !github::regular_changed_files(&tree, c.files) {
            return Ok(skip(
                "Policy requires successful checks, approvals and regular source changes.",
            ));
        }
        if !shipping {
            if self.store.steward_history(c.job).await? {
                return Ok(skip("A steward mutation requires human approval."));
            }
            if let Some(steward) = &self.apps.steward
                && c.reader
                    .has_steward_commit(t, &steward.config.bot_login)
                    .await?
            {
                return Ok(skip("A steward commit requires human approval."));
            }
        }
        let input = analysis::review_input(c.policy, c.files);
        if input.omitted > 0 || input.files.is_empty() {
            return Ok(skip(
                "Automatic approval requires complete model review coverage.",
            ));
        }
        if !self.reserve(c.job, &self.models.review).await? {
            return Ok(skip("Model budget reached or job cancelled."));
        }
        let review = analysis::review(&self.models.review, &input).await?;
        if !review.findings.is_empty() {
            self.store.report(c.job, &json!({"review": review})).await?;
            return Ok(skip("Review has unresolved findings."));
        }
        if !self.reserve(c.job, verifier).await? {
            return Ok(skip("Model budget reached or job cancelled."));
        }
        let verification = Self::verify(
            verifier,
            analysis::VERIFY,
            analysis::verification_input(&input, &review, &rules.criteria),
        )
        .await?;
        let supported = verification.safe_to_approve && verification.risk == Severity::Low;
        self.store
            .report(
                c.job,
                &json!({"review": review, "verification": verification, "eligible": supported}),
            )
            .await?;
        if !supported {
            return Ok(skip("Independent verification requires human review."));
        }
        if c.mode != Mode::Active {
            return Ok(success("Recorded an eligible operation in Observe."));
        }
        let (app, operation, permissions) = if shipping {
            (&self.apps.shipper, "ship", json!({"contents": "write"}))
        } else {
            (
                &self.apps.approver,
                "approve",
                json!({"pull_requests": "write"}),
            )
        };
        let Some(app) = app else {
            return Ok(skip(
                "No dedicated GitHub App is configured for this operation.",
            ));
        };
        let publisher = self.github.token(app, t, permissions).await?;
        if !self.eligible_checks(&c, shipping).await? || !self.before_write(&c, operation).await? {
            return Ok(skip("Live evidence changed or the operation already ran."));
        }
        let result_sha = if shipping {
            Some(publisher.merge(t).await?.to_string())
        } else {
            publisher.approve(t).await?;
            None
        };
        self.store
            .complete_write(c.job, operation, result_sha)
            .await?;
        Ok(success(if shipping {
            "Merged the authorized head commit."
        } else {
            "Approved the verified head commit."
        }))
    }

    async fn eligible_checks(&self, c: &ContextForJob<'_>, shipping: bool) -> Result<bool> {
        let t = &c.job.spec.target;
        let required_people = c
            .policy
            .rules
            .min_human_approvals
            .max(usize::from(shipping));
        let (checks, protected, (people, blocked)) = tokio::try_join!(
            c.reader.checks(t),
            c.reader.branch_protected(t, &c.pull.base.branch),
            c.reader.human_reviews(t, c.pull.user.id),
        )?;
        Ok(protected
            && !blocked
            && people >= required_people
            && github::required_checks(&t.head, &checks, &c.policy.rules.checks))
    }

    async fn verify(provider: &Provider, instruction: &str, input: Value) -> Result<Verification> {
        let result: Verification = provider.json(instruction, input, 1_600).await?;
        ensure!(
            safe_text(&result.rationale, 900) && !analysis::sensitive(&result.rationale),
            "invalid verifier rationale"
        );
        Ok(result)
    }

    async fn before_write(&self, c: &ContextForJob<'_>, operation: &str) -> Result<bool> {
        if self.store.cancelled(c.job).await? {
            return Ok(false);
        }
        let t = &c.job.spec.target;
        let (live, pull) = tokio::try_join!(Self::authorize(c.reader, c.job), c.reader.pull(t))?;
        if !live
            || github::confirm_fixed_snapshot(c.pull, &pull, t).is_err()
            || operation == "ship"
                && (pull.mergeable != Some(true)
                    || pull.mergeable_state.as_deref() != Some("clean"))
        {
            return Ok(false);
        }
        self.store.claim_write(c.job, operation).await
    }

    async fn repair(&self, c: ContextForJob<'_>, trusted_branches: &[String]) -> Result<Decision> {
        let t = &c.job.spec.target;
        let rules = &c.policy.rules;
        if !rules.allow_fix
            || trusted_branches.contains(&c.pull.head.branch)
            || self.store.repair_count(c.job).await? >= i64::from(rules.max_repairs)
            || c.reader.branch_protected(t, &c.pull.head.branch).await?
        {
            return Ok(skip(
                "Repair is disabled, exhausted, or blocked for this branch.",
            ));
        }
        let (Some(repair), Some(verifier)) = (&self.models.repair, &self.models.verification)
        else {
            return Ok(skip(
                "Repair and independent verification models are required.",
            ));
        };
        if c.pull.mergeable == Some(false) {
            if c.job.spec.actor.is_none() || !rules.resolve_text_conflicts {
                return Ok(skip(
                    "A Git conflict requires an explicit fix command and conflict policy.",
                ));
            }
            return self.reconcile_conflict(c, repair, verifier).await;
        }
        let evidence = if let Some(name) = &c.job.spec.failed_check {
            if !rules.fix_on_failed_check {
                return Ok(skip("Automatic CI repair is disabled."));
            }
            let checks = c.reader.checks(t).await?;
            let failed = rules
                .checks
                .iter()
                .filter(|check| {
                    &check.name == name && Some(check.app_id) == c.job.spec.check_app_id
                })
                .find_map(|required| {
                    github::latest_check(&t.head, &checks, required).filter(|check| {
                        check.status == "completed"
                            && check.conclusion.as_deref() == Some("failure")
                    })
                });
            let Some(check) = failed else {
                return Ok(skip("No trusted check is failing on this commit."));
            };
            let output = check.output.as_ref().map(|output| {
                analysis::log_excerpt(&format!(
                    "{}\n{}",
                    output.title.as_deref().unwrap_or_default(),
                    output.summary.as_deref().unwrap_or_default()
                ))
            });
            let log = if self.config.send_actions_log
                && check
                    .app
                    .as_ref()
                    .is_some_and(|app| app.slug == "github-actions")
            {
                let actions = self
                    .github
                    .token(&self.apps.reader, t, json!({"actions": "read"}))
                    .await?;
                github::read_actions_log(t, check, &actions)
                    .await?
                    .map(|text| analysis::log_excerpt(&text))
            } else {
                None
            };
            json!({"failed_check": name, "check_output": output, "log_excerpt": log})
        } else {
            json!({"manual_repair": true})
        };
        let input = analysis::review_input(c.policy, c.files);
        if input.files.is_empty() || !self.reserve(c.job, &self.models.review).await? {
            return Ok(skip(
                "No supported repair inputs, available budget, or live job.",
            ));
        }
        let review = analysis::review(&self.models.review, &input).await?;
        let feedback = c.reader.human_feedback(t, c.job.spec.actor_id).await?;
        let eligible = |file: &&ChangedFile| c.policy.repair_allowed(file);
        let path = input
            .files
            .iter()
            .filter(eligible)
            .find(|file| {
                feedback
                    .iter()
                    .any(|(path, body)| *path == file.filename && !analysis::sensitive(body))
            })
            .or_else(|| {
                input.files.iter().filter(eligible).find(|file| {
                    review
                        .findings
                        .iter()
                        .any(|finding| finding.path == file.filename)
                })
            })
            .or_else(|| {
                c.job
                    .spec
                    .failed_check
                    .as_ref()
                    .and_then(|_| input.files.iter().find(eligible))
            });
        let Some(file) = path else {
            return Ok(skip(
                "No allowed file matches a finding or collaborator feedback.",
            ));
        };
        let tree = c.reader.tree(t, &t.head).await?;
        let Some(entry) = tree
            .iter()
            .find(|entry| entry.path == file.filename && entry.mode == "100644")
        else {
            return Ok(skip("Repair requires a regular non-executable file."));
        };
        let original = c.reader.blob_text(t, entry).await?;
        if analysis::sensitive(&original) || analysis::contains_test_code(&original) {
            return Ok(skip("Repair input contains restricted data or tests."));
        }
        if !self.reserve(c.job, repair).await? {
            return Ok(skip("Model budget reached or job cancelled."));
        }
        let message = feedback
            .iter()
            .filter(|(path, _)| *path == file.filename)
            .map(|(_, body)| analysis::log_excerpt(body))
            .take(3)
            .collect::<Vec<_>>();
        let proposal: Replacement = repair.json(analysis::REPAIR, json!({
            "file": file, "source": original, "diagnostic": evidence, "human_feedback": message,
            "findings": review.findings.iter().filter(|finding| finding.path == file.filename).collect::<Vec<_>>()
        }), 7_000).await?;
        if !valid_replacement(&original, &file.filename, &proposal) {
            return Ok(skip("Repair candidate exceeded acceptable change bounds."));
        }
        if !self.reserve(c.job, verifier).await? {
            return Ok(skip("Model budget reached or job cancelled."));
        }
        let verification = Self::verify(verifier, analysis::VERIFY_REPAIR, json!({
            "path": proposal.path, "before": original, "after": proposal.content, "diagnostic": evidence,
            "human_feedback": message
        })).await?;
        self.finalize_repair(&c, &proposal, verification, "source_repair")
            .await
    }

    async fn finalize_repair(
        &self,
        c: &ContextForJob<'_>,
        proposal: &Replacement,
        verification: Verification,
        repair_kind: &str,
    ) -> Result<Decision> {
        let supported = verification.safe_to_approve && verification.risk == Severity::Low;
        self.store
            .report(
                c.job,
                &json!({"path": proposal.path, "repair_explanation": proposal.explanation,
            "verification": verification, "eligible": supported, "repair_kind": repair_kind}),
            )
            .await?;
        if !supported {
            return Ok(skip("Independent verification rejected the repair."));
        }
        if c.mode != Mode::Active {
            return Ok(success("Observe recorded the repair proposal."));
        }
        let Some(app) = &self.apps.steward else {
            return Ok(skip("No dedicated steward GitHub App is configured."));
        };
        self.publish_fix(c, app, proposal).await
    }

    async fn reconcile_conflict(
        &self,
        c: ContextForJob<'_>,
        repair: &Provider,
        verifier: &Provider,
    ) -> Result<Decision> {
        let target = &c.job.spec.target;
        let head_diff = c
            .reader
            .compare(target, &c.pull.base.sha, &target.head)
            .await?;
        let ancestor = head_diff.merge_base()?;
        let base_diff = c.reader.compare(target, ancestor, &c.pull.base.sha).await?;
        let Some(file) = crate::conflict::candidate(c.policy, c.files, &base_diff.files) else {
            return Ok(skip(
                "The conflict is outside the supported single-file text case.",
            ));
        };
        let path = file.filename.as_str();
        let (ancestor, base, head) = tokio::try_join!(
            c.reader.text_at(target, path, ancestor),
            c.reader.text_at(target, path, &c.pull.base.sha),
            c.reader.text_at(target, path, &target.head),
        )?;
        let (Some(ancestor), Some(base), Some(head)) = (ancestor, base, head) else {
            return Ok(skip("Conflict inputs are missing."));
        };
        if [&ancestor, &base, &head].iter().any(|text| {
            text.len() > 8_000 || analysis::sensitive(text) || analysis::contains_test_code(text)
        }) || diffy::merge(&ancestor, &base, &head).is_ok()
        {
            return Ok(skip(
                "The exact-head conflict could not be reproduced within policy bounds.",
            ));
        }
        if !self.reserve(c.job, repair).await? {
            return Ok(skip("Model budget reached or job cancelled."));
        }
        let proposal: Replacement = repair
            .json(
                crate::conflict::RECONCILE,
                json!({"path": path, "ancestor": ancestor, "base": base, "head": head}),
                7_000,
            )
            .await?;
        if !valid_replacement(&head, path, &proposal) {
            return Ok(skip("Conflict proposal exceeded acceptable change bounds."));
        }
        let Some(merged) = crate::conflict::result(&ancestor, &base, &proposal.content) else {
            return Ok(skip(
                "The proposed repair still conflicts with the trusted base.",
            ));
        };
        if !self.reserve(c.job, verifier).await? {
            return Ok(skip("Model budget reached or job cancelled."));
        }
        let verification = Self::verify(
            verifier,
            crate::conflict::VERIFY,
            json!({
                "path": path, "ancestor": ancestor, "base": base, "head": head,
                "replacement": proposal.content, "merged": merged,
            }),
        )
        .await?;
        self.finalize_repair(&c, &proposal, verification, "text_conflict")
            .await
    }

    async fn publish_fix(
        &self,
        c: &ContextForJob<'_>,
        app: &App,
        proposal: &Replacement,
    ) -> Result<Decision> {
        let t = &c.job.spec.target;
        let writer = self
            .github
            .token(app, t, json!({"contents": "write"}))
            .await?;
        if c.reader.branch_protected(t, &c.pull.head.branch).await?
            || !self.before_write(c, "fix").await?
        {
            return Ok(skip("Repair already applied or job state changed."));
        }
        let commit = writer
            .fix(
                t,
                &c.pull.head.branch,
                &proposal.path,
                &proposal.content,
                &proposal.explanation,
            )
            .await
            .context("apply exact-head repair")?;
        self.store
            .complete_write(c.job, "fix", Some(commit.to_string()))
            .await?;
        Ok(success(
            "Committed the verified correction at the expected head.",
        ))
    }
}

struct ContextForJob<'a> {
    job: &'a Lease,
    reader: &'a Session,
    pull: &'a Pull,
    policy: &'a EffectivePolicy,
    mode: Mode,
    files: &'a [ChangedFile],
}

fn valid_replacement(original: &str, path: &str, value: &Replacement) -> bool {
    if value.path != path
        || value.content.len() > 8_000
        || value.content.trim().is_empty()
        || value.content == original
        || !safe_text(&value.explanation, 500)
        || analysis::sensitive(&value.content)
        || analysis::sensitive(&value.explanation)
        || analysis::contains_test_code(&value.content)
        || value
            .content
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\r' | '\n' | '\t'))
    {
        return false;
    }
    let before: Vec<_> = original.lines().collect();
    let after: Vec<_> = value.content.lines().collect();
    let prefix = before
        .iter()
        .zip(&after)
        .take_while(|(left, right)| left == right)
        .count();
    let suffix = before[prefix..]
        .iter()
        .rev()
        .zip(after[prefix..].iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    (before.len() + after.len() - 2 * (prefix + suffix)) <= 80
}
