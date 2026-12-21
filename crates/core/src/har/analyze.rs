//! Pure HAR analysis: deterministic network metrics, waterfalls, slowest endpoints, duplicate & N+1
//! detection, budget enforcement, and unsafe/pathological request findings.
//!
//! Every function here takes only [`Scrubbed`] archives; raw HARs can never enter analysis.

use super::parse::{
    entry_bytes, entry_time_ms, entry_to_json, f64_to_u64_rounded, is_static_asset_path, normalize_path_template,
    parse_rfc3339_ms, perf_entry_to_json, response_payload_bytes, u64_to_f64, ParsedUrl, RawEntry,
};
use super::scrub::Scrubbed;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Default single-response payload threshold for [`Unsafe::UnboundedResponse`] (2 MiB).
pub(crate) const DEFAULT_UNBOUNDED_BYTES: u64 = 2 * 1024 * 1024;
/// Default distinct parameterized calls to the same endpoint template that trigger [`Unsafe::NPlusOne`].
pub(crate) const DEFAULT_N_PLUS_ONE_THRESHOLD: usize = 5;
/// Default slow request threshold in milliseconds (`net-slow`).
pub(crate) const DEFAULT_SLOW_MS: u64 = 800;

/// Configuration for analyzing scrubbed HAR traces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalysisConfig {
    pub slow_ms: u64,
    pub allow_hosts: Vec<String>,
    pub unbounded_bytes: u64,
    pub n_plus_one_threshold: usize,
    pub max_requests: Option<u64>,
    pub max_bytes: Option<u64>,
    pub max_dupes: Option<u64>,
    pub max_slow: Option<u64>,
    pub max_waterfall_ms: Option<u64>,
}

impl Default for AnalysisConfig {
    fn default() -> Self {
        Self {
            slow_ms: DEFAULT_SLOW_MS,
            allow_hosts: Vec::new(),
            unbounded_bytes: DEFAULT_UNBOUNDED_BYTES,
            n_plus_one_threshold: DEFAULT_N_PLUS_ONE_THRESHOLD,
            max_requests: None,
            max_bytes: None,
            max_dupes: None,
            max_slow: None,
            max_waterfall_ms: None,
        }
    }
}

/// One numeric speed-app network metric computed from scrubbed HARs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NetworkNumber {
    pub metric: String,
    pub unit: String,
    pub value: f64,
}

/// One slow endpoint timing entry in a screen report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EndpointTiming {
    pub method: String,
    pub host: String,
    pub path: String,
    pub status: u16,
    pub time_ms: f64,
    pub bytes: u64,
}

/// One group of exact duplicate requests within a screen load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateGroup {
    pub method: String,
    pub host: String,
    pub path: String,
    pub count: usize,
    pub dupes: usize,
}

/// One detected N+1 call pattern within a screen load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NPlusOneGroup {
    pub method: String,
    pub host: String,
    pub path_template: String,
    pub count: usize,
    pub distinct_targets: usize,
}

/// Per-screen HAR analysis breakdown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScreenReport {
    pub screen: String,
    pub requests: u64,
    pub bytes: u64,
    pub dupes: u64,
    pub slow: u64,
    pub waterfall_ms: u64,
    pub slowest_endpoints: Vec<EndpointTiming>,
    pub duplicates: Vec<DuplicateGroup>,
    pub n_plus_one: Vec<NPlusOneGroup>,
}

/// One exceeded hard network budget from `[network]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetBreach {
    pub metric: String,
    pub actual: u64,
    pub limit: u64,
    pub unit: String,
    pub detail: String,
}

/// Classification of a HAR finding for issue titles, labels, and public-tracker policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SecurityClass {
    SecretLeak,
    MissingGuard,
    Other,
    NPlusOne,
    UnboundedResponse,
}

impl SecurityClass {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SecretLeak => "secret-leak",
            Self::MissingGuard => "missing-guard",
            Self::Other => "other",
            Self::NPlusOne => "n-plus-one",
            Self::UnboundedResponse => "unbounded-response",
        }
    }

    /// True for security-sensitive classes that must be held on public trackers (`PUBLIC_FINDING`).
    #[must_use]
    pub(crate) fn is_security(self) -> bool {
        matches!(self, Self::SecretLeak | Self::MissingGuard | Self::Other)
    }
}

/// What makes a captured HAR request unsafe or pathological.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Unsafe {
    /// A token, key, or session ID appeared in a URL query string. Carries only the parameter name, never its value.
    SecretInUrl { param: String },
    /// A `Set-Cookie` header lacked one or more of `Secure`, `HttpOnly`, `SameSite`.
    LooseCookie { name: String, missing: Vec<String> },
    /// Response sent `Access-Control-Allow-Origin: *` together with `Access-Control-Allow-Credentials: true`.
    WildcardCorsWithCredentials,
    /// An `http://` request made from an `https://` page or referrer.
    MixedContent,
    /// A request contacted a host outside `allow_hosts` (or outside the inferred app origin when `allow_hosts` is empty).
    UnknownHost,
    /// Repeated parameterized calls to the same endpoint template within one screen load (N+1 fan-out).
    NPlusOne { method: String, count: usize },
    /// A single response exceeded the configured `unbounded_bytes` limit.
    UnboundedResponse { bytes: u64, limit: u64 },
}

impl Unsafe {
    #[must_use]
    pub fn class(&self) -> SecurityClass {
        match self {
            Self::SecretInUrl { .. } => SecurityClass::SecretLeak,
            Self::LooseCookie { .. } | Self::WildcardCorsWithCredentials | Self::MixedContent => {
                SecurityClass::MissingGuard
            }
            Self::UnknownHost => SecurityClass::Other,
            Self::NPlusOne { .. } => SecurityClass::NPlusOne,
            Self::UnboundedResponse { .. } => SecurityClass::UnboundedResponse,
        }
    }

    #[must_use]
    pub(crate) fn kind_slug(&self) -> &'static str {
        match self {
            Self::SecretInUrl { .. } => "secret-in-url",
            Self::LooseCookie { .. } => "loose-cookie",
            Self::WildcardCorsWithCredentials => "wildcard-cors-with-credentials",
            Self::MixedContent => "mixed-content",
            Self::UnknownHost => "unknown-host",
            Self::NPlusOne { .. } => "n-plus-one",
            Self::UnboundedResponse { .. } => "unbounded-response",
        }
    }

    /// One-line human summary (guaranteed to contain no secret value).
    #[must_use]
    pub fn summary(&self) -> String {
        match self {
            Self::SecretInUrl { param } if param == "path" => "secret/token passed in URL path".into(),
            Self::SecretInUrl { param } if param == "userinfo" => "credentials passed in URL userinfo".into(),
            Self::SecretInUrl { param } if param == "fragment" => "secret/token passed in URL fragment".into(),
            Self::SecretInUrl { param } if param == "query" => "secret/token passed in URL query".into(),
            Self::SecretInUrl { param } => format!("secret/token passed in URL query parameter `{param}`"),
            Self::LooseCookie { name, missing } => {
                format!("cookie `{name}` missing attribute(s): {}", missing.join(", "))
            }
            Self::WildcardCorsWithCredentials => {
                "response sets `Access-Control-Allow-Origin: *` with `Access-Control-Allow-Credentials: true`".into()
            }
            Self::MixedContent => "insecure `http://` request made from an `https://` page context".into(),
            Self::UnknownHost => "request contacted a host not in the app origin or `allow_hosts`".into(),
            Self::NPlusOne { method, count } => {
                format!("N+1 call pattern: {count} `{method}` requests to the same parameterized endpoint in one load")
            }
            Self::UnboundedResponse { bytes, limit } => {
                format!("unbounded response payload: {bytes} bytes exceeds limit of {limit} bytes")
            }
        }
    }
}

