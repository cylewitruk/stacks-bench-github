//! The per-job reporter.
//!
//! Constructed for each fleet job, the [`Reporter`] owns GitHub/Slack report
//! preparation and terminal rendering. The fleet state machine owns durable job
//! lifecycle transitions; workers only execute.
//!
//! [`Reporter::ensure_fleet_reporting`] reconciles provider identities before
//! an assignment is offered. [`Reporter::report_fleet_terminal`] renders a
//! terminal outcome only after fenced acceptance and artifact promotion.
//!
//! A test-only `run` method retains the former in-process path as a
//! behavior-parity harness; it is not compiled into the production daemon.

use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use sbgh_core::benchmark_report::{BenchmarkComparisonProvenance, BenchmarkComparisonSnapshot};
use sbgh_core::config::DaemonConfig;
use sbgh_core::db::{BaselineSelection, BenchmarkRunMetric};
#[cfg(test)]
use sbgh_core::models::{GitRefKind, ResolvedCommit};
use sbgh_github::{
    CheckRunOutput, CheckRunState, CheckRunUpdate, GitHubApi, GitHubError, GitHubResult,
};
use tokio::sync::OnceCell;
#[cfg(test)]
use tokio::sync::{mpsc, oneshot};
use tokio::time;

use crate::artifact_store::ArtifactStore;
#[cfg(test)]
use crate::artifact_store::{ArtifactStoreConfig, build_store_or_local};
use crate::bench_summary::RunResult;
use crate::comparison::{self, BaselineComparison, MultiVariantComparison, VariantRunStats};
use crate::job_source::{ProgressTarget, RunnableJob, RunnableJobStore};
#[cfg(test)]
use crate::report::build_report_surface;
#[cfg(test)]
use crate::report::log_nonfatal_projection;
use crate::report::{
    CompletionReport, ReportSurface, check_name, marked_pr_comment, pr_report_marker,
    report_external_id, task_label,
};
use crate::slack_report::SlackSessionRegistry;
#[cfg(test)]
use sbgh_driver::{Terminal, WorkerEvent};
use sbgh_slack::SlackClient;

/// Resolve the App's numeric id via `GET /app`, cached on **success** in `cell`
/// (a `get_or_try_init` that leaves the cell empty on error, so a transient
/// startup blip is retried on the next job rather than disabling the reconcile
/// for the whole process). `None` → the Check Run reconcile is skipped this
/// time and a fresh check may still be created; PR-comment creation instead
/// fails closed because its marker is not safe without an authenticated author
/// id. Check creation also fails closed while the App identity is unavailable:
/// without a trustworthy lookup, “not checked” is not equivalent to “not
/// found.” The `OnceCell` is shared across the daemon's jobs (the fleet coordinator
/// owns it), so successful resolution happens at most once.
pub async fn resolved_app_id(cell: &OnceCell<i64>, gh: &dyn GitHubApi) -> Option<i64> {
    match cell
        .get_or_try_init(|| async {
            let id = gh.current_app_id().await?;
            tracing::info!(app_id = id, "resolved GitHub App id (check reconcile enabled)");
            Ok::<i64, sbgh_core::Error>(id)
        })
        .await
    {
        Ok(id) => Some(*id),
        Err(e) => {
            tracing::warn!(error = ?e, "could not resolve App id via GET /app; reconcile skipped (will retry)");
            None
        }
    }
}

/// Display name of the Check Run the daemon posts. Stable so the
/// reconcile filter (`check_name`) and GitHub's per-name dedup both work.
/// Test-only result passed from the legacy reporter to its in-process worker.
#[derive(Debug)]
#[cfg(test)]
pub enum Prepared {
    Run { commit: String },
    Abort,
}

/// Owns the GitHub + lifecycle side-effects for one job (see module docs).
pub struct Reporter {
    config: Arc<DaemonConfig>,
    jobs: Arc<dyn RunnableJobStore>,
    gh: Arc<dyn GitHubApi>,
    artifact_store: Arc<dyn ArtifactStore>,
    /// Shared App-id cache (the fleet coordinator owns it). Resolved lazily by
    /// `ensure_check` only when a Check Run is actually wanted, so a no-report
    /// job makes no `GET /app` call.
    app_id: Arc<OnceCell<i64>>,
    /// The Slack surface for `ProgressTarget::Slack` jobs, shared from the
    /// coordinator. `None` for a GitHub-only deployment.
    #[allow(dead_code)]
    slack: Option<Arc<dyn SlackClient>>,
    /// Submission-scoped Slack reporting sessions, shared from the coordinator so a
    /// repeat submission's per-run surfaces reuse one canonical snapshot session.
    #[allow(dead_code)]
    slack_sessions: Arc<SlackSessionRegistry>,
    job: RunnableJob,
}

/// Wall-clock opportunity for optional comparison enrichment after terminal receipt.
const COMPARISON_LOOKUP_BUDGET: chrono::Duration = chrono::Duration::minutes(20);
/// Delay between projection attempts; enforced by the durable event queue.
const COMPARISON_LOOKUP_RETRY_DELAY: chrono::Duration = chrono::Duration::seconds(30);
/// Bound one request; retries never sleep in the projection loop.
const COMPARISON_LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

/// A transient comparison failure that should defer this event, not the projector.
#[derive(Debug)]
pub struct ComparisonLookupPending {
    /// Earliest time to retry, bounded by the original event's deadline.
    pub retry_at: DateTime<Utc>,
}

impl fmt::Display for ComparisonLookupPending {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "comparison lookup temporarily unavailable; retry at {}", self.retry_at)
    }
}
impl std::error::Error for ComparisonLookupPending {}

/// A completed lookup or a settled absence; transient failures return an error.
#[derive(Debug)]
enum ComparisonLookup<T> {
    /// Provider supplied the requested value.
    Available(T),
    /// The comparison cannot be obtained, or its wall-clock budget expired.
    Unavailable(&'static str),
}

/// Attempt one lookup, using the persisted terminal-event timestamp as the budget anchor.
async fn comparison_lookup<T>(
    request: impl Future<Output = GitHubResult<T>>,
    received_at: DateTime<Utc>,
) -> anyhow::Result<ComparisonLookup<T>> {
    match time::timeout(COMPARISON_LOOKUP_TIMEOUT, request).await {
        Ok(Ok(value)) => return Ok(ComparisonLookup::Available(value)),
        Ok(Err(GitHubError::Response { status: 404 | 410 | 422, .. })) => {
            return Ok(ComparisonLookup::Unavailable(
                "GitHub comparison target is missing or no longer comparable",
            ));
        }
        Ok(Err(GitHubError::OrphanedPullRequestHead)) => {
            return Ok(ComparisonLookup::Unavailable(
                "PR head repository was deleted; comparison unavailable",
            ));
        }
        Ok(Err(error)) => tracing::warn!(%error, "benchmark comparison lookup failed"),
        Err(_) => tracing::warn!("benchmark comparison lookup timed out"),
    }
    let deadline = received_at + COMPARISON_LOOKUP_BUDGET;
    let now = Utc::now();
    if now >= deadline {
        return Ok(ComparisonLookup::Unavailable(
            "GitHub comparison lookup failed within the retry window",
        ));
    }
    Err(ComparisonLookupPending {
        retry_at: (now + COMPARISON_LOOKUP_RETRY_DELAY).min(deadline),
    }
    .into())
}

/// Baseline lookup outcome; operational failures travel separately as errors.
struct BaselineLookup {
    /// Comparable baseline and measured values when available.
    comparison: Option<BaselineComparison>,
    /// Stable explanation when no comparison can be selected.
    unavailable_reason: Option<&'static str>,
}

impl BaselineLookup {
    /// Record a settled absence rather than a transient lookup failure.
    fn unavailable(reason: &'static str) -> Self {
        Self {
            comparison: None,
            unavailable_reason: Some(reason),
        }
    }
}

pub(crate) struct ReporterDependencies {
    pub jobs: Arc<dyn RunnableJobStore>,
    pub gh: Arc<dyn GitHubApi>,
    pub artifact_store: Arc<dyn ArtifactStore>,
    pub app_id: Arc<OnceCell<i64>>,
    pub slack: Option<Arc<dyn SlackClient>>,
    pub slack_sessions: Arc<SlackSessionRegistry>,
}

impl Reporter {
    #[cfg(test)]
    pub fn new(
        config: Arc<DaemonConfig>,
        jobs: Arc<dyn RunnableJobStore>,
        gh: Arc<dyn GitHubApi>,
        app_id: Arc<OnceCell<i64>>,
        slack: Option<Arc<dyn SlackClient>>,
        slack_sessions: Arc<SlackSessionRegistry>,
        job: RunnableJob,
    ) -> Self {
        let artifact_store = build_store_or_local(&ArtifactStoreConfig::local(
            config
                .paths
                .results_archive_dir
                .clone(),
        ));
        Self::new_with_dependencies(
            config,
            ReporterDependencies {
                jobs,
                gh,
                artifact_store,
                app_id,
                slack,
                slack_sessions,
            },
            job,
        )
    }

    pub(crate) fn new_with_dependencies(
        config: Arc<DaemonConfig>,
        dependencies: ReporterDependencies,
        job: RunnableJob,
    ) -> Self {
        let ReporterDependencies {
            jobs,
            gh,
            artifact_store,
            app_id,
            slack,
            slack_sessions,
        } = dependencies;
        Self {
            config,
            jobs,
            gh,
            artifact_store,
            app_id,
            slack,
            slack_sessions,
            job,
        }
    }

    /// Prepare only the external reporting identities for a fleet job.
    /// Execution and lifecycle persistence are owned by the fleet state
    /// machine; this retains the existing search-before-create reconciliation
    /// without claiming or starting the job inline.
    pub(crate) async fn ensure_fleet_reporting(mut self) -> RunnableJob {
        self.ensure_reporting().await;
        self.job
    }

