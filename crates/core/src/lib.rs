mod policy;
pub use policy::*;

use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fmt};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Sha(String);

impl TryFrom<String> for Sha {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
            Ok(Self(value.to_ascii_lowercase()))
        } else {
            Err("expected a full GitHub commit SHA")
        }
    }
}

impl From<Sha> for String {
    fn from(value: Sha) -> Self {
        value.0
    }
}

impl fmt::Display for Sha {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Intent {
    Review,
    Fix,
    Approve,
    Ship,
    Cancel,
}

impl Intent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Review => "review",
            Self::Fix => "fix",
            Self::Approve => "approve",
            Self::Ship => "ship",
            Self::Cancel => "cancel",
        }
    }

    pub fn command(body: &str) -> Option<(Self, Sha)> {
        if body.contains(['\r', '\n']) {
            return None;
        }
        let mut words = body.split_ascii_whitespace();
        if words.next()? != "/open-ship" {
            return None;
        }
        let intent = match words.next()? {
            "review" => Self::Review,
            "fix" => Self::Fix,
            "approve" => Self::Approve,
            "ship" => Self::Ship,
            "cancel" => Self::Cancel,
            _ => return None,
        };
        let sha = Sha::try_from(words.next()?.to_owned()).ok()?;
        words.next().is_none().then_some((intent, sha))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Target {
    pub repository_id: i64,
    pub installation_id: i64,
    pub owner: String,
    pub repo: String,
    pub pr: u64,
    pub head: Sha,
}

impl Target {
    pub fn valid(&self) -> bool {
        fn name(value: &str) -> bool {
            !value.is_empty()
                && value.len() <= 100
                && !matches!(value, "." | "..")
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        }
        self.repository_id > 0
            && self.installation_id > 0
            && self.pr > 0
            && name(&self.owner)
            && name(&self.repo)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobSpec {
    pub target: Target,
    pub intent: Intent,
    /// Presence requires a live permission check. GitHub event author association is not authorization.
    pub actor: Option<String>,
    pub actor_id: Option<u64>,
    pub comment_id: Option<u64>,
    pub failed_check: Option<String>,
    pub passed_check: Option<String>,
    pub check_app_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangedFile {
    pub filename: String,
    pub status: String,
    pub additions: u64,
    pub deletions: u64,
    pub patch: Option<String>,
    pub previous_filename: Option<String>,
}

impl ChangedFile {
    pub fn right_lines(&self) -> BTreeSet<u32> {
        let mut lines = BTreeSet::new();
        let mut next = None::<u32>;
        for line in self.patch.as_deref().unwrap_or_default().lines() {
            if let Some(hunk) = line.strip_prefix("@@ -") {
                next = hunk
                    .split_once(" +")
                    .and_then(|(_, right)| right.split([',', ' ']).next()?.parse().ok());
            } else if let Some(number) = next {
                match line.as_bytes().first() {
                    Some(b'+') => {
                        lines.insert(number);
                        next = number.checked_add(1);
                    }
                    Some(b' ') => next = number.checked_add(1),
                    Some(b'-' | b'\\') => {}
                    _ => next = None,
                }
            }
        }
        lines
    }

    pub fn complete_text_patch(&self) -> bool {
        self.patch.as_ref().is_some_and(|patch| {
            let mut additions = 0;
            let mut deletions = 0;
            let mut in_hunk = false;
            for line in patch.lines() {
                if line.starts_with("@@ -") {
                    in_hunk = true;
                } else if in_hunk && line.starts_with('+') {
                    additions += 1;
                } else if in_hunk && line.starts_with('-') {
                    deletions += 1;
                }
            }
            in_hunk && additions == self.additions && deletions == self.deletions
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Low,
    Medium,
    High,
    Critical,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    pub path: String,
    pub line: u32,
    pub severity: Severity,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub summary: String,
    pub findings: Vec<Finding>,
}

impl Review {
    pub fn validate(&self, files: &[ChangedFile]) -> bool {
        safe_text(&self.summary, 1_200)
            && self.findings.len() <= 16
            && self.findings.iter().all(|finding| {
                safe_text(&finding.message, 900)
                    && files.iter().any(|file| {
                        file.filename == finding.path && file.right_lines().contains(&finding.line)
                    })
            })
    }
}

pub fn safe_text(text: &str, maximum: usize) -> bool {
    !text.trim().is_empty() && text.len() <= maximum && !text.chars().any(char::is_control)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Verification {
    pub risk: Severity,
    pub safe_to_approve: bool,
    pub rationale: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Replacement {
    pub path: String,
    pub content: String,
    pub explanation: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_command() {
        let sha = "a".repeat(40);
        assert_eq!(
            Intent::command(&format!("/open-ship ship {sha}"))
                .unwrap()
                .0,
            Intent::Ship
        );
        assert!(Intent::command(&format!("> /open-ship ship {sha}")).is_none());
        assert!(Intent::command(&format!("/open-ship ship {sha}\n")).is_none());
        assert!(Intent::command("/open-ship ship deadbeef").is_none());
    }

    #[test]
    fn only_added_lines_are_anchors() {
        let file = ChangedFile {
            filename: "src/lib.rs".into(),
            status: "modified".into(),
            additions: 2,
            deletions: 1,
            patch: Some("@@ -4,3 +4,4 @@\n old\n-removed\n+replacement\n unchanged\n+new".into()),
            previous_filename: None,
        };
        assert_eq!(file.right_lines(), [5, 7].into_iter().collect());
        assert!(file.complete_text_patch());
        assert!(
            !ChangedFile {
                additions: 3,
                ..file
            }
            .complete_text_patch()
        );
    }
}
