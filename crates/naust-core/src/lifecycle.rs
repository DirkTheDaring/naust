//! Pure project lifecycle & governance domain logic (ADR-026):
//! - Glob + bounded `re:` pattern matching (linear-time Rust `regex`, zero ReDoS)
//! - Tag immutability rule validation and matching
//! - Tag retention policy validation and dry-run/live evaluation
//! - 5-field UTC cron schedule parsing and matching
//!
//! Transport-, config-, and storage-free so `naust-core` remains pure.

use regex::RegexBuilder;
use semver::Version;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

pub const MAX_RULES_PER_PROJECT: usize = 64;
pub const MAX_PATTERN_LEN: usize = 256;
pub const MAX_REGEX_BYTES: usize = 64 * 1024;
pub const MAX_AFFECTED_TAGS: usize = 500;

/// Compiled glob or bounded `re:` pattern.
#[derive(Debug, Clone)]
pub struct CompiledPattern {
    raw: String,
    regex: regex::Regex,
}

impl CompiledPattern {
    /// Compiles a glob pattern (default) or an explicit `re:<expr>` regex.
    ///
    /// Glob rules:
    /// - `**` matches any sequence of characters (including `/`)
    /// - `*` matches any sequence of characters except `/`
    /// - `?` matches any single character except `/`
    pub fn compile(pattern: &str) -> Result<Self, String> {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            return Err("pattern must not be empty".to_string());
        }
        if trimmed.len() > MAX_PATTERN_LEN {
            return Err(format!(
                "pattern exceeds maximum length of {MAX_PATTERN_LEN} bytes"
            ));
        }
        let regex_src = if let Some(expr) = trimmed.strip_prefix("re:") {
            if expr.is_empty() {
                return Err("regex pattern after 're:' must not be empty".to_string());
            }
            expr.to_string()
        } else {
            glob_to_regex(trimmed)
        };
        let regex = RegexBuilder::new(&regex_src)
            .size_limit(MAX_REGEX_BYTES)
            .dfa_size_limit(MAX_REGEX_BYTES)
            .build()
            .map_err(|e| format!("invalid pattern '{trimmed}': {e}"))?;
        Ok(Self {
            raw: trimmed.to_string(),
            regex,
        })
    }

    pub fn is_match(&self, value: &str) -> bool {
        self.regex.is_match(value)
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }
}

fn glob_to_regex(glob: &str) -> String {
    let mut out = String::with_capacity(glob.len() * 2 + 2);
    out.push('^');
    let chars: Vec<char> = glob.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    out.push_str(".*");
                    i += 2;
                    // Collapse consecutive `*` runs.
                    while i < chars.len() && chars[i] == '*' {
                        i += 1;
                    }
                } else {
                    out.push_str("[^/]*");
                    i += 1;
                }
            }
            '?' => {
                out.push_str("[^/]");
                i += 1;
            }
            c => {
                if "\\.+^$|()[]{}".contains(c) {
                    out.push('\\');
                }
                out.push(c);
                i += 1;
            }
        }
    }
    out.push('$');
    out
}

fn default_true() -> bool {
    true
}

/// A single tag immutability rule scoped to a project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImmutabilityRule {
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub repo_pattern: String,
    pub tag_pattern: String,
    #[serde(default)]
    pub exclude_repo_pattern: Option<String>,
    #[serde(default)]
    pub exclude_tag_pattern: Option<String>,
}

