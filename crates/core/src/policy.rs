use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const POLICY_PATH: &str = ".github/open-ship.toml";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Observe,
    Review,
    Active,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    pub mode: Mode,
    pub review_on_push: bool,
    pub verify_reviews: bool,
    pub allow_forks: bool,
    pub allow_approval: bool,
    pub approve_on_check_success: bool,
    pub allow_ship: bool,
    pub allow_fix: bool,
    pub fix_on_failed_check: bool,
    pub resolve_text_conflicts: bool,
    pub protected_paths: Vec<String>,
    pub approval_paths: Vec<String>,
    pub repair_paths: Vec<String>,
    pub checks: Vec<RequiredCheck>,
    pub min_human_approvals: usize,
    pub max_files: usize,
    pub max_changed_lines: u64,
    pub max_repairs: u32,
    pub criteria: String,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            mode: Mode::Observe,
            review_on_push: true,
            verify_reviews: false,
            allow_forks: false,
            allow_approval: false,
            approve_on_check_success: false,
            allow_ship: false,
            allow_fix: false,
            fix_on_failed_check: false,
            resolve_text_conflicts: false,
            protected_paths: vec![],
            approval_paths: vec![],
            repair_paths: vec![],
            checks: vec![],
            min_human_approvals: 1,
            max_files: 30,
            max_changed_lines: 800,
            max_repairs: 1,
            criteria: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RequiredCheck {
    pub name: String,
    pub app_id: i64,
}

#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error("invalid policy syntax")]
    Syntax(#[from] toml::de::Error),
    #[error("invalid policy glob")]
    Glob(#[from] globset::Error),
    #[error("policy values fall outside permitted limits")]
    Bounds,
}

const PROTECTED: &[&str] = &[
    ".*/**",
    "**/.*/**",
    "**/.*",
    "**/tests/**",
    "**/test/**",
    "**/spec/**",
    "**/__tests__/**",
    "**/__snapshots__/**",
    "**/fixtures/**",
    "**/specs/**",
    "**/*test*.*",
    "**/*spec*.*",
    "**/*fixture*.*",
    "**/*snapshot*.*",
    "**/scripts/**",
    "**/ci/**",
    "**/config/**",
    "**/infra/**",
    "**/deploy/**",
    "**/*lock*",
    "**/*config*",
    "**/*secret*",
    "**/*credential*",
    "**/*policy*",
    "**/cargo.toml",
    "**/package.json",
    "**/pyproject.toml",
    "**/go.mod",
    "**/requirements*.txt",
    "**/makefile",
    "**/dockerfile*",
    "**/compose*.yml",
    "**/compose*.yaml",
    "**/build.rs",
    "**/codeowners",
    "**/agents.md",
    "**/*.pem",
    "**/*.key",
    "**/*.p12",
    "**/*.crt",
    "**/*.env",
    "**/*.tf",
    "**/*.yaml",
    "**/*.yml",
    "**/*.toml",
    "**/*.ini",
];

pub struct EffectivePolicy {
    pub rules: Policy,
    protected: GlobSet,
    approval: GlobSet,
    repair: GlobSet,
}

impl EffectivePolicy {
    pub fn parse(text: Option<&str>) -> Result<Self, PolicyError> {
        let rules: Policy = match text {
            Some(text) => toml::from_str(text)?,
            None => Policy::default(),
        };
        if !(1..=100).contains(&rules.max_files)
            || !(1..=5_000).contains(&rules.max_changed_lines)
            || rules.max_repairs > 5
            || rules.criteria.len() > 4_000
            || rules.min_human_approvals > 20
            || rules.checks.len() > 20
            || rules
                .checks
                .iter()
                .any(|check| check.app_id <= 0 || !crate::safe_text(&check.name, 120))
            || rules
                .checks
                .iter()
                .map(|check| (&check.name, check.app_id))
                .collect::<BTreeSet<_>>()
                .len()
                != rules.checks.len()
            || rules.fix_on_failed_check && (!rules.allow_fix || rules.checks.is_empty())
            || rules.resolve_text_conflicts && !rules.allow_fix
            || rules.approve_on_check_success && !rules.allow_approval
            || rules.allow_fix && (rules.repair_paths.is_empty() || rules.max_repairs == 0)
            || (rules.allow_approval || rules.allow_ship)
                && (rules.approval_paths.is_empty() || rules.checks.is_empty())
        {
            return Err(PolicyError::Bounds);
        }
        fn compile<'a>(
            patterns: impl IntoIterator<Item = &'a str>,
        ) -> Result<GlobSet, PolicyError> {
            let mut builder = GlobSetBuilder::new();
            for (index, pattern) in patterns.into_iter().enumerate() {
                if index >= 128 || pattern.is_empty() || pattern.len() > 160 {
                    return Err(PolicyError::Bounds);
                }
                builder.add(
                    GlobBuilder::new(pattern)
                        .literal_separator(true)
                        .case_insensitive(true)
                        .build()?,
                );
            }
            Ok(builder.build()?)
        }
        let protected = compile(
            PROTECTED
                .iter()
                .copied()
                .chain(rules.protected_paths.iter().map(String::as_str)),
        )?;
        let approval = compile(rules.approval_paths.iter().map(String::as_str))?;
        let repair = compile(rules.repair_paths.iter().map(String::as_str))?;
        Ok(Self {
            rules,
            protected,
            approval,
            repair,
        })
    }

    pub fn protected(&self, path: &str) -> bool {
        path.len() > 300
            || path.contains(['\\', ':'])
            || path.chars().any(char::is_control)
            || path
                .split('/')
                .any(|part| part.is_empty() || part.starts_with('.'))
            || self.protected.is_match(path)
    }

    pub fn approval_allowed(&self, files: &[crate::ChangedFile]) -> bool {
        !files.is_empty()
            && files.iter().all(|file| {
                !self.protected(&file.filename)
                    && self.approval.is_match(&file.filename)
                    && matches!(file.status.as_str(), "added" | "modified")
                    && file.previous_filename.is_none()
                    && file.complete_text_patch()
            })
    }

    pub fn repair_allowed(&self, file: &crate::ChangedFile) -> bool {
        !self.protected(&file.filename)
            && self.repair.is_match(&file.filename)
            && matches!(file.status.as_str(), "added" | "modified")
            && file.previous_filename.is_none()
            && file.complete_text_patch()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_sensitive_paths() {
        let policy = EffectivePolicy::parse(None).unwrap();
        assert_eq!(policy.rules.mode, Mode::Observe);
        for path in [
            ".github/open-ship.toml",
            "pkg/TESTS/main.rs",
            "src/../library.rs",
            "src\\main.rs",
            "CODEOWNERS",
            "Cargo.toml",
            "src/main_test.rs",
        ] {
            assert!(policy.protected(path), "{path}");
        }
        assert!(!policy.protected("src/library.rs"));
        assert!(EffectivePolicy::parse(Some("allow_approval = true")).is_err());
    }
}
