use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use ship_core::{Intent, JobSpec, Sha, Target};

pub fn signature_valid(secret: &[u8], body: &[u8], header: &str) -> bool {
    let Some(hash) = header.strip_prefix("sha256=") else {
        return false;
    };
    let mut bytes = [0; 32];
    if hex::decode_to_slice(hash, &mut bytes).is_err() {
        return false;
    }
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&bytes).is_ok()
}

pub fn digest(body: &[u8]) -> String {
    hex::encode(Sha256::digest(body))
}

#[derive(Deserialize)]
struct User {
    login: String,
    id: u64,
    #[serde(rename = "type")]
    kind: String,
}
#[derive(Deserialize)]
struct Repository {
    id: i64,
    name: String,
    owner: Owner,
}
#[derive(Deserialize)]
struct Owner {
    login: String,
}
#[derive(Deserialize)]
struct Installation {
    id: i64,
}
#[derive(Deserialize)]
struct Head {
    sha: Sha,
}
#[derive(Deserialize)]
struct Pull {
    number: u64,
    head: Head,
}
#[derive(Deserialize)]
struct Issue {
    number: u64,
    pull_request: Option<serde_json::Value>,
}
#[derive(Deserialize)]
struct Comment {
    id: u64,
    body: String,
    user: User,
}
#[derive(Deserialize)]
struct Check {
    head_sha: Sha,
    name: String,
    conclusion: Option<String>,
    pull_requests: Vec<Pull>,
    app: Option<CheckSource>,
}
#[derive(Deserialize)]
struct CheckSource {
    id: i64,
}
#[derive(Deserialize)]
struct Payload {
    action: String,
    installation: Installation,
    repository: Repository,
    pull_request: Option<Pull>,
    issue: Option<Issue>,
    comment: Option<Comment>,
    check_run: Option<Check>,
}

pub fn event(kind: &str, body: &[u8]) -> Result<Option<JobSpec>, serde_json::Error> {
    if !matches!(kind, "pull_request" | "issue_comment" | "check_run") {
        return Ok(None);
    }
    let payload: Payload = serde_json::from_slice(body)?;
    let Some((pr, head, intent, actor, comment_id, check)) = (match kind {
        "pull_request"
            if matches!(
                payload.action.as_str(),
                "opened" | "reopened" | "synchronize" | "ready_for_review"
            ) =>
        {
            payload
                .pull_request
                .map(|pr| (pr.number, pr.head.sha, Intent::Review, None, None, None))
        }
        "issue_comment" if payload.action == "created" => payload
            .issue
            .zip(payload.comment)
            .filter(|(issue, comment)| issue.pull_request.is_some() && comment.user.kind == "User")
            .and_then(|(issue, comment)| {
                let (intent, head) = Intent::command(&comment.body)?;
                Some((
                    issue.number,
                    head,
                    intent,
                    Some(comment.user),
                    Some(comment.id),
                    None,
                ))
            }),
        "check_run" if payload.action == "completed" => payload.check_run.and_then(|check| {
            let [pr] = check.pull_requests.as_slice() else {
                return None;
            };
            let intent = match check.conclusion.as_deref() {
                Some("success") => Intent::Approve,
                Some("failure") => Intent::Fix,
                _ => return None,
            };
            let app_id = check.app?.id;
            if app_id <= 0
                || pr.head.sha != check.head_sha
                || !ship_core::safe_text(&check.name, 120)
            {
                return None;
            }
            Some((
                pr.number,
                check.head_sha,
                intent,
                None,
                None,
                Some((check.name, app_id)),
            ))
        }),
        _ => None,
    }) else {
        return Ok(None);
    };
    let spec = JobSpec {
        target: Target {
            repository_id: payload.repository.id,
            installation_id: payload.installation.id,
            owner: payload.repository.owner.login,
            repo: payload.repository.name,
            pr,
            head,
        },
        intent,
        actor: actor.as_ref().map(|user| user.login.clone()),
        actor_id: actor.map(|user| user.id),
        comment_id,
        failed_check: check
            .as_ref()
            .filter(|_| intent == Intent::Fix)
            .map(|(name, _)| name.clone()),
        passed_check: check
            .as_ref()
            .filter(|_| intent == Intent::Approve)
            .map(|(name, _)| name.clone()),
        check_app_id: check.map(|(_, id)| id),
    };
    Ok(spec.target.valid().then_some(spec))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_test_vector() {
        let key = b"It's a Secret to Everybody";
        let body = b"Hello, World!";
        let good = "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";
        assert!(signature_valid(key, body, good));
        assert!(!signature_valid(key, b"Hello World!", good));
        assert!(!signature_valid(key, body, "sha1=12"));
    }
}