/// One actionable unsafe or pathological finding extracted from a [`Scrubbed`] HAR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarFinding {
    pub kind: Unsafe,
    pub screen: String,
    pub host: String,
    /// Request path without query string (or normalized path template for `NPlusOne`).
    pub path: String,
    /// Redacted HAR entry as JSON (safe to include in repro issue).
    pub entry: String,
}

impl HarFinding {
    #[must_use]
    pub fn class(&self) -> SecurityClass {
        self.kind.class()
    }

    /// Canonical issue title used for filing and open-issue deduplication.
    #[must_use]
    pub(crate) fn issue_title(&self) -> String {
        let prefix = if self.class().is_security() {
            "security"
        } else {
            "network"
        };
        format!("{prefix}: {} in {}{}", self.class().as_str(), self.host, self.path)
    }

    /// Stable deduplication key stamped into issue bodies and events.
    #[must_use]
    pub(crate) fn dedupe_key(&self) -> String {
        let extra = match &self.kind {
            Unsafe::SecretInUrl { param } => format!(":{param}"),
            Unsafe::LooseCookie { name, .. } => format!(":{name}"),
            Unsafe::NPlusOne { method, .. } => format!(":{method}"),
            _ => String::new(),
        };
        format!("{}/{}{}{extra}", self.kind.kind_slug(), self.host, self.path)
    }
}

/// Complete deterministic analysis of one or more scrubbed HAR screens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HarReport {
    pub requests: u64,
    pub bytes: u64,
    pub dupes: u64,
    pub slow: u64,
    pub max_waterfall_ms: u64,
    pub screens: Vec<ScreenReport>,
    pub numbers: Vec<NetworkNumber>,
    pub budget_breaches: Vec<BudgetBreach>,
    pub findings: Vec<HarFinding>,
}

/// Compute the speed-app network metrics from `hars`: totals (`net-requests`, `net-bytes`, `net-dupes`,
/// `net-slow`) followed by per-screen metrics (`:<screen>`) in sorted screen order.
#[must_use]
pub fn numbers(hars: &[Scrubbed], slow_ms: u64) -> Vec<NetworkNumber> {
    let mut ordered: Vec<&Scrubbed> = hars.iter().collect();
    ordered.sort_by(|a, b| a.screen().cmp(b.screen()));

    let mut total_req: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_dupes: u64 = 0;
    let mut total_slow: u64 = 0;
    let mut per_screen = Vec::with_capacity(ordered.len());

    for har in ordered {
        let counts = count_screen(har, slow_ms);
        total_req = total_req.saturating_add(counts.requests);
        total_bytes = total_bytes.saturating_add(counts.bytes);
        total_dupes = total_dupes.saturating_add(counts.dupes);
        total_slow = total_slow.saturating_add(counts.slow);
        per_screen.push((har.screen().to_string(), counts));
    }

    let mut out = vec![
        NetworkNumber {
            metric: "net-requests".into(),
            unit: "req".into(),
            value: u64_to_f64(total_req),
        },
        NetworkNumber {
            metric: "net-bytes".into(),
            unit: "B".into(),
            value: u64_to_f64(total_bytes),
        },
        NetworkNumber {
            metric: "net-dupes".into(),
            unit: "dupes".into(),
            value: u64_to_f64(total_dupes),
        },
        NetworkNumber {
            metric: "net-slow".into(),
            unit: "slow".into(),
            value: u64_to_f64(total_slow),
        },
    ];
    for (screen, c) in per_screen {
        out.push(NetworkNumber {
            metric: format!("net-requests:{screen}"),
            unit: "req".into(),
            value: u64_to_f64(c.requests),
        });
        out.push(NetworkNumber {
            metric: format!("net-bytes:{screen}"),
            unit: "B".into(),
            value: u64_to_f64(c.bytes),
        });
        out.push(NetworkNumber {
            metric: format!("net-dupes:{screen}"),
            unit: "dupes".into(),
            value: u64_to_f64(c.dupes),
        });
        out.push(NetworkNumber {
            metric: format!("net-slow:{screen}"),
            unit: "slow".into(),
            value: u64_to_f64(c.slow),
        });
    }
    out
}

/// Full deterministic HAR analysis: metrics, waterfalls, slowest endpoints, duplicates, N+1 calls,
/// budget breaches, and unsafe/pathological findings.
#[must_use]
pub fn analyze(hars: &[Scrubbed], cfg: &AnalysisConfig) -> HarReport {
    let mut ordered: Vec<&Scrubbed> = hars.iter().collect();
    ordered.sort_by(|a, b| a.screen().cmp(b.screen()));

    let mut screens = Vec::with_capacity(ordered.len());
    let mut total_req: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_dupes: u64 = 0;
    let mut total_slow: u64 = 0;
    let mut max_waterfall_ms: u64 = 0;

    for har in &ordered {
        let rep = analyze_screen(har, cfg);
        total_req = total_req.saturating_add(rep.requests);
        total_bytes = total_bytes.saturating_add(rep.bytes);
        total_dupes = total_dupes.saturating_add(rep.dupes);
        total_slow = total_slow.saturating_add(rep.slow);
        max_waterfall_ms = max_waterfall_ms.max(rep.waterfall_ms);
        screens.push(rep);
    }

    let metric_nums = numbers(hars, cfg.slow_ms);
    let found = findings(hars, cfg);
    let mut report = HarReport {
        requests: total_req,
        bytes: total_bytes,
        dupes: total_dupes,
        slow: total_slow,
        max_waterfall_ms,
        screens,
        numbers: metric_nums,
        budget_breaches: Vec::new(),
        findings: found,
    };
    report.budget_breaches = check_budgets(&report, cfg);
    report
}

/// Evaluate configured hard network budgets against a computed [`HarReport`].
#[must_use]
pub(crate) fn check_budgets(report: &HarReport, cfg: &AnalysisConfig) -> Vec<BudgetBreach> {
    check_budget_values(
        report.requests,
        report.bytes,
        report.dupes,
        report.slow,
        report.max_waterfall_ms,
        cfg,
    )
}

fn median_u64(values: &[u64]) -> u64 {
    if values.is_empty() {
        return 0;
    }
    let mut v: Vec<f64> = values.iter().copied().map(u64_to_f64).collect();
    v.sort_by(f64::total_cmp);
    let n = v.len();
    let mid = n / 2;
    let med = match (v.get(mid), mid.checked_sub(1).and_then(|i| v.get(i))) {
        (Some(hi), Some(lo)) if n.is_multiple_of(2) => (hi + lo) / 2.0,
        (Some(m), _) => *m,
        _ => 0.0,
    };
    f64_to_u64_rounded(med)
}

/// Evaluate hard network budgets against cross-run medians (matching cached `ratchet-row` medians) and
/// collect deduplicated findings across **all** capture runs so no earlier run's findings are discarded.
#[must_use]
pub(crate) fn analyze_runs(runs: &[Vec<Scrubbed>], cfg: &AnalysisConfig) -> (Vec<BudgetBreach>, Vec<HarFinding>) {
    if runs.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut requests = Vec::with_capacity(runs.len());
    let mut bytes = Vec::with_capacity(runs.len());
    let mut dupes = Vec::with_capacity(runs.len());
    let mut slow = Vec::with_capacity(runs.len());
    let mut waterfalls = Vec::with_capacity(runs.len());
    let mut seen_findings: BTreeSet<(String, String)> = BTreeSet::new();
    let mut all_findings = Vec::new();

    for hars in runs {
        let report = analyze(hars, cfg);
        requests.push(report.requests);
        bytes.push(report.bytes);
        dupes.push(report.dupes);
        slow.push(report.slow);
        waterfalls.push(report.max_waterfall_ms);
        for finding in report.findings {
            let key = (finding.screen.clone(), finding.dedupe_key());
            if seen_findings.insert(key) {
                all_findings.push(finding);
            }
        }
    }

    let breaches = check_budget_values(
        median_u64(&requests),
        median_u64(&bytes),
        median_u64(&dupes),
        median_u64(&slow),
        median_u64(&waterfalls),
        cfg,
    );
    (breaches, all_findings)
}

