//! Pure benchmark comparison + confidence.
//!
//! Turns a PR run's metric + a baseline's metric into a delta on the combined
//! **Execution+Commit** budget, plus a confidence read expressed in sigmas
//! against the measured noise floor. Pure and side-effect-free; reporters
//! consume these values to render headlines, summaries, and verdicts.
//!
//! Why Execution+Commit and not wall-clock: the two buckets vary inversely
//! run-to-run but their **sum is conserved** at a low CV, while envelope
//! wall-clock carries VM-boot / archive / teardown noise unrelated to the
//! benched code (see the variance study + roadmap-v7).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sbgh_core::benchmark_report::{
    BenchmarkComparisonSide, BenchmarkComparisonTable, BenchmarkTimingRow,
};
use sbgh_core::db::{BaselineSelection, BenchmarkRunMetric};
use sbgh_core::models::{JobMetric, SubmissionSpec};
use uuid::Uuid;

/// Confidence verdict for a delta, derived from how many sigmas it is against
/// the noise floor. `Provisional` means the noise floor isn't configured yet
/// (`noise_cv_pct` unset) — the delta is shown, the confidence isn't.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// `< 1σ` — within the noise; no signal.
    Inconclusive,
    /// `1–2σ` — weak signal.
    Weak,
    /// `2–3σ` — moderate.
    Moderate,
    /// `≥ 3σ` — strong (likely real).
    Strong,
    /// No `noise_cv_pct` configured — sigma unknown, delta only.
    Provisional,
}

/// The result of comparing a PR run against a baseline. Durations are the
/// combined Execution+Commit **totals** over the measured blocks (µs);
/// `delta_pct` is signed (`+` = slower than baseline). `sigma` is `None` when
/// the noise floor isn't configured.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Comparison {
    pub base_combined_us: i64,
    pub pr_combined_us: i64,
    pub delta_pct: f64,
    pub sigma: Option<f64>,
    pub verdict: Verdict,
}

impl Comparison {
    /// Combined Execution+Commit total of a metric (µs).
    fn combined(m: &JobMetric) -> i64 {
        m.execution_duration_us + m.commit_duration_us
    }
}

/// Per-variant run aggregate used by multi-variant comparisons.
#[derive(Debug, Clone, PartialEq)]
pub struct VariantRunStats {
    pub requested: i32,
    pub completed: usize,
    pub combined_mean_us: Option<f64>,
    /// Mean setup total across runs with promoted metrics.
    pub setup_mean_us: Option<f64>,
    /// Mean execution total across runs with promoted metrics.
    pub execution_mean_us: Option<f64>,
    /// Mean commit total across runs with promoted metrics.
    pub commit_mean_us: Option<f64>,
    pub combined_min_us: Option<i64>,
    pub combined_max_us: Option<i64>,
    pub combined_stddev_us: Option<f64>,
    pub combined_cv_pct: Option<f64>,
    pub workload: Option<WorkloadShape>,
    pub workload_consistent: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkloadShape {
    pub measured_blocks: i64,
    pub warmup_blocks: i64,
}

/// One spec/variant in a multi-variant comparison.
#[derive(Debug, Clone, PartialEq)]
pub struct ComparisonVariant {
    pub task_spec_id: Uuid,
    pub spec_index: i32,
    pub ref_display: String,
    pub commit: Option<String>,
    pub baseline_calibration_id: Option<i64>,
    pub stats: VariantRunStats,
}

/// Why a variant could not be compared against the baseline variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComparisonUnavailable {
    MissingBaselineMetric,
    MissingVariantMetric,
    IncomparableWorkload,
    DegenerateBaseline,
}

/// One variant's delta against the submission's baseline variant (spec 0).
#[derive(Debug, Clone, PartialEq)]
pub struct VariantDelta {
    pub variant: ComparisonVariant,
    pub comparison: Option<Comparison>,
    pub unavailable: Option<ComparisonUnavailable>,
}