/// Validates a project's immutability rule list.
pub fn validate_immutability_rules(rules: &[ImmutabilityRule]) -> Result<(), String> {
    if rules.len() > MAX_RULES_PER_PROJECT {
        return Err(format!(
            "at most {MAX_RULES_PER_PROJECT} immutability rules are allowed per project"
        ));
    }
    let mut ids = HashSet::new();
    for rule in rules {
        let id = rule.id.trim();
        if id.is_empty() || id.len() > 64 {
            return Err("immutability rule 'id' must be 1..=64 characters".to_string());
        }
        if !ids.insert(id.to_string()) {
            return Err(format!("duplicate immutability rule id '{id}'"));
        }
        CompiledPattern::compile(&rule.repo_pattern)
            .map_err(|e| format!("rule '{id}' repo_pattern: {e}"))?;
        CompiledPattern::compile(&rule.tag_pattern)
            .map_err(|e| format!("rule '{id}' tag_pattern: {e}"))?;
        if let Some(ref ex) = rule.exclude_repo_pattern
            && !ex.trim().is_empty()
        {
            CompiledPattern::compile(ex)
                .map_err(|e| format!("rule '{id}' exclude_repo_pattern: {e}"))?;
        }
        if let Some(ref ex) = rule.exclude_tag_pattern
            && !ex.trim().is_empty()
        {
            CompiledPattern::compile(ex)
                .map_err(|e| format!("rule '{id}' exclude_tag_pattern: {e}"))?;
        }
    }
    Ok(())
}

/// Returns the first enabled immutability rule matching `(rel_repo, tag)`, if any.
pub fn match_immutability_rule<'a>(
    rules: &'a [ImmutabilityRule],
    rel_repo: &str,
    tag: &str,
) -> Option<&'a ImmutabilityRule> {
    for rule in rules {
        if !rule.enabled {
            continue;
        }
        if matches_repo_and_tag(
            &rule.repo_pattern,
            rule.exclude_repo_pattern.as_deref(),
            &rule.tag_pattern,
            rule.exclude_tag_pattern.as_deref(),
            rel_repo,
            tag,
        ) {
            return Some(rule);
        }
    }
    None
}

fn matches_repo_and_tag(
    repo_pat: &str,
    exclude_repo_pat: Option<&str>,
    tag_pat: &str,
    exclude_tag_pat: Option<&str>,
    rel_repo: &str,
    tag: &str,
) -> bool {
    let Ok(rp) = CompiledPattern::compile(repo_pat) else {
        return false;
    };
    if !rp.is_match(rel_repo) {
        return false;
    }
    if let Some(ex) = exclude_repo_pat.filter(|s| !s.trim().is_empty())
        && let Ok(ep) = CompiledPattern::compile(ex)
        && ep.is_match(rel_repo)
    {
        return false;
    }
    let Ok(tp) = CompiledPattern::compile(tag_pat) else {
        return false;
    };
    if !tp.is_match(tag) {
        return false;
    }
    if let Some(ex) = exclude_tag_pat.filter(|s| !s.trim().is_empty())
        && let Ok(ep) = CompiledPattern::compile(ex)
        && ep.is_match(tag)
    {
        return false;
    }
    true
}

/// A single tag retention rule scoped to a project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionRule {
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub repo_pattern: String,
    pub tag_pattern: String,
    #[serde(default)]
    pub exclude_repo_pattern: Option<String>,
    #[serde(default)]
    pub exclude_tag_pattern: Option<String>,
    #[serde(default)]
    pub keep_last_n: Option<usize>,
    #[serde(default)]
    pub keep_days: Option<u64>,
    #[serde(default)]
    pub keep_tags: Vec<String>,
    #[serde(default)]
    pub keep_latest_semver: Option<usize>,
    #[serde(default)]
    pub allow_prerelease: bool,
}

/// Stored retention configuration for a project.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionPolicyConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub schedule: Option<String>,
    #[serde(default)]
    pub rules: Vec<RetentionRule>,
}