/// Evaluate hard network budgets against head cross-run medians while collecting deduplicated findings
/// from both head and base capture runs so unsafe requests present only at base are never discarded.
#[must_use]
pub(crate) fn analyze_ab_runs(
    base_runs: &[Vec<Scrubbed>],
    head_runs: &[Vec<Scrubbed>],
    cfg: &AnalysisConfig,
) -> (Vec<BudgetBreach>, Vec<HarFinding>) {
    let (breaches, mut all_findings) = analyze_runs(head_runs, cfg);
    let mut seen: BTreeSet<(String, String)> = all_findings
        .iter()
        .map(|f| (f.screen.clone(), f.dedupe_key()))
        .collect();
    for hars in base_runs {
        for finding in findings(hars, cfg) {
            let key = (finding.screen.clone(), finding.dedupe_key());
            if seen.insert(key) {
                all_findings.push(finding);
            }
        }
    }
    (breaches, all_findings)
}

fn check_budget_values(
    requests: u64,
    bytes: u64,
    dupes: u64,
    slow: u64,
    max_waterfall_ms: u64,
    cfg: &AnalysisConfig,
) -> Vec<BudgetBreach> {
    let mut out = Vec::new();
    let mut check = |metric: &str, actual: u64, limit: Option<u64>, unit: &str| {
        if let Some(lim) = limit {
            if actual > lim {
                out.push(BudgetBreach {
                    metric: metric.to_string(),
                    actual,
                    limit: lim,
                    unit: unit.to_string(),
                    detail: format!("{metric} {actual} {unit} exceeds budget {lim} {unit}"),
                });
            }
        }
    };
    check("net-requests", requests, cfg.max_requests, "req");
    check("net-bytes", bytes, cfg.max_bytes, "B");
    check("net-dupes", dupes, cfg.max_dupes, "dupes");
    check("net-slow", slow, cfg.max_slow, "slow");
    check("net-waterfall-ms", max_waterfall_ms, cfg.max_waterfall_ms, "ms");
    out
}

/// Pure unsafe & pathological request detector across `hars`.
#[must_use]
pub(crate) fn findings(hars: &[Scrubbed], cfg: &AnalysisConfig) -> Vec<HarFinding> {
    let mut ordered: Vec<&Scrubbed> = hars.iter().collect();
    ordered.sort_by(|a, b| a.screen().cmp(b.screen()));

    let mut out = Vec::new();
    let mut seen: BTreeSet<(String, String, String, String)> = BTreeSet::new();

    for har in ordered {
        let origin = detect_app_origin(har.entries());
        for (idx, entry) in har.entries().iter().enumerate() {
            collect_entry_findings(har, idx, entry, origin.as_ref(), cfg, &mut seen, &mut out);
        }
        collect_n_plus_one_findings(har, cfg.n_plus_one_threshold, &mut seen, &mut out);
    }
    out
}

#[derive(Debug, Clone, Copy, Default)]
struct ScreenCounts {
    requests: u64,
    bytes: u64,
    dupes: u64,
    slow: u64,
}

type DuplicateKey = (String, String, Option<[u8; 32]>);

fn count_screen(har: &Scrubbed, slow_ms: u64) -> ScreenCounts {
    let entries = har.entries();
    let slow_threshold = u64_to_f64(slow_ms);
    let mut requests: u64 = 0;
    let mut bytes: u64 = 0;
    let mut slow: u64 = 0;
    let mut seen_calls: BTreeMap<DuplicateKey, usize> = BTreeMap::new();

    for (idx, e) in entries.iter().enumerate() {
        requests = requests.saturating_add(1);
        bytes = bytes.saturating_add(entry_bytes(e));
        if entry_time_ms(e) > slow_threshold {
            slow = slow.saturating_add(1);
        }
        let key = duplicate_key(har, idx, e);
        *seen_calls.entry(key).or_insert(0) += 1;
    }

    let dupes: u64 = seen_calls
        .values()
        .map(|&n| u64::try_from(n.saturating_sub(1)).unwrap_or(0))
        .sum();
    ScreenCounts {
        requests,
        bytes,
        dupes,
        slow,
    }
}

fn analyze_screen(har: &Scrubbed, cfg: &AnalysisConfig) -> ScreenReport {
    let counts = count_screen(har, cfg.slow_ms);
    let entries = har.entries();

    let mut timings: Vec<EndpointTiming> = entries
        .iter()
        .map(|e| {
            let parsed = ParsedUrl::parse(&e.request.url);
            EndpointTiming {
                method: e.request.method.to_ascii_uppercase(),
                host: parsed.as_ref().map_or_default(|u| u.host.clone()),
                path: parsed
                    .as_ref()
                    .map_or_else(|| e.request.url.clone(), |u| u.path.clone()),
                status: e.response.status,
                time_ms: entry_time_ms(e),
                bytes: entry_bytes(e),
            }
        })
        .collect();
    timings.sort_by(|a, b| {
        b.time_ms
            .total_cmp(&a.time_ms)
            .then_with(|| a.host.cmp(&b.host))
            .then_with(|| a.path.cmp(&b.path))
    });
    timings.truncate(5);

    let duplicates = duplicate_groups(har);
    let n_plus_one = detect_n_plus_one_groups(entries, cfg.n_plus_one_threshold)
        .into_iter()
        .map(|(group, _)| group)
        .collect();
    let waterfall_ms = compute_waterfall_ms(entries);

    ScreenReport {
        screen: har.screen().to_string(),
        requests: counts.requests,
        bytes: counts.bytes,
        dupes: counts.dupes,
        slow: counts.slow,
        waterfall_ms,
        slowest_endpoints: timings,
        duplicates,
        n_plus_one,
    }
}

fn duplicate_key(har: &Scrubbed, idx: usize, entry: &RawEntry) -> DuplicateKey {
    (
        entry.request.method.trim().to_ascii_uppercase(),
        entry.request.url.clone(),
        har.entry_fingerprint(idx),
    )
}

fn duplicate_groups(har: &Scrubbed) -> Vec<DuplicateGroup> {
    let mut counts: BTreeMap<DuplicateKey, usize> = BTreeMap::new();
    for (idx, e) in har.entries().iter().enumerate() {
        *counts.entry(duplicate_key(har, idx, e)).or_insert(0) += 1;
    }
    let mut out = Vec::new();
    for ((method, url, _), count) in counts {
        if count > 1 {
            let parsed = ParsedUrl::parse(&url);
            out.push(DuplicateGroup {
                method,
                host: parsed.as_ref().map_or_default(|u| u.host.clone()),
                path: parsed.as_ref().map_or(url, |u| u.path.clone()),
                count,
                dupes: count - 1,
            });
        }
    }
    out.sort_by(|a, b| b.dupes.cmp(&a.dupes).then_with(|| a.path.cmp(&b.path)));
    out
}

