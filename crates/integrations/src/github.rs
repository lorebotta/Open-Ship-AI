use crate::model::{bounded_body, bounded_json};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use reqwest::{Client, Method, RequestBuilder, StatusCode, Url};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use ship_core::{ChangedFile, Intent, Review, Sha, Target};
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const API: &str = "https://api.github.com/";
const STEWARD_PREFIX: &str = "Open Ship Steward: ";
const MAX_RESPONSE: usize = 4_000_000;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    pub app_id: u64,
    pub installation_id: i64,
    pub private_key_file: String,
    pub bot_login: String,
}

#[derive(Clone)]
pub struct App {
    pub config: AppConfig,
    key: Arc<EncodingKey>,
}

impl App {
    pub async fn load(config: AppConfig) -> Result<Self> {
        ensure!(
            config.app_id > 0
                && config.installation_id > 0
                && config.bot_login.ends_with("[bot]")
                && config.bot_login.len() <= 70,
            "invalid GitHub App identity"
        );
        let pem = tokio::fs::read(&config.private_key_file)
            .await
            .context("read GitHub App key")?;
        let key = EncodingKey::from_rsa_pem(&pem).context("load GitHub App RSA key")?;
        Ok(Self {
            config,
            key: Arc::new(key),
        })
    }
}

#[derive(Clone)]
pub struct GitHub {
    client: Client,
    root: Url,
}