/// Validates a project's retention policy (schedule + rules).
pub fn validate_retention_policy(policy: &RetentionPolicyConfig) -> Result<(), String> {
    if let Some(ref sched) = policy.schedule {
        let trimmed = sched.trim();
        if !trimmed.is_empty() {
            CronSchedule::parse(trimmed)?;
        }
    }
    if policy.rules.len() > MAX_RULES_PER_PROJECT {
        return Err(format!(
            "at most {MAX_RULES_PER_PROJECT} retention rules are allowed per project"
        ));
    }
    let mut ids = HashSet::new();
    for rule in &policy.rules {
        let id = rule.id.trim();
        if id.is_empty() || id.len() > 64 {
            return Err("retention rule 'id' must be 1..=64 characters".to_string());
        }
        if !ids.insert(id.to_string()) {
            return Err(format!("duplicate retention rule id '{id}'"));
        }
        CompiledPattern::compile(&rule.repo_pattern)
            .map_err(|e| format!("rule '{id}' repo_pattern: {e}"))?;
        CompiledPattern::compile(&rule.tag_pattern)
            .map_err(|e| format!("rule '{id}' tag_pattern: {e}"))?;
        if let Some(ref ex) = rule.exclude_repo_pattern
            && !ex.trim().is_empty()
        {
            CompiledPattern::compile(ex)
                .map_err(|e| format!("rule '{id}' exclude_repo_pattern: {e}"))?;
        }
        if let Some(ref ex) = rule.exclude_tag_pattern
            && !ex.trim().is_empty()
        {
            CompiledPattern::compile(ex)
                .map_err(|e| format!("rule '{id}' exclude_tag_pattern: {e}"))?;
        }
        if rule.keep_tags.len() > 128 {
            return Err(format!(
                "rule '{id}' keep_tags exceeds maximum of 128 entries"
            ));
        }
        for kt in &rule.keep_tags {
            if kt.is_empty() || kt.len() > 128 {
                return Err(format!(
                    "rule '{id}' keep_tags entries must be 1..=128 bytes"
                ));
            }
        }
    }
    Ok(())
}

