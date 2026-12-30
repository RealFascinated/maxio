use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{LazyLock, Mutex};

use super::principal::Principal;
use super::types::{PolicyDocumentRaw, PrincipalSpec, StatementRaw};

/// Statement elements MaxIO evaluates. Writes containing any other element are refused,
/// because ignoring it would silently widen or narrow the grant.
const EVALUATED_STATEMENT_ELEMENTS: [&str; 5] =
    ["Sid", "Effect", "Action", "Resource", "Principal"];

/// Fingerprints of stored policies already warned about, so per-request parsing logs once per policy.
static WARNED_POLICY_FINGERPRINTS: LazyLock<Mutex<HashSet<u64>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Allow,
    Deny,
}

#[derive(Debug, Clone)]
pub struct Statement {
    pub effect: Effect,
    pub actions: Vec<String>,
    pub resources: Vec<String>,
    pub principal: Option<PrincipalSpec>,
}

#[derive(Debug, Clone)]
pub struct PolicyDocument {
    pub statements: Vec<Statement>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthDecision {
    Allow,
    Deny,
    NoMatch,
}

/// Parses a stored policy. An Allow with a Condition is dropped, since conditions are not
/// evaluated and an unconditional grant would be wrong; a Deny with a Condition stays and denies always.
pub fn parse_policy_document(raw: &PolicyDocumentRaw) -> Result<PolicyDocument, String> {
    let mut statements = Vec::with_capacity(raw.statement.len());
    let mut skipped_conditional_allows = 0;
    for s in &raw.statement {
        let effect = match s.effect.to_ascii_lowercase().as_str() {
            "allow" => Effect::Allow,
            "deny" => Effect::Deny,
            other => return Err(format!("invalid Effect: {other}")),
        };
        if effect == Effect::Allow && s.condition.is_some() {
            skipped_conditional_allows += 1;
            continue;
        }
        statements.push(Statement {
            effect,
            actions: s.action.clone(),
            resources: s.resource.clone(),
            principal: s.principal.clone(),
        });
    }
    if skipped_conditional_allows > 0 {
        warn_skipped_conditional_allows(raw, skipped_conditional_allows);
    }
    Ok(PolicyDocument { statements })
}

/// Logs once per distinct policy that has Allow statements MaxIO ignores.
/// Parsing runs on every request that reads a bucket policy, so this must not log each time.
fn warn_skipped_conditional_allows(raw: &PolicyDocumentRaw, skipped: usize) {
    let fingerprint = {
        let mut hasher = DefaultHasher::new();
        serde_json::to_string(raw)
            .unwrap_or_default()
            .hash(&mut hasher);
        hasher.finish()
    };
    let mut warned = WARNED_POLICY_FINGERPRINTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if warned.insert(fingerprint) {
        tracing::warn!(
            skipped,
            "stored policy has Allow statements with a Condition; MaxIO does not evaluate conditions, so they grant nothing"
        );
    }
}

pub fn parse_policy_json(json: &str) -> Result<PolicyDocument, String> {
    let raw: PolicyDocumentRaw =
        serde_json::from_str(json).map_err(|e| format!("invalid policy JSON: {e}"))?;
    parse_policy_document(&raw)
}

/// Parses a policy document submitted through a write path, refusing any statement element
/// MaxIO does not evaluate (non-null Condition, NotAction/NotResource/NotPrincipal, unknown keys).
pub fn parse_writable_policy(json: &str) -> Result<PolicyDocumentRaw, String> {
    let document: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("invalid policy JSON: {e}"))?;
    if let Some(statements) = document
        .get("Statement")
        .and_then(serde_json::Value::as_array)
    {
        for (index, statement) in statements.iter().enumerate() {
            let Some(elements) = statement.as_object() else {
                continue;
            };
            for (name, value) in elements {
                let supported = if name == "Condition" {
                    value.is_null()
                } else {
                    EVALUATED_STATEMENT_ELEMENTS.contains(&name.as_str())
                };
                if !supported {
                    return Err(format!(
                        "Statement[{index}]: {name} is not supported by MaxIO"
                    ));
                }
            }
        }
    }
    serde_json::from_value(document).map_err(|e| format!("invalid policy JSON: {e}"))
}

