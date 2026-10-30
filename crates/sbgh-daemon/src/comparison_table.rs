//! Shared comparison formatting for GitHub and Slack.

use std::fmt::Write as _;

use sbgh_core::benchmark_report::{BenchmarkComparisonSide, BenchmarkComparisonTable};
use sbgh_github::encode_ref_path;
use sbgh_slack::SlackTable;

/// Bound provider output while preserving all candidates in the report API.
pub const MAX_TABLES: usize = 4;

/// Format a duration without discarding sub-millisecond changes.
pub fn duration(value: f64) -> String {
    if value.abs() >= 1_000_000.0 {
        format!("{:.2} s", value / 1_000_000.0)
    } else if value.abs() >= 1_000.0 {
        format!("{:.2} ms", value / 1_000.0)
    } else {
        format!("{value:.2} µs")
    }
}

/// Literal display text with bounded length and no markup or line injection.
fn safe(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(100)
        .collect::<String>()
        .replace(['`', '*', '_', '[', ']'], "'")
        .replace('|', "¦")
        .replace('<', "‹")
        .replace('>', "›")
        .replace('@', "＠")
}

/// Identify the immutable revision and independent sample count.
fn context(label: &str, side: &BenchmarkComparisonSide) -> String {
    let commit = side
        .commit
        .as_deref()
        .unwrap_or("unknown");
    let short: String = commit
        .chars()
        .take(8)
        .collect();
    let entries = side
        .measured_entries
        .map_or_else(|| "unavailable".into(), |n| n.to_string());
    let deviation = side
        .combined_stddev_us
        .map(duration)
        .unwrap_or_else(|| "unavailable".into());
    format!(
        "{label}: {} @ {}; {}/{} clean runs with metrics; {entries} measured entries/run; combined SD {deviation}",
        safe(&side.reference),
        safe(&short),
        side.samples,
        side.requested
    )
}

/// Format the same numeric cells for each provider.
fn formatted(table: &BenchmarkComparisonTable) -> SlackTable {
    let mut notes = vec![
        context("Baseline", &table.baseline),
        context("Candidate", &table.candidate),
        table.headline.clone(),
        "Totals are means across clean runs; / entry divides by measured replay items (blocks for block-range workloads), not repetitions or profiler rows.".into(),
    ];
    for row in &table.rows {
        if let Some(reason) = &row.unavailable {
            let note = format!("{}: {reason}", row.label);
            if !notes.contains(&note) {
                notes.push(note);
            }
        }
    }
    SlackTable {
        title: format!(
            "{} → {}",
            safe(&table.baseline.reference),
            safe(&table.candidate.reference)
        ),
        notes,
        headers: ["Metric", "Baseline → candidate", "Change", "Change %"]
            .map(String::from)
            .to_vec(),
        rows: table
            .rows
            .iter()
            .map(|row| {
                vec![
                    row.label.clone(),
                    format!(
                        "{} → {}",
                        row.baseline_us
                            .map(duration)
                            .unwrap_or_else(|| "N/A".into()),
                        row.candidate_us
                            .map(duration)
                            .unwrap_or_else(|| "N/A".into())
                    ),
                    row.delta_us
                        .map(|v| {
                            format!("{}{}", if v < 0.0 { "-" } else { "+" }, duration(v.abs()))
                        })
                        .unwrap_or_else(|| "N/A".into()),
                    row.delta_pct
                        .map(|v| format!("{v:+.2}%"))
                        .unwrap_or_else(|| "N/A".into()),
                ]
            })
            .collect(),
    }
}

/// Reconstruct links exclusively from frozen revision identities.
fn provenance_links(table: &BenchmarkComparisonTable) -> Option<(String, String, String)> {
    let p = table.provenance.as_ref()?;
    let baseline = table
        .baseline
        .commit
        .as_deref()?;
    let candidate = table
        .candidate
        .commit
        .as_deref()?;
    let commit = format!(
        "https://github.com/{}/commit/{}",
        encode_ref_path(&p.baseline_repository),
        encode_ref_path(baseline)
    );
    let diff = format!(
        "https://github.com/{}/compare/{}...{}",
        encode_ref_path(&p.comparison_repository),
        encode_ref_path(baseline),
        encode_ref_path(candidate)
    );
    let date = p
        .baseline_committed_at
        .as_deref()
        .unwrap_or("unknown");
    Some((
        format!(
            "{} · committed {} · {}",
            safe(&p.baseline_repository),
            safe(date),
            safe(&p.selection)
        ),
        commit,
        diff,
    ))
}