/// Compute waterfall wall span (ms) from earliest entry start to latest entry finish.
///
/// Entries lacking a valid RFC 3339 `startedDateTime` cannot be placed on the wall clock, so their
/// durations are added conservatively to the timestamped wall span (reducing to the sum of all entry
/// durations when no entry carries a valid timestamp).
fn compute_waterfall_ms(entries: &[RawEntry]) -> u64 {
    let mut min_start: Option<i64> = None;
    let mut max_end: Option<i64> = None;
    let mut untimestamped_ms: f64 = 0.0;
    let mut max_entry_ms: u64 = 0;

    for e in entries {
        let raw_ms = entry_time_ms(e);
        let rounded_ms = f64_to_u64_rounded(raw_ms);
        max_entry_ms = max_entry_ms.max(rounded_ms);
        let Some(start) = parse_rfc3339_ms(&e.started_date_time) else {
            untimestamped_ms += raw_ms;
            continue;
        };
        let dur_ms = i64::try_from(rounded_ms).unwrap_or(i64::MAX);
        let end = start.saturating_add(dur_ms);
        min_start = Some(min_start.map_or(start, |cur| cur.min(start)));
        max_end = Some(max_end.map_or(end, |cur| cur.max(end)));
    }
    let timestamped_span = match (min_start, max_end) {
        (Some(s), Some(e)) => u64::try_from(e.saturating_sub(s)).unwrap_or(0),
        _ => 0,
    };
    timestamped_span
        .saturating_add(f64_to_u64_rounded(untimestamped_ms))
        .max(max_entry_ms)
}

type NPlusOneKey = (String, String, String, String);

struct NPlusOneBucket {
    count: usize,
    distinct: BTreeSet<String>,
    first_idx: usize,
}

/// Detect N+1 call patterns: `>= threshold` non-static calls to the same `(method, host, path_template, query_keys)`
/// across at least 2 distinct URLs within one screen load. Returns each group paired with its first entry index.
fn detect_n_plus_one_groups(entries: &[RawEntry], threshold: usize) -> Vec<(NPlusOneGroup, usize)> {
    let threshold = threshold.max(2);
    let mut groups: BTreeMap<NPlusOneKey, NPlusOneBucket> = BTreeMap::new();

    for (idx, e) in entries.iter().enumerate() {
        let Some(parsed) = ParsedUrl::parse(&e.request.url) else {
            continue;
        };
        if is_static_asset_path(&parsed.path) {
            continue;
        }
        let method = e.request.method.trim().to_ascii_uppercase();
        let template = normalize_path_template(&parsed.path);
        let mut qkeys: Vec<String> = parsed.query_pairs().into_iter().map(|(k, _)| k).collect();
        qkeys.sort();
        qkeys.dedup();
        let key = (method, parsed.host.clone(), template, qkeys.join(","));
        let slot = groups.entry(key).or_insert_with(|| NPlusOneBucket {
            count: 0,
            distinct: BTreeSet::new(),
            first_idx: idx,
        });
        slot.count += 1;
        slot.distinct.insert(e.request.url.clone());
    }

    let mut out = Vec::new();
    for ((method, host, path_template, _), bucket) in groups {
        if bucket.count >= threshold && bucket.distinct.len() >= 2 {
            out.push((
                NPlusOneGroup {
                    method,
                    host,
                    path_template,
                    count: bucket.count,
                    distinct_targets: bucket.distinct.len(),
                },
                bucket.first_idx,
            ));
        }
    }
    out.sort_by(|(a, _), (b, _)| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.host.cmp(&b.host))
            .then_with(|| a.path_template.cmp(&b.path_template))
    });
    out
}

#[derive(Debug, Clone)]
struct AppOrigin {
    scheme: String,
    host: String,
}

fn detect_app_origin(entries: &[RawEntry]) -> Option<AppOrigin> {
    let html_first = entries.iter().find_map(|e| {
        let mime = e.response.content.mime_type.to_ascii_lowercase();
        if mime.contains("text/html") {
            ParsedUrl::parse(&e.request.url)
        } else {
            None
        }
    });
    let first = html_first.or_else(|| entries.iter().find_map(|e| ParsedUrl::parse(&e.request.url)))?;
    Some(AppOrigin {
        scheme: first.scheme,
        host: first.host,
    })
}

fn collect_entry_findings(
    har: &Scrubbed,
    idx: usize,
    entry: &RawEntry,
    origin: Option<&AppOrigin>,
    cfg: &AnalysisConfig,
    seen: &mut BTreeSet<(String, String, String, String)>,
    out: &mut Vec<HarFinding>,
) {
    let Some(parsed) = ParsedUrl::parse(&entry.request.url) else {
        return;
    };
    let screen = har.screen();
    let host = &parsed.host;
    let path = &parsed.path;
    let mut push = |kind: Unsafe| {
        let dedupe_detail = match &kind {
            Unsafe::SecretInUrl { param } => param.clone(),
            Unsafe::LooseCookie { name, .. } => name.clone(),
            _ => String::new(),
        };
        let key = (
            screen.to_string(),
            kind.kind_slug().to_string(),
            format!("{host}{path}"),
            dedupe_detail,
        );
        if seen.insert(key) {
            let rendered_entry = if kind.class().is_security() {
                entry_to_json(entry)
            } else {
                perf_entry_to_json(entry)
            };
            out.push(HarFinding {
                kind,
                screen: screen.to_string(),
                host: host.clone(),
                path: path.clone(),
                entry: rendered_entry,
            });
        }
    };

    // 1. SecretInUrl: parameter name only, never value.
    for param in har.secret_url_params_for(idx) {
        push(Unsafe::SecretInUrl { param: param.clone() });
    }

    // 2. LooseCookie: missing Secure / HttpOnly / SameSite.
    for (name, missing) in loose_cookies(entry) {
        push(Unsafe::LooseCookie { name, missing });
    }

    // 3. WildcardCorsWithCredentials: ACAO: * + ACAC: true.
    if has_wildcard_cors_with_credentials(entry) {
        push(Unsafe::WildcardCorsWithCredentials);
    }

    // 4. MixedContent: http:// request from https:// app origin or https:// Referer/Origin header.
    if is_mixed_content(&parsed, entry, origin) {
        push(Unsafe::MixedContent);
    }

    // 5. UnknownHost: host outside app origin and allow_hosts.
    if is_unknown_host(host, origin, &cfg.allow_hosts) {
        push(Unsafe::UnknownHost);
    }

    // 6. UnboundedResponse: single response exceeds configured byte cap.
    let resp_bytes = response_payload_bytes(entry);
    if cfg.unbounded_bytes > 0 && resp_bytes > cfg.unbounded_bytes {
        push(Unsafe::UnboundedResponse {
            bytes: resp_bytes,
            limit: cfg.unbounded_bytes,
        });
    }
}

fn collect_n_plus_one_findings(
    har: &Scrubbed,
    threshold: usize,
    seen: &mut BTreeSet<(String, String, String, String)>,
    out: &mut Vec<HarFinding>,
) {
    let entries = har.entries();
    for (group, first_idx) in detect_n_plus_one_groups(entries, threshold) {
        let Some(sample) = entries.get(first_idx) else {
            continue;
        };
        let key = (
            har.screen().to_string(),
            "n-plus-one".to_string(),
            format!("{}{}", group.host, group.path_template),
            group.method.clone(),
        );
        if seen.insert(key) {
            out.push(HarFinding {
                kind: Unsafe::NPlusOne {
                    method: group.method,
                    count: group.count,
                },
                screen: har.screen().to_string(),
                host: group.host,
                path: group.path_template,
                entry: perf_entry_to_json(sample),
            });
        }
    }
}

fn loose_cookies(entry: &RawEntry) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    let mut seen_names = BTreeSet::new();

    for h in &entry.response.headers {
        if !h.name.trim().eq_ignore_ascii_case("set-cookie") {
            continue;
        }
        for cookie in super::scrub::split_set_cookie_values(&h.value) {
            let (name, missing) = check_set_cookie_header(cookie);
            seen_names.insert(name.to_ascii_lowercase());
            if !missing.is_empty() {
                out.push((name, missing));
            }
        }
    }

    for c in &entry.response.cookies {
        if seen_names.contains(&c.name.to_ascii_lowercase()) {
            continue;
        }
        let mut missing = Vec::new();
        if c.secure != Some(true) {
            missing.push("Secure".to_string());
        }
        if c.http_only != Some(true) {
            missing.push("HttpOnly".to_string());
        }
        if !c.same_site.as_deref().is_some_and(is_valid_same_site) {
            missing.push("SameSite".to_string());
        }
        if !missing.is_empty() {
            out.push((c.name.clone(), missing));
        }
    }

    out
}