/// Candidate tag metadata fed into the pure retention evaluator.
#[derive(Clone, Debug)]
pub struct TagCandidate {
    pub repo: String,
    pub rel_repo: String,
    pub tag: String,
    pub last_modified_unix: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionAction {
    Delete,
    Retain,
    Immutable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionDecision {
    pub repo: String,
    pub tag: String,
    pub action: RetentionAction,
    pub reason: String,
}

fn parse_semver_tag(tag: &str) -> Option<Version> {
    let trimmed = tag.strip_prefix('v').unwrap_or(tag);
    Version::parse(trimmed).ok()
}

/// Evaluates retention decisions for all tags in a single repository.
///
/// Semantics:
/// - Tags not matched by any enabled retention rule are retained (`no matching retention rule`).
/// - Among tags matched by at least one enabled rule, if ANY matching rule's keep criteria
///   preserves a tag (`keep_tags`, `keep_last_n`, `keep_days`, `keep_latest_semver`), it is
///   retained.
/// - Otherwise, if an enabled immutability rule matches `(rel_repo, tag)`, it is preserved
///   with `RetentionAction::Immutable`.
/// - Otherwise it is marked `RetentionAction::Delete`.
pub fn evaluate_retention_for_repo(
    tags: &[TagCandidate],
    retention_rules: &[RetentionRule],
    immutability_rules: &[ImmutabilityRule],
    now_unix: u64,
) -> Vec<RetentionDecision> {
    let enabled_rules: Vec<&RetentionRule> = retention_rules.iter().filter(|r| r.enabled).collect();

    // Map tag index -> list of matching retention rule indices.
    let mut matched_by: HashMap<usize, Vec<&RetentionRule>> = HashMap::new();
    // Map tag index -> preservation reason (if kept by any matching rule).
    let mut kept_reason: HashMap<usize, String> = HashMap::new();

    for rule in &enabled_rules {
        let mut rule_matches: Vec<usize> = Vec::new();
        for (idx, cand) in tags.iter().enumerate() {
            if matches_repo_and_tag(
                &rule.repo_pattern,
                rule.exclude_repo_pattern.as_deref(),
                &rule.tag_pattern,
                rule.exclude_tag_pattern.as_deref(),
                &cand.rel_repo,
                &cand.tag,
            ) {
                matched_by.entry(idx).or_default().push(rule);
                rule_matches.push(idx);
            }
        }
        if rule_matches.is_empty() {
            continue;
        }

        // 1. Explicit keep_tags
        if !rule.keep_tags.is_empty() {
            for &idx in &rule_matches {
                if rule.keep_tags.iter().any(|k| k == &tags[idx].tag) {
                    kept_reason
                        .entry(idx)
                        .or_insert_with(|| format!("kept by rule '{}' (keep_tags)", rule.id));
                }
            }
        }

        // 2. keep_days
        if let Some(days) = rule.keep_days
            && days > 0
        {
            let window_secs = days.saturating_mul(86_400);
            for &idx in &rule_matches {
                if now_unix.saturating_sub(tags[idx].last_modified_unix) <= window_secs {
                    kept_reason.entry(idx).or_insert_with(|| {
                        format!("kept by rule '{}' (keep_days={days})", rule.id)
                    });
                }
            }
        }

        // 3. keep_last_n (newest by last_modified_unix DESC, tie-break by tag ASC)
        if let Some(n) = rule.keep_last_n
            && n > 0
        {
            let mut sorted = rule_matches.clone();
            sorted.sort_by(|&a, &b| {
                tags[b]
                    .last_modified_unix
                    .cmp(&tags[a].last_modified_unix)
                    .then_with(|| tags[a].tag.cmp(&tags[b].tag))
            });
            for idx in sorted.into_iter().take(n) {
                kept_reason
                    .entry(idx)
                    .or_insert_with(|| format!("kept by rule '{}' (keep_last_n={n})", rule.id));
            }
        }

        // 4. keep_latest_semver
        if let Some(n) = rule.keep_latest_semver
            && n > 0
        {
            let mut semvers: Vec<(Version, usize)> = rule_matches
                .iter()
                .filter_map(|&idx| {
                    let v = parse_semver_tag(&tags[idx].tag)?;
                    if !rule.allow_prerelease && !v.pre.is_empty() {
                        return None;
                    }
                    Some((v, idx))
                })
                .collect();
            semvers.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| tags[a.1].tag.cmp(&tags[b.1].tag))
            });
            for (_, idx) in semvers.into_iter().take(n) {
                kept_reason.entry(idx).or_insert_with(|| {
                    format!("kept by rule '{}' (keep_latest_semver={n})", rule.id)
                });
            }
        }
    }

    let mut decisions = Vec::with_capacity(tags.len());
    for (idx, cand) in tags.iter().enumerate() {
        let Some(rules_hit) = matched_by.get(&idx) else {
            decisions.push(RetentionDecision {
                repo: cand.repo.clone(),
                tag: cand.tag.clone(),
                action: RetentionAction::Retain,
                reason: "no matching retention rule".to_string(),
            });
            continue;
        };
        if let Some(reason) = kept_reason.get(&idx) {
            decisions.push(RetentionDecision {
                repo: cand.repo.clone(),
                tag: cand.tag.clone(),
                action: RetentionAction::Retain,
                reason: reason.clone(),
            });
        } else if let Some(imm) =
            match_immutability_rule(immutability_rules, &cand.rel_repo, &cand.tag)
        {
            decisions.push(RetentionDecision {
                repo: cand.repo.clone(),
                tag: cand.tag.clone(),
                action: RetentionAction::Immutable,
                reason: format!("protected by immutability rule '{}'", imm.id),
            });
        } else {
            let first_rule_id = rules_hit[0].id.as_str();
            decisions.push(RetentionDecision {
                repo: cand.repo.clone(),
                tag: cand.tag.clone(),
                action: RetentionAction::Delete,
                reason: format!("expired under rule '{first_rule_id}'"),
            });
        }
    }
    decisions
}

/// Minimal, zero-dependency 5-field UTC cron schedule (`minute hour dom month dow`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CronSchedule {
    minutes: Vec<bool>, // 0..=59
    hours: Vec<bool>,   // 0..=23
    dom: Vec<bool>,     // 1..=31 (index 0 unused)
    months: Vec<bool>,  // 1..=12 (index 0 unused)
    dow: Vec<bool>,     // 0..=6 (0 = Sunday)
}