    /// Render an already-persisted fleet terminal through the existing
    /// provider-owned surfaces. This deliberately performs no lifecycle DB
    /// write: terminal acceptance is atomic in `FleetStore`.
    pub(crate) async fn report_fleet_terminal(
        &self,
        surface: &dyn ReportSurface,
        outcome: &sbgh_fleet::TerminalOutcome,
        received_at: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        let mut snapshot = self
            .jobs
            .submission_report(self.job.task_submission_id)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "submission {} has no canonical report snapshot",
                    self.job.task_submission_id
                )
            })?;
        match outcome {
            sbgh_fleet::TerminalOutcome::Completed { summary, block_validation } => {
                anyhow::ensure!(
                    matches!(
                        snapshot.lifecycle.state,
                        sbgh_core::reporting::ReportLifecycleState::Queued
                            | sbgh_core::reporting::ReportLifecycleState::Running
                            | sbgh_core::reporting::ReportLifecycleState::Completed
                    ),
                    "completed terminal outcome disagrees with canonical lifecycle {:?}",
                    snapshot.lifecycle.state
                );
                let (multi_variant_comparison, baseline_comparison, unavailable_reason) =
                    match &snapshot.task {
                        sbgh_core::reporting::TaskReport::Benchmark(detail)
                            if detail.comparison.is_none()
                                && snapshot.lifecycle.state
                                    == sbgh_core::reporting::ReportLifecycleState::Completed =>
                        {
                            let multi = self
                                .multi_variant_comparison()
                                .await?;
                            if multi.is_some() {
                                (multi, None, None)
                            } else {
                                let lookup = self
                                    .baseline_comparison(summary, received_at)
                                    .await?;
                                (
                                    None,
                                    lookup.comparison,
                                    lookup
                                        .unavailable_reason
                                        .map(String::from),
                                )
                            }
                        }
                        sbgh_core::reporting::TaskReport::Benchmark(_)
                        | sbgh_core::reporting::TaskReport::BuildOnly(_)
                        | sbgh_core::reporting::TaskReport::BlockValidation(_) => {
                            (None, None, None)
                        }
                    };
                anyhow::ensure!(
                    block_validation.is_some()
                        == matches!(
                            &snapshot.task,
                            sbgh_core::reporting::TaskReport::BlockValidation(_)
                        ),
                    "terminal outcome task detail disagrees with canonical submission report"
                );
                if snapshot.lifecycle.state == sbgh_core::reporting::ReportLifecycleState::Completed
                {
                    if let sbgh_core::reporting::TaskReport::Benchmark(detail) = &mut snapshot.task
                    {
                        if detail.comparison.is_none() {
                            let tables = multi_variant_comparison
                                .as_ref()
                                .map(MultiVariantComparison::tables)
                                .or_else(|| {
                                    baseline_comparison
                                        .as_ref()
                                        .map(|c| vec![c.table.clone()])
                                })
                                .unwrap_or_default();
                            let frozen = self
                                .jobs
                                .freeze_benchmark_comparisons(
                                    self.job.task_submission_id,
                                    if !tables.is_empty() {
                                        BenchmarkComparisonSnapshot::Tables { tables }
                                    } else if let Some(reason) = unavailable_reason {
                                        BenchmarkComparisonSnapshot::Unavailable { reason }
                                    } else {
                                        BenchmarkComparisonSnapshot::NotApplicable
                                    },
                                )
                                .await?;
                            detail.comparison = Some(frozen);
                        }
                    }
                }
                surface
                    .completed(CompletionReport {
                        snapshot,
                        summary,
                        baseline_comparison: baseline_comparison.as_ref(),
                        multi_variant_comparison: multi_variant_comparison.as_ref(),
                    })
                    .await
            }
            sbgh_fleet::TerminalOutcome::Failed { error, .. } => {
                anyhow::ensure!(
                    snapshot.lifecycle.state == sbgh_core::reporting::ReportLifecycleState::Failed,
                    "failed terminal outcome disagrees with canonical lifecycle {:?}",
                    snapshot.lifecycle.state
                );
                surface
                    .failed(&snapshot, error)
                    .await
            }
            sbgh_fleet::TerminalOutcome::Cancelled { reason } => {
                anyhow::ensure!(
                    snapshot.lifecycle.state
                        == sbgh_core::reporting::ReportLifecycleState::Cancelled,
                    "cancelled terminal outcome disagrees with canonical lifecycle {:?}",
                    snapshot.lifecycle.state
                );
                surface
                    .cancelled(&snapshot, reason)
                    .await
            }
        }
    }

    /// The reporter task body. Consumes `self`; see module docs for the
    /// lifecycle and the `Err` semantics.
    #[cfg(test)]
    pub async fn run(
        mut self,
        mut events_rx: mpsc::Receiver<WorkerEvent>,
        prepared_tx: oneshot::Sender<Prepared>,
    ) -> anyhow::Result<()> {
        // ── prepare: resolve commit (FATAL) ───────────────────────────
        let resolved_commit = match self.resolve_commit().await {
            Ok(c) => c,
            Err(e) => {
                let msg = format!("pre-flight failed: {e}");
                tracing::error!(job_id = %self.job.id, error = ?e, "pre-flight failed");
                let _ = self
                    .jobs
                    .fail(&self.job, &msg, None)
                    .await;
                let _ = prepared_tx.send(Prepared::Abort);
                return Err(e);
            }
        };

        // ── prepare: reporting surfaces (NON-FATAL) ───────────────────
        if !self.job.commit.is_empty() {
            self.ensure_reporting().await;
        }

        // ── prepare: claimed → running (persist resolved commit) ──────
        let commit_persisted = resolved_commit.is_some();
        if let Err(e) = self
            .jobs
            .start_running(&self.job, resolved_commit)
            .await
        {
            // Lost the claim (stale) — leave it for the sweep; don't fail.
            tracing::error!(job_id = %self.job.id, error = ?e, "start_running failed (stale claim?)");
            let _ = prepared_tx.send(Prepared::Abort);
            return Err(e);
        }
        tracing::info!(
            job_id = %self.job.id,
            commit = %self.job.commit,
            commit_persisted,
            "job running (claimed → running)",
        );

        // The one reporting surface for this job: the Slack snapshot, an
        // explicit no-op for Slack without a client, or the GitHub
        // comment+check. Built **once** and shared across
        // `started`, the drain loop, and `finish`, so a stateful surface (the
        // Slack message) keeps a single projected state across the whole run.
        let surface = build_report_surface(
            self.gh.clone(),
            self.jobs.clone(),
            self.artifact_store.clone(),
            self.slack.as_ref(),
            &self.slack_sessions,
            &self.job,
        );

        // Defensive empty-commit guard: now `running`, fail terminally so it
        // records a terminal state instead of looping via the sweep.
        if self.job.commit.is_empty() {
            let msg = "no resolved commit; cannot benchmark";
            tracing::error!(job_id = %self.job.id, git_ref = %self.job.git_ref_display, "{msg}");
            let _ = self
                .jobs
                .fail(&self.job, msg, None)
                .await;
            let snapshot = self
                .test_report_snapshot(
                    sbgh_core::reporting::ReportLifecycleState::Failed,
                    Some(msg.into()),
                )
                .await;
            log_nonfatal_projection(
                self.job.id,
                surface
                    .failed(&snapshot, msg)
                    .await,
            );
            let _ = prepared_tx.send(Prepared::Abort);
            return Ok(());
        }

        log_nonfatal_projection(self.job.id, surface.started().await);

        // ── gate the worker on the resolved commit ────────────────────
        if prepared_tx
            .send(Prepared::Run {
                commit: self.job.commit.clone(),
            })
            .is_err()
        {
            // The worker dropped before the hand-off — it won't run, and the
            // job is already `running`. Terminal-fail it so it can't hang.
            return self
                .abandon(surface.as_ref(), "worker dropped before the run could start")
                .await;
        }

        // ── drain the worker's event stream ───────────────────────────
        let mut terminal_err: Option<anyhow::Error> = None;
        let mut saw_terminal = false;
        while let Some(ev) = events_rx.recv().await {
            match ev {
                WorkerEvent::Phase { label, elapsed } => {
                    log_nonfatal_projection(
                        self.job.id,
                        surface
                            .phase(&label.into(), elapsed)
                            .await,
                    );
                }
                WorkerEvent::Heartbeat { label, elapsed } => {
                    log_nonfatal_projection(
                        self.job.id,
                        surface
                            .heartbeat(&label.into(), elapsed)
                            .await,
                    );
                }
                WorkerEvent::Progress(progress) => {
                    log_nonfatal_projection(
                        self.job.id,
                        surface
                            .progress(&progress.into())
                            .await,
                    );
                }
                WorkerEvent::Finished(terminal) => {
                    saw_terminal = true;
                    terminal_err = self
                        .finish(surface.as_ref(), terminal)
                        .await;
                    // The worker drops its senders after `Finished`, so the
                    // next `recv` returns `None` and the loop ends.
                }
            }
        }

        // The channel closed without a `Finished` after we gated the worker to
        // run — it panicked or exited abnormally. Don't leave the job stuck in
        // `running`: terminal-fail and back off the loop.
        if !saw_terminal {
            return self
                .abandon(surface.as_ref(), "worker exited before reporting a terminal outcome")
                .await;
        }

        match terminal_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Terminal-fail a job whose worker disappeared without a terminal event
    /// (so it can't hang in `running`) and back off the poll loop. The job is
    /// already `running` by the time the worker is gated, so there's nothing to
    /// leave for the `claimed`-only stuck-claim sweep.
    #[cfg(test)]
    async fn abandon(&self, surface: &dyn ReportSurface, msg: &str) -> anyhow::Result<()> {
        tracing::error!(job_id = %self.job.id, "{msg}");
        let _ = self
            .jobs
            .fail(&self.job, msg, None)
            .await;
        let snapshot = self
            .test_report_snapshot(
                sbgh_core::reporting::ReportLifecycleState::Failed,
                Some(msg.into()),
            )
            .await;
        log_nonfatal_projection(
            self.job.id,
            surface
                .failed(&snapshot, msg)
                .await,
        );
        Err(anyhow::anyhow!("{msg}"))
    }

    /// Resolve the PR baseline; transient lookup errors leave projection retryable.
    async fn baseline_comparison(
        &self,
        summary: &serde_json::Value,
        received_at: DateTime<Utc>,
    ) -> anyhow::Result<BaselineLookup> {
        let ProgressTarget::PullRequest { pr_number, .. } = &self.job.progress else {
            return Ok(BaselineLookup {
                comparison: None,
                unavailable_reason: None,
            });
        };
        let pr_number = *pr_number as u64;
        let Some(workload_key) = self
            .job
            .workload_key
            .as_deref()
        else {
            return Ok(BaselineLookup::unavailable(
                "The benchmark workload identity is unavailable",
            ));
        };

        // PR base ref + head identity (the issue_comment payload didn't carry them).
        let pr = match comparison_lookup(
            async {
                self.gh
                    .get_pull_request(self.job.installation_id, &self.job.repository, pr_number)
                    .await
            },
            received_at,
        )
        .await?
        {
            ComparisonLookup::Available(pr) => pr,
            ComparisonLookup::Unavailable(reason) => {
                return Ok(BaselineLookup::unavailable(reason));
            }
        };

        // The benchmarked commit was captured at claim time. If the PR branch
        // advanced during the run, the *current* head (and its merge-base /
        // baseline / diff link) no longer matches the metrics we have — comparing
        // them would mislead. Degrade to absolute-only rather than compare
        // across commits.
        if pr.head.sha != self.job.commit {
            tracing::debug!(
                job_id = %self.job.id,
                benchmarked = %self.job.commit,
                current_head = %pr.head.sha,
                "vs-baseline: PR head moved during the run; absolute-only",
            );
            return Ok(BaselineLookup::unavailable(
                "The PR head advanced beyond the benchmarked commit",
            ));
        }

        // Merge-base (fork point), cross-fork-safe head form.
        let merge_base = match comparison_lookup(
            async {
                self.gh
                    .compare_commits(
                        self.job.installation_id,
                        &self.job.repository,
                        &pr.base.branch,
                        &pr.head.repo.owner,
                        &pr.head.branch,
                    )
                    .await
            },
            received_at,
        )
        .await?
        {
            ComparisonLookup::Available(Some(mb)) => mb,
            ComparisonLookup::Available(None) => {
                return Ok(BaselineLookup::unavailable("No merge base is available for this PR"));
            }
            ComparisonLookup::Unavailable(reason) => {
                return Ok(BaselineLookup::unavailable(reason));
            }
        };

        // The matching baseline (exact → nearest-before), repo resolved.
        let baseline = match self
            .jobs
            .find_baseline(
                self.job.id,
                &merge_base.hash,
                &pr.base.branch,
                merge_base.committed_at,
                workload_key,
            )
            .await
        {
            Ok(Some(b)) => b,
            Ok(None) => {
                return Ok(BaselineLookup::unavailable(
                    "No matching baseline exists for the benchmarked revision and workload",
                ));
            }
            Err(e) => return Err(anyhow::anyhow!(e).context("resolving PR benchmark comparison")),
        };

        let baseline_stats = VariantRunStats::from_metrics(
            1,
            &[BenchmarkRunMetric {
                task_run_index: 0,
                metric: baseline.metric.clone(),
            }],
        );
        let mut runs = match self
            .jobs
            .benchmark_run_metrics(self.job.task_spec_id)
            .await
        {
            Ok(runs) => runs,
            Err(error) => {
                return Err(anyhow::anyhow!(error).context("resolving PR benchmark comparison"));
            }
        };
        if runs.is_empty() && self.job.requested_run_count == 1 {
            runs.extend(
                self.pr_metric(summary)
                    .await
                    .map(|metric| BenchmarkRunMetric { task_run_index: 0, metric }),
            );
        }
        let candidate_stats = VariantRunStats::from_metrics(self.job.requested_run_count, &runs);
        let (comparison, _) = comparison::compare_variant(
            &baseline_stats,
            &candidate_stats,
            self.config
                .reporting
                .noise_cv_pct,
        );
        let mut table = comparison::baseline_table(
            (&baseline.git_ref_display, &baseline.commit, &baseline_stats),
            (&pr.head.branch, &self.job.commit, &candidate_stats),
            comparison,
        );

        let selection = match baseline.selection {
            BaselineSelection::Exact => "exact fork-point",
            BaselineSelection::NearestBefore => "nearest baseline before fork-point",
        };

        table.provenance = Some(BenchmarkComparisonProvenance {
            baseline_repository: baseline.repository.clone(),
            baseline_committed_at: baseline
                .committed_at
                .map(|d| {
                    d.format("%Y-%m-%d")
                        .to_string()
                }),
            selection: selection.into(),
            comparison_repository: self.job.repository.clone(),
            candidate_owner: pr.head.repo.owner.clone(),
        });
        Ok(BaselineLookup {
            unavailable_reason: None,
            comparison: Some(BaselineComparison {
                comparison,
                table,
                baseline_repo: baseline.repository,
                baseline_commit: baseline.commit,
                baseline_ref: baseline.git_ref_display,
                baseline_committed_at: baseline.committed_at,
                selection: baseline.selection,
                base_repo: self.job.repository.clone(),
                head_owner: pr.head.repo.owner,
                head_ref: pr.head.branch,
            }),
        })
    }

    /// Resolve a multi-variant comparison, propagating transient storage errors for a
    /// benchmark. Computed only after the current terminal state
    /// has been persisted, so the final run's promoted metric is included.
    async fn multi_variant_comparison(&self) -> anyhow::Result<Option<MultiVariantComparison>> {
        if self
            .job
            .submission_requested_run_count
            <= self.job.requested_run_count
        {
            return Ok(None);
        }
        if self.job.submission_run_index + 1
            < self
                .job
                .submission_requested_run_count
        {
            return Ok(None);
        }

        let specs = match self
            .jobs
            .submission_specs(self.job.task_submission_id)
            .await
        {
            Ok(specs) if specs.len() > 1 => specs,
            Ok(_) => return Ok(None),
            Err(e) => {
                return Err(anyhow::anyhow!(e).context("loading multi-variant comparison metrics"));
            }
        };

        let mut metrics_by_spec = HashMap::with_capacity(specs.len());
        for spec in &specs {
            match self
                .jobs
                .benchmark_run_metrics(spec.id)
                .await
            {
                Ok(metrics) => {
                    metrics_by_spec.insert(spec.id, metrics);
                }
                Err(e) => {
                    return Err(
                        anyhow::anyhow!(e).context("loading multi-variant comparison metrics")
                    );
                }
            }
        }

        Ok(MultiVariantComparison::from_specs(
            &specs,
            &metrics_by_spec,
            self.config
                .reporting
                .noise_cv_pct,
        ))
    }

    /// This run's metric, parsed from the archived `run.json` referenced in the
    /// forensics `summary` — the same `metric_from_run` the persistence path
    /// uses, so the comment's delta is on the numbers we store.
    async fn pr_metric(&self, summary: &serde_json::Value) -> Option<sbgh_core::models::JobMetric> {
        let key = summary
            .get("run_json_archived_path")?
            .as_str()?;
        let path = self
            .artifact_store
            .get(key)
            .await
            .ok()?;
        let bytes = std::fs::read(path).ok()?;
        let run = RunResult::from_bytes(&bytes)?;
        crate::job_source::metric_from_run(self.job.id, &run)
    }

    #[cfg(test)]
    async fn finish(
        &self,
        surface: &dyn ReportSurface,
        terminal: Terminal,
    ) -> Option<anyhow::Error> {
        match terminal {
            Terminal::Completed { summary, .. } => {
                tracing::info!(
                    job_id = %self.job.id,
                    repo = %self.job.repository,
                    commit = %self.job.commit,
                    task_kind = ?self.job.task_kind,
                    build_target = ?self.job.build_target,
                    "job completed; persisting result",
                );
                if let Err(e) = self
                    .jobs
                    .complete(&self.job, &summary)
                    .await
                {
                    tracing::error!(job_id = %self.job.id, error = ?e, "persisting completed result failed");
                    return Some(e);
                }
                tracing::info!(job_id = %self.job.id, "job result persisted (status=completed)");
                let multi_variant_comparison = self
                    .multi_variant_comparison()
                    .await
                    .unwrap();
                if let Some(comparison) = &multi_variant_comparison {
                    tracing::debug!(
                        job_id = %self.job.id,
                        variants = comparison.variants.len(),
                        "group comparison summary computed",
                    );
                }
                let comparison = self
                    .baseline_comparison(&summary, Utc::now())
                    .await
                    .unwrap()
                    .comparison;
                let snapshot = self
                    .test_report_snapshot(
                        sbgh_core::reporting::ReportLifecycleState::Completed,
                        None,
                    )
                    .await;
                log_nonfatal_projection(
                    self.job.id,
                    surface
                        .completed(CompletionReport {
                            snapshot,
                            summary: &summary,
                            baseline_comparison: comparison.as_ref(),
                            multi_variant_comparison: multi_variant_comparison.as_ref(),
                        })
                        .await,
                );
                None
            }
            Terminal::Failed { error, summary } => {
                // VM-side or libvirt-side failure (virsh start refused, VM
                // powered off before phase=done, timeout, etc.).
                tracing::error!(
                    job_id = %self.job.id,
                    task_kind = ?self.job.task_kind,
                    build_target = ?self.job.build_target,
                    finish_reason = ?summary.get("finish_reason"),
                    last_phase = ?summary.get("last_phase"),
                    error = %error,
                    "job failed",
                );
                if let Err(e) = self
                    .jobs
                    .fail(&self.job, &error, Some(&summary))
                    .await
                {
                    tracing::error!(job_id = %self.job.id, error = ?e, "persisting failed result failed");
                    return Some(e);
                }
                let snapshot = self
                    .test_report_snapshot(
                        sbgh_core::reporting::ReportLifecycleState::Failed,
                        Some(error.clone()),
                    )
                    .await;
                log_nonfatal_projection(
                    self.job.id,
                    surface
                        .failed(&snapshot, &error)
                        .await,
                );
                None
            }
            Terminal::SetupError { error } => {
                // The run couldn't start. Record the forensics-less failure and
                // back off the poll loop (matches the prior `return Err`).
                tracing::error!(job_id = %self.job.id, error = %error, "recipe returned setup error");
                let _ = self
                    .jobs
                    .fail(&self.job, &error, None)
                    .await;
                let snapshot = self
                    .test_report_snapshot(
                        sbgh_core::reporting::ReportLifecycleState::Failed,
                        Some(error.clone()),
                    )
                    .await;
                log_nonfatal_projection(
                    self.job.id,
                    surface
                        .failed(&snapshot, &error)
                        .await,
                );
                Some(anyhow::anyhow!("{error}"))
            }
            Terminal::Aborted => {
                // The run already tore its host artifacts down. Record a
                // terminal cancellation:
                // a deliberately-stopped run, not a failure: status `cancelled`
                // + a neutral-gray check, re-triggerable.
                let msg = "aborted by shutdown";
                tracing::warn!(job_id = %self.job.id, "{msg}");
                if let Err(e) = self
                    .jobs
                    .cancel(&self.job, msg)
                    .await
                {
                    // The terminal write didn't land — the job may still be
                    // `running`. Surface it loudly + back off rather than
                    // reporting the job as cleanly handled.
                    tracing::error!(job_id = %self.job.id, error = ?e, "persisting cancelled terminal failed");
                    return Some(e);
                }
                let snapshot = self
                    .test_report_snapshot(
                        sbgh_core::reporting::ReportLifecycleState::Cancelled,
                        Some(msg.into()),
                    )
                    .await;
                log_nonfatal_projection(
                    self.job.id,
                    surface
                        .cancelled(&snapshot, msg)
                        .await,
                );
                None
            }
        }
    }

    #[cfg(test)]
    async fn test_report_snapshot(
        &self,
        state: sbgh_core::reporting::ReportLifecycleState,
        failure: Option<String>,
    ) -> sbgh_core::reporting::SubmissionReportView {
        if let Ok(Some(snapshot)) = self
            .jobs
            .submission_report(self.job.task_submission_id)
            .await
        {
            return snapshot;
        }
        use sbgh_core::reporting::{
            BenchmarkReportView, BlockValidationReportView, BuildOnlyReportView, ReportIdentity,
            ReportLifecycle, SubmissionReportView, TaskReport,
        };
        let task = match self.job.task_kind {
            sbgh_core::models::TaskKind::Benchmark => TaskReport::Benchmark(BenchmarkReportView {
                comparison: None,
                requested_runs: self
                    .job
                    .submission_requested_run_count
                    .max(1) as u32,
                completed_runs: u32::from(
                    state == sbgh_core::reporting::ReportLifecycleState::Completed,
                ),
            }),
            sbgh_core::models::TaskKind::BuildOnly => {
                TaskReport::BuildOnly(BuildOnlyReportView { cache_outcome: None })
            }
            sbgh_core::models::TaskKind::BlockValidation => {
                TaskReport::BlockValidation(BlockValidationReportView::from_request(None))
            }
        };
        SubmissionReportView {
            identity: ReportIdentity {
                submission_id: self.job.task_submission_id,
                current_job_id: Some(self.job.id),
                current_attempt_id: None,
                task_kind: self.job.task_kind,
                source: sbgh_core::models::JobSource::Daemon,
                repository: self.job.repository.clone(),
                commit: self.job.commit.clone(),
            },
            lifecycle: ReportLifecycle {
                state,
                phase: None,
                completed_jobs: u32::from(
                    state == sbgh_core::reporting::ReportLifecycleState::Completed,
                ),
                total_jobs: self
                    .job
                    .submission_requested_run_count
                    .max(1) as u32,
                failure,
            },
            task,
            artifacts: Vec::new(),
            forensics: None,
        }
    }

    /// Resolve the job's commit when empty: a PR job → the PR head SHA; a Slack
    /// ad-hoc job → its rev (`[slack].default_rev` / `--rev`); a `tag_created`
    /// baseline → the tag ref. `branch_push` carries its commit from enqueue
    /// (non-empty → no-op). Mutates `self.job.commit`.
    #[cfg(test)]
    async fn resolve_commit(&mut self) -> anyhow::Result<Option<ResolvedCommit>> {
        if !self.job.commit.is_empty() {
            return Ok(None);
        }
        if let ProgressTarget::PullRequest { pr_number, .. } = self.job.progress {
            let sha = self
                .gh
                .pr_head_sha(self.job.installation_id, &self.job.repository, pr_number as u64)
                .await?;
            tracing::info!(job_id = %self.job.id, pr_number, sha = %sha, "resolved PR head SHA at claim time");
            self.job.commit = sha.clone();
            return Ok(Some(ResolvedCommit { hash: sha, committed_at: None }));
        }
        if let ProgressTarget::Slack { .. } = self.job.progress {
            // A Slack ad-hoc job's rev is a branch/tag/SHA — resolve the **bare**
            // ref, which GitHub's `commits/{ref}` accepts for any of those forms
            // (a tag job qualifies `tags/<name>` because it KNOWS it's a tag; a
            // Slack rev's kind is unknown, so the bare ref is correct).
            let resolved = self
                .gh
                .resolve_commit(
                    self.job.installation_id,
                    &self.job.repository,
                    &self.job.git_ref_display,
                )
                .await?;
            tracing::info!(job_id = %self.job.id, rev = %self.job.git_ref_display, commit = %resolved.hash, "resolved Slack rev to commit at claim time");
            self.job.commit = resolved.hash.clone();
            return Ok(Some(resolved));
        }
        if self.job.git_ref_kind == GitRefKind::Tag {
            // Qualified `tags/<name>` so it unambiguously targets the tag.
            let tag_ref = format!("tags/{}", self.job.git_ref_display);
            let resolved = self
                .gh
                .resolve_commit(self.job.installation_id, &self.job.repository, &tag_ref)
                .await?;
            tracing::info!(job_id = %self.job.id, tag = %self.job.git_ref_display, commit = %resolved.hash, "resolved tag to commit at claim time");
            self.job.commit = resolved.hash.clone();
            return Ok(Some(resolved));
        }
        tracing::warn!(
            job_id = %self.job.id,
            git_ref = %self.job.git_ref_display,
            "job has no resolved commit; the empty-commit guard will fail it",
        );
        Ok(None)
    }

    /// Create the Check Run (after the commit is resolved) and/or post the
    /// initial PR comment, per `[reporting]`. NON-FATAL. Mutates
    /// `self.job.progress` with the created ids.
    async fn ensure_reporting(&mut self) {
        match self.job.progress.clone() {
            ProgressTarget::PullRequest {
                pr_number,
                mut comment_id,
                mut check_run_id,
                mut check_run_url,
            } => {
                // Check first, so the comment can carry its link.
                if self
                    .config
                    .reporting
                    .pr_report
                    .wants_check()
                    && check_run_id.is_none()
                    && let Some((id, url)) = self.ensure_check().await
                {
                    check_run_id = Some(id);
                    check_run_url = url;
                }
                if self
                    .config
                    .reporting
                    .pr_report
                    .wants_comment()
                    && comment_id.is_none()
                    && let Some(id) = self
                        .post_initial_comment(pr_number, check_run_url.as_deref())
                        .await
                {
                    comment_id = Some(id);
                }
                self.job.progress = ProgressTarget::PullRequest {
                    pr_number,
                    comment_id,
                    check_run_id,
                    check_run_url,
                };
            }
            ProgressTarget::CommitCheck { mut check_run_id } => {
                if self
                    .config
                    .reporting
                    .baseline_report
                    .wants_check()
                    && check_run_id.is_none()
                    && let Some((id, _)) = self.ensure_check().await
                {
                    check_run_id = Some(id);
                }
                self.job.progress = ProgressTarget::CommitCheck { check_run_id };
            }
            // Slack jobs have no GitHub surface to ensure — the request
            // reaction is added by the connector at enqueue, and the threaded
            // result is posted at terminal (connector slice). Nothing here.
            ProgressTarget::Slack { .. } => {}
            // Build-only and silent jobs have no GitHub surface.
            ProgressTarget::Silent => {}
        }
    }

    /// Reconcile-or-create the in-progress Check Run on `job.commit`, persist
    /// its id+url, and return them. Non-fatal (returns `None` on error). The
    /// reconcile (when the App id resolved via `GET /app`) reuses a run created
    /// just before a crash rather than duplicating it.
    async fn ensure_check(&self) -> Option<(i64, Option<String>)> {
        let check_name = check_name(self.job.task_kind)?;
        let external_id = report_external_id(self.job.task_submission_id, self.job.task_kind);
        let app_id = resolved_app_id(&self.app_id, self.gh.as_ref()).await?;
        match self
            .gh
            .find_check_run_by_external_id(
                self.job.installation_id,
                &self.job.repository,
                &self.job.commit,
                check_name,
                app_id,
                &external_id,
            )
            .await
        {
            Ok(Some(existing)) => {
                self.persist_check_id(existing.id, existing.html_url.as_deref())
                    .await;
                tracing::info!(job_id = %self.job.id, check_run_id = existing.id, "reconciled existing check run");
                return Some((existing.id, existing.html_url));
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(job_id = %self.job.id, error = ?e, "check reconcile lookup failed; refusing to create blindly");
                return None;
            }
        }

        let label = task_label(self.job.task_kind);
        let output = CheckRunOutput {
            title: format!("{label} {}", self.job.task_submission_id),
            summary: format!("Running {label} for commit `{}`…", self.job.commit),
            text: None,
        };
        match self
            .gh
            .create_check_run(
                self.job.installation_id,
                &self.job.repository,
                &self.job.commit,
                check_name,
                &external_id,
                CheckRunUpdate {
                    state: CheckRunState::InProgress,
                    output,
                },
            )
            .await
        {
            Ok(posted) => {
                self.persist_check_id(posted.id, posted.html_url.as_deref())
                    .await;
                tracing::info!(job_id = %self.job.id, check_run_id = posted.id, "created check run");
                Some((posted.id, posted.html_url))
            }
            Err(e) => {
                tracing::warn!(job_id = %self.job.id, error = ?e, "create check run failed (non-fatal)");
                None
            }
        }
    }

    /// Persist the check run identity (`check_run_created` event) the reclaim
    /// path reads back. Non-fatal, but a failure is logged **loudly**: the
    /// in-memory job keeps the id (so this run still updates the right check),
    /// but the next claim won't see it and could create a DUPLICATE check.
    async fn persist_check_id(&self, id: i64, url: Option<&str>) {
        if let Err(e) = self
            .jobs
            .set_check_run(&self.job, id, url)
            .await
        {
            tracing::warn!(
                job_id = %self.job.id,
                check_run_id = id,
                error = ?e,
                "PERSISTING check identity failed — a re-claim may duplicate the check (non-fatal)",
            );
        }
    }

    /// Reconcile or post the initial PR comment and persist its id. Lookup
    /// failure is not permission to create: a later claim may retry safely.
    async fn post_initial_comment(&self, pr_number: i64, check_link: Option<&str>) -> Option<i64> {
        let marker = pr_report_marker(self.job.task_submission_id);
        let link = check_link
            .map(|u| format!(" — [view check ↗]({u})"))
            .unwrap_or_default();
        let body = marked_pr_comment(
            self.job.task_submission_id,
            &format!(
                ":construction: starting {task} `{id}` (commit `{sha}`)…{link}",
                task = task_label(self.job.task_kind),
                id = self.job.task_submission_id,
                sha = self.job.commit,
            ),
        );
        let Some(app_id) = resolved_app_id(&self.app_id, self.gh.as_ref()).await else {
            tracing::warn!(
                job_id = %self.job.id,
                "PR comment reconciliation skipped because App identity is unavailable"
            );
            return None;
        };
        match self
            .gh
            .find_pr_comment_by_marker(
                self.job.installation_id,
                &self.job.repository,
                pr_number as u64,
                app_id,
                &marker,
            )
            .await
        {
            Ok(Some(existing)) => {
                self.persist_comment_id(existing.id)
                    .await;
                if let Err(error) = self
                    .gh
                    .update_pr_comment(
                        self.job.installation_id,
                        &self.job.repository,
                        existing.id,
                        &body,
                    )
                    .await
                {
                    tracing::warn!(
                        job_id = %self.job.id,
                        comment_id = existing.id,
                        ?error,
                        "reconciled PR comment could not be refreshed"
                    );
                }
                return Some(existing.id);
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    job_id = %self.job.id,
                    ?error,
                    "PR comment reconcile lookup failed; refusing to create blindly"
                );
                return None;
            }
        }
        match self
            .gh
            .create_pr_comment(
                self.job.installation_id,
                &self.job.repository,
                pr_number as u64,
                &body,
            )
            .await
        {
            Ok(posted) => {
                self.persist_comment_id(posted.id)
                    .await;
                tracing::info!(job_id = %self.job.id, pr_number, comment_id = posted.id, "posted initial PR comment");
                Some(posted.id)
            }
            Err(e) => {
                tracing::warn!(job_id = %self.job.id, error = ?e, "post initial PR comment failed (non-fatal)");
                None
            }
        }
    }

    async fn persist_comment_id(&self, comment_id: i64) {
        if let Err(error) = self
            .jobs
            .set_comment_id(&self.job, comment_id)
            .await
        {
            tracing::warn!(
                job_id = %self.job.id,
                comment_id,
                ?error,
                "persisting reconciled PR comment identity failed; marker lookup will retry",
            );
        }
    }
}