/// Build bounded literal tables for Slack's monospace renderer.
pub fn slack(tables: &[BenchmarkComparisonTable]) -> Vec<SlackTable> {
    tables
        .iter()
        .take(MAX_TABLES)
        .map(|table| {
            let mut formatted = formatted(table);
            if let Some(p) = &table.provenance {
                formatted.notes.push(format!(
                    "Baseline source: {}; committed {}; {}",
                    safe(&p.baseline_repository),
                    safe(
                        p.baseline_committed_at
                            .as_deref()
                            .unwrap_or("unknown")
                    ),
                    safe(&p.selection)
                ));
            }
            formatted
        })
        .collect()
}

/// Render GitHub Markdown tables from the same formatted cells as Slack.
pub fn github(tables: &[BenchmarkComparisonTable]) -> String {
    let mut out = String::new();
    for source in tables.iter().take(MAX_TABLES) {
        let table = formatted(source);
        if let Some((label, commit, diff)) = provenance_links(source) {
            let _ = writeln!(out, "\nBaseline [{label}]({commit}) · [diff]({diff})\n");
        }
        let _ = writeln!(out, "\n**{}**\n", table.title);
        for note in &table.notes {
            let _ = writeln!(out, "{}\n", note);
        }
        let _ = writeln!(out, "| {} |", table.headers.join(" | "));
        out.push_str("| ---- | ---- | ---- | ---- |\n");
        for row in table.rows {
            let _ = writeln!(out, "| {} |", row.join(" | "));
        }
    }
    if tables.len() > MAX_TABLES {
        let _ = writeln!(
            out,
            "\n{} additional comparisons available in the authenticated report API.\n",
            tables.len() - MAX_TABLES
        );
    }
    out
}

/// Small comparison fixture shared by renderer tests.
#[cfg(test)]
pub fn test_table() -> BenchmarkComparisonTable {
    use sbgh_core::benchmark_report::BenchmarkTimingRow;
    let side = BenchmarkComparisonSide {
        reference: "main".into(),
        commit: Some("a".repeat(40)),
        samples: 2,
        requested: 2,
        measured_entries: Some(1000),
        combined_stddev_us: Some(10_000.0),
    };
    BenchmarkComparisonTable {
        baseline: side.clone(),
        candidate: BenchmarkComparisonSide {
            reference: "candidate".into(),
            ..side
        },
        provenance: None,
        headline: "Execution + commit: -8.00% (strong); component deltas are descriptive".into(),
        rows: vec![BenchmarkTimingRow {
            label: "Execution + commit".into(),
            baseline_us: Some(100_000_000.0),
            candidate_us: Some(92_000_000.0),
            delta_us: Some(-8_000_000.0),
            delta_pct: Some(-8.0),
            unavailable: None,
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sbgh_slack::{ReportingIdentity, SlackProgressView, render_snapshot};

    /// Both providers expose identical values and human-readable units.
    #[test]
    fn providers_render_the_same_numeric_comparison() {
        let tables = vec![test_table()];
        let github = github(&tables);
        let mut view = SlackProgressView::queued(
            ReportingIdentity::for_request("t", "c", "m"),
            "Benchmark",
            "candidate",
        );
        view.tables = slack(&tables);
        let slack = render_snapshot(&view);
        for expected in [
            "100.00 s → 92.00 s",
            "-8.00 s",
            "-8.00%",
            "2/2 clean runs",
            "10.00 ms",
            "1000 measured entries/run",
        ] {
            assert!(github.contains(expected), "{github}");
            assert!(slack.contains(expected), "{slack}");
        }
        assert!(github.contains("| Metric | Baseline → candidate | Change | Change % |"));
        assert!(slack.contains("```\nMetric"));
    }

    /// Provider limits and literal escaping preserve useful comparisons safely.
    #[test]
    fn tables_bound_candidates_and_escape_refs_without_losing_missing_values() {
        let mut table = test_table();
        table.candidate.reference = "<@channel> ```\n| *fake*".repeat(100);
        table.rows[0].candidate_us = None;
        table.rows[0].delta_us = None;
        table.rows[0].delta_pct = None;
        table.rows[0].unavailable = Some("missing metrics".into());
        let tables = vec![table; 8];
        let github = github(&tables);
        assert_eq!(
            github
                .matches("| Metric |")
                .count(),
            MAX_TABLES
        );
        assert!(github.contains("4 additional comparisons"));
        assert!(github.contains("100.00 s → N/A"));
        assert!(!github.contains("<@channel>"));
        assert!(!github.contains("```"));
        let mut view = SlackProgressView::queued(
            ReportingIdentity::for_request("t", "c", "m"),
            "Benchmark",
            "main",
        );
        view.tables = slack(&tables);
        let message = render_snapshot(&view);
        assert!(!message.contains("<@channel>"));
        assert!(message.contains("100.00 s → N/A"));
        assert!(message.chars().count() < 12_000);
    }
}