impl CronSchedule {
    pub fn parse(expr: &str) -> Result<Self, String> {
        let fields: Vec<&str> = expr.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(format!(
                "cron schedule must have exactly 5 fields (minute hour dom month dow), got {}",
                fields.len()
            ));
        }
        let minutes = parse_cron_field(fields[0], 0, 59, false)?;
        let hours = parse_cron_field(fields[1], 0, 23, false)?;
        let dom = parse_cron_field(fields[2], 1, 31, false)?;
        let months = parse_cron_field(fields[3], 1, 12, false)?;
        let dow = parse_cron_field(fields[4], 0, 6, true)?;
        Ok(Self {
            minutes,
            hours,
            dom,
            months,
            dow,
        })
    }

    pub fn matches_utc(&self, dt: time::OffsetDateTime) -> bool {
        let min = dt.minute() as usize;
        let hour = dt.hour() as usize;
        let day = dt.day() as usize;
        let month = dt.month() as u8 as usize;
        let dow = dt.weekday().number_days_from_sunday() as usize;
        self.minutes.get(min).copied().unwrap_or(false)
            && self.hours.get(hour).copied().unwrap_or(false)
            && self.dom.get(day).copied().unwrap_or(false)
            && self.months.get(month).copied().unwrap_or(false)
            && self.dow.get(dow).copied().unwrap_or(false)
    }
}

