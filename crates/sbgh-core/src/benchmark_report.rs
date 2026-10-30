//! Durable, provider-neutral benchmark comparison values.

use serde::{Deserialize, Serialize};

/// One candidate compared with a named baseline over clean run aggregates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkComparisonTable {
    /// Baseline identity and sampling context.
    pub baseline: BenchmarkComparisonSide,
    /// Candidate identity and sampling context.
    pub candidate: BenchmarkComparisonSide,
    /// Confidence applies only to the combined execution and commit total.
    pub headline: String,
    /// Optional provenance for a selected PR baseline.
    #[serde(default)]
    pub provenance: Option<BenchmarkComparisonProvenance>,
    /// Phase totals and normalized timings, in microseconds.
    pub rows: Vec<BenchmarkTimingRow>,
}

/// Identity, sample count and variability for one side of a comparison.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkComparisonSide {
    /// Human-readable source reference.
    pub reference: String,
    /// Immutable executable revision, when recorded.
    pub commit: Option<String>,
    /// Number of runs with promoted metrics, not in-process repetitions.
    pub samples: usize,
    /// Requested clean run count.
    pub requested: usize,
    /// Common measured-entry denominator; absent for inconsistent workloads.
    pub measured_entries: Option<u64>,
    /// Sample standard deviation of combined totals; absent for fewer than two runs.
    pub combined_stddev_us: Option<f64>,
}

/// Numeric comparison for a phase total or a per-entry mean.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkTimingRow {
    /// Metric name, including any normalization scope.
    pub label: String,
    /// Baseline mean in microseconds.
    pub baseline_us: Option<f64>,
    /// Candidate mean in microseconds.
    pub candidate_us: Option<f64>,
    /// Candidate minus baseline; absent when incomparable.
    pub delta_us: Option<f64>,
    /// Percentage change; absent for a zero baseline or incomparable values.
    pub delta_pct: Option<f64>,
    /// Explanation for unavailable values or deltas.
    pub unavailable: Option<String>,
}

/// Frozen source identity used to reconstruct baseline and diff links.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkComparisonProvenance {
    /// Repository containing the selected baseline.
    pub baseline_repository: String,
    /// Baseline commit date, when known.
    pub baseline_committed_at: Option<String>,
    /// Explanation of the baseline selection policy.
    pub selection: String,
    /// Repository in which to construct the comparison link.
    pub comparison_repository: String,
    /// Owner of the candidate fork.
    pub candidate_owner: String,
}

/// Final comparison evaluation, distinct from an unevaluated report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum BenchmarkComparisonSnapshot {
    /// Comparable candidates with their timing values.
    Tables {
        /// All candidate tables.
        tables: Vec<BenchmarkComparisonTable>,
    },
    /// An applicable comparison could not be produced.
    Unavailable {
        /// Stable explanation of the missing comparison.
        reason: String,
    },
    /// This submission does not request or support a comparison.
    NotApplicable,
}

impl BenchmarkComparisonSnapshot {
    /// Available tables, or an empty slice for outcomes without a comparison.
    pub fn tables(&self) -> &[BenchmarkComparisonTable] {
        match self {
            Self::Tables { tables } => tables,
            _ => &[],
        }
    }

    /// User-visible explanation; not-applicable outcomes remain quiet.
    pub fn unavailable_reason(&self) -> Option<&str> {
        match self {
            Self::Unavailable { reason } => Some(reason),
            _ => None,
        }
    }
}