fn is_supported_policy_version(version: &str) -> bool {
    version == "2012-10-17" || version == "2008-10-17"
}

fn validate_principal_for_bucket_policy(principal: &Option<PrincipalSpec>) -> Result<(), String> {
    let Some(principal) = principal else {
        return Err("bucket policy statement requires Principal".into());
    };
    match principal {
        PrincipalSpec::Star(s) if s == "*" => Ok(()),
        PrincipalSpec::Star(_) => Err("invalid Principal format".into()),
        PrincipalSpec::Map(map) => {
            if map.star {
                return Ok(());
            }
            if map.aws.is_empty() {
                return Err("Principal.AWS must not be empty".into());
            }
            for arn in &map.aws {
                if arn == "*" {
                    continue;
                }
                if arn.starts_with("arn:aws:iam::") || arn.starts_with("arn:aws:sts::") {
                    continue;
                }
                return Err(format!("invalid Principal ARN: {arn}"));
            }
            Ok(())
        }
    }
}

/// Whether a bucket policy Resource element may refer to `bucket`.
pub fn resource_allowed_for_bucket(resource: &str, bucket: &str) -> bool {
    if resource == "*" {
        return true;
    }
    const PREFIX: &str = "arn:aws:s3:::";
    if !resource.starts_with(PREFIX) {
        return false;
    }
    let rest = &resource[PREFIX.len()..];
    if rest.is_empty() {
        return false;
    }
    let bucket_part = rest.split('/').next().unwrap_or(rest);
    if bucket_part == bucket {
        return true;
    }
    glob_match(bucket_part, bucket)
}

/// Validate a bucket policy document before PutBucketPolicy.
pub fn validate_bucket_policy_for_put(json: &str, bucket: &str) -> Result<PolicyDocument, String> {
    let raw = parse_writable_policy(json)?;

    if !is_supported_policy_version(&raw.version) {
        return Err(format!(
            "unsupported policy Version: {} (expected 2012-10-17 or 2008-10-17)",
            raw.version
        ));
    }

    if raw.statement.is_empty() {
        return Err("policy must contain at least one Statement".into());
    }

    for (i, stmt) in raw.statement.iter().enumerate() {
        validate_principal_for_bucket_policy(&stmt.principal)
            .map_err(|e| format!("Statement[{i}]: {e}"))?;

        if stmt.action.is_empty() {
            return Err(format!("Statement[{i}]: Action must not be empty"));
        }
        if stmt.resource.is_empty() {
            return Err(format!("Statement[{i}]: Resource must not be empty"));
        }
        for resource in &stmt.resource {
            if !resource_allowed_for_bucket(resource, bucket) {
                return Err(format!(
                    "Statement[{i}]: Resource {resource} is not allowed for bucket {bucket}"
                ));
            }
        }
    }

    parse_policy_document(&raw)
}

/// Evaluate whether `principal` may perform `action` on `resource`.
pub fn evaluate(
    principal: &Principal,
    action: &str,
    resource: &str,
    identity_policies: &[PolicyDocument],
    bucket_policy: Option<&PolicyDocument>,
) -> AuthDecision {
    if principal.is_root {
        return AuthDecision::Allow;
    }

    let mut explicit_deny = false;
    let mut identity_allow = false;
    let mut bucket_allow = false;

    for doc in identity_policies {
        match eval_document(doc, principal, action, resource, false) {
            AuthDecision::Deny => explicit_deny = true,
            AuthDecision::Allow => identity_allow = true,
            AuthDecision::NoMatch => {}
        }
    }

    if let Some(doc) = bucket_policy {
        match eval_document(doc, principal, action, resource, true) {
            AuthDecision::Deny => explicit_deny = true,
            AuthDecision::Allow => bucket_allow = true,
            AuthDecision::NoMatch => {}
        }
    }

    if explicit_deny {
        return AuthDecision::Deny;
    }
    if identity_allow || bucket_allow {
        return AuthDecision::Allow;
    }
    AuthDecision::NoMatch
}