fn check_set_cookie_header(value: &str) -> (String, Vec<String>) {
    let mut parts = value.split(';');
    let first = parts.next().unwrap_or_default().trim();
    let name = first.split_once('=').map_or(first, |(n, _)| n.trim()).to_string();
    let mut has_secure = false;
    let mut has_http_only = false;
    let mut has_same_site = false;

    for attr in parts {
        let trimmed = attr.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower == "secure" {
            has_secure = true;
        } else if lower == "httponly" {
            has_http_only = true;
        } else if let Some(val) = lower.strip_prefix("samesite=") {
            if is_valid_same_site(val) {
                has_same_site = true;
            }
        }
    }

    let mut missing = Vec::new();
    if !has_secure {
        missing.push("Secure".to_string());
    }
    if !has_http_only {
        missing.push("HttpOnly".to_string());
    }
    if !has_same_site {
        missing.push("SameSite".to_string());
    }
    (name, missing)
}

fn is_valid_same_site(val: &str) -> bool {
    matches!(val.trim().to_ascii_lowercase().as_str(), "strict" | "lax" | "none")
}

fn has_wildcard_cors_with_credentials(entry: &RawEntry) -> bool {
    let mut wildcard_origin = false;
    let mut allow_creds = false;
    for h in &entry.response.headers {
        let name = h.name.trim();
        let val = h.value.trim();
        if name.eq_ignore_ascii_case("access-control-allow-origin") && val == "*" {
            wildcard_origin = true;
        } else if name.eq_ignore_ascii_case("access-control-allow-credentials") && val.eq_ignore_ascii_case("true") {
            allow_creds = true;
        }
    }
    wildcard_origin && allow_creds
}

fn is_mixed_content(parsed: &ParsedUrl, entry: &RawEntry, origin: Option<&AppOrigin>) -> bool {
    if parsed.scheme != "http" {
        return false;
    }
    if origin.is_some_and(|o| o.scheme == "https") {
        return true;
    }
    entry.request.headers.iter().any(|h| {
        (h.name.trim().eq_ignore_ascii_case("referer") || h.name.trim().eq_ignore_ascii_case("origin"))
            && h.value.trim().to_ascii_lowercase().starts_with("https://")
    })
}

fn is_unknown_host(host: &str, origin: Option<&AppOrigin>, allow_hosts: &[String]) -> bool {
    if allow_hosts.iter().any(|allowed| !allowed.trim().is_empty()) {
        return !allow_hosts.iter().any(|allowed| host_matches_pattern(host, allowed));
    }
    !origin.is_some_and(|o| o.host.eq_ignore_ascii_case(host))
}