/// Multi-variant comparison: one baseline variant plus N deltas against it.
#[derive(Debug, Clone, PartialEq)]
pub struct MultiVariantComparison {
    pub baseline: ComparisonVariant,
    pub variants: Vec<VariantDelta>,
}

impl MultiVariantComparison {
    pub fn from_specs(
        specs: &[SubmissionSpec],
        metrics_by_spec: &HashMap<Uuid, Vec<BenchmarkRunMetric>>,
        noise_cv_pct: Option<f64>,
    ) -> Option<Self> {
        let mut specs = specs.to_vec();
        specs.sort_by_key(|spec| spec.spec_index);
        let (baseline_spec, variant_specs) = specs.split_first()?;
        if variant_specs.is_empty() {
            return None;
        }

        let baseline = variant_from_spec(baseline_spec, metrics_by_spec);
        let variants = variant_specs
            .iter()
            .map(|spec| {
                let variant = variant_from_spec(spec, metrics_by_spec);
                let (comparison, unavailable) =
                    compare_variant(&baseline.stats, &variant.stats, noise_cv_pct);
                VariantDelta {
                    variant,
                    comparison,
                    unavailable,
                }
            })
            .collect();

        Some(Self { baseline, variants })
    }
}

fn variant_from_spec(
    spec: &SubmissionSpec,
    metrics_by_spec: &HashMap<Uuid, Vec<BenchmarkRunMetric>>,
) -> ComparisonVariant {
    let metrics = metrics_by_spec
        .get(&spec.id)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    ComparisonVariant {
        task_spec_id: spec.id,
        spec_index: spec.spec_index,
        ref_display: spec.git_ref_display.clone(),
        commit: spec.git_commit_hash.clone(),
        baseline_calibration_id: spec.baseline_calibration_id,
        stats: VariantRunStats::from_metrics(spec.requested_run_count, metrics),
    }
}