fn eval_document(
    doc: &PolicyDocument,
    principal: &Principal,
    action: &str,
    resource: &str,
    is_bucket_policy: bool,
) -> AuthDecision {
    let mut deny = false;
    let mut allow = false;

    for stmt in &doc.statements {
        if is_bucket_policy {
            if stmt.principal.is_none() || !principal_matches(&stmt.principal, principal) {
                continue;
            }
        } else if stmt.principal.is_some() {
            // Identity policies should not have Principal
            continue;
        }

        if !action_matches(action, &stmt.actions) {
            continue;
        }
        if !resource_matches(resource, &stmt.resources) {
            continue;
        }

        match stmt.effect {
            Effect::Deny => deny = true,
            Effect::Allow => allow = true,
        }
    }

    if deny {
        AuthDecision::Deny
    } else if allow {
        AuthDecision::Allow
    } else {
        AuthDecision::NoMatch
    }
}

fn principal_matches(spec: &Option<PrincipalSpec>, principal: &Principal) -> bool {
    let Some(spec) = spec else {
        return true;
    };
    match spec {
        PrincipalSpec::Star(s) if s == "*" => true,
        PrincipalSpec::Map(map) => {
            if map.star {
                return true;
            }
            map.aws.iter().any(|p| {
                p == "*"
                    || p == &principal.arn()
                    || p.ends_with(&format!(":user/{}", principal.username))
            })
        }
        _ => false,
    }
}

fn action_matches(action: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|p| glob_match(p, action))
}

fn resource_matches(resource: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|p| glob_match(p, resource))
}

/// Matches `value` against an IAM-style glob: `*` matches any run (including empty and `/`),
/// `?` matches exactly one char, everything else is literal.
///
/// Iterative two-pointer match: on mismatch only the most recent `*` is revisited, so the
/// cost is O(pattern × value) with no allocation (earlier stars never need to absorb more).
fn glob_match(pattern: &str, value: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    let mut pattern_rest = pattern;
    let mut value_rest = value;
    // Pattern after the most recent `*`, and the value suffix that star has absorbed so far.
    let mut star_pattern_rest: Option<&str> = None;
    let mut star_value_rest = value;
    loop {
        match pattern_rest.chars().next() {
            Some('*') => {
                pattern_rest = &pattern_rest[1..];
                star_pattern_rest = Some(pattern_rest);
                star_value_rest = value_rest;
                continue;
            }
            Some(token) => {
                if let Some(value_char) = value_rest.chars().next() {
                    if token == '?' || token == value_char {
                        pattern_rest = &pattern_rest[token.len_utf8()..];
                        value_rest = &value_rest[value_char.len_utf8()..];
                        continue;
                    }
                }
            }
            None => {
                if value_rest.is_empty() {
                    return true;
                }
            }
        }
        // Mismatch: let the most recent `*` absorb one more value char and retry from it.
        let Some(star_pattern) = star_pattern_rest else {
            return false;
        };
        let Some(absorbed_char) = star_value_rest.chars().next() else {
            return false;
        };
        star_value_rest = &star_value_rest[absorbed_char.len_utf8()..];
        pattern_rest = star_pattern;
        value_rest = star_value_rest;
    }
}

/// Build a bucket policy document for console public read/list toggles.
pub fn public_read_policy(bucket: &str) -> PolicyDocumentRaw {
    PolicyDocumentRaw {
        version: "2012-10-17".to_string(),
        statement: vec![StatementRaw {
            sid: Some("PublicRead".to_string()),
            effect: "Allow".to_string(),
            action: vec!["s3:GetObject".to_string()],
            resource: vec![format!("arn:aws:s3:::{bucket}/*")],
            principal: Some(PrincipalSpec::Star("*".to_string())),
            condition: None,
        }],
    }
}

pub fn public_list_policy(bucket: &str) -> PolicyDocumentRaw {
    PolicyDocumentRaw {
        version: "2012-10-17".to_string(),
        statement: vec![StatementRaw {
            sid: Some("PublicList".to_string()),
            effect: "Allow".to_string(),
            action: vec!["s3:ListBucket".to_string()],
            resource: vec![format!("arn:aws:s3:::{bucket}")],
            principal: Some(PrincipalSpec::Star("*".to_string())),
            condition: None,
        }],
    }
}