fn host_matches_pattern(host: &str, pattern: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    let p = pattern.trim().to_ascii_lowercase();
    if p.is_empty() {
        return false;
    }
    if let Some(suffix) = p.strip_prefix("*.") {
        h.ends_with(&format!(".{suffix}"))
    } else {
        h == p
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::har::scrub::scrub_json;
    use anyhow::Result;

    fn sample_har() -> Result<Scrubbed> {
        let raw = r#"{
            "log": {
                "version": "1.2",
                "entries": [
                    {
                        "startedDateTime": "2026-12-20T10:00:00.000Z",
                        "time": 120.0,
                        "request": { "method": "GET", "url": "https://app.example.dev/dashboard" },
                        "response": {
                            "status": 200,
                            "headers": [
                                {"name": "Set-Cookie", "value": "sid=secret123; Path=/; HttpOnly"}
                            ],
                            "content": { "size": 4000, "mimeType": "text/html" },
                            "_transferSize": 4200
                        }
                    },
                    {
                        "startedDateTime": "2026-12-20T10:00:00.100Z",
                        "time": 950.0,
                        "request": { "method": "GET", "url": "https://api.example.dev/v1/feed?api_key=leak999" },
                        "response": {
                            "status": 200,
                            "headers": [
                                {"name": "Access-Control-Allow-Origin", "value": "*"},
                                {"name": "Access-Control-Allow-Credentials", "value": "true"}
                            ],
                            "content": { "size": 1000, "mimeType": "application/json" },
                            "_transferSize": 1200
                        }
                    },
                    {
                        "startedDateTime": "2026-12-20T10:00:00.100Z",
                        "time": 950.0,
                        "request": { "method": "GET", "url": "https://api.example.dev/v1/feed?api_key=leak999" },
                        "response": {
                            "status": 200,
                            "content": { "size": 1000, "mimeType": "application/json" },
                            "_transferSize": 1200
                        }
                    },
                    {
                        "startedDateTime": "2026-12-20T10:00:00.500Z",
                        "time": 50.0,
                        "request": { "method": "GET", "url": "http://tracker.evil.test/pixel.gif" },
                        "response": {
                            "status": 200,
                            "content": { "size": 100, "mimeType": "image/gif" },
                            "_transferSize": 150
                        }
                    }
                ]
            }
        }"#;
        scrub_json("dashboard", raw)
    }

    #[test]
    fn computes_deterministic_numbers_and_all_unsafe_findings() -> Result<()> {
        let har = sample_har()?;
        let cfg = AnalysisConfig {
            slow_ms: 800,
            allow_hosts: vec!["app.example.dev".into(), "api.example.dev".into()],
            ..AnalysisConfig::default()
        };
        let report = analyze(&[har], &cfg);
        assert_eq!(report.requests, 4);
        assert_eq!(report.bytes, 4200 + 1200 + 1200 + 150);
        assert_eq!(report.dupes, 1);
        assert_eq!(report.slow, 2);
        assert_eq!(report.max_waterfall_ms, 1050);

        let names: Vec<(&str, f64)> = report.numbers.iter().map(|n| (n.metric.as_str(), n.value)).collect();
        assert_eq!(
            names,
            vec![
                ("net-requests", 4.0),
                ("net-bytes", 6750.0),
                ("net-dupes", 1.0),
                ("net-slow", 2.0),
                ("net-requests:dashboard", 4.0),
                ("net-bytes:dashboard", 6750.0),
                ("net-dupes:dashboard", 1.0),
                ("net-slow:dashboard", 2.0),
            ]
        );

        let kinds: Vec<&str> = report.findings.iter().map(|f| f.kind.kind_slug()).collect();
        assert!(kinds.contains(&"loose-cookie"), "{kinds:?}");
        assert!(kinds.contains(&"secret-in-url"), "{kinds:?}");
        assert!(kinds.contains(&"wildcard-cors-with-credentials"), "{kinds:?}");
        assert!(kinds.contains(&"mixed-content"), "{kinds:?}");
        let unknown_hosts: Vec<&str> = report
            .findings
            .iter()
            .filter(|f| matches!(f.kind, Unsafe::UnknownHost))
            .map(|f| f.host.as_str())
            .collect();
        assert_eq!(unknown_hosts, ["tracker.evil.test"]);
        // Verify no raw secret leaked into any finding entry JSON.
        for f in &report.findings {
            assert!(!f.entry.contains("secret123"), "{}", f.entry);
            assert!(!f.entry.contains("leak999"), "{}", f.entry);
        }
        Ok(())
    }

    #[test]
    fn detects_n_plus_one_unbounded_and_budget_breaches() -> Result<()> {
        let mut entries = String::new();
        for id in 1..=6 {
            if !entries.is_empty() {
                entries.push(',');
            }
            let size = if id == 6 { 3_000_000 } else { 512 };
            entries.push_str(&format!(
                r#"{{"startedDateTime":"2026-12-20T10:00:00.000Z","time":40.0,"request":{{"method":"GET","url":"https://app.example.dev/api/users/{id}"}},"response":{{"status":200,"content":{{"size":{size},"mimeType":"application/json"}},"_transferSize":{size}}}}}"#
            ));
        }
        let raw = format!(r#"{{"log":{{"version":"1.2","entries":[{entries}]}}}}"#);
        let har = scrub_json("users", &raw)?;
        let cfg = AnalysisConfig {
            slow_ms: 800,
            unbounded_bytes: 2_000_000,
            n_plus_one_threshold: 5,
            max_requests: Some(4),
            max_bytes: Some(1_000_000),
            ..AnalysisConfig::default()
        };
        let report = analyze(&[har], &cfg);
        assert_eq!(report.budget_breaches.len(), 2, "{:?}", report.budget_breaches);
        assert!(report
            .findings
            .iter()
            .any(|f| matches!(&f.kind, Unsafe::NPlusOne { count: 6, .. }) && f.path == "/api/users/:id"));
        assert!(report
            .findings
            .iter()
            .any(|f| matches!(&f.kind, Unsafe::UnboundedResponse { bytes: 3_000_000, .. })));
        Ok(())
    }

    #[test]
    fn requests_differing_only_by_redacted_secret_token_are_not_counted_as_dupes() -> Result<()> {
        let raw = r#"{
            "log": {
                "version": "1.2",
                "entries": [
                    {
                        "startedDateTime": "2026-12-20T10:00:00.000Z",
                        "time": 10.0,
                        "request": { "method": "GET", "url": "https://app.example.dev/api/data?token=alpha_one" },
                        "response": { "status": 200, "content": { "size": 50 }, "bodySize": 50 }
                    },
                    {
                        "startedDateTime": "2026-12-20T10:00:00.100Z",
                        "time": 10.0,
                        "request": { "method": "GET", "url": "https://app.example.dev/api/data?token=beta_two" },
                        "response": { "status": 200, "content": { "size": 50 }, "bodySize": 50 }
                    },
                    {
                        "startedDateTime": "2026-12-20T10:00:00.200Z",
                        "time": 10.0,
                        "request": { "method": "GET", "url": "https://app.example.dev/api/data?token=alpha_one" },
                        "response": { "status": 200, "content": { "size": 50 }, "bodySize": 50 }
                    }
                ]
            }
        }"#;
        let har = scrub_json("tokens", raw)?;
        let report = analyze(&[har], &AnalysisConfig::default());
        // Two identical `alpha_one` calls produce 1 dupe; `beta_two` is distinct and not counted as a second dupe.
        assert_eq!(report.dupes, 1, "{report:?}");
        Ok(())
    }

    #[test]
    fn unbounded_response_finding_omits_large_response_body_from_entry_json() -> Result<()> {
        let huge = format!(r#"{{"data":"{}"}}"#, "x".repeat(2_500_000 - 11));
        assert_eq!(huge.len(), 2_500_000);
        let raw = serde_json::json!({
            "log": {
                "version": "1.2",
                "entries": [{
                    "startedDateTime": "2026-12-20T10:00:00.000Z",
                    "time": 80.0,
                    "request": { "method": "GET", "url": "https://app.example.dev/api/export" },
                    "response": {
                        "status": 200,
                        "content": { "size": 2_500_000, "mimeType": "application/json", "text": huge },
                        "_transferSize": 2_500_000
                    }
                }]
            }
        })
        .to_string();
        let har = scrub_json("export", &raw)?;
        let report = analyze(&[har], &AnalysisConfig::default());
        let finding = report
            .findings
            .iter()
            .find(|f| matches!(f.kind, Unsafe::UnboundedResponse { .. }))
            .ok_or_else(|| anyhow::anyhow!("missing UnboundedResponse finding"))?;
        assert!(
            finding.entry.len() < 4_096,
            "entry JSON should be compact, got {} bytes",
            finding.entry.len()
        );
        assert!(finding.entry.contains("<omitted 2500000 bytes>"), "{}", finding.entry);
        assert!(!finding.entry.contains("xxxxxxxxxx"));
        Ok(())
    }

    #[test]
    fn performance_findings_omit_security_evidence_from_same_entry() -> Result<()> {
        let raw = r#"{
            "log": {
                "pages": [{"title": "https://app.example/?token=page-canary"}],
                "entries": [{
                    "startedDateTime": "2026-12-20T10:00:00.000Z",
                    "time": 80.0,
                    "request": {
                        "method": "GET",
                        "url": "https://app.example/api/export?%74oken=query-canary&page=1",
                        "headers": [
                            {"name": "Authorization", "value": "Bearer secret-auth"},
                            {"name": "Accept-Encoding", "value": "gzip"}
                        ],
                        "queryString": [
                            {"name": "%74oken", "value": "query-canary"},
                            {"name": "page", "value": "1"}
                        ]
                    },
                    "response": {
                        "status": 200,
                        "headers": [
                            {"name": "Access-Control-Allow-Origin", "value": "*"},
                            {"name": "Access-Control-Allow-Credentials", "value": "true"},
                            {"name": "Set-Cookie", "value": "sid=cookie-canary; Path=/"},
                            {"name": "Content-Type", "value": "application/json"}
                        ],
                        "cookies": [{"name": "sid", "value": "cookie-canary"}],
                        "content": {"size": 3000000, "mimeType": "application/json"}
                    }
                }]
            }
        }"#;
        let har = scrub_json("home", raw)?;
        let report = analyze(&[har], &AnalysisConfig::default());
        let unbounded = report
            .findings
            .iter()
            .find(|f| matches!(f.kind, Unsafe::UnboundedResponse { .. }))
            .ok_or_else(|| anyhow::anyhow!("missing UnboundedResponse"))?;
        for forbidden in [
            "Access-Control-Allow-Credentials",
            "Access-Control-Allow-Origin",
            "Set-Cookie",
            "Authorization",
            "query-canary",
            "cookie-canary",
            "%74oken",
            "token",
            "<redacted>",
        ] {
            assert!(
                !unbounded.entry.contains(forbidden),
                "UnboundedResponse entry leaked `{forbidden}`:\n{}",
                unbounded.entry
            );
        }
        assert!(unbounded.entry.contains("page=1"), "{}", unbounded.entry);
        assert!(unbounded.entry.contains("Content-Type"), "{}", unbounded.entry);
        Ok(())
    }

    const POST_DATA_PARAMS_HAR: &str = r#"{
        "log": {
            "version": "1.2",
            "entries": [
                {
                    "startedDateTime": "2026-12-20T10:00:00.000Z",
                    "time": 10.0,
                    "request": {
                        "method": "POST",
                        "url": "https://app.example.dev/api/form",
                        "postData": {
                            "mimeType": "application/x-www-form-urlencoded",
                            "params": [{"name": "item", "value": "1"}]
                        }
                    },
                    "response": { "status": 200, "content": { "size": 20 } }
                },
                {
                    "startedDateTime": "2026-12-20T10:00:00.050Z",
                    "time": 10.0,
                    "request": {
                        "method": "POST",
                        "url": "https://app.example.dev/api/form",
                        "postData": {
                            "mimeType": "application/x-www-form-urlencoded",
                            "params": [{"name": "item", "value": "2"}]
                        }
                    },
                    "response": { "status": 200, "content": { "size": 20 } }
                },
                {
                    "startedDateTime": "2026-12-20T10:00:00.100Z",
                    "time": 10.0,
                    "request": {
                        "method": "POST",
                        "url": "https://app.example.dev/api/form",
                        "postData": {
                            "mimeType": "application/x-www-form-urlencoded",
                            "params": [{"name": "item", "value": "1"}]
                        }
                    },
                    "response": { "status": 200, "content": { "size": 20 } }
                },
                {
                    "startedDateTime": "2026-12-20T10:00:00.150Z",
                    "time": 10.0,
                    "request": {
                        "method": "POST",
                        "url": "https://app.example.dev/api/auth",
                        "postData": {
                            "mimeType": "application/x-www-form-urlencoded",
                            "params": [{"name": "token", "value": "alpha_secret"}]
                        }
                    },
                    "response": { "status": 200, "content": { "size": 20 } }
                },
                {
                    "startedDateTime": "2026-12-20T10:00:00.200Z",
                    "time": 10.0,
                    "request": {
                        "method": "POST",
                        "url": "https://app.example.dev/api/auth",
                        "postData": {
                            "mimeType": "application/x-www-form-urlencoded",
                            "params": [{"name": "token", "value": "beta_secret"}]
                        }
                    },
                    "response": { "status": 200, "content": { "size": 20 } }
                }
            ]
        }
    }"#;

    #[test]
    fn post_requests_with_different_post_data_params_and_no_text_are_not_duplicates() -> Result<()> {
        let har = scrub_json("forms", POST_DATA_PARAMS_HAR)?;
        let report = analyze(&[har], &AnalysisConfig::default());
        // Only the two identical `item=1` POSTs count as 1 duplicate; `item=2` and the two distinct secret params do not.
        assert_eq!(report.dupes, 1, "{report:?}");
        Ok(())
    }

    #[test]
    fn url_credentials_generate_secret_in_url_finding_without_leaking_creds() -> Result<()> {
        let raw = r#"{
            "log": {
                "version": "1.2",
                "entries": [{
                    "startedDateTime": "2026-12-20T10:00:00.000Z",
                    "time": 15.0,
                    "request": { "method": "GET", "url": "https://user:password@app.example/" },
                    "response": { "status": 200, "content": { "size": 10 } }
                }]
            }
        }"#;
        let har = scrub_json("home", raw)?;
        let report = analyze(&[har], &AnalysisConfig::default());
        let finding = report
            .findings
            .iter()
            .find(|f| matches!(&f.kind, Unsafe::SecretInUrl { param } if param == "userinfo"))
            .ok_or_else(|| anyhow::anyhow!("expected SecretInUrl userinfo finding: {:?}", report.findings))?;
        assert_eq!(finding.host, "app.example");
        assert_eq!(finding.path, "/");
        assert_eq!(finding.kind.summary(), "credentials passed in URL userinfo");
        assert!(!finding.entry.contains("user:password"), "{}", finding.entry);
        assert!(
            finding.entry.contains("https://<redacted>@app.example/"),
            "{}",
            finding.entry
        );
        Ok(())
    }

    #[test]
    fn explicit_allow_hosts_flags_inferred_origin_and_strips_signed_url_from_perf_finding() -> Result<()> {
        let sig = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let raw = format!(
            r#"{{"log":{{"entries":[{{"request":{{"method":"GET","url":"https://other.example/export?X-Amz-Signature={sig}&X-Amz-Credential=demo"}},"response":{{"status":200,"content":{{"size":3500000}}}}}}]}}}}"#
        );
        let har = scrub_json("home", &raw)?;
        // Empty allow_hosts trusts the inferred origin (`other.example`).
        let default_report = analyze(std::slice::from_ref(&har), &AnalysisConfig::default());
        assert!(!default_report
            .findings
            .iter()
            .any(|f| matches!(f.kind, Unsafe::UnknownHost)));

        // Explicit allow_hosts enforces the allowlist even for the sole/inferred origin.
        let cfg = AnalysisConfig {
            allow_hosts: vec!["app.example".into()],
            ..AnalysisConfig::default()
        };
        let report = analyze(&[har], &cfg);
        assert!(report
            .findings
            .iter()
            .any(|f| matches!(f.kind, Unsafe::UnknownHost) && f.host == "other.example"));
        assert!(report
            .findings
            .iter()
            .any(|f| matches!(&f.kind, Unsafe::SecretInUrl { param } if param == "X-Amz-Signature")));
        assert!(report
            .findings
            .iter()
            .any(|f| matches!(&f.kind, Unsafe::SecretInUrl { param } if param == "X-Amz-Credential")));
        let perf = report
            .findings
            .iter()
            .find(|f| matches!(f.kind, Unsafe::UnboundedResponse { .. }))
            .ok_or_else(|| anyhow::anyhow!("missing UnboundedResponse finding"))?;
        for forbidden in [sig, "demo", "X-Amz-Signature", "X-Amz-Credential"] {
            assert!(
                !perf.entry.contains(forbidden),
                "perf entry leaked `{forbidden}`:\n{}",
                perf.entry
            );
        }
        Ok(())
    }

    #[test]
    fn multiline_set_cookie_redacts_every_cookie_and_checks_each_independently() -> Result<()> {
        let raw = r#"{
            "log": {
                "version": "1.2",
                "entries": [{
                    "startedDateTime": "2026-12-20T10:00:00.000Z",
                    "time": 20.0,
                    "request": { "method": "GET", "url": "https://app.example/login" },
                    "response": {
                        "status": 200,
                        "headers": [{
                            "name": "Set-Cookie",
                            "value": "loose_one=firstSecretValue; Path=/\nstrict_two=secondSecretValue; Path=/; Secure; HttpOnly; SameSite=Strict\nloose_three=thirdSecretValue; Path=/; Secure"
                        }],
                        "content": { "size": 50 }
                    }
                }]
            }
        }"#;
        let har = scrub_json("login", raw)?;
        let report = analyze(&[har], &AnalysisConfig::default());
        let loose: Vec<_> = report
            .findings
            .iter()
            .filter_map(|f| match &f.kind {
                Unsafe::LooseCookie { name, missing } => Some((name.as_str(), missing.clone(), f.entry.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(loose.len(), 2, "expected loose_one and loose_three only: {loose:?}");
        assert!(loose.iter().any(|(n, m, _)| *n == "loose_one"
            && m == &vec!["Secure".to_string(), "HttpOnly".to_string(), "SameSite".to_string()]));
        assert!(loose
            .iter()
            .any(|(n, m, _)| *n == "loose_three" && m == &vec!["HttpOnly".to_string(), "SameSite".to_string()]));
        for (_, _, entry) in loose {
            for secret in ["firstSecretValue", "secondSecretValue", "thirdSecretValue"] {
                assert!(!entry.contains(secret), "finding entry leaked `{secret}`:\n{entry}");
            }
        }
        Ok(())
    }

    #[test]
    fn omitted_body_size_counts_content_size_for_byte_budgets_and_strips_oauth_code_from_perf_finding() -> Result<()> {
        let raw = r#"{
            "log": {
                "version": "1.2",
                "entries": [{
                    "startedDateTime": "2026-12-20T10:00:00.000Z",
                    "time": 65.0,
                    "request": {
                        "method": "GET",
                        "url": "https://app.example/oauth/callback?code=demoAuthCode&state=ok",
                        "queryString": [
                            {"name": "code", "value": "demoAuthCode"},
                            {"name": "state", "value": "ok"}
                        ]
                    },
                    "response": {
                        "status": 200,
                        "content": { "size": 3100000, "mimeType": "application/json" }
                    }
                }]
            }
        }"#;
        let har = scrub_json("oauth", raw)?;
        let cfg = AnalysisConfig {
            max_bytes: Some(2_000_000),
            ..AnalysisConfig::default()
        };
        let report = analyze(&[har], &cfg);
        assert_eq!(report.bytes, 3_100_000);
        assert!(
            report
                .budget_breaches
                .iter()
                .any(|b| b.metric == "net-bytes" && b.actual == 3_100_000 && b.limit == 2_000_000),
            "expected net-bytes breach: {:?}",
            report.budget_breaches
        );
        assert!(report
            .findings
            .iter()
            .any(|f| matches!(&f.kind, Unsafe::SecretInUrl { param } if param == "code")));
        let unbounded = report
            .findings
            .iter()
            .find(|f| matches!(f.kind, Unsafe::UnboundedResponse { bytes: 3_100_000, .. }))
            .ok_or_else(|| anyhow::anyhow!("missing UnboundedResponse finding: {:?}", report.findings))?;
        for forbidden in ["demoAuthCode", "code=", "\"code\"", "<redacted>"] {
            assert!(
                !unbounded.entry.contains(forbidden),
                "UnboundedResponse entry leaked `{forbidden}`:\n{}",
                unbounded.entry
            );
        }
        assert!(unbounded.entry.contains("state=ok"), "{}", unbounded.entry);
        Ok(())
    }

    #[test]
    fn omitted_time_uses_timings_fallback_for_slow_waterfall_and_budgets() -> Result<()> {
        let raw = r#"{
            "log": {
                "version": "1.2",
                "entries": [{
                    "startedDateTime": "2026-12-20T10:00:00.000Z",
                    "timings": { "blocked": -1, "dns": -1, "connect": -1, "send": 0, "wait": 1250, "receive": 0 },
                    "request": { "method": "GET", "url": "https://app.example/api/slow" },
                    "response": { "status": 200, "content": { "size": 120 } }
                }]
            }
        }"#;
        let har = scrub_json("slow-timings", raw)?;
        let cfg = AnalysisConfig {
            slow_ms: 500,
            max_slow: Some(0),
            max_waterfall_ms: Some(1000),
            ..AnalysisConfig::default()
        };
        let report = analyze(&[har], &cfg);
        assert_eq!(report.slow, 1, "expected 1 slow request via timings.wait fallback");
        assert_eq!(
            report.max_waterfall_ms, 1250,
            "expected 1250ms waterfall via timings.wait"
        );
        let slow_metric = report.numbers.iter().find(|n| n.metric == "net-slow").map(|n| n.value);
        assert_eq!(slow_metric, Some(1.0));
        assert!(
            report
                .budget_breaches
                .iter()
                .any(|b| b.metric == "net-slow" && b.actual == 1 && b.limit == 0),
            "expected net-slow breach: {:?}",
            report.budget_breaches
        );
        assert!(
            report
                .budget_breaches
                .iter()
                .any(|b| b.metric == "net-waterfall-ms" && b.actual == 1250 && b.limit == 1000),
            "expected net-waterfall-ms breach: {:?}",
            report.budget_breaches
        );
        Ok(())
    }

    #[test]
    fn waterfall_conservatively_includes_entries_with_missing_or_invalid_timestamps() -> Result<()> {
        // Exact reviewer repro: 10ms timestamped entry + 5000ms untimestamped entry must not report a 10ms waterfall.
        let raw = r#"{"log":{"entries":[
            {"startedDateTime":"2026-01-01T00:00:00Z","time":10,"request":{"url":"https://app.example/"},"response":{}},
            {"time":5000,"request":{"url":"https://app.example/slow"},"response":{}}
        ]}}"#;
        let report = analyze(
            &[scrub_json("home", raw)?],
            &AnalysisConfig {
                max_waterfall_ms: Some(1000),
                ..AnalysisConfig::default()
            },
        );
        assert_eq!(report.max_waterfall_ms, 5010);
        assert!(
            report
                .budget_breaches
                .iter()
                .any(|b| b.metric == "net-waterfall-ms" && b.actual == 5010 && b.limit == 1000),
            "expected net-waterfall-ms breach: {:?}",
            report.budget_breaches
        );

        // Parallel timestamped entries (span 200ms) + malformed timestamp entry (300ms) -> 500ms.
        let mixed = r#"{"log":{"entries":[
            {"startedDateTime":"2026-01-01T00:00:00.000Z","time":200,"request":{"url":"https://app.example/a"},"response":{}},
            {"startedDateTime":"2026-01-01T00:00:00.000Z","time":150,"request":{"url":"https://app.example/b"},"response":{}},
            {"startedDateTime":"not-a-timestamp","time":300,"request":{"url":"https://app.example/c"},"response":{}}
        ]}}"#;
        let report_mixed = analyze(
            &[scrub_json("mixed", mixed)?],
            &AnalysisConfig {
                max_waterfall_ms: Some(400),
                ..AnalysisConfig::default()
            },
        );
        assert_eq!(report_mixed.max_waterfall_ms, 500);
        assert!(
            report_mixed
                .budget_breaches
                .iter()
                .any(|b| b.metric == "net-waterfall-ms" && b.actual == 500 && b.limit == 400),
            "expected net-waterfall-ms breach for invalid timestamp: {:?}",
            report_mixed.budget_breaches
        );
        Ok(())
    }

    #[test]
    fn request_header_bytes_count_toward_budget_and_bare_query_token_uses_safe_finding() -> Result<()> {
        let raw = r#"{"log":{"version":"1.2","entries":[{"request":{"method":"GET","url":"https://app.example/home?ghp_SYNTHETIC_ONLY","queryString":[{"name":"ghp_SYNTHETIC_ONLY","value":""}],"headersSize":512},"response":{"status":200,"bodySize":0,"headersSize":100,"content":{"size":0}}}]}}"#;
        let report = analyze(
            &[scrub_json("home", raw)?],
            &AnalysisConfig {
                max_bytes: Some(500),
                ..AnalysisConfig::default()
            },
        );
        assert_eq!(report.bytes, 612);
        assert!(
            report
                .budget_breaches
                .iter()
                .any(|b| b.metric == "net-bytes" && b.actual == 612 && b.limit == 500),
            "expected net-bytes breach including request headers: {:?}",
            report.budget_breaches
        );
        let secret = report
            .findings
            .iter()
            .find(|f| matches!(f.kind, Unsafe::SecretInUrl { .. }))
            .ok_or_else(|| anyhow::anyhow!("expected SecretInUrl finding: {:?}", report.findings))?;
        assert_eq!(secret.kind, Unsafe::SecretInUrl { param: "query".into() });
        assert!(!secret.kind.summary().contains("ghp_SYNTHETIC_ONLY"));
        assert!(!secret.dedupe_key().contains("ghp_SYNTHETIC_ONLY"));
        assert!(!secret.entry.contains("ghp_SYNTHETIC_ONLY"));
        Ok(())
    }

    #[test]
    fn analyze_ab_runs_preserves_base_only_findings_while_scoping_budgets_to_head() -> Result<()> {
        let base_raw = r#"{"log":{"version":"1.2","entries":[
            {"request":{"method":"GET","url":"https://app.example/a?token=base_secret"},"response":{"status":200,"content":{"size":50}}},
            {"request":{"method":"GET","url":"https://evil.example/pixel"},"response":{"status":200,"content":{"size":50}}},
            {"request":{"method":"GET","url":"https://app.example/b"},"response":{"status":200,"content":{"size":50}}}
        ]}}"#;
        let head_raw = r#"{"log":{"version":"1.2","entries":[
            {"request":{"method":"GET","url":"https://app.example/a"},"response":{"status":200,"content":{"size":50}}}
        ]}}"#;
        let cfg = AnalysisConfig {
            allow_hosts: vec!["app.example".into()],
            max_requests: Some(2),
            ..AnalysisConfig::default()
        };
        let (breaches, found) = analyze_ab_runs(
            &[vec![scrub_json("home", base_raw)?]],
            &[vec![scrub_json("home", head_raw)?]],
            &cfg,
        );
        assert!(
            breaches.is_empty(),
            "base overrun must not fail head budget: {breaches:?}"
        );
        assert!(found
            .iter()
            .any(|f| matches!(&f.kind, Unsafe::SecretInUrl { param } if param == "token")));
        assert!(found.iter().any(|f| matches!(f.kind, Unsafe::UnknownHost)));
        Ok(())
    }
}