/// Whether every provider identity required by the configured fleet-reporting
/// surface is present on `job`. Silent jobs intentionally have no surface.
pub(crate) fn fleet_reporting_ready(config: &DaemonConfig, job: &RunnableJob) -> bool {
    match &job.progress {
        ProgressTarget::PullRequest { comment_id, check_run_id, .. } => {
            (!config
                .reporting
                .pr_report
                .wants_comment()
                || comment_id.is_some())
                && (!config
                    .reporting
                    .pr_report
                    .wants_check()
                    || check_run_id.is_some())
        }
        ProgressTarget::CommitCheck { check_run_id } => {
            !config
                .reporting
                .baseline_report
                .wants_check()
                || check_run_id.is_some()
        }
        ProgressTarget::Slack { plan_message_ts, .. } => plan_message_ts.is_some(),
        ProgressTarget::Silent => true,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Mutex as StdMutex;

    use async_trait::async_trait;
    use sbgh_core::config::{
        ApiConfig, BaselineReport, DaemonServerConfig, FleetConfig, GitHubConfig, LvmConfig,
        PathsConfig, PrReport, ReportingConfig, RunnerConfig, StacksBenchConfig, VmConfig,
    };
    use sbgh_core::db::BenchmarkRunMetric;
    use sbgh_core::models::{BuildTarget, GitRefKind, JobMetric, SubmissionSpec, TaskKind};
    use sbgh_github::test_support::{FakeCall, FakeGitHub};
    use tempfile::TempDir;
    use uuid::Uuid;

    use super::*;
    use crate::job_source::BaselineRef;
    use sbgh_slack::{COMPLETED_REACTION, RUNNING_REACTION};

    fn job_with(progress: ProgressTarget) -> RunnableJob {
        RunnableJob {
            id: Uuid::new_v4(),
            task_submission_id: Uuid::new_v4(),
            task_spec_id: Uuid::new_v4(),
            task_run_index: 0,
            requested_run_count: 1,
            submission_requested_run_count: 1,
            submission_run_index: 0,
            baseline_calibration_id: None,
            submission_artifact_prefix: Uuid::new_v4().to_string(),
            repository: "acme/widgets".into(),
            commit: "abc123".into(),
            git_ref_display: "feature".into(),
            git_ref_kind: GitRefKind::Branch,
            installation_id: 7,
            task_kind: sbgh_core::models::TaskKind::Benchmark,
            build_target: sbgh_core::models::BuildTarget::StacksBench,
            workload_key: None,
            bench_args: vec![],
            progress,
            claim_token: Some(Uuid::new_v4()),
        }
    }

    /// A minimal [`RunnableJobStore`] that records which lifecycle methods the
    /// reporter called — enough to prove the channel-close terminal-fail path.
    /// `baseline` is the staged `find_baseline` response (roadmap-v7).
    #[derive(Default)]
    struct RecordingStore {
        calls: StdMutex<Vec<&'static str>>,
        baseline: Option<BaselineRef>,
        specs: Vec<SubmissionSpec>,
        metrics: HashMap<Uuid, Vec<BenchmarkRunMetric>>,
        report: Option<sbgh_core::reporting::SubmissionReportView>,
        frozen: StdMutex<Option<BenchmarkComparisonSnapshot>>,
        fail_freeze: std::sync::atomic::AtomicBool,
        submission_specs_calls: std::sync::atomic::AtomicUsize,
    }

    impl RecordingStore {
        fn rec(&self, m: &'static str) {
            self.calls
                .lock()
                .unwrap()
                .push(m);
        }
        fn calls(&self) -> Vec<&'static str> {
            self.calls
                .lock()
                .unwrap()
                .clone()
        }
        fn with_submission(
            specs: Vec<SubmissionSpec>,
            metrics: HashMap<Uuid, Vec<BenchmarkRunMetric>>,
        ) -> Self {
            Self {
                specs,
                metrics,
                ..Self::default()
            }
        }
        fn with_report(report: sbgh_core::reporting::SubmissionReportView) -> Self {
            Self {
                report: Some(report),
                ..Self::default()
            }
        }
    }

    #[async_trait]
    impl RunnableJobStore for RecordingStore {
        async fn freeze_benchmark_comparisons(
            &self,
            _submission_id: Uuid,
            _snapshot: sbgh_core::benchmark_report::BenchmarkComparisonSnapshot,
        ) -> anyhow::Result<sbgh_core::benchmark_report::BenchmarkComparisonSnapshot> {
            if self
                .fail_freeze
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                anyhow::bail!("temporary comparison storage outage");
            }
            Ok(self
                .frozen
                .lock()
                .unwrap()
                .get_or_insert(_snapshot)
                .clone())
        }

        async fn claim_next(&self) -> anyhow::Result<Option<RunnableJob>> {
            Ok(None)
        }
        async fn load_runnable(&self, _job_id: uuid::Uuid) -> anyhow::Result<Option<RunnableJob>> {
            Ok(None)
        }
        async fn list_queued(&self) -> anyhow::Result<Vec<RunnableJob>> {
            Ok(vec![])
        }
        async fn start_running(
            &self,
            _job: &RunnableJob,
            _resolved: Option<ResolvedCommit>,
        ) -> anyhow::Result<()> {
            self.rec("start_running");
            Ok(())
        }
        async fn sweep_stuck_claims(&self, _lease: chrono::Duration) -> anyhow::Result<u64> {
            Ok(0)
        }
        async fn complete(
            &self,
            _job: &RunnableJob,
            _summary: &serde_json::Value,
        ) -> anyhow::Result<()> {
            self.rec("complete");
            Ok(())
        }
        async fn find_baseline(
            &self,
            _subject_job_id: Uuid,
            _merge_base_sha: &str,
            _base_ref: &str,
            _at: Option<chrono::DateTime<chrono::Utc>>,
            _workload_key: &str,
        ) -> anyhow::Result<Option<BaselineRef>> {
            Ok(self.baseline.clone())
        }
        async fn benchmark_run_metrics(
            &self,
            task_spec_id: Uuid,
        ) -> anyhow::Result<Vec<BenchmarkRunMetric>> {
            Ok(self
                .metrics
                .get(&task_spec_id)
                .cloned()
                .unwrap_or_default())
        }
        async fn submission_specs(
            &self,
            _task_submission_id: Uuid,
        ) -> anyhow::Result<Vec<SubmissionSpec>> {
            self.submission_specs_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.specs.clone())
        }
        async fn submission_report(
            &self,
            _task_submission_id: Uuid,
        ) -> anyhow::Result<Option<sbgh_core::reporting::SubmissionReportView>> {
            let mut report = self.report.clone();
            if let Some(report) = &mut report {
                if let (sbgh_core::reporting::TaskReport::Benchmark(detail), Some(frozen)) = (
                    &mut report.task,
                    self.frozen
                        .lock()
                        .unwrap()
                        .as_ref(),
                ) {
                    detail.comparison = Some(frozen.clone());
                }
            }
            Ok(report)
        }
        async fn fail(
            &self,
            _job: &RunnableJob,
            _error: &str,
            _summary: Option<&serde_json::Value>,
        ) -> anyhow::Result<()> {
            self.rec("fail");
            Ok(())
        }
        async fn cancel(&self, _job: &RunnableJob, _remark: &str) -> anyhow::Result<()> {
            self.rec("cancel");
            Ok(())
        }
        async fn set_comment_id(&self, _job: &RunnableJob, _id: i64) -> anyhow::Result<()> {
            self.rec("set_comment_id");
            Ok(())
        }
        async fn set_check_run(
            &self,
            _job: &RunnableJob,
            _id: i64,
            _url: Option<&str>,
        ) -> anyhow::Result<()> {
            self.rec("set_check_run");
            Ok(())
        }
        async fn set_plan_message_ts(
            &self,
            _job: &RunnableJob,
            _message_ts: &str,
        ) -> anyhow::Result<()> {
            self.rec("set_plan_message_ts");
            Ok(())
        }
        async fn running_job_ids(&self) -> anyhow::Result<Vec<uuid::Uuid>> {
            Ok(vec![])
        }
        async fn cancel_orphan(&self, _job_id: uuid::Uuid, _remark: &str) -> anyhow::Result<bool> {
            Ok(false)
        }
    }

    /// A `baseline_report = none` config so the reporter's `prepare` touches no
    /// GitHub surfaces (a `CommitCheck` job wants no check) — keeping the
    /// channel-close test focused on the lifecycle, not reporting.
    fn no_report_config(tmp: &TempDir) -> DaemonConfig {
        let p = tmp.path();
        DaemonConfig {
            server: DaemonServerConfig {
                database_url: "postgres://unused".into(),
                service_user: "sbgh".into(),
            },
            github: GitHubConfig {
                client_id: "Iv23litest".into(),
                api_base_url: "https://api.github.test".into(),
                private_key_path: PathBuf::from("/dev/null"),
            },
            tasks: sbgh_core::config::TasksConfig { block_validation: None },
            fleet: FleetConfig::default(),
            vm: VmConfig {
                golden_image: p.join("golden.qcow2"),
                build_vcpus: 4,
                bench_vcpus: 2,
                build_memory: sbgh_core::memory::MemorySize::from_gib(16),
                bench_memory: sbgh_core::memory::MemorySize::from_gib(8),
                boot_disk_gib: 64,
                job_timeout_secs: 30,
                network: "sandbox-egress".into(),
                poll_interval_secs: 1,
                heartbeat_interval_secs: 60,
            },
            paths: PathsConfig {
                jobs_dir: p.join("jobs"),
                git_mirror: p.join("mirror.git"),
                results_tmpfs_root: p.join("tmpfs"),
                results_archive_dir: p.join("archive"),
                virsh_binary: "/usr/bin/virsh".into(),
                sudo_binary: "/usr/bin/sudo".into(),
                qemu_img_binary: "/usr/bin/qemu-img".into(),
                cloud_localds_binary: "/usr/bin/cloud-localds".into(),
                git_binary: "/usr/bin/git".into(),
            },
            lvm: LvmConfig {
                vg_name: "sbgh-vg".into(),
                thinpool: "thinpool".into(),
                chainstate_base_prefix: "mainnet-".into(),
                chainstate_snapshot_size_gib: None,
                min_data_free_percent: 5.0,
                min_metadata_free_percent: 5.0,
            },
            stacks_bench: StacksBenchConfig { default_args: String::new() },
            api: ApiConfig {
                listen: vec!["127.0.0.1:8787".into()],
                cookie_path: "/tmp/sbgh-test.cookie".into(),
                ingest_token: None,
            },
            reporting: ReportingConfig {
                pr_report: PrReport::Comment,
                baseline_report: BaselineReport::None,
                noise_cv_pct: None,
            },
            runner: RunnerConfig {
                max_concurrent_jobs: 1,
                max_clean_repetitions: 5,
                max_variants: 2,
                max_comparison_lifecycles: 10,
                cpu_sets: vec![],
                host_cpus: None,
            },
            artifacts: Default::default(),
            slack: Default::default(),
            llm: Default::default(),
        }
    }

    #[tokio::test]
    async fn fleet_block_validation_prepares_both_github_surfaces() {
        let tmp = TempDir::new().unwrap();
        let mut config = no_report_config(&tmp);
        config.reporting.pr_report = PrReport::Both;
        let store = Arc::new(RecordingStore::default());
        let gh = Arc::new(FakeGitHub::new());
        let mut job = job_with(ProgressTarget::PullRequest {
            pr_number: 42,
            comment_id: None,
            check_run_id: None,
            check_run_url: None,
        });
        job.task_kind = TaskKind::BlockValidation;
        job.build_target = BuildTarget::StacksInspect;
        let submission_id = job.task_submission_id;

        let prepared = Reporter::new(
            Arc::new(config.clone()),
            store.clone(),
            gh.clone(),
            Arc::new(OnceCell::new()),
            None,
            Default::default(),
            job,
        )
        .ensure_fleet_reporting()
        .await;

        assert!(fleet_reporting_ready(&config, &prepared));
        let ProgressTarget::PullRequest {
            comment_id,
            check_run_id,
            check_run_url,
            ..
        } = prepared.progress
        else {
            panic!("expected PR reporting target")
        };
        assert_eq!(comment_id, Some(1000));
        assert_eq!(check_run_id, Some(5000));
        assert_eq!(check_run_url.as_deref(), Some("https://github.test/checks/5000"));
        assert!(
            store
                .calls()
                .contains(&"set_check_run")
        );
        assert!(
            store
                .calls()
                .contains(&"set_comment_id")
        );

        let external_id = report_external_id(submission_id, TaskKind::BlockValidation);
        let calls = gh.calls();
        assert!(
            calls
                .iter()
                .any(|call| matches!(
                    call,
                    FakeCall::CreateCheckRun { name, external_id: actual, .. }
                        if name == "stacks-block-validation" && actual == &external_id
                ))
        );
        assert!(
            calls
                .iter()
                .any(|call| matches!(
                    call,
                    FakeCall::CreateComment { body, .. }
                        if body.contains("starting block validation")
                            && body.contains(&pr_report_marker(submission_id))
                ))
        );
    }

    #[test]
    fn fleet_reporting_readiness_requires_every_configured_identity() {
        let tmp = TempDir::new().unwrap();
        let mut config = no_report_config(&tmp);
        config.reporting.pr_report = PrReport::Both;
        let mut job = job_with(ProgressTarget::PullRequest {
            pr_number: 42,
            comment_id: None,
            check_run_id: None,
            check_run_url: None,
        });
        job.task_kind = TaskKind::BlockValidation;
        job.build_target = BuildTarget::StacksInspect;

        assert!(!fleet_reporting_ready(&config, &job));
        job.progress = ProgressTarget::PullRequest {
            pr_number: 42,
            comment_id: Some(1000),
            check_run_id: None,
            check_run_url: None,
        };
        assert!(!fleet_reporting_ready(&config, &job));
        job.progress = ProgressTarget::PullRequest {
            pr_number: 42,
            comment_id: Some(1000),
            check_run_id: Some(5000),
            check_run_url: Some("https://github.test/checks/5000".into()),
        };
        assert!(fleet_reporting_ready(&config, &job));

        job.progress = ProgressTarget::Slack {
            channel: "C1".into(),
            message_ts: "1.0".into(),
            reporting_identity: "a".repeat(64),
            plan_message_ts: None,
        };
        assert!(
            !fleet_reporting_ready(&config, &job),
            "Slack work must not start before its canonical message is durable"
        );
        job.progress = ProgressTarget::Slack {
            channel: "C1".into(),
            message_ts: "1.0".into(),
            reporting_identity: "a".repeat(64),
            plan_message_ts: Some("1.1".into()),
        };
        assert!(fleet_reporting_ready(&config, &job));
    }

    /// If the worker is gated to run but the event channel closes **without** a
    /// `Finished` (the worker panicked/exited), the reporter must terminal-fail
    /// the job — not return `Ok` and leave it stuck in `running`.
    #[tokio::test]
    async fn abnormal_channel_close_terminal_fails_the_job() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(RecordingStore::default());
        let reporter = Reporter::new(
            Arc::new(no_report_config(&tmp)),
            store.clone(),
            Arc::new(FakeGitHub::new()),
            Arc::new(OnceCell::new()),
            None,
            Default::default(),
            // Pre-resolved commit → prepare's resolve is a no-op; `CommitCheck`
            // + `baseline_report = none` → prepare creates no surfaces.
            job_with(ProgressTarget::CommitCheck { check_run_id: None }),
        );

        // Close the event channel up front: after the reporter gates the worker,
        // its drain loop sees the stream end with no `Finished`.
        let (events_tx, events_rx) = mpsc::channel(4);
        drop(events_tx);
        // Hold the prepared receiver so the reporter's `Run` hand-off succeeds.
        let (prepared_tx, _prepared_rx) = oneshot::channel();

        let result = reporter
            .run(events_rx, prepared_tx)
            .await;

        assert!(result.is_err(), "abnormal close after gating must Err (backoff)");
        let calls = store.calls();
        assert!(calls.contains(&"start_running"), "the job did reach `running`");
        assert!(
            calls.contains(&"fail"),
            "the orphaned `running` job must be terminal-failed, got {calls:?}"
        );
    }

    /// Phase 4C: a `Terminal::Aborted` (operator shutdown) is recorded as a
    /// **cancellation**, not a failure — the store sees `cancel` (not `fail`)
    /// and the Check Run is concluded `cancelled` (neutral-gray), not
    /// `failure`.
    #[tokio::test]
    async fn aborted_terminal_cancels_the_job_and_check() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(RecordingStore::default());
        let gh = Arc::new(FakeGitHub::new());
        let reporter = Reporter::new(
            Arc::new(no_report_config(&tmp)),
            store.clone(),
            gh.clone(),
            Arc::new(OnceCell::new()),
            None,
            Default::default(),
            // Pre-resolved commit; a check id already on the job (as if read
            // back on re-claim) so the cancelled conclusion has a target.
            job_with(ProgressTarget::CommitCheck { check_run_id: Some(900) }),
        );

        // Deliver a single `Finished(Aborted)`, then close the channel.
        let (events_tx, events_rx) = mpsc::channel(4);
        events_tx
            .send(WorkerEvent::Finished(Terminal::Aborted))
            .await
            .unwrap();
        drop(events_tx);
        let (prepared_tx, _prepared_rx) = oneshot::channel();

        let result = reporter
            .run(events_rx, prepared_tx)
            .await;
        assert!(result.is_ok(), "a clean abort terminalizes without backoff");

        // Store recorded `cancel`, never `fail`.
        let calls = store.calls();
        assert!(calls.contains(&"cancel"), "abort records a cancellation, got {calls:?}");
        assert!(!calls.contains(&"fail"), "abort must NOT record a failure, got {calls:?}");

        // The check was concluded `cancelled` (neutral-gray), not `failure`.
        let concluded = gh
            .calls()
            .into_iter()
            .find_map(|c| match c {
                FakeCall::UpdateCheckRun { check_run_id: 900, state, .. } => Some(state),
                _ => None,
            })
            .expect("the check was concluded");
        assert_eq!(
            concluded,
            sbgh_github::CheckRunState::Completed(sbgh_github::CheckRunConclusion::Cancelled),
        );
    }

    // ─── Slack snapshot wiring ───

    /// Counts the Slack calls the reporter's snapshot publisher makes through `run`.
    #[derive(Default)]
    struct TimelineFakeSlack {
        posts: StdMutex<usize>,
        updates: StdMutex<usize>,
        update_texts: StdMutex<Vec<String>>,
        added: StdMutex<Vec<String>>,
        messages: StdMutex<Vec<sbgh_slack::FoundMessage>>,
    }

    #[async_trait]
    impl SlackClient for TimelineFakeSlack {
        async fn post_ephemeral(&self, _c: &str, _u: &str, _t: &str) -> sbgh_slack::Result<()> {
            Ok(())
        }
        async fn post_message(
            &self,
            _target: &sbgh_slack::SlackMessageTarget,
            text: &str,
            _identity: &sbgh_slack::ReportingIdentity,
            snapshot_version: u64,
        ) -> sbgh_slack::Result<String> {
            *self.posts.lock().unwrap() += 1;
            self.messages
                .lock()
                .unwrap()
                .push(sbgh_slack::FoundMessage {
                    ts: "PLAN_TS".into(),
                    text: text.into(),
                    snapshot_version,
                });
            Ok("PLAN_TS".into())
        }
        async fn update_message(
            &self,
            _c: &str,
            _ts: &str,
            text: &str,
            _identity: &sbgh_slack::ReportingIdentity,
            _snapshot_version: u64,
        ) -> sbgh_slack::Result<()> {
            *self.updates.lock().unwrap() += 1;
            self.update_texts
                .lock()
                .unwrap()
                .push(text.into());
            Ok(())
        }
        async fn find_messages(
            &self,
            _target: &sbgh_slack::SlackMessageTarget,
            _identity: &sbgh_slack::ReportingIdentity,
        ) -> sbgh_slack::Result<Vec<sbgh_slack::FoundMessage>> {
            Ok(self
                .messages
                .lock()
                .unwrap()
                .clone())
        }
        async fn add_reaction(&self, _c: &str, _ts: &str, r: &str) -> sbgh_slack::Result<()> {
            self.added
                .lock()
                .unwrap()
                .push(r.into());
            Ok(())
        }
        async fn remove_reaction(&self, _c: &str, _ts: &str, _r: &str) -> sbgh_slack::Result<()> {
            Ok(())
        }
    }

    /// A Slack job driven through `run` posts one snapshot, updates it through
    /// phase and completion, and preserves the reaction lifecycle.
    #[tokio::test]
    async fn slack_job_drives_the_snapshot_through_run() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(RecordingStore::default());
        let slack = Arc::new(TimelineFakeSlack::default());
        let reporter = Reporter::new(
            Arc::new(no_report_config(&tmp)),
            store.clone(),
            Arc::new(FakeGitHub::new()),
            Arc::new(OnceCell::new()),
            Some(slack.clone()),
            Default::default(),
            job_with(ProgressTarget::Slack {
                channel: "C1".into(),
                message_ts: "REQ".into(),
                reporting_identity: "0".repeat(64),
                plan_message_ts: None,
            }),
        );

        // A phase event advances the snapshot, then a clean completion.
        let (events_tx, events_rx) = mpsc::channel(4);
        events_tx
            .send(WorkerEvent::Phase {
                label: sbgh_driver::PhaseLabel::new("running", false),
                elapsed: std::time::Duration::ZERO,
            })
            .await
            .unwrap();
        events_tx
            .send(WorkerEvent::Finished(Terminal::Completed {
                summary: serde_json::json!({}),
                block_validation: None,
            }))
            .await
            .unwrap();
        drop(events_tx);
        let (prepared_tx, _prepared_rx) = oneshot::channel();

        reporter
            .run(events_rx, prepared_tx)
            .await
            .unwrap();

        // started() posts once; phase(running) + completed update the same ts.
        assert_eq!(*slack.posts.lock().unwrap(), 1, "the canonical message is posted exactly once");
        assert!(*slack.updates.lock().unwrap() >= 2, "phase + terminal snapshot updates");
        assert_eq!(
            *slack.added.lock().unwrap(),
            vec![RUNNING_REACTION.to_string(), COMPLETED_REACTION.to_string()],
            "⏳ → 🚀 (run 0 started) → ✅ (completed)",
        );
        // The posted ts was persisted for resume-on-reclaim.
        assert!(
            store
                .calls()
                .contains(&"set_plan_message_ts"),
            "{:?}",
            store.calls()
        );
    }

    // ─── roadmap-v7: vs-baseline comparison wiring ───

    fn baseline_metric(exec: i64, commit: i64) -> sbgh_core::models::JobMetric {
        sbgh_core::models::JobMetric {
            job_id: Uuid::nil(),
            envelope_duration_us: 0,
            replay_duration_us: 0,
            total_duration_us: 0,
            setup_duration_us: 0,
            execution_duration_us: exec,
            commit_duration_us: commit,
            clarity_runtime: 0,
            transactions: 0,
            read_length: 0,
            write_length: 0,
            measured_blocks: 5000,
            warmup_blocks: 1000,
            created_at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
        }
    }

    fn comparison_spec(
        submission_id: Uuid,
        index: i32,
        rev: &str,
        calibration_id: i64,
    ) -> SubmissionSpec {
        SubmissionSpec {
            id: Uuid::from_u128((index + 1) as u128),
            task_submission_id: submission_id,
            spec_index: index,
            requested_run_count: 1,
            baseline_calibration_id: Some(calibration_id),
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

    fn run_metric(index: i32, metric: JobMetric) -> BenchmarkRunMetric {
        BenchmarkRunMetric { task_run_index: index, metric }
    }

    fn side(owner: &str, name: &str, branch: &str, sha: &str) -> sbgh_github::PullRequestSide {
        sbgh_github::PullRequestSide {
            repo: sbgh_github::RepoRef {
                id: 1,
                owner: owner.into(),
                name: name.into(),
            },
            sha: sha.into(),
            branch: branch.into(),
        }
    }

    /// A completed PR run with a comparable baseline produces a vs-baseline
    /// delta: get_pull_request → compare_commits → find_baseline → compare.
    #[tokio::test]
    async fn baseline_comparison_renders_delta_for_pr_run() {
        let tmp = TempDir::new().unwrap();
        // This run's combined Exec+Commit = 718_000 + 300_000 = 1_018_000µs.
        // Place run.json under the config's archive root at the summary key
        // (Decision 0002 — pr_metric resolves it via ArtifactStore::get).
        let run_json_key = "job/run.json";
        let run_json = tmp
            .path()
            .join("archive")
            .join(run_json_key);
        std::fs::create_dir_all(run_json.parent().unwrap()).unwrap();
        std::fs::write(
            &run_json,
            r#"{"success":true,"duration_secs":1100.0,"data":{"measured_blocks":5000,
               "warmup_blocks":1000,"duration_secs":1000.0,"summary":{"total_duration_us":1100000000,
               "setup_duration_us":50000000,"execution_duration_us":718000,"commit_duration_us":300000,
               "transactions":12345,"clarity_runtime":99,"write_length":100,"read_length":200}}}"#,
        )
        .unwrap();

        // Baseline combined = 1_000_000µs → this run is +1.8%.
        let store = Arc::new(RecordingStore {
            calls: Default::default(),
            baseline: Some(BaselineRef {
                metric: baseline_metric(700_000, 300_000),
                repository: "stacks-network/stacks-core".into(),
                commit: "basecommit0".into(),
                git_ref_display: "develop".into(),
                committed_at: chrono::DateTime::from_timestamp(1_716_000_000, 0),
                selection: sbgh_core::db::BaselineSelection::NearestBefore,
            }),
            ..Default::default()
        });

        let gh = Arc::new(FakeGitHub::new());
        // The PR head SHA matches the benchmarked commit (`job_with` → "abc123").
        gh.set_pull_request(
            "cylewitruk/stacks-core",
            7,
            side("cylewitruk", "stacks-core", "develop", "basesha"),
            side("cylewitruk", "stacks-core", "feat/foo", "abc123"),
        );
        gh.set_merge_base(
            "cylewitruk/stacks-core",
            "develop",
            "cylewitruk",
            "feat/foo",
            "mergebase0",
            chrono::DateTime::from_timestamp(1_715_000_000, 0),
        );

        let mut config = no_report_config(&tmp);
        config.reporting.noise_cv_pct = Some(0.37);

        let mut job = job_with(ProgressTarget::PullRequest {
            pr_number: 7,
            comment_id: Some(11),
            check_run_id: Some(22),
            check_run_url: None,
        });
        job.repository = "cylewitruk/stacks-core".into();
        job.workload_key = Some("wk1".into());

        let reporter = Reporter::new(
            Arc::new(config),
            store,
            gh,
            Arc::new(OnceCell::new()),
            None,
            Default::default(),
            job,
        );

        let summary = serde_json::json!({ "run_json_archived_path": run_json_key });
        let c = reporter
            .baseline_comparison(&summary, Utc::now())
            .await
            .unwrap()
            .comparison
            .expect("a comparable baseline → Some");

        assert!(
            (c.comparison
                .unwrap()
                .delta_pct
                - 1.8)
                .abs()
                < 0.01,
            "delta {}",
            c.comparison
                .unwrap()
                .delta_pct
        );
        assert_eq!(c.comparison.unwrap().verdict, crate::comparison::Verdict::Strong);
        assert!(
            c.comparison
                .unwrap()
                .sigma
                .unwrap()
                > 3.0
        );
        assert_eq!(c.baseline_repo, "stacks-network/stacks-core");
        assert_eq!(c.baseline_commit, "basecommit0");
        assert_eq!(c.baseline_ref, "develop");
        assert_eq!(c.base_repo, "cylewitruk/stacks-core");
        assert_eq!(c.head_owner, "cylewitruk");
        assert_eq!(c.head_ref, "feat/foo");
        assert_eq!(c.selection, sbgh_core::db::BaselineSelection::NearestBefore);
        let rendered = crate::comparison_table::github(&[c.table]);
        assert_eq!(
            rendered
                .matches("nearest baseline before fork-point")
                .count(),
            1
        );
        assert_eq!(
            rendered
                .matches("committed ")
                .count(),
            1
        );
        assert!(!rendered.contains("Baseline source:"));
    }

    #[tokio::test]
    async fn multi_variant_comparison_loads_specs_and_metrics_for_final_submission_run() {
        let tmp = TempDir::new().unwrap();
        let submission_id = Uuid::new_v4();
        let baseline = comparison_spec(submission_id, 0, "release/3.4.0.0.2", 11);
        let candidate = comparison_spec(submission_id, 1, "release/3.4.0.0.3", 22);
        let store = Arc::new(RecordingStore::with_submission(
            vec![baseline.clone(), candidate.clone()],
            HashMap::from([
                (baseline.id, vec![run_metric(0, baseline_metric(700_000, 300_000))]),
                (candidate.id, vec![run_metric(0, baseline_metric(718_000, 300_000))]),
            ]),
        ));
        let mut job = job_with(ProgressTarget::Slack {
            channel: "C1".into(),
            message_ts: "REQ".into(),
            reporting_identity: "0".repeat(64),
            plan_message_ts: Some("PLAN".into()),
        });
        job.task_submission_id = submission_id;
        job.task_spec_id = candidate.id;
        job.task_run_index = 0;
        job.requested_run_count = 1;
        job.submission_run_index = 1;
        job.submission_requested_run_count = 2;

        let reporter = Reporter::new(
            Arc::new(no_report_config(&tmp)),
            store,
            Arc::new(FakeGitHub::new()),
            Arc::new(OnceCell::new()),
            None,
            Default::default(),
            job,
        );

        let comparison = reporter
            .multi_variant_comparison()
            .await
            .unwrap()
            .expect("final comparison run computes submission summary");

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
        assert_eq!(
            comparison.variants[0]
                .variant
                .ref_display,
            "release/3.4.0.0.3"
        );
        assert_eq!(
            comparison.variants[0]
                .variant
                .baseline_calibration_id,
            Some(22)
        );
        assert!(
            (comparison.variants[0]
                .comparison
                .as_ref()
                .unwrap()
                .delta_pct
                - 1.8)
                .abs()
                < 1e-9
        );

        let slack = Arc::new(TimelineFakeSlack::default());
        let slack_client: Arc<dyn SlackClient> = slack.clone();
        let sessions = Arc::new(SlackSessionRegistry::new());
        let surface = build_report_surface(
            reporter.gh.clone(),
            reporter.jobs.clone(),
            reporter
                .artifact_store
                .clone(),
            Some(&slack_client),
            &sessions,
            &reporter.job,
        );
        let summary = serde_json::json!({});
        let snapshot = reporter
            .test_report_snapshot(sbgh_core::reporting::ReportLifecycleState::Completed, None)
            .await;
        surface
            .completed(CompletionReport {
                snapshot,
                summary: &summary,
                baseline_comparison: None,
                multi_variant_comparison: Some(&comparison),
            })
            .await
            .unwrap();

        let updates = slack
            .update_texts
            .lock()
            .unwrap();
        let rendered = updates
            .last()
            .expect("comparison updates the shared message");
        assert!(rendered.contains("release/3.4.0.0.2"), "{rendered}");
        assert!(rendered.contains("release/3.4.0.0.3"), "{rendered}");
        assert!(rendered.contains("+1.80%"), "{rendered}");
        assert!(rendered.contains("Run: 2/2"), "{rendered}");
    }

    /// A baseline (non-PR) job has no fork-point → no comparison.
    #[tokio::test]
    async fn baseline_comparison_none_for_non_pr_job() {
        let tmp = TempDir::new().unwrap();
        let reporter = Reporter::new(
            Arc::new(no_report_config(&tmp)),
            Arc::new(RecordingStore::default()),
            Arc::new(FakeGitHub::new()),
            Arc::new(OnceCell::new()),
            None,
            Default::default(),
            job_with(ProgressTarget::CommitCheck { check_run_id: Some(1) }),
        );
        assert!(
            reporter
                .baseline_comparison(&serde_json::json!({}), Utc::now())
                .await
                .unwrap()
                .comparison
                .is_none(),
        );
    }

    /// Codex Phase-3: if the PR branch advanced during the run (current head
    /// SHA ≠ the benchmarked commit), degrade to absolute-only — never
    /// compare the moved head's merge-base against the old commit's
    /// metrics.
    #[tokio::test]
    async fn baseline_comparison_none_when_pr_head_moved() {
        let tmp = TempDir::new().unwrap();
        let gh = Arc::new(FakeGitHub::new());
        // Current head SHA differs from the benchmarked commit ("abc123").
        gh.set_pull_request(
            "cylewitruk/stacks-core",
            7,
            side("cylewitruk", "stacks-core", "develop", "basesha"),
            side("cylewitruk", "stacks-core", "feat/foo", "movedsha"),
        );
        let mut config = no_report_config(&tmp);
        config.reporting.noise_cv_pct = Some(0.37);
        let mut job = job_with(ProgressTarget::PullRequest {
            pr_number: 7,
            comment_id: Some(11),
            check_run_id: Some(22),
            check_run_url: None,
        });
        job.repository = "cylewitruk/stacks-core".into();
        job.workload_key = Some("wk1".into());
        let reporter = Reporter::new(
            Arc::new(config),
            Arc::new(RecordingStore::default()),
            gh,
            Arc::new(OnceCell::new()),
            None,
            Default::default(),
            job,
        );
        assert!(
            reporter
                .baseline_comparison(&serde_json::json!({}), Utc::now())
                .await
                .unwrap()
                .comparison
                .is_none(),
            "a moved PR head must not compare across commits",
        );
    }

    #[tokio::test]
    async fn validation_terminal_does_not_query_benchmark_comparison_data() {
        use sbgh_core::reporting::{
            BlockValidationReportView, ReportIdentity, ReportLifecycle, ReportLifecycleState,
            SubmissionReportView, TaskReport,
        };

        let tmp = TempDir::new().unwrap();
        let mut job = job_with(ProgressTarget::CommitCheck { check_run_id: None });
        job.task_kind = TaskKind::BlockValidation;
        job.build_target = BuildTarget::StacksInspect;
        let result = sbgh_fleet::BlockValidationResult {
            valid: true,
            checked_blocks: 1,
            invalid_blocks: Vec::new(),
            chainstate_origin: "nightly".into(),
            observed: sbgh_fleet::ObservedValidationIndex {
                pre_nakamoto_count: 1,
                nakamoto_count: 1,
            },
            resolved_range: sbgh_fleet::InclusiveRange { start: 1, end: 1 },
            segments: vec![sbgh_fleet::ValidationEpochSegment {
                epoch: sbgh_fleet::ValidationEpoch::Nakamoto,
                global_range: sbgh_fleet::InclusiveRange { start: 1, end: 1 },
                local_range: sbgh_fleet::InclusiveRange { start: 0, end: 0 },
            }],
            shard_count: 1,
            max_concurrency: 1,
        };
        let report = SubmissionReportView {
            identity: ReportIdentity {
                submission_id: job.task_submission_id,
                current_job_id: Some(job.id),
                current_attempt_id: None,
                task_kind: TaskKind::BlockValidation,
                source: sbgh_core::models::JobSource::Daemon,
                repository: job.repository.clone(),
                commit: job.commit.clone(),
            },
            lifecycle: ReportLifecycle {
                state: ReportLifecycleState::Completed,
                phase: None,
                completed_jobs: 1,
                total_jobs: 1,
                failure: None,
            },
            task: TaskReport::BlockValidation(BlockValidationReportView::from_result(
                None, &result,
            )),
            artifacts: Vec::new(),
            forensics: None,
        };
        let store = Arc::new(RecordingStore::with_report(report));
        let reporter = Reporter::new(
            Arc::new(no_report_config(&tmp)),
            store.clone(),
            Arc::new(FakeGitHub::new()),
            Arc::new(OnceCell::new()),
            None,
            Default::default(),
            job,
        );

        reporter
            .report_fleet_terminal(
                &crate::report::NoopReportSurface,
                &sbgh_fleet::TerminalOutcome::Completed {
                    summary: serde_json::json!({}),
                    block_validation: Some(result),
                },
                Utc::now(),
            )
            .await
            .unwrap();

        assert_eq!(
            store
                .submission_specs_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "validation must not enter benchmark comparison reads",
        );
    }
    /// Restart replay uses frozen comparisons even when the current PR is unavailable.
    #[tokio::test]
    async fn frozen_comparison_report_replays_github_comment_and_check_without_ref_lookup() {
        let tmp = TempDir::new().unwrap();
        let gh = Arc::new(FakeGitHub::new());
        let job = job_with(ProgressTarget::PullRequest {
            pr_number: 7,
            comment_id: Some(12),
            check_run_id: Some(34),
            check_run_url: None,
        });
        let mut reporter = Reporter::new(
            Arc::new(no_report_config(&tmp)),
            Arc::new(RecordingStore::default()),
            gh.clone(),
            Arc::new(OnceCell::new()),
            None,
            Default::default(),
            job,
        );
        let mut snapshot = reporter
            .test_report_snapshot(sbgh_core::reporting::ReportLifecycleState::Completed, None)
            .await;
        let sbgh_core::reporting::TaskReport::Benchmark(detail) = &mut snapshot.task else {
            panic!("benchmark fixture");
        };
        let mut first = crate::comparison_table::test_table();
        first.provenance = Some(BenchmarkComparisonProvenance {
            baseline_repository: "upstream/widgets".into(),
            baseline_committed_at: Some("2026-10-29".into()),
            selection: "nearest baseline before fork-point".into(),
            comparison_repository: "acme/widgets".into(),
            candidate_owner: "contributor".into(),
        });
        first.candidate.commit = Some("b".repeat(40));
        first.headline = "Execution + commit: -8.00% ↓ faster (provisional; set [reporting].noise_cv_pct to calibrate confidence)".into();
        let mut second = first.clone();
        second.candidate.reference = "second-candidate".into();
        detail.comparison =
            Some(BenchmarkComparisonSnapshot::Tables { tables: vec![first, second] });
        reporter.jobs = Arc::new(RecordingStore::with_report(snapshot));
        let run_path = tmp
            .path()
            .join("archive/job/run.json");
        std::fs::create_dir_all(run_path.parent().unwrap()).unwrap();
        std::fs::write(
            &run_path,
            serde_json::json!({
                "schema_version":1, "result_type":"run", "result_version":1, "success":true,
                "result": {"run_id":42, "measured_entries":1000, "warmup_entries":100,
                    "interrupted":true, "summary": {"transactions":12345, "clarity_runtime":99,
                    "read_length":200, "write_length":100}}
            })
            .to_string(),
        )
        .unwrap();
        let outcome = sbgh_fleet::TerminalOutcome::Completed {
            summary: serde_json::json!({"run_json_archived_path":"job/run.json"}),
            block_validation: None,
        };
        for _ in 0..2 {
            let surface = build_report_surface(
                gh.clone(),
                reporter.jobs.clone(),
                reporter
                    .artifact_store
                    .clone(),
                None,
                &Default::default(),
                &reporter.job,
            );
            reporter
                .report_fleet_terminal(surface.as_ref(), &outcome, Utc::now())
                .await
                .unwrap();
        }
        let calls = gh.calls();
        assert!(
            !calls
                .iter()
                .any(|call| matches!(
                    call,
                    FakeCall::GetPullRequest { .. } | FakeCall::CompareCommits { .. }
                ))
        );
        let comments: Vec<_> = calls
            .iter()
            .filter_map(|call| match call {
                FakeCall::UpdateComment { body, .. } => Some(body),
                _ => None,
            })
            .collect();
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[0], comments[1]);
        assert!(comments[0].contains("100.00 s → 92.00 s"));
        assert!(comments[0].contains("second-candidate"));
        for expected in [
            "Investigate locally",
            "bench summary 42",
            "Interrupted (partial measurements)",
            "Measured entries",
            "1,000 (100 warmup)",
            "Transactions replayed",
            "12,345",
            "Clarity runtime",
            "Read / write length",
            "noise_cv_pct",
            "↓ faster",
            "committed 2026-10-29",
            "https://github.com/upstream/widgets/commit/",
            "nearest baseline before fork-point",
            &format!(
                "https://github.com/acme/widgets/compare/{}...{}",
                "a".repeat(40),
                "b".repeat(40)
            ),
        ] {
            assert!(comments[0].contains(expected), "missing {expected}: {}", comments[0]);
        }
        let checks: Vec<_> = calls
            .iter()
            .filter_map(|call| match call {
                FakeCall::UpdateCheckRun { output, .. } => output.text.as_ref(),
                _ => None,
            })
            .collect();
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0], checks[1]);
        assert!(checks[0].contains("100.00 s → 92.00 s"));
        let slack = Arc::new(TimelineFakeSlack::default());
        let client: Arc<dyn SlackClient> = slack.clone();
        reporter.job.progress = ProgressTarget::Slack {
            channel: "C1".into(),
            message_ts: "REQ".into(),
            reporting_identity: "0".repeat(64),
            plan_message_ts: Some("PLAN".into()),
        };
        for _ in 0..2 {
            let surface = build_report_surface(
                gh.clone(),
                reporter.jobs.clone(),
                reporter
                    .artifact_store
                    .clone(),
                Some(&client),
                &Default::default(),
                &reporter.job,
            );
            reporter
                .report_fleet_terminal(surface.as_ref(), &outcome, Utc::now())
                .await
                .unwrap();
        }
        let messages = slack
            .update_texts
            .lock()
            .unwrap()
            .clone();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0], messages[1]);
        for expected in [
            "100.00 s → 92.00 s",
            "Interrupted: yes (partial measurements)",
            "Measured entries",
            "12,345",
            "Clarity runtime",
            "Read / write length",
            "noise_cv_pct",
        ] {
            assert!(messages[0].contains(expected), "missing {expected}: {}", messages[0]);
        }
        assert!(
            messages[0]
                .find("Interrupted:")
                .unwrap()
                < messages[0]
                    .find("Measured entries")
                    .unwrap()
        );
        drop(messages);
        let mut plain = reporter
            .jobs
            .submission_report(
                reporter
                    .job
                    .task_submission_id,
            )
            .await
            .unwrap()
            .unwrap();
        let sbgh_core::reporting::TaskReport::Benchmark(detail) = &mut plain.task else {
            panic!("benchmark");
        };
        detail.comparison = Some(BenchmarkComparisonSnapshot::NotApplicable);
        reporter.jobs = Arc::new(RecordingStore::with_report(plain));
        let surface = build_report_surface(
            gh,
            reporter.jobs.clone(),
            reporter
                .artifact_store
                .clone(),
            Some(&client),
            &Default::default(),
            &reporter.job,
        );
        reporter
            .report_fleet_terminal(surface.as_ref(), &outcome, Utc::now())
            .await
            .unwrap();
        let messages = slack
            .update_texts
            .lock()
            .unwrap()
            .clone();
        let plain = messages.last().unwrap();
        assert!(!plain.contains("Comparison unavailable"));
        assert!(!plain.contains("Individual run details"));
        assert!(plain.contains("Interrupted:"));
    }
    /// Lookup/save failures retry before publication; a settled absence survives restart.
    #[tokio::test]
    async fn comparison_evaluation_retries_storage_errors_and_freezes_unavailability() {
        let tmp = TempDir::new().unwrap();
        let gh = Arc::new(FakeGitHub::new());
        let mut job = job_with(ProgressTarget::PullRequest {
            pr_number: 7,
            comment_id: Some(12),
            check_run_id: Some(34),
            check_run_url: None,
        });
        job.workload_key = Some("wk".into());
        let mut reporter = Reporter::new(
            Arc::new(no_report_config(&tmp)),
            Arc::new(RecordingStore::default()),
            gh.clone(),
            Arc::new(OnceCell::new()),
            None,
            Default::default(),
            job,
        );
        let snapshot = reporter
            .test_report_snapshot(sbgh_core::reporting::ReportLifecycleState::Completed, None)
            .await;
        let store = Arc::new(RecordingStore::with_report(snapshot));
        reporter.jobs = store.clone();
        let surface = build_report_surface(
            gh.clone(),
            reporter.jobs.clone(),
            reporter
                .artifact_store
                .clone(),
            None,
            &Default::default(),
            &reporter.job,
        );
        let outcome = sbgh_fleet::TerminalOutcome::Completed {
            summary: serde_json::json!({}),
            block_validation: None,
        };
        gh.set_pull_request(
            "acme/widgets",
            7,
            side("acme", "widgets", "main", "base"),
            side("contributor", "widgets", "feature", "abc123"),
        );
        gh.set_merge_base("acme/widgets", "main", "contributor", "feature", "base", None);
        store
            .fail_freeze
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            reporter
                .report_fleet_terminal(surface.as_ref(), &outcome, Utc::now())
                .await
                .is_err()
        );
        assert!(
            store
                .frozen
                .lock()
                .unwrap()
                .is_none()
        );
        assert!(
            !gh.calls()
                .iter()
                .any(|c| matches!(
                    c,
                    FakeCall::UpdateComment { .. } | FakeCall::UpdateCheckRun { .. }
                ))
        );
        reporter
            .report_fleet_terminal(surface.as_ref(), &outcome, Utc::now())
            .await
            .unwrap();
        let frozen = store
            .frozen
            .lock()
            .unwrap()
            .clone()
            .unwrap();
        assert!(frozen.tables().is_empty());
        assert!(
            frozen
                .unavailable_reason()
                .is_some()
        );
        let lookups = gh
            .calls()
            .iter()
            .filter(|c| matches!(c, FakeCall::GetPullRequest { .. }))
            .count();
        // Reconstruct the store from the saved report, as a fresh daemon would.
        let saved = store
            .submission_report(
                reporter
                    .job
                    .task_submission_id,
            )
            .await
            .unwrap()
            .unwrap();
        reporter.jobs = Arc::new(RecordingStore::with_report(saved));
        gh.set_pull_request(
            "acme/widgets",
            7,
            side("acme", "widgets", "main", "base"),
            side("contributor", "widgets", "feature", "new-head"),
        );
        reporter
            .report_fleet_terminal(surface.as_ref(), &outcome, Utc::now())
            .await
            .unwrap();
        assert_eq!(
            gh.calls()
                .iter()
                .filter(|c| matches!(c, FakeCall::GetPullRequest { .. }))
                .count(),
            lookups
        );
        let calls = gh.calls();
        let comments: Vec<_> = calls
            .iter()
            .filter_map(|c| match c {
                FakeCall::UpdateComment { body, .. } => Some(body),
                _ => None,
            })
            .collect();
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[0], comments[1]);
        assert!(comments[0].contains("Comparison unavailable"));
    }
    /// Permanent errors settle immediately; other failures cannot starve final publication.
    #[tokio::test(start_paused = true)]
    async fn comparison_provider_failures_are_bounded_and_frozen_for_replay() {
        for compare_endpoint in [false, true] {
            for statuses in
                [&[404][..], &[410], &[422], &[503, 503, 503], &[429, 429, 429], &[503, 429]]
            {
                let tmp = TempDir::new().unwrap();
                let gh = Arc::new(FakeGitHub::new());
                gh.set_pull_request(
                    "acme/widgets",
                    7,
                    side("acme", "widgets", "main", "base"),
                    side("contributor", "widgets", "feature", "abc123"),
                );
                gh.set_merge_base("acme/widgets", "main", "contributor", "feature", "base", None);
                if compare_endpoint {
                    gh.fail_comparison_lookups(statuses);
                } else {
                    gh.fail_pull_request_lookups(statuses);
                }
                let mut job = job_with(ProgressTarget::PullRequest {
                    pr_number: 7,
                    comment_id: Some(12),
                    check_run_id: Some(34),
                    check_run_url: None,
                });
                job.workload_key = Some("wk".into());
                let mut reporter = Reporter::new(
                    Arc::new(no_report_config(&tmp)),
                    Arc::new(RecordingStore::default()),
                    gh.clone(),
                    Arc::new(OnceCell::new()),
                    None,
                    Default::default(),
                    job,
                );
                let snapshot = reporter
                    .test_report_snapshot(
                        sbgh_core::reporting::ReportLifecycleState::Completed,
                        None,
                    )
                    .await;
                let store = Arc::new(RecordingStore::with_report(snapshot));
                reporter.jobs = store.clone();
                let surface = build_report_surface(
                    gh.clone(),
                    store.clone(),
                    reporter
                        .artifact_store
                        .clone(),
                    None,
                    &Default::default(),
                    &reporter.job,
                );
                let outcome = sbgh_fleet::TerminalOutcome::Completed {
                    summary: serde_json::json!({}),
                    block_validation: None,
                };
                if statuses.len() > 1 {
                    for _ in 0..2 {
                        let error = reporter
                            .report_fleet_terminal(surface.as_ref(), &outcome, Utc::now())
                            .await
                            .unwrap_err();
                        assert!(
                            error
                                .downcast_ref::<ComparisonLookupPending>()
                                .is_some()
                        );
                        assert!(
                            store
                                .frozen
                                .lock()
                                .unwrap()
                                .is_none()
                        );
                    }
                }
                let received_at = if statuses.len() == 3 {
                    Utc::now() - COMPARISON_LOOKUP_BUDGET
                } else {
                    Utc::now()
                };
                reporter
                    .report_fleet_terminal(surface.as_ref(), &outcome, received_at)
                    .await
                    .unwrap();
                let frozen = store
                    .frozen
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap();
                let reason = frozen
                    .unavailable_reason()
                    .unwrap();
                let attempts = gh
                    .calls()
                    .iter()
                    .filter(|call| match call {
                        FakeCall::GetPullRequest { .. } => !compare_endpoint,
                        FakeCall::CompareCommits { .. } => compare_endpoint,
                        _ => false,
                    })
                    .count();
                assert_eq!(attempts, if statuses.len() == 1 { 1 } else { 3 });
                assert!(
                    reason.contains(if statuses.len() == 1 {
                        "missing or no longer comparable"
                    } else if statuses.len() == 2 {
                        "No matching baseline"
                    } else {
                        "retry window"
                    }),
                    "{reason}"
                );
                let saved = store
                    .submission_report(
                        reporter
                            .job
                            .task_submission_id,
                    )
                    .await
                    .unwrap()
                    .unwrap();
                reporter.jobs = Arc::new(RecordingStore::with_report(saved));
                let lookup_count = gh.calls().len();
                reporter
                    .report_fleet_terminal(surface.as_ref(), &outcome, Utc::now())
                    .await
                    .unwrap();
                let calls = gh.calls();
                assert!(
                    !calls[lookup_count..]
                        .iter()
                        .any(|call| matches!(
                            call,
                            FakeCall::GetPullRequest { .. } | FakeCall::CompareCommits { .. }
                        ))
                );
                let comments: Vec<_> = calls
                    .iter()
                    .filter_map(|call| match call {
                        FakeCall::UpdateComment { body, .. } => Some(body),
                        _ => None,
                    })
                    .collect();
                assert_eq!(comments.len(), 2);
                assert_eq!(comments[0], comments[1]);
                assert!(comments[0].contains(reason));
                assert_eq!(
                    calls
                        .iter()
                        .filter(|call| matches!(
                            call,
                            FakeCall::UpdateCheckRun {
                                state: sbgh_github::CheckRunState::Completed(_),
                                ..
                            }
                        ))
                        .count(),
                    2
                );
            }
        }
    }

    /// Timeout returns control after one request; only an expired durable budget settles it.
    #[tokio::test(start_paused = true)]
    async fn comparison_lookup_timeouts_defer_until_the_durable_deadline() {
        let started = time::Instant::now();
        let error = comparison_lookup(std::future::pending::<GitHubResult<()>>(), Utc::now())
            .await
            .unwrap_err();
        let pending = error
            .downcast_ref::<ComparisonLookupPending>()
            .unwrap();
        assert!(pending.retry_at > Utc::now());
        assert_eq!(started.elapsed(), COMPARISON_LOOKUP_TIMEOUT);
        let result = comparison_lookup(
            std::future::pending::<GitHubResult<()>>(),
            Utc::now() - COMPARISON_LOOKUP_BUDGET,
        )
        .await
        .unwrap();
        std::assert_matches!(result, ComparisonLookup::Unavailable(reason) if reason.contains("retry window"));
    }

    /// Deleted source repositories settle immediately without a retry or misleading attempt count.
    #[tokio::test(start_paused = true)]
    async fn orphaned_pr_head_is_a_settled_comparison_outcome() {
        let started = time::Instant::now();
        let result = comparison_lookup(
            async { Err::<(), _>(GitHubError::OrphanedPullRequestHead) },
            Utc::now(),
        )
        .await
        .unwrap();
        std::assert_matches!(result, ComparisonLookup::Unavailable(reason) if reason.contains("repository was deleted"));
        assert_eq!(started.elapsed(), Duration::ZERO);
    }
}