#[derive(Clone)]
pub struct Session {
    github: GitHub,
    token: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct User {
    pub login: String,
    pub id: u64,
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Repository {
    pub id: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Ref {
    pub sha: Sha,
    #[serde(rename = "ref")]
    pub branch: String,
    pub repo: Option<Repository>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Pull {
    pub state: String,
    pub draft: bool,
    pub title: String,
    pub head: Ref,
    pub base: Ref,
    pub user: User,
    pub changed_files: usize,
    pub additions: u64,
    pub deletions: u64,
    pub mergeable: Option<bool>,
    pub mergeable_state: Option<String>,
}

impl Pull {
    pub fn current(&self, target: &Target) -> bool {
        self.state == "open"
            && self.head.sha == target.head
            && self
                .base
                .repo
                .as_ref()
                .is_some_and(|repo| repo.id == target.repository_id)
    }

    pub fn same_repository(&self, target: &Target) -> bool {
        self.head
            .repo
            .as_ref()
            .is_some_and(|repo| repo.id == target.repository_id)
    }
}

#[derive(Debug, Deserialize)]
pub struct Check {
    pub id: u64,
    pub name: String,
    pub head_sha: Sha,
    pub status: String,
    pub conclusion: Option<String>,
    pub app: Option<CheckApp>,
    pub output: Option<CheckOutput>,
    pub details_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CheckApp {
    pub id: i64,
    pub slug: String,
}

#[derive(Debug, Deserialize)]
pub struct CheckOutput {
    pub title: Option<String>,
    pub summary: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SubmittedReview {
    user: Option<User>,
    state: String,
    commit_id: Option<Sha>,
}

#[derive(Debug, Deserialize)]
struct CommitUser {
    login: String,
}

#[derive(Debug, Deserialize)]
struct CommitInfo {
    message: String,
}

#[derive(Debug, Deserialize)]
struct Commit {
    author: Option<CommitUser>,
    committer: Option<CommitUser>,
    commit: CommitInfo,
}

#[derive(Debug, Deserialize)]
struct GitCommit {
    tree: GitObject,
}

#[derive(Debug, Deserialize)]
struct GitObject {
    sha: Sha,
}

#[derive(Debug, Deserialize)]
pub struct Comparison {
    pub files: Vec<ChangedFile>,
    merge_base_commit: Option<GitObject>,
}

impl Comparison {
    pub fn merge_base(&self) -> Result<&Sha> {
        Ok(&self
            .merge_base_commit
            .as_ref()
            .context("missing GitHub merge base")?
            .sha)
    }
}

#[derive(Debug, Deserialize)]
pub struct TreeEntry {
    pub path: String,
    pub mode: String,
    pub sha: Sha,
}

#[derive(Debug, Deserialize)]
struct Tree {
    tree: Vec<TreeEntry>,
    truncated: bool,
}

#[derive(Debug, Deserialize)]
struct Blob {
    sha: Sha,
    encoding: String,
    content: String,
    size: usize,
}

#[derive(Debug, Deserialize)]
struct Access {
    permission: String,
    user: User,
}

#[derive(Debug, Deserialize)]
struct Comment {
    body: String,
    user: User,
    issue_url: String,
}

#[derive(Debug, Deserialize)]
struct Branch {
    protected: bool,
}

impl GitHub {
    pub fn new() -> Result<Self> {
        Self::with_root(Url::parse(API)?)
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn test_loopback(addr: std::net::SocketAddr) -> Result<Self> {
        ensure!(addr.ip().is_loopback(), "test API must use loopback");
        Self::with_root(Url::parse(&format!("http://{addr}/"))?)
    }

    fn with_root(root: Url) -> Result<Self> {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("open-ship-ai/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(18))
            .build()?;
        Ok(Self { client, root })
    }

    fn url(&self, path: &[&str]) -> Url {
        let mut url = self.root.clone();
        url.path_segments_mut()
            .expect("GitHub API has a hierarchical URL")
            .pop_if_empty()
            .extend(path);
        url
    }

    pub async fn token(&self, app: &App, target: &Target, permissions: Value) -> Result<Session> {
        #[derive(Serialize)]
        struct Claims {
            iat: u64,
            exp: u64,
            iss: String,
        }
        #[derive(Deserialize)]
        struct Grant {
            token: String,
        }
        ensure!(target.valid(), "invalid GitHub target");
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let jwt = encode(
            &Header::new(Algorithm::RS256),
            &Claims {
                iat: now.saturating_sub(30),
                exp: now + 90,
                iss: app.config.app_id.to_string(),
            },
            &app.key,
        )?;
        let install = app.config.installation_id.to_string();
        let request = self
            .client
            .post(self.url(&["app", "installations", &install, "access_tokens"]))
            .bearer_auth(jwt)
            .json(&json!({
                "repository_ids": [target.repository_id], "permissions": permissions
            }));
        let grant: Grant = bounded_json(send(request).await?, 16_384, "GitHub").await?;
        Ok(Session {
            github: self.clone(),
            token: grant.token,
        })
    }

    pub fn from_actions_token(&self, token: String) -> Session {
        Session {
            github: self.clone(),
            token,
        }
    }
}

async fn send(request: RequestBuilder) -> Result<reqwest::Response> {
    request
        .header("accept", "application/vnd.github+json")
        .header("x-github-api-version", "2026-03-10")
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("GitHub request failed"))
}

impl Session {
    fn repo_url(&self, t: &Target, path: &[&str]) -> Url {
        let mut url = self.github.url(&["repos", &t.owner, &t.repo]);
        url.path_segments_mut()
            .expect("GitHub API URL")
            .extend(path);
        url
    }

    fn request(&self, method: Method, url: Url) -> RequestBuilder {
        self.github
            .client
            .request(method, url)
            .bearer_auth(&self.token)
    }

    async fn get<T: DeserializeOwned>(&self, url: Url) -> Result<T> {
        bounded_json(
            send(self.request(Method::GET, url)).await?,
            MAX_RESPONSE,
            "GitHub",
        )
        .await
    }

    async fn page<T: DeserializeOwned>(&self, mut url: Url) -> Result<T> {
        url.query_pairs_mut().append_pair("per_page", "100");
        let response = send(self.request(Method::GET, url)).await?;
        ensure!(
            !response
                .headers()
                .get_all("link")
                .iter()
                .any(|h| h.to_str().is_ok_and(|value| value.contains("rel=\"next\""))),
            "GitHub data exceeds pagination bounds"
        );
        bounded_json(response, MAX_RESPONSE, "GitHub").await
    }

    pub async fn pull(&self, t: &Target) -> Result<Pull> {
        self.get(self.repo_url(t, &["pulls", &t.pr.to_string()]))
            .await
    }

    pub async fn files(&self, t: &Target, pull: &Pull) -> Result<Vec<ChangedFile>> {
        let result = self.compare(t, &pull.base.sha, &pull.head.sha).await?;
        ensure!(
            result.files.len() == pull.changed_files,
            "GitHub did not return the complete PR file list"
        );
        Ok(result.files)
    }

    pub async fn compare(&self, t: &Target, left: &Sha, right: &Sha) -> Result<Comparison> {
        let revision = format!("{left}...{right}");
        let mut url = self.repo_url(t, &["compare", &revision]);
        url.query_pairs_mut().append_pair("per_page", "1");
        let result: Comparison = self.get(url).await?;
        ensure!(
            result.files.len() < 300,
            "GitHub comparison reached its file limit"
        );
        Ok(result)
    }

    pub async fn text_at(&self, t: &Target, path: &str, sha: &Sha) -> Result<Option<String>> {
        let commit: GitCommit = self
            .get(self.repo_url(t, &["git", "commits", &sha.to_string()]))
            .await?;
        let mut directory = commit.tree.sha;
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            let tree: Tree = self
                .get(self.repo_url(t, &["git", "trees", &directory.to_string()]))
                .await?;
            ensure!(!tree.truncated, "incomplete trusted policy tree");
            let Some(entry) = tree.tree.into_iter().find(|item| item.path == part) else {
                return Ok(None);
            };
            if parts.peek().is_none() {
                return self.read_blob(t, &entry, 16_384).await.map(Some);
            }
            ensure!(
                entry.mode == "040000",
                "policy parent is not a Git directory"
            );
            directory = entry.sha;
        }
        Ok(None)
    }

    pub async fn tree(&self, t: &Target, sha: &Sha) -> Result<Vec<TreeEntry>> {
        let commit: GitCommit = self
            .get(self.repo_url(t, &["git", "commits", &sha.to_string()]))
            .await?;
        let mut url = self.repo_url(t, &["git", "trees", &commit.tree.sha.to_string()]);
        url.query_pairs_mut().append_pair("recursive", "1");
        let result: Tree = self.get(url).await?;
        ensure!(!result.truncated, "GitHub tree is incomplete");
        Ok(result.tree)
    }

    pub async fn blob_text(&self, t: &Target, entry: &TreeEntry) -> Result<String> {
        self.read_blob(t, entry, 8_000).await
    }

    async fn read_blob(&self, t: &Target, entry: &TreeEntry, limit: usize) -> Result<String> {
        ensure!(
            entry.mode == "100644",
            "file is not a regular non-executable blob"
        );
        let blob: Blob = self
            .get(self.repo_url(t, &["git", "blobs", &entry.sha.to_string()]))
            .await?;
        ensure!(
            blob.sha == entry.sha && blob.encoding == "base64" && blob.size <= limit,
            "Git blob exceeds file bounds"
        );
        decode(&blob.content, blob.size)
    }

    pub async fn authorized(&self, t: &Target, login: &str, id: u64) -> Result<bool> {
        if !valid_login(login) {
            return Ok(false);
        }
        let url = self.repo_url(t, &["collaborators", login, "permission"]);
        let response = send(self.request(Method::GET, url)).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        let result: Access = bounded_json(response, 16_384, "GitHub").await?;
        Ok(
            matches!(result.permission.as_str(), "write" | "admin" | "maintain")
                && result.user.id == id
                && result.user.login.eq_ignore_ascii_case(login)
                && result.user.kind == "User",
        )
    }

    pub async fn command_is_live(
        &self,
        t: &Target,
        id: u64,
        actor_id: u64,
        intent: Intent,
    ) -> Result<bool> {
        let response = send(self.request(
            Method::GET,
            self.repo_url(t, &["issues", "comments", &id.to_string()]),
        ))
        .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        let comment: Comment = bounded_json(response, 65_536, "GitHub").await?;
        Ok(comment.user.id == actor_id
            && comment.user.kind == "User"
            && comment
                .issue_url
                .eq_ignore_ascii_case(self.repo_url(t, &["issues", &t.pr.to_string()]).as_str())
            && Intent::command(&comment.body) == Some((intent, t.head.clone())))
    }

    pub async fn branch_protected(&self, t: &Target, branch: &str) -> Result<bool> {
        let branch: Branch = self.get(self.repo_url(t, &["branches", branch])).await?;
        Ok(branch.protected)
    }

    pub async fn checks(&self, t: &Target) -> Result<Vec<Check>> {
        #[derive(Deserialize)]
        struct Checks {
            total_count: usize,
            check_runs: Vec<Check>,
        }
        let mut url = self.repo_url(t, &["commits", &t.head.to_string(), "check-runs"]);
        // Evaluate all reruns to reject ambiguity when multiple results share an ID ordering.
        url.query_pairs_mut().append_pair("filter", "all");
        let data: Checks = self.page(url).await?;
        ensure!(
            data.total_count == data.check_runs.len(),
            "GitHub check list is incomplete"
        );
        Ok(data.check_runs)
    }

    pub async fn human_reviews(&self, t: &Target, pr_author: u64) -> Result<(usize, bool)> {
        let reviews: Vec<SubmittedReview> = self
            .page(self.repo_url(t, &["pulls", &t.pr.to_string(), "reviews"]))
            .await?;
        let mut latest = BTreeMap::new();
        for review in reviews {
            let Some(user) = review.user else {
                continue;
            };
            if user.kind == "User"
                && user.id != pr_author
                && matches!(
                    review.state.as_str(),
                    "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED"
                )
            {
                latest.insert(user.id, (user, review.state, review.commit_id));
            }
        }
        let mut approved = 0;
        let mut blocked = false;
        for (_, (user, state, sha)) in latest {
            let exact_approval = state == "APPROVED" && sha.as_ref() == Some(&t.head);
            if (exact_approval || state == "CHANGES_REQUESTED")
                && self.authorized(t, &user.login, user.id).await?
            {
                approved += usize::from(exact_approval);
                blocked |= state == "CHANGES_REQUESTED";
            }
        }
        Ok((approved, blocked))
    }

    pub async fn human_feedback(
        &self,
        t: &Target,
        actor_id: Option<u64>,
    ) -> Result<Vec<(String, String)>> {
        #[derive(Deserialize)]
        struct Feedback {
            user: Option<User>,
            commit_id: Sha,
            path: String,
            body: String,
        }
        if actor_id.is_none() {
            return Ok(vec![]);
        }
        let comments: Vec<Feedback> = self
            .page(self.repo_url(t, &["pulls", &t.pr.to_string(), "comments"]))
            .await?;
        Ok(comments
            .into_iter()
            .rev()
            .filter(|item| {
                item.commit_id == t.head
                    && item
                        .user
                        .as_ref()
                        .is_some_and(|user| user.kind == "User" && Some(user.id) == actor_id)
            })
            .take(8)
            .map(|item| (item.path, item.body))
            .collect())
    }

    pub async fn has_steward_commit(&self, t: &Target, bot: &str) -> Result<bool> {
        let values: Vec<Commit> = self
            .page(self.repo_url(t, &["pulls", &t.pr.to_string(), "commits"]))
            .await?;
        ensure!(!values.is_empty(), "missing PR commit provenance");
        Ok(values.into_iter().any(|item| {
            item.author
                .iter()
                .chain(item.committer.iter())
                .any(|user| user.login.eq_ignore_ascii_case(bot))
                || item.commit.message.starts_with(STEWARD_PREFIX)
        }))
    }

    pub async fn publish_review(&self, t: &Target, review: &Review) -> Result<()> {
        let comments: Vec<Value> = review.findings.iter().map(|finding| json!({
            "path": finding.path, "line": finding.line, "side": "RIGHT",
            "body": format!("**{:?}**  {}", finding.severity, inert_markdown(&finding.message))
        })).collect();
        let body = format!("**Open Ship AI**\n\n{}", inert_markdown(&review.summary));
        self.submit_review(
            t,
            json!({
                "commit_id": t.head, "event": "COMMENT", "body": body, "comments": comments
            }),
        )
        .await
    }

    pub async fn approve(&self, t: &Target) -> Result<()> {
        self.submit_review(
            t,
            json!({"commit_id": t.head, "event": "APPROVE",
            "body": "Open Ship AI applied the configured approval policy at this commit."}),
        )
        .await
    }

    async fn submit_review(&self, t: &Target, body: Value) -> Result<()> {
        let url = self.repo_url(t, &["pulls", &t.pr.to_string(), "reviews"]);
        let reply: Value = bounded_json(
            send(self.request(Method::POST, url).json(&body)).await?,
            MAX_RESPONSE,
            "GitHub",
        )
        .await?;
        ensure!(
            reply["id"].as_u64().is_some() && reply["commit_id"] == body["commit_id"],
            "GitHub did not confirm review for expected commit"
        );
        Ok(())
    }

    pub async fn check_report(&self, t: &Target, review: &Review) -> Result<()> {
        let url = self.repo_url(t, &["check-runs"]);
        let body = json!({
            "name": "Open Ship AI / Review", "head_sha": t.head, "status": "completed",
            "conclusion": "neutral", "output": {"title": "Open Ship AI review",
                "summary": inert_markdown(&review.summary)}
        });
        let reply: Value = bounded_json(
            send(self.request(Method::POST, url).json(&body)).await?,
            MAX_RESPONSE,
            "GitHub",
        )
        .await?;
        ensure!(
            reply["id"].as_u64().is_some() && reply["head_sha"] == body["head_sha"],
            "GitHub did not confirm check run for expected commit"
        );
        Ok(())
    }

    pub async fn fix(
        &self,
        t: &Target,
        branch: &str,
        path: &str,
        content: &str,
        explanation: &str,
    ) -> Result<Sha> {
        let query = "mutation($input: CreateCommitOnBranchInput!) {
            createCommitOnBranch(input: $input) { commit { oid } }
        }";
        let body = json!({"query": query, "variables": {"input": {
            "branch": {"repositoryNameWithOwner": format!("{}/{}", t.owner, t.repo), "branchName": branch},
            "expectedHeadOid": t.head,
            "message": {"headline": format!("{STEWARD_PREFIX}repair {}", t.pr), "body": explanation},
            "fileChanges": {"additions": [{"path": path, "contents": STANDARD.encode(content)}]}
        }}});
        let reply: Value = bounded_json(
            send(
                self.request(Method::POST, self.github.url(&["graphql"]))
                    .json(&body),
            )
            .await?,
            MAX_RESPONSE,
            "GitHub",
        )
        .await?;
        ensure!(
            reply.get("errors").is_none(),
            "GitHub rejected the guarded steward commit"
        );
        let sha = reply
            .pointer("/data/createCommitOnBranch/commit/oid")
            .and_then(Value::as_str)
            .context("GitHub did not confirm guarded commit")?;
        Sha::try_from(sha.to_owned()).map_err(anyhow::Error::msg)
    }

    pub async fn merge(&self, t: &Target) -> Result<Sha> {
        let url = self.repo_url(t, &["pulls", &t.pr.to_string(), "merge"]);
        let reply: Value = bounded_json(
            send(self.request(Method::PUT, url).json(&json!({
                "sha": t.head, "merge_method": "squash"
            })))
            .await?,
            16_384,
            "GitHub",
        )
        .await?;
        ensure!(reply["merged"] == true, "GitHub did not confirm merge");
        let sha = reply["sha"]
            .as_str()
            .context("GitHub did not return merge commit SHA")?;
        Sha::try_from(sha.to_owned()).map_err(anyhow::Error::msg)
    }
}

fn valid_login(login: &str) -> bool {
    !login.is_empty()
        && login.len() <= 39
        && login
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn decode(base64: &str, size: usize) -> Result<String> {
    let clean: String = base64
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    let bytes = STANDARD.decode(clean).context("invalid GitHub base64")?;
    ensure!(
        bytes.len() == size && !bytes.contains(&0),
        "unexpected Git object contents"
    );
    String::from_utf8(bytes).context("Git object is not UTF-8")
}

fn inert_markdown(text: &str) -> String {
    let reserved = "\\`*_{}[]<>()#+-.!|@~:/";
    let mut safe = String::new();
    for c in text.chars() {
        if reserved.contains(c) {
            safe.push('\\');
        }
        safe.push(c);
    }
    safe
}

pub fn required_checks(
    head: &Sha,
    checks: &[Check],
    required: &[ship_core::RequiredCheck],
) -> bool {
    !required.is_empty()
        && required.iter().all(|requirement| {
            latest_check(head, checks, requirement).is_some_and(|check| {
                check.status == "completed" && check.conclusion.as_deref() == Some("success")
            })
        })
}

pub fn latest_check<'a>(
    head: &Sha,
    checks: &'a [Check],
    requirement: &ship_core::RequiredCheck,
) -> Option<&'a Check> {
    checks
        .iter()
        .filter(|item| {
            item.name == requirement.name
                && &item.head_sha == head
                && item
                    .app
                    .as_ref()
                    .is_some_and(|app| app.id == requirement.app_id)
        })
        .max_by_key(|item| item.id)
}

pub fn regular_changed_files(tree: &[TreeEntry], files: &[ChangedFile]) -> bool {
    let regular: HashSet<&str> = tree
        .iter()
        .filter(|file| file.mode == "100644")
        .map(|file| file.path.as_str())
        .collect();
    files
        .iter()
        .all(|file| regular.contains(file.filename.as_str()))
}

pub fn confirm_fixed_snapshot(previous: &Pull, current: &Pull, target: &Target) -> Result<()> {
    if !current.current(target)
        || current.draft
        || previous.base.sha != current.base.sha
        || previous.base.branch != current.base.branch
        || previous.head.branch != current.head.branch
        || previous.head.repo.as_ref().map(|repo| repo.id)
            != current.head.repo.as_ref().map(|repo| repo.id)
        || previous.user.id != current.user.id
    {
        bail!("PR state changed during the job");
    }
    Ok(())
}

pub async fn read_actions_log(
    t: &Target,
    check: &Check,
    reader: &Session,
) -> Result<Option<String>> {
    let Some(app) = &check.app else {
        return Ok(None);
    };
    if app.slug != "github-actions" {
        return Ok(None);
    }
    let Some(url) = check
        .details_url
        .as_ref()
        .and_then(|url| Url::parse(url).ok())
    else {
        return Ok(None);
    };
    if url.scheme() != "https" || url.host_str() != Some("github.com") {
        return Ok(None);
    }
    let Some(path) = url.path_segments().map(Iterator::collect::<Vec<_>>) else {
        return Ok(None);
    };
    let [owner, repo, "actions", "runs", run, "job", job] = path.as_slice() else {
        return Ok(None);
    };
    if !owner.eq_ignore_ascii_case(&t.owner)
        || !repo.eq_ignore_ascii_case(&t.repo)
        || run.parse::<u64>().is_err()
        || job.parse::<u64>().is_err()
    {
        return Ok(None);
    }
    #[derive(Deserialize)]
    struct ActionJob {
        head_sha: Sha,
        name: String,
        check_run_url: String,
    }
    let item: ActionJob = reader
        .get(reader.repo_url(t, &["actions", "jobs", job]))
        .await?;
    if item.head_sha != t.head
        || item.name != check.name
        || item.check_run_url
            != reader
                .repo_url(t, &["check-runs", &check.id.to_string()])
                .as_str()
    {
        return Ok(None);
    }
    let response = send(reader.request(
        Method::GET,
        reader.repo_url(t, &["actions", "jobs", job, "logs"]),
    ))
    .await?;
    let response = if response.status() == StatusCode::FOUND {
        let Some(redirect) = response
            .headers()
            .get("location")
            .and_then(|h| h.to_str().ok())
            .and_then(|url| Url::parse(url).ok())
        else {
            return Ok(None);
        };
        if redirect.scheme() != "https"
            || !redirect.username().is_empty()
            || redirect.password().is_some()
            || !redirect.host_str().is_some_and(|host| {
                host.ends_with(".blob.core.windows.net")
                    || host.ends_with(".actions.githubusercontent.com")
                    || host.ends_with(".blob.storage.github.net")
            })
        {
            return Ok(None);
        }
        reader
            .github
            .client
            .get(redirect)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Actions log fetch failed"))?
    } else {
        response
    };
    let bytes = bounded_body(response, 512_000, "Actions").await?;
    let tail = &bytes[bytes.len().saturating_sub(6_000)..];
    Ok(Some(String::from_utf8_lossy(tail).into_owned()))
}