impl VariantRunStats {
    pub fn from_metrics(requested: i32, runs: &[BenchmarkRunMetric]) -> Self {
        let mut values = Vec::with_capacity(runs.len());
        let mut workload = None;
        let mut workload_consistent = true;

        for run in runs {
            values.push(Comparison::combined(&run.metric));
            let shape = WorkloadShape {
                measured_blocks: run.metric.measured_blocks,
                warmup_blocks: run.metric.warmup_blocks,
            };
            match workload {
                Some(existing) if existing != shape => workload_consistent = false,
                None => workload = Some(shape),
                _ => {}
            }
        }

        let aggregate = aggregate_values(&values);
        Self {
            requested,
            completed: runs.len(),
            setup_mean_us: mean_metric(runs, |m| m.setup_duration_us),
            execution_mean_us: mean_metric(runs, |m| m.execution_duration_us),
            commit_mean_us: mean_metric(runs, |m| m.commit_duration_us),
            combined_mean_us: aggregate
                .as_ref()
                .map(|stats| stats.mean_us),
            combined_min_us: aggregate
                .as_ref()
                .map(|stats| stats.min_us),
            combined_max_us: aggregate
                .as_ref()
                .map(|stats| stats.max_us),
            combined_stddev_us: aggregate
                .as_ref()
                .map(|stats| stats.stddev_us),
            combined_cv_pct: aggregate
                .as_ref()
                .map(|stats| stats.cv_pct),
            workload,
            workload_consistent,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct AggregateStats {
    min_us: i64,
    max_us: i64,
    mean_us: f64,
    stddev_us: f64,
    cv_pct: f64,
}

fn aggregate_values(values: &[i64]) -> Option<AggregateStats> {
    let first = *values.first()?;
    let (mut min_us, mut max_us) = (first, first);
    let mut sum = 0.0;
    for &value in values {
        min_us = min_us.min(value);
        max_us = max_us.max(value);
        sum += value as f64;
    }
    let count = values.len() as f64;
    let mean_us = sum / count;
    let variance = if values.len() > 1 {
        values
            .iter()
            .map(|value| {
                let delta = *value as f64 - mean_us;
                delta * delta
            })
            .sum::<f64>()
            / (count - 1.0)
    } else {
        0.0
    };
    let stddev_us = variance.sqrt();
    let cv_pct = if mean_us > 0.0 { stddev_us / mean_us * 100.0 } else { 0.0 };
    Some(AggregateStats {
        min_us,
        max_us,
        mean_us,
        stddev_us,
        cv_pct,
    })
}

/// Compare aggregate headline timings using their observed noise.
pub fn compare_variant(
    baseline: &VariantRunStats,
    variant: &VariantRunStats,
    noise_cv_pct: Option<f64>,
) -> (Option<Comparison>, Option<ComparisonUnavailable>) {
    let Some(base_combined) = baseline.combined_mean_us else {
        return (None, Some(ComparisonUnavailable::MissingBaselineMetric));
    };
    let Some(variant_combined) = variant.combined_mean_us else {
        return (None, Some(ComparisonUnavailable::MissingVariantMetric));
    };
    let comparable_workload = baseline.workload_consistent
        && variant.workload_consistent
        && baseline.workload.is_some()
        && baseline.workload == variant.workload;
    if !comparable_workload {
        return (None, Some(ComparisonUnavailable::IncomparableWorkload));
    }
    if base_combined <= 0.0 {
        return (None, Some(ComparisonUnavailable::DegenerateBaseline));
    }

    let delta_pct = (variant_combined - base_combined) / base_combined * 100.0;
    let (sigma, verdict) =
        comparison_confidence(baseline, variant, base_combined, delta_pct, noise_cv_pct);

    (
        Some(Comparison {
            base_combined_us: base_combined.round() as i64,
            pr_combined_us: variant_combined.round() as i64,
            delta_pct,
            sigma,
            verdict,
        }),
        None,
    )
}

fn comparison_confidence(
    baseline: &VariantRunStats,
    variant: &VariantRunStats,
    base_combined: f64,
    delta_pct: f64,
    noise_cv_pct: Option<f64>,
) -> (Option<f64>, Verdict) {
    if baseline.completed > 1 && variant.completed > 1 {
        let base_stddev = baseline
            .combined_stddev_us
            .unwrap_or(0.0);
        let variant_stddev = variant
            .combined_stddev_us
            .unwrap_or(0.0);
        let standard_error_us = ((base_stddev * base_stddev / baseline.completed as f64)
            + (variant_stddev * variant_stddev / variant.completed as f64))
            .sqrt();
        if standard_error_us > 0.0 {
            let standard_error_pct = standard_error_us / base_combined * 100.0;
            let sigma = delta_pct.abs() / standard_error_pct;
            return (Some(sigma), verdict_for(sigma));
        }
        let sigma = if delta_pct == 0.0 { 0.0 } else { f64::INFINITY };
        return (Some(sigma), verdict_for(sigma));
    }

    match noise_cv_pct {
        Some(cv) if cv > 0.0 => {
            let sigma_diff = std::f64::consts::SQRT_2 * cv;
            let sigma = delta_pct.abs() / sigma_diff;
            (Some(sigma), verdict_for(sigma))
        }
        _ => (None, Verdict::Provisional),
    }
}

/// A [`Comparison`] plus the provenance the report renders: which baseline it
/// cites (repo/commit/ref/date/selection) and the PR head identity for the
/// cross-fork-safe diff link. Built by the reporter (Phase 3), consumed by
/// `bench_summary`.
#[derive(Debug, Clone)]
pub struct BaselineComparison {
    pub comparison: Option<Comparison>,
    /// Shared numeric table captured with this baseline selection.
    pub table: BenchmarkComparisonTable,
    /// Baseline repo `owner/name` — may differ from the PR's (fork PR vs.
    /// upstream baseline); used for the commit link.
    pub baseline_repo: String,
    pub baseline_commit: String,
    pub baseline_ref: String,
    pub baseline_committed_at: Option<DateTime<Utc>>,
    pub selection: BaselineSelection,
    /// The PR's base repo `owner/name` + head identity, for the
    /// `…/compare/<baseline>...<head_owner>:<head_ref>` diff link.
    pub base_repo: String,
    pub head_owner: String,
    pub head_ref: String,
}

/// Mean of a persisted timing column, rejecting invalid negative values.
fn mean_metric(runs: &[BenchmarkRunMetric], value: impl Fn(&JobMetric) -> i64) -> Option<f64> {
    if runs.is_empty()
        || runs
            .iter()
            .any(|run| value(&run.metric) < 0)
    {
        return None;
    }
    Some(
        runs.iter()
            .map(|run| value(&run.metric) as f64)
            .sum::<f64>()
            / runs.len() as f64,
    )
}

impl MultiVariantComparison {
    /// Build one numeric table per candidate without provider-specific markup.
    pub fn tables(&self) -> Vec<BenchmarkComparisonTable> {
        self.variants
            .iter()
            .map(|delta| {
                comparison_table(
                    side(
                        &self.baseline.ref_display,
                        self.baseline.commit.clone(),
                        &self.baseline.stats,
                    ),
                    side(
                        &delta.variant.ref_display,
                        delta.variant.commit.clone(),
                        &delta.variant.stats,
                    ),
                    &self.baseline.stats,
                    &delta.variant.stats,
                    delta.comparison,
                )
            })
            .collect()
    }
}

/// Build a PR table using the selected baseline and all promoted candidate runs.
pub fn baseline_table(
    baseline: (&str, &str, &VariantRunStats),
    candidate: (&str, &str, &VariantRunStats),
    comparison: Option<Comparison>,
) -> BenchmarkComparisonTable {
    comparison_table(
        side(baseline.0, Some(baseline.1.into()), baseline.2),
        side(candidate.0, Some(candidate.1.into()), candidate.2),
        baseline.2,
        candidate.2,
        comparison,
    )
}

/// Capture sampling metadata without manufacturing single-run variability.
fn side(
    reference: &str,
    commit: Option<String>,
    stats: &VariantRunStats,
) -> BenchmarkComparisonSide {
    BenchmarkComparisonSide {
        reference: reference.into(),
        commit,
        samples: stats.completed,
        requested: stats.requested.max(0) as usize,
        measured_entries: stats
            .workload
            .filter(|_| stats.workload_consistent)
            .and_then(|workload| u64::try_from(workload.measured_blocks).ok())
            .filter(|count| *count > 0),
        combined_stddev_us: (stats.completed > 1)
            .then_some(stats.combined_stddev_us)
            .flatten(),
    }
}

/// Compare phase means only when both aggregates describe the same workload.
fn comparison_table(
    baseline: BenchmarkComparisonSide,
    candidate: BenchmarkComparisonSide,
    base: &VariantRunStats,
    new: &VariantRunStats,
    comparison: Option<Comparison>,
) -> BenchmarkComparisonTable {
    let compatible = base.workload_consistent
        && new.workload_consistent
        && base.workload.is_some()
        && base.workload == new.workload;
    let denominator = baseline
        .measured_entries
        .filter(|_| compatible)
        .map(|n| n as f64);
    let mut rows = Vec::new();
    for (label, before, after) in [
        ("Execution + commit", base.combined_mean_us, new.combined_mean_us),
        ("Setup", base.setup_mean_us, new.setup_mean_us),
        ("Execution", base.execution_mean_us, new.execution_mean_us),
        ("Commit", base.commit_mean_us, new.commit_mean_us),
        (
            "Execution + commit / entry",
            base.combined_mean_us
                .zip(denominator)
                .map(|(v, n)| v / n),
            new.combined_mean_us
                .zip(denominator)
                .map(|(v, n)| v / n),
        ),
    ] {
        let unavailable = if before.is_none() || after.is_none() {
            Some("missing metrics or denominator".into())
        } else if !compatible {
            Some("incomparable workload".into())
        } else if before == Some(0.0) {
            Some("zero baseline; percentage unavailable".into())
        } else {
            None
        };
        let delta = before
            .zip(after)
            .filter(|_| compatible)
            .map(|(b, n)| n - b);
        rows.push(BenchmarkTimingRow {
            label: label.into(),
            baseline_us: before,
            candidate_us: after,
            delta_us: delta,
            delta_pct: delta
                .zip(before)
                .filter(|(_, b)| *b > 0.0)
                .map(|(d, b)| d / b * 100.0),
            unavailable,
        });
    }
    let headline = match comparison {
        Some(c) => {
            let verdict = match c.verdict {
                Verdict::Strong => "strong",
                Verdict::Moderate => "moderate",
                Verdict::Weak => "weak",
                Verdict::Inconclusive => "inconclusive",
                Verdict::Provisional => "provisional",
            };
            let direction = if c.delta_pct > 0.05 {
                "↑ slower"
            } else if c.delta_pct < -0.05 {
                "↓ faster"
            } else {
                "≈ no change"
            };
            let confidence = c
                .sigma
                .map(|z| format!("≈{z:.1}σ; {verdict}"))
                .unwrap_or_else(|| {
                    "provisional; set [reporting].noise_cv_pct to calibrate confidence".into()
                });
            format!(
                "Execution + commit: {:+.2}% {direction} ({confidence}); component deltas are descriptive",
                c.delta_pct
            )
        }
        None => {
            "Execution + commit: comparison unavailable; component deltas are descriptive".into()
        }
    };
    BenchmarkComparisonTable {
        baseline,
        candidate,
        headline,
        provenance: None,
        rows,
    }
}

fn verdict_for(z: f64) -> Verdict {
    if z < 1.0 {
        Verdict::Inconclusive
    } else if z < 2.0 {
        Verdict::Weak
    } else if z < 3.0 {
        Verdict::Moderate
    } else {
        Verdict::Strong
    }
}

#[cfg(test)]
mod tests {
    use sbgh_core::models::{BuildTarget, GitRefKind, TaskKind};

    use super::*;

    /// Build a metric with the given Execution+Commit split + block counts;
    /// other fields are irrelevant to `compare`.
    fn metric(exec_us: i64, commit_us: i64, measured: i64, warmup: i64) -> JobMetric {
        JobMetric {
            job_id: uuid::Uuid::nil(),
            envelope_duration_us: 0,
            replay_duration_us: 0,
            total_duration_us: 0,
            setup_duration_us: 0,
            execution_duration_us: exec_us,
            commit_duration_us: commit_us,
            clarity_runtime: 0,
            transactions: 0,
            read_length: 0,
            write_length: 0,
            measured_blocks: measured,
            warmup_blocks: warmup,
            created_at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
        }
    }

    fn spec(index: i32, rev: &str, requested: i32, calibration_id: Option<i64>) -> SubmissionSpec {
        SubmissionSpec {
            id: uuid::Uuid::from_u128((index + 1) as u128),
            task_submission_id: uuid::Uuid::from_u128(99),
            spec_index: index,
            requested_run_count: requested,
            baseline_calibration_id: calibration_id,
            github_repo_id: 10,
            task_kind: TaskKind::Benchmark,
            build_target: BuildTarget::StacksBench,
            git_ref_kind: GitRefKind::Branch,
            git_ref_display: rev.into(),
            git_commit_hash: Some(format!("{rev}-sha")),
            git_committed_at: None,
            workload_key: Some("wk".into()),
            created_at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
            updated_at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
        }
    }

    fn run(index: i32, metric: JobMetric) -> BenchmarkRunMetric {
        BenchmarkRunMetric { task_run_index: index, metric }
    }

    fn metrics(entries: impl IntoIterator<Item = (i32, JobMetric)>) -> Vec<BenchmarkRunMetric> {
        entries
            .into_iter()
            .map(|(index, metric)| run(index, metric))
            .collect()
    }

    fn metric_map(
        entries: impl IntoIterator<Item = (uuid::Uuid, Vec<BenchmarkRunMetric>)>,
    ) -> HashMap<uuid::Uuid, Vec<BenchmarkRunMetric>> {
        entries.into_iter().collect()
    }

    /// Feed single-run fixtures through the production aggregate comparison.
    fn compare(pr: &JobMetric, base: &JobMetric, noise: Option<f64>) -> Option<Comparison> {
        compare_variant(
            &VariantRunStats::from_metrics(1, &[run(0, base.clone())]),
            &VariantRunStats::from_metrics(1, &[run(0, pr.clone())]),
            noise,
        )
        .0
    }

    #[test]
    fn slower_run_is_positive_delta_with_sigma_and_verdict() {
        // base 1_000_000µs, pr 1_018_000µs → +1.8%. cv 0.37 → σ_diff ≈ 0.523,
        // z ≈ 3.44 → Strong.
        let base = metric(700_000, 300_000, 5000, 1000);
        let pr = metric(718_000, 300_000, 5000, 1000);
        let c = compare(&pr, &base, Some(0.37)).unwrap();
        assert_eq!(c.base_combined_us, 1_000_000);
        assert_eq!(c.pr_combined_us, 1_018_000);
        assert!((c.delta_pct - 1.8).abs() < 1e-9, "delta_pct = {}", c.delta_pct);
        let z = c.sigma.unwrap();
        assert!((z - 3.44).abs() < 0.02, "sigma = {z}");
        assert_eq!(c.verdict, Verdict::Strong);
    }

    #[test]
    fn faster_run_is_negative_delta_abs_sigma() {
        let base = metric(700_000, 300_000, 5000, 1000);
        let pr = metric(690_000, 300_000, 5000, 1000); // -1.0%
        let c = compare(&pr, &base, Some(0.37)).unwrap();
        assert!(c.delta_pct < 0.0);
        assert!((c.delta_pct + 1.0).abs() < 1e-9);
        // |−1.0%| / 0.523 ≈ 1.91 → Weak.
        assert_eq!(c.verdict, Verdict::Weak);
    }

    #[test]
    fn sub_noise_delta_is_inconclusive() {
        let base = metric(700_000, 300_000, 5000, 1000);
        let pr = metric(700_300, 300_000, 5000, 1000); // +0.03%
        let c = compare(&pr, &base, Some(0.37)).unwrap();
        assert_eq!(c.verdict, Verdict::Inconclusive);
        assert!(c.sigma.unwrap() < 1.0);
    }

    #[test]
    fn no_noise_floor_is_provisional_without_sigma() {
        let base = metric(700_000, 300_000, 5000, 1000);
        let pr = metric(740_000, 300_000, 5000, 1000);
        let c = compare(&pr, &base, None).unwrap();
        assert_eq!(c.verdict, Verdict::Provisional);
        assert!(c.sigma.is_none());
        // A zero/negative cv is treated the same as unset.
        assert_eq!(
            compare(&pr, &base, Some(0.0))
                .unwrap()
                .verdict,
            Verdict::Provisional
        );
    }

    #[test]
    fn workload_mismatch_is_incomparable() {
        let base = metric(700_000, 300_000, 5000, 1000);
        assert!(
            compare(&metric(700_000, 300_000, 4000, 1000), &base, Some(0.37)).is_none(),
            "different measured_blocks → incomparable",
        );
        assert!(
            compare(&metric(700_000, 300_000, 5000, 500), &base, Some(0.37)).is_none(),
            "different warmup_blocks → incomparable",
        );
    }

    #[test]
    fn degenerate_baseline_is_none() {
        let base = metric(0, 0, 5000, 1000);
        let pr = metric(700_000, 300_000, 5000, 1000);
        assert!(compare(&pr, &base, Some(0.37)).is_none());
    }

    #[test]
    fn multi_variant_comparison_is_baseline_plus_variant_deltas() {
        let base = spec(0, "release/3.4.0.0.2", 1, Some(11));
        let candidate = spec(1, "release/3.4.0.0.3", 1, Some(22));
        let metrics = metric_map([
            (base.id, metrics([(0, metric(700_000, 300_000, 5000, 1000))])),
            (candidate.id, metrics([(0, metric(718_000, 300_000, 5000, 1000))])),
        ]);

        let comparison = MultiVariantComparison::from_specs(
            &[candidate.clone(), base.clone()],
            &metrics,
            Some(0.37),
        )
        .expect("two specs yield a comparison summary");

        assert_eq!(
            comparison
                .baseline
                .ref_display,
            "release/3.4.0.0.2"
        );
        assert_eq!(
            comparison
                .baseline
                .baseline_calibration_id,
            Some(11)
        );
        assert_eq!(comparison.variants.len(), 1);
        let delta = &comparison.variants[0];
        assert_eq!(delta.variant.ref_display, "release/3.4.0.0.3");
        assert_eq!(
            delta
                .variant
                .baseline_calibration_id,
            Some(22)
        );
        assert!(delta.unavailable.is_none());
        assert!(
            (delta
                .comparison
                .as_ref()
                .unwrap()
                .delta_pct
                - 1.8)
                .abs()
                < 1e-9
        );
    }

    #[test]
    fn repeated_multi_variant_comparison_uses_variant_means_and_sample_noise() {
        let base = spec(0, "base", 2, Some(1));
        let candidate = spec(1, "candidate", 2, Some(2));
        let metrics = metric_map([
            (
                base.id,
                metrics([
                    (0, metric(900_000, 100_000, 5000, 1000)),
                    (1, metric(920_000, 100_000, 5000, 1000)),
                ]),
            ),
            (
                candidate.id,
                metrics([
                    (0, metric(1_050_000, 100_000, 5000, 1000)),
                    (1, metric(1_070_000, 100_000, 5000, 1000)),
                ]),
            ),
        ]);

        let comparison =
            MultiVariantComparison::from_specs(&[base.clone(), candidate.clone()], &metrics, None)
                .unwrap();
        let delta = comparison.variants[0]
            .comparison
            .as_ref()
            .expect("repeated metrics compare without configured noise floor");

        assert_eq!(delta.base_combined_us, 1_010_000);
        assert_eq!(delta.pr_combined_us, 1_160_000);
        assert!((delta.delta_pct - 14.851_485).abs() < 1e-5);
        assert!(delta.sigma.is_some(), "sample noise classifies repeated comparisons");
        assert_eq!(delta.verdict, Verdict::Strong);
    }

    #[test]
    fn multi_variant_comparison_marks_sub_noise_single_run_inconclusive() {
        let base = spec(0, "base", 1, Some(1));
        let candidate = spec(1, "candidate", 1, Some(2));
        let metrics = metric_map([
            (base.id, metrics([(0, metric(700_000, 300_000, 5000, 1000))])),
            (candidate.id, metrics([(0, metric(700_300, 300_000, 5000, 1000))])),
        ]);

        let comparison =
            MultiVariantComparison::from_specs(&[base, candidate], &metrics, Some(0.37)).unwrap();
        assert_eq!(
            comparison.variants[0]
                .comparison
                .as_ref()
                .unwrap()
                .verdict,
            Verdict::Inconclusive,
        );
    }

    #[test]
    fn multi_variant_comparison_keeps_partial_missing_metric_data() {
        let base = spec(0, "base", 1, Some(1));
        let candidate = spec(1, "candidate", 1, Some(2));
        let metrics = metric_map([(base.id, metrics([(0, metric(700_000, 300_000, 5000, 1000))]))]);

        let comparison =
            MultiVariantComparison::from_specs(&[base, candidate], &metrics, Some(0.37)).unwrap();
        let delta = &comparison.variants[0];
        assert_eq!(delta.variant.stats.completed, 0);
        assert_eq!(delta.unavailable, Some(ComparisonUnavailable::MissingVariantMetric));
        assert!(delta.comparison.is_none());
    }

    #[test]
    fn multi_variant_comparison_preserves_workload_mismatch_guard() {
        let base = spec(0, "base", 1, Some(1));
        let candidate = spec(1, "candidate", 1, Some(2));
        let metrics = metric_map([
            (base.id, metrics([(0, metric(700_000, 300_000, 5000, 1000))])),
            (candidate.id, metrics([(0, metric(700_000, 300_000, 4000, 1000))])),
        ]);

        let comparison =
            MultiVariantComparison::from_specs(&[base, candidate], &metrics, Some(0.37)).unwrap();
        assert_eq!(
            comparison.variants[0].unavailable,
            Some(ComparisonUnavailable::IncomparableWorkload),
        );
    }
    /// Phase means and per-entry values use the same clean runs as the headline.
    #[test]
    fn comparison_tables_aggregate_phases_and_preserve_each_candidate() {
        let specs =
            vec![spec(0, "base", 2, None), spec(1, "new", 3, None), spec(2, "missing", 1, None)];
        let mut baseline = metric(80_000_000, 20_000_000, 1000, 20);
        baseline.setup_duration_us = 4_000_000;
        let mut first = metric(70_000_000, 16_000_000, 1000, 20);
        first.setup_duration_us = 2_000_000;
        let mut second = metric(80_000_000, 18_000_000, 1000, 20);
        second.setup_duration_us = 4_000_000;
        let metrics = metric_map([
            (specs[0].id, vec![run(0, baseline.clone()), run(1, baseline)]),
            (specs[1].id, vec![run(0, first), run(1, second)]),
        ]);
        let comparison = MultiVariantComparison::from_specs(&specs, &metrics, None).unwrap();
        let tables = comparison.tables();
        assert_eq!(tables.len(), 2);
        let table = &tables[0];
        assert_eq!(table.candidate.samples, 2);
        assert_eq!(table.candidate.requested, 3);
        assert!(
            table
                .candidate
                .combined_stddev_us
                .unwrap()
                > 0.0
        );
        assert_eq!(table.rows[0].baseline_us, Some(100_000_000.0));
        assert_eq!(table.rows[0].candidate_us, Some(92_000_000.0));
        assert_eq!(table.rows[0].delta_us, Some(-8_000_000.0));
        assert_eq!(table.rows[0].delta_pct, Some(-8.0));
        assert_eq!(table.rows[1].candidate_us, Some(3_000_000.0));
        assert_eq!(table.rows[2].candidate_us, Some(75_000_000.0));
        assert_eq!(table.rows[3].candidate_us, Some(17_000_000.0));
        assert_eq!(table.rows[4].candidate_us, Some(92_000.0));
        assert_eq!(tables[1].candidate.samples, 0);
        assert!(
            tables[1]
                .rows
                .iter()
                .all(|r| r.candidate_us.is_none() && r.delta_pct.is_none())
        );
    }

    /// Zero baselines keep absolute differences; incompatible workloads never produce deltas.
    #[test]
    fn comparison_tables_distinguish_zero_and_incomparable_baselines() {
        let base = VariantRunStats::from_metrics(1, &[run(0, metric(0, 0, 10, 0))]);
        let new = VariantRunStats::from_metrics(1, &[run(0, metric(100, 20, 10, 0))]);
        let table = baseline_table(("base", "a", &base), ("new", "b", &new), None);
        assert_eq!(table.rows[0].baseline_us, Some(0.0));
        assert_eq!(table.rows[0].delta_us, Some(120.0));
        assert_eq!(table.rows[0].delta_pct, None);
        assert!(
            table.rows[0]
                .unavailable
                .as_ref()
                .unwrap()
                .contains("zero baseline")
        );
        assert_eq!(
            table
                .baseline
                .combined_stddev_us,
            None
        );
        let mixed = VariantRunStats::from_metrics(
            2,
            &[run(0, metric(100, 20, 10, 0)), run(1, metric(100, 20, 11, 0))],
        );
        let table = baseline_table(("base", "a", &base), ("new", "b", &mixed), None);
        assert!(
            table
                .rows
                .iter()
                .all(|r| r.delta_us.is_none() && r.delta_pct.is_none())
        );
        assert_eq!(
            table
                .candidate
                .measured_entries,
            None
        );
        assert_eq!(table.rows[4].candidate_us, None);
    }
}