pub fn merge_public_access_policy(
    bucket: &str,
    existing: Option<&str>,
    public_read: bool,
    public_list: bool,
) -> Result<String, String> {
    let mut statements: Vec<StatementRaw> = existing
        .and_then(|p| serde_json::from_str::<PolicyDocumentRaw>(p).ok())
        .map(|d| d.statement)
        .unwrap_or_default();

    statements.retain(|s| {
        s.sid.as_deref() != Some("PublicRead") && s.sid.as_deref() != Some("PublicList")
    });

    if public_read {
        statements.extend(public_read_policy(bucket).statement);
    }
    if public_list {
        statements.extend(public_list_policy(bucket).statement);
    }

    let doc = PolicyDocumentRaw {
        version: "2012-10-17".to_string(),
        statement: statements,
    };
    let json = serde_json::to_string(&doc).map_err(|e| e.to_string())?;
    validate_bucket_policy_for_put(&json, bucket)?;
    Ok(json)
}

pub fn policy_has_public_read(policy_json: Option<&str>) -> bool {
    policy_json
        .and_then(|p| parse_policy_json(p).ok())
        .map(|doc| {
            doc.statements.iter().any(|s| {
                s.effect == Effect::Allow
                    && s.actions
                        .iter()
                        .any(|a| a == "s3:GetObject" || a == "s3:*" || a == "*")
                    && s.principal.is_some()
            })
        })
        .unwrap_or(false)
}

pub fn policy_has_public_list(policy_json: Option<&str>) -> bool {
    policy_json
        .and_then(|p| parse_policy_json(p).ok())
        .map(|doc| {
            doc.statements.iter().any(|s| {
                s.effect == Effect::Allow
                    && s.actions
                        .iter()
                        .any(|a| a == "s3:ListBucket" || a == "s3:*" || a == "*")
                    && s.principal.is_some()
            })
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Direct recursive transcription of the glob rules, used as the oracle for `glob_match`.
    fn naive_glob_match(pattern: &[char], value: &[char]) -> bool {
        match pattern.split_first() {
            None => value.is_empty(),
            Some(('*', rest)) => {
                (0..=value.len()).any(|skip| naive_glob_match(rest, &value[skip..]))
            }
            Some(('?', rest)) => !value.is_empty() && naive_glob_match(rest, &value[1..]),
            Some((literal, rest)) => {
                value.first() == Some(literal) && naive_glob_match(rest, &value[1..])
            }
        }
    }

    /// Every string of length 0..=max_len built from `alphabet`.
    fn all_strings(alphabet: &[char], max_len: usize) -> Vec<String> {
        let mut strings = vec![String::new()];
        let mut frontier = vec![String::new()];
        for _ in 0..max_len {
            let mut next_frontier = Vec::new();
            for prefix in &frontier {
                for &ch in alphabet {
                    let mut extended = prefix.clone();
                    extended.push(ch);
                    next_frontier.push(extended);
                }
            }
            strings.extend(next_frontier.iter().cloned());
            frontier = next_frontier;
        }
        strings
    }

    #[test]
    fn glob_match_agrees_with_reference_on_exhaustive_short_inputs() {
        let alphabet = ['a', 'b', 'é', '*', '?'];
        let strings = all_strings(&alphabet, 4);
        for pattern in &strings {
            let pattern_chars: Vec<char> = pattern.chars().collect();
            for value in &strings {
                let value_chars: Vec<char> = value.chars().collect();
                let expected = naive_glob_match(&pattern_chars, &value_chars);
                assert_eq!(
                    glob_match(pattern, value),
                    expected,
                    "pattern={pattern:?} value={value:?}"
                );
            }
        }
    }

    #[test]
    fn glob_match_stays_fast_with_many_wildcards() {
        // Seven wildcards against a 60-char key: the old recursive matcher took ~8 s in release.
        let pattern = format!("{}*b", "*a".repeat(6));
        let value = "a".repeat(60);
        let started = Instant::now();
        assert!(!glob_match(&pattern, &value));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "glob_match took {:?}",
            started.elapsed()
        );
    }
}