fn parse_cron_field(
    field: &str,
    min: usize,
    max: usize,
    is_dow: bool,
) -> Result<Vec<bool>, String> {
    let mut table = vec![false; max + 1];
    for part in field.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(format!("empty segment in cron field '{field}'"));
        }
        let (range_part, step) = if let Some((l, r)) = part.split_once('/') {
            let s: usize = r
                .parse()
                .map_err(|_| format!("invalid step '{r}' in cron field '{field}'"))?;
            if s == 0 {
                return Err(format!("cron step must be >= 1 in '{field}'"));
            }
            (l, s)
        } else {
            (part, 1)
        };

        let upper = if is_dow { 7 } else { max };
        let parse_val = |raw: &str| -> Result<usize, String> {
            let v: usize = raw
                .parse()
                .map_err(|_| format!("invalid number '{raw}' in cron field '{field}'"))?;
            if v < min || v > upper {
                return Err(format!(
                    "value {v} out of range {min}..={upper} in cron field '{field}'"
                ));
            }
            Ok(v)
        };

        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let s = parse_val(a)?;
            let e = parse_val(b)?;
            if s > e {
                return Err(format!(
                    "invalid range '{range_part}' in cron field '{field}'"
                ));
            }
            (s, e)
        } else {
            let v = parse_val(range_part)?;
            (v, v)
        };

        let mut cur = start;
        while cur <= end {
            let slot = if is_dow { cur % 7 } else { cur };
            table[slot] = true;
            cur += step;
        }
    }
    Ok(table)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_and_bounded_regex_matching() {
        let g = CompiledPattern::compile("v*").unwrap();
        assert!(g.is_match("v1.0.0"));
        assert!(!g.is_match("latest"));

        let nested = CompiledPattern::compile("services/**").unwrap();
        assert!(nested.is_match("services/api"));
        assert!(nested.is_match("services/v2/worker"));
        assert!(!nested.is_match("other/api"));

        let single = CompiledPattern::compile("services/*").unwrap();
        assert!(single.is_match("services/api"));
        assert!(!single.is_match("services/v2/worker"));

        let re = CompiledPattern::compile("re:^release-[0-9]+\\.[0-9]+$").unwrap();
        assert!(re.is_match("release-1.2"));
        assert!(!re.is_match("release-1.2-rc1"));

        assert!(CompiledPattern::compile("").is_err());
        assert!(CompiledPattern::compile("re:").is_err());
        assert!(CompiledPattern::compile("re:[invalid").is_err());
    }

    #[test]
    fn immutability_matching_respects_excludes() {
        let rules = vec![ImmutabilityRule {
            id: "imm-1".to_string(),
            enabled: true,
            repo_pattern: "**".to_string(),
            tag_pattern: "v*".to_string(),
            exclude_repo_pattern: Some("sandbox/*".to_string()),
            exclude_tag_pattern: Some("*-rc*".to_string()),
        }];
        validate_immutability_rules(&rules).unwrap();
        assert!(match_immutability_rule(&rules, "app", "v1.0.0").is_some());
        assert!(match_immutability_rule(&rules, "app", "v1.0.0-rc1").is_none());
        assert!(match_immutability_rule(&rules, "sandbox/test", "v1.0.0").is_none());
    }

    #[test]
    fn retention_evaluates_keep_criteria_and_respects_immutability() {
        let now = 1_700_000_000u64;
        let tags = vec![
            TagCandidate {
                repo: "acme/app".into(),
                rel_repo: "app".into(),
                tag: "latest".into(),
                last_modified_unix: now - 100 * 86_400,
            },
            TagCandidate {
                repo: "acme/app".into(),
                rel_repo: "app".into(),
                tag: "v2.0.0".into(),
                last_modified_unix: now - 60 * 86_400,
            },
            TagCandidate {
                repo: "acme/app".into(),
                rel_repo: "app".into(),
                tag: "v1.0.0".into(),
                last_modified_unix: now - 90 * 86_400,
            },
            TagCandidate {
                repo: "acme/app".into(),
                rel_repo: "app".into(),
                tag: "dev-new".into(),
                last_modified_unix: now - 2 * 86_400,
            },
            TagCandidate {
                repo: "acme/app".into(),
                rel_repo: "app".into(),
                tag: "dev-old".into(),
                last_modified_unix: now - 45 * 86_400,
            },
        ];
        let ret_rules = vec![RetentionRule {
            id: "ret-1".into(),
            enabled: true,
            repo_pattern: "**".into(),
            tag_pattern: "**".into(),
            exclude_repo_pattern: None,
            exclude_tag_pattern: None,
            keep_last_n: Some(1),
            keep_days: Some(7),
            keep_tags: vec!["latest".into()],
            keep_latest_semver: Some(1),
            allow_prerelease: false,
        }];
        let imm_rules = vec![ImmutabilityRule {
            id: "imm-v".into(),
            enabled: true,
            repo_pattern: "**".into(),
            tag_pattern: "v*".into(),
            exclude_repo_pattern: None,
            exclude_tag_pattern: None,
        }];

        let decisions = evaluate_retention_for_repo(&tags, &ret_rules, &imm_rules, now);
        let by_tag: HashMap<&str, RetentionAction> = decisions
            .iter()
            .map(|d| (d.tag.as_str(), d.action))
            .collect();

        assert_eq!(by_tag["latest"], RetentionAction::Retain);
        assert_eq!(by_tag["v2.0.0"], RetentionAction::Retain); // latest semver
        assert_eq!(by_tag["v1.0.0"], RetentionAction::Immutable); // expired, but immutable!
        assert_eq!(by_tag["dev-new"], RetentionAction::Retain); // keep_days + keep_last_n
        assert_eq!(by_tag["dev-old"], RetentionAction::Delete);
    }

    #[test]
    fn cron_schedule_parses_and_matches_utc() {
        let sched = CronSchedule::parse("0 3 * * 1-5").unwrap();
        // 2026-12-28 is a Monday
        let mon_0300 = time::OffsetDateTime::from_unix_timestamp(1798426800).unwrap();
        assert_eq!(mon_0300.hour(), 3);
        assert_eq!(mon_0300.minute(), 0);
        assert!(sched.matches_utc(mon_0300));

        let mon_0301 = mon_0300 + time::Duration::minutes(1);
        assert!(!sched.matches_utc(mon_0301));

        // Friday-Sunday (5-7 where 7 == Sunday) must parse and match Sunday.
        let weekend = CronSchedule::parse("0 3 * * 5-7").unwrap();
        let sun_0300 = mon_0300 - time::Duration::days(1);
        assert!(weekend.matches_utc(sun_0300));
        assert!(!weekend.matches_utc(mon_0300));

        assert!(CronSchedule::parse("0 3 * *").is_err());
        assert!(CronSchedule::parse("60 3 * * *").is_err());
        assert!(CronSchedule::parse("*/0 * * * *").is_err());
    }
}
