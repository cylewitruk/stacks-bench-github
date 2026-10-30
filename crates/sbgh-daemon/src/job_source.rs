//! The daemon's queue abstraction.
//!
//! The fleet coordinator drives reporting and immutable assignment preparation
//! over a [`RunnableJobStore`], decoupling those concerns from the `job`
//! family's storage shape. The legacy inline-runner tests retain the same seam.
//!
//!   - [`RunnableJob`] — a storage-neutral execution view (everything the
//!     driver + progress reporter need), assembled from the `job` family.
//!   - [`RunnableJobStore`] — claim + lifecycle, implemented by [`JobSource`]
//!     over [`sbgh_core::db::JobStore`] + [`RepoStore`] + [`PullRequestStore`].
//!
//! `pr_comment` jobs report on a [`ProgressTarget::PullRequest`] (a Check Run
//! on the PR head and/or a summary comment, per `[reporting]`); baseline jobs
//! (`branch_push`/`tag_created`) on a [`ProgressTarget::CommitCheck`] (a
//! commit-level Check Run). The comment id and check run id+url are each
//! recorded on a `comment_posted` / `check_run_created` `job_event`, read back
//! on re-claim so a reclaimed job updates them rather than duplicating.
//! `tag_created` jobs are enqueued with no commit and resolved before the fleet
//! payload becomes schedulable. Intermediate phases arrive through the durable,
//! task-neutral attempt-event ledger.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sbgh_core::bench_args::normalize_stored_value;
use sbgh_core::benchmark_report::BenchmarkComparisonSnapshot;
use sbgh_core::db::{
    BaselineSelection, BenchmarkRunMetric, JobCompletion, JobFailure, JobStore, PullRequestStore,
    RepoStore,
};
use sbgh_core::models::{
    GitRefKind, Job, JobMetric, JobResult, QueuedEventDetail, ResolvedCommit, SubmissionSpec,
};
use uuid::Uuid;

use crate::artifact_store::ArtifactStore;
use crate::bench_summary::RunResult;

/// Where a job's lifecycle progress should be surfaced (roadmap-v4).
#[derive(Debug, Clone)]
pub enum ProgressTarget {
    /// `/benchmark` PR job — a Check Run on the PR head and/or a summary
    /// comment (per `[reporting].pr_report`). `comment_id`/`check_run_id` are
    /// `None` until the daemon creates them; `check_run_url` carries the
    /// created check's link so the comment can point at it (read back on
    /// re-claim).
    PullRequest {
        pr_number: i64,
        comment_id: Option<i64>,
        check_run_id: Option<i64>,
        check_run_url: Option<String>,
    },
    /// Baseline job (`branch_push`/`tag_created`) — a commit-level Check Run
    /// (per `[reporting].baseline_report`), no PR comment. `check_run_id` is
    /// `None` until created / read back on re-claim, and stays `None` when
    /// `baseline_report = none` (the "report nothing" case).
    CommitCheck { check_run_id: Option<i64> },
    /// Slack-sourced job — reports into the thread on
    /// the user's request message: `channel` is the Slack channel and
    /// `message_ts` the request's timestamp (the thread anchor + the
    /// message the status reaction is added to). No GitHub surface. Assembled
    /// from submission-owned Slack provenance, with a legacy queued-detail
    /// fallback used only while assembling already-live pre-migration work.
    /// New scheduling requires submission provenance at the fleet-store gate.
    /// `plan_message_ts` is the canonical bot message timestamp (the field
    /// keeps its historical name), read from submission-owned provenance so a
    /// reclaimed job updates the same message.
    Slack {
        channel: String,
        message_ts: String,
        /// Opaque request-stable identity embedded in Slack message metadata.
        reporting_identity: String,
        /// The canonical message timestamp, populated at claim time so a
        /// reclaimed job resumes it. `None` until first post/reconciliation.
        plan_message_ts: Option<String>,
    },
    /// Build-only job (v10 0005 / item 0031 warming) — builds + caches an
    /// artifact and stops. It has no measurement to render, so it reports
    /// nothing: the empty report surface set (`report = none`). Derived for
    /// `task_kind = build_only`; routed to a no-op report surface.
    Silent,
}

/// Storage-neutral execution context for one benchmark run. Assembled by
/// a [`RunnableJobStore`] from the `job` family.
#[derive(Debug, Clone)]
pub struct RunnableJob {
    pub id: Uuid,
    /// 0037: user-facing benchmark request this run belongs to.
    pub task_submission_id: Uuid,
    /// 0037: concrete workload/rev variant within the submission.
    pub task_spec_id: Uuid,
    /// 0037/0038: isolated execution number for this spec. Singleton jobs are
    /// 0.
    pub task_run_index: i32,
    /// Requested isolated run count for this spec. Singleton jobs store 1.
    pub requested_run_count: i32,
    /// Total measured executions in this benchmark submission across all specs.
    /// Build-only submissions store 0.
    pub submission_requested_run_count: i32,
    /// Zero-based measured-execution index across the whole submission. For a
    /// two-variant, one-repeat comparison, spec 1 run 0 is submission run 1.
    pub submission_run_index: i32,
    /// Shared stacks-bench baseline calibration id for repeat submissions, once run
    /// 0 has produced it.
    pub baseline_calibration_id: Option<i64>,
    /// Submission-scoped artifact prefix. Repeat runs use it for the carried SQLite
    /// DB.
    pub submission_artifact_prefix: String,
    /// `owner/name`. Drives the git clone URL.
    pub repository: String,
    /// Resolved commit/SHA to benchmark. Empty when unresolved at claim
    /// time, which the runner resolves in preflight: `pr_comment` via the
    /// PR head SHA, `tag_created` via the tag ref. `branch_push` carries
    /// its commit from enqueue.
    pub commit: String,
    /// Human-readable ref label (PR head branch / watched branch / tag),
    /// for logs + progress.
    pub git_ref_display: String,
    /// What kind of ref `git_ref_display` is. Drives commit resolution
    /// when `commit` is empty: a `Tag` resolves via
    /// `GitHubApi::resolve_commit`.
    pub git_ref_kind: GitRefKind,
    pub installation_id: i64,
    /// v10 (0005): the run-shape axis — selects the recipe at dispatch
    /// (`benchmark` → bench, `build_only` → build + cache, silent).
    pub task_kind: sbgh_core::models::TaskKind,
    /// v10 (0005): which artifact binary the recipe builds/runs. Dispatch keys
    /// on `(task_kind, build_target)` and fails closed on unsupported combos,
    /// so a `stacks_inspect` row can't silently run the `stacks_bench`
    /// path.
    pub build_target: sbgh_core::models::BuildTarget,
    /// roadmap-v7: the job's workload key, for the vs-baseline lookup (only a
    /// baseline of the *same* workload is comparable). `None` on pre-v7 rows.
    pub workload_key: Option<String>,
    /// Resolved `stacks-bench` CLI args. Empty → the driver falls back to
    /// the configured `default_args`. Fleet enqueue records the resolved token
    /// snapshot in queued detail so preparation never consults changed defaults.
    pub bench_args: Vec<String>,
    pub progress: ProgressTarget,
    /// Claim token. The store guards its `running`/terminal writes on
    /// `(id, claim_token)` so a write that lost its lease to the
    /// stuck-claim sweep is a no-op.
    pub claim_token: Option<Uuid>,
}

/// roadmap-v7: a resolved comparison baseline — the measured metric + the
/// provenance the report links to. The repo is `owner/name` (resolved from the
/// anchor's `github_repo_id` by the store), since the baseline may live in a
/// *different* repo than the PR (a fork PR vs. an upstream baseline).
#[derive(Debug, Clone)]
pub struct BaselineRef {
    pub metric: JobMetric,
    pub repository: String,
    pub commit: String,
    pub git_ref_display: String,
    pub committed_at: Option<DateTime<Utc>>,
    pub selection: BaselineSelection,
}

/// Claim + lifecycle over the job queue. Implemented by [`JobSource`]; the
/// runner tests use a fake impl, which is why this stays a trait.
#[async_trait]
pub trait RunnableJobStore: Send + Sync + 'static {
    /// Claim the next runnable job, transitioning `queued → claimed` (the
    /// `claimed → running` step happens in [`Self::start_running`] once
    /// execution actually begins).
    async fn claim_next(&self) -> anyhow::Result<Option<RunnableJob>>;

    /// Assemble the read-only [`RunnableJob`] view for an existing job by id,
    /// **without** claiming it (no status change; `claim_token = None`). Used
    /// by orphan recovery (4C-2) to conclude a stuck orphan's Check Run +
    /// stale comment through the normal reporting path. `None` if the row
    /// is gone.
    async fn load_runnable(&self, job_id: Uuid) -> anyhow::Result<Option<RunnableJob>>;

    /// All `queued` jobs in claim order, as read-only [`RunnableJob`] views
    /// (`claim_token = None`). Phase 5: the coordinator reports each waiting
    /// job its queue position on a check. Empty when nothing is queued.
    async fn list_queued(&self) -> anyhow::Result<Vec<RunnableJob>>;

    /// Mark the job as actually running, persisting a commit resolved
    /// during preflight (if any): `claimed → running` carrying the
    /// resolved commit under the claim-token guard. A `ResolvedCommit`
    /// with `committed_at: None` (the PR-head-resolve case yields only a
    /// SHA) leaves the existing `git_committed_at` untouched.
    async fn start_running(
        &self,
        job: &RunnableJob,
        resolved_commit: Option<ResolvedCommit>,
    ) -> anyhow::Result<()>;

    /// Recover jobs stranded mid-claim. A row can be left in `claimed` if
    /// the daemon crashes (or preflight errors) after `claim_next`
    /// but before `start_running`; this resets `claimed` rows older than
    /// `lease` back to `queued`. Returns the number of rows recovered.
    async fn sweep_stuck_claims(&self, lease: chrono::Duration) -> anyhow::Result<u64>;

    /// Terminal success. `summary` is the daemon forensics blob
    /// (archive paths, console tail, finish reason).
    async fn complete(&self, job: &RunnableJob, summary: &serde_json::Value) -> anyhow::Result<()>;

    /// roadmap-v7: resolve the baseline a PR run should be compared against
    /// (the merge-base, else nearest-before on the target branch) into a
    /// render-ready [`BaselineRef`] — the baseline metric + its repo
    /// `owner/name` (resolved from the anchor's `github_repo_id`) +
    /// commit/ref/selection. `None` if no comparable baseline exists.
    /// Best-effort; the caller degrades to absolute-only.
    async fn find_baseline(
        &self,
        subject_job_id: Uuid,
        merge_base_sha: &str,
        base_ref: &str,
        merge_base_committed_at: Option<DateTime<Utc>>,
        workload_key: &str,
    ) -> anyhow::Result<Option<BaselineRef>>;

    /// v15 Phase 5: promoted metrics for all completed isolated runs in the
    /// same submission spec. Used by submission-level reporting to render aggregate
    /// repeat statistics from durable `job_metric` rows.
    async fn benchmark_run_metrics(
        &self,
        task_spec_id: Uuid,
    ) -> anyhow::Result<Vec<BenchmarkRunMetric>> {
        let _ = task_spec_id;
        Ok(Vec::new())
    }

    async fn submission_specs(
        &self,
        task_submission_id: Uuid,
    ) -> anyhow::Result<Vec<SubmissionSpec>> {
        let _ = task_submission_id;
        Ok(Vec::new())
    }

    /// Freeze a terminal comparison evaluation, including absence; retries return the original.
    async fn freeze_benchmark_comparisons(
        &self,
        submission_id: Uuid,
        snapshot: BenchmarkComparisonSnapshot,
    ) -> anyhow::Result<BenchmarkComparisonSnapshot>;

    /// Canonical durable snapshot consumed by live terminal renderers.
    async fn submission_report(
        &self,
        _task_submission_id: Uuid,
    ) -> anyhow::Result<Option<sbgh_core::reporting::SubmissionReportView>> {
        Ok(None)
    }

    /// Terminal failure. `summary` is the same forensics blob shape when
    /// available (setup-time failures may have none).
    async fn fail(
        &self,
        job: &RunnableJob,
        error: &str,
        summary: Option<&serde_json::Value>,
    ) -> anyhow::Result<()>;

    /// Terminal **cancellation** (roadmap-v5 Phase 4C): a deliberately-stopped
    /// run (operator shutdown/abort), recorded as `cancelled` not `failed` so
    /// it doesn't read as a broken benchmark. Like [`fail`](Self::fail) but
    /// with no forensics summary (a cancelled run produced none).
    async fn cancel(&self, job: &RunnableJob, remark: &str) -> anyhow::Result<()>;

    /// Persist the GitHub comment id the daemon just posted. Only
    /// called for [`ProgressTarget::PullRequest`] jobs.
    async fn set_comment_id(&self, job: &RunnableJob, comment_id: i64) -> anyhow::Result<()>;

    /// Persist the Check Run id + html_url the daemon just created (a
    /// `check_run_created` `job_event`), read back on re-claim so a reclaimed
    /// job updates the existing check (and can rebuild the comment link)
    /// instead of creating a duplicate.
    async fn set_check_run(
        &self,
        job: &RunnableJob,
        check_run_id: i64,
        html_url: Option<&str>,
    ) -> anyhow::Result<()>;

    /// Persist the canonical Slack message timestamp in the historical
    /// `plan_message_sent` event so re-claim updates rather than duplicates.
    async fn set_plan_message_ts(&self, job: &RunnableJob, message_ts: &str) -> anyhow::Result<()>;

    /// Orphan recovery (roadmap-v5 Phase 4B-2): job ids stranded in `running`.
    /// At daemon startup these are necessarily orphans from a crashed/killed
    /// prior daemon, so the runner cleans each one's leaked VM (via
    /// `cleanup_by_job_id`) and then [`cancel_orphan`](Self::cancel_orphan)s
    /// it.
    async fn running_job_ids(&self) -> anyhow::Result<Vec<Uuid>>;

    /// Orphan recovery (4B-2 + 4C): terminal-**cancel** a job stranded in
    /// `running`, with no claim-token guard (the claimer is dead; runs at
    /// startup before any new claim). A crash-orphan is re-triggerable, not a
    /// failure, so it's `cancelled`. Returns `false` if the row wasn't
    /// `running` — idempotent.
    async fn cancel_orphan(&self, job_id: Uuid, remark: &str) -> anyhow::Result<bool>;
}

/// [`RunnableJobStore`] over the `job` family. Composes
/// [`JobStore`] (claim + lifecycle) with [`RepoStore`] (resolve
/// `github_repo_id → owner/name`) and [`PullRequestStore`] (resolve a
/// `pr_comment` job's PR number for comment posting), and reads the
/// queued `job_event` for the run's `bench_args`.
///
/// `pr_comment` jobs report on a [`ProgressTarget::PullRequest`] (comment id +
/// check id recorded as `comment_posted` / `check_run_created` `job_event`s,
/// read back on re-claim for idempotency); baseline jobs
/// (`branch_push`/`tag_created`) report on a [`ProgressTarget::CommitCheck`].
pub struct JobSource {
    jobs: Arc<dyn JobStore>,
    repos: Arc<dyn RepoStore>,
    pull_requests: Arc<dyn PullRequestStore>,
    /// The configured artifact store, for resolving a completed job's
    /// `run.json` store key (Decision 0002) when persisting its metric.
    store: Arc<dyn ArtifactStore>,
}

impl JobSource {
    pub fn new(
        jobs: Arc<dyn JobStore>,
        repos: Arc<dyn RepoStore>,
        pull_requests: Arc<dyn PullRequestStore>,
        store: Arc<dyn ArtifactStore>,
    ) -> Self {
        Self {
            jobs,
            repos,
            pull_requests,
            store,
        }
    }
}

#[async_trait]
impl RunnableJobStore for JobSource {
    async fn claim_next(&self) -> anyhow::Result<Option<RunnableJob>> {
        let claim_token = Uuid::new_v4();
        let Some(job) = self
            .jobs
            .claim_next_queued(claim_token)
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(
            self.assemble_runnable(job, Some(claim_token))
                .await?,
        ))
    }

    async fn load_runnable(&self, job_id: Uuid) -> anyhow::Result<Option<RunnableJob>> {
        let Some(job) = self
            .jobs
            .lookup_job(job_id)
            .await?
        else {
            return Ok(None);
        };
        // Read-only view: no claim taken, so `claim_token = None`.
        Ok(Some(
            self.assemble_runnable(job, None)
                .await?,
        ))
    }

    async fn list_queued(&self) -> anyhow::Result<Vec<RunnableJob>> {
        let mut out = Vec::new();
        for job in self
            .jobs
            .queued_jobs_ordered()
            .await?
        {
            // Read-only assembly, claim order preserved (`claim_token = None`).
            out.push(
                self.assemble_runnable(job, None)
                    .await?,
            );
        }
        Ok(out)
    }

    async fn start_running(
        &self,
        job: &RunnableJob,
        resolved_commit: Option<ResolvedCommit>,
    ) -> anyhow::Result<()> {
        let claim_token = self.expect_token(job)?;
        let ok = self
            .jobs
            .mark_running(job.id, claim_token, resolved_commit)
            .await?;
        if !ok {
            anyhow::bail!("mark_running for job {} was a no-op (stale claim?)", job.id);
        }
        Ok(())
    }

    async fn sweep_stuck_claims(&self, lease: chrono::Duration) -> anyhow::Result<u64> {
        Ok(self
            .jobs
            .sweep_stuck_claims(lease)
            .await?)
    }

    async fn complete(&self, job: &RunnableJob, summary: &serde_json::Value) -> anyhow::Result<()> {
        let claim_token = self.expect_token(job)?;
        let (result, metric) = extract_outcome(job.id, summary, self.store.as_ref()).await;
        let ok = self
            .jobs
            .complete_job(&JobCompletion {
                job_id: job.id,
                claim_token,
                result,
                metric,
                baseline_calibration_id: baseline_calibration_id(summary),
                event_detail: Some(summary.clone()),
            })
            .await?;
        if !ok {
            anyhow::bail!("complete_job for job {} was a no-op (stale claim?)", job.id);
        }
        Ok(())
    }

    async fn find_baseline(
        &self,
        subject_job_id: Uuid,
        merge_base_sha: &str,
        base_ref: &str,
        merge_base_committed_at: Option<DateTime<Utc>>,
        workload_key: &str,
    ) -> anyhow::Result<Option<BaselineRef>> {
        let Some(m) = self
            .jobs
            .find_baseline_for(
                subject_job_id,
                merge_base_sha,
                base_ref,
                merge_base_committed_at,
                workload_key,
            )
            .await?
        else {
            return Ok(None);
        };
        // Resolve the baseline's repo `owner/name` for the report link — it may
        // be a different repo than the PR (fork PR vs. upstream baseline).
        let repo = self
            .repos
            .lookup_repo(m.anchor.github_repo_id)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!("baseline references unknown repo {}", m.anchor.github_repo_id)
            })?;
        Ok(Some(BaselineRef {
            metric: m.metric,
            repository: format!("{}/{}", repo.owner, repo.name),
            commit: m.anchor.commit,
            git_ref_display: m.anchor.git_ref_display,
            committed_at: m.anchor.committed_at,
            selection: m.anchor.selection,
        }))
    }

    async fn benchmark_run_metrics(
        &self,
        task_spec_id: Uuid,
    ) -> anyhow::Result<Vec<BenchmarkRunMetric>> {
        Ok(self
            .jobs
            .benchmark_run_metrics(task_spec_id)
            .await?)
    }

    async fn submission_specs(
        &self,
        task_submission_id: Uuid,
    ) -> anyhow::Result<Vec<SubmissionSpec>> {
        Ok(self
            .jobs
            .lookup_submission_specs(task_submission_id)
            .await?)
    }

    async fn freeze_benchmark_comparisons(
        &self,
        submission_id: Uuid,
        tables: BenchmarkComparisonSnapshot,
    ) -> anyhow::Result<BenchmarkComparisonSnapshot> {
        Ok(self
            .jobs
            .freeze_benchmark_comparisons(submission_id, tables)
            .await?)
    }

    async fn submission_report(
        &self,
        task_submission_id: Uuid,
    ) -> anyhow::Result<Option<sbgh_core::reporting::SubmissionReportView>> {
        Ok(self
            .jobs
            .submission_report(task_submission_id)
            .await?)
    }

    async fn fail(
        &self,
        job: &RunnableJob,
        error: &str,
        summary: Option<&serde_json::Value>,
    ) -> anyhow::Result<()> {
        let claim_token = self.expect_token(job)?;
        // Record a forensics result row when the summary carries an
        // archive dir (a VM-side failure still produced artefacts);
        // a setup-time failure (no summary) records the event only.
        let result = summary.and_then(|s| {
            archive_dir(s).map(|dir| JobResult {
                job_id: job.id,
                run_json: None,
                archive_dir: dir,
                created_at: Utc::now(),
            })
        });
        let ok = self
            .jobs
            .fail_job(&JobFailure {
                job_id: job.id,
                claim_token,
                result,
                remark: error.to_string(),
                event_detail: summary.cloned(),
            })
            .await?;
        if !ok {
            // Guard miss: the job is neither `claimed` nor `running`
            // under our token — the sweep already reclaimed our lease (so
            // it's back to `queued` or held by another claim). Don't
            // clobber that; the sweep/next claim handles it. (`fail_job`
            // DOES terminalize a `claimed` job under our token, so a
            // pre-`start_running` preflight failure does NOT reach here —
            // it terminalizes cleanly rather than looping.)
            tracing::warn!(
                job_id = %job.id,
                "fail_job was a no-op (lost our claim to the sweep); leaving for re-claim"
            );
        }
        Ok(())
    }

    async fn cancel(&self, job: &RunnableJob, remark: &str) -> anyhow::Result<()> {
        let claim_token = self.expect_token(job)?;
        let ok = self
            .jobs
            .cancel_job(job.id, claim_token, remark)
            .await?;
        if !ok {
            // Same stale-claim semantics as `fail`: the sweep reclaimed our
            // lease, so leave the row for re-claim rather than clobbering it.
            tracing::warn!(
                job_id = %job.id,
                "cancel_job was a no-op (lost our claim to the sweep); leaving for re-claim"
            );
        }
        Ok(())
    }

    async fn set_comment_id(&self, job: &RunnableJob, comment_id: i64) -> anyhow::Result<()> {
        self.jobs
            .record_submission_comment(job.id, comment_id)
            .await?;
        Ok(())
    }

    async fn set_check_run(
        &self,
        job: &RunnableJob,
        check_run_id: i64,
        html_url: Option<&str>,
    ) -> anyhow::Result<()> {
        let check_name = crate::report::check_name(job.task_kind)
            .ok_or_else(|| anyhow::anyhow!("silent task cannot own a GitHub check"))?;
        let external_id = crate::report::report_external_id(job.task_submission_id, job.task_kind);
        self.jobs
            .record_submission_check(job.id, check_run_id, html_url, check_name, &external_id)
            .await?;
        Ok(())
    }

    async fn set_plan_message_ts(&self, job: &RunnableJob, message_ts: &str) -> anyhow::Result<()> {
        // The claimed-world convenience wrapper over `JobStore::record_plan_message_ts`
        // (which the pre-claim Slack connector also uses, by `job.id`) — the
        // `plan_message_sent` event shape lives there. Read back on (re-)claim via
        // `latest_plan_message_ts` for resume-without-duplicate.
        self.jobs
            .record_plan_message_ts(job.id, message_ts)
            .await?;
        Ok(())
    }

    async fn running_job_ids(&self) -> anyhow::Result<Vec<Uuid>> {
        Ok(self
            .jobs
            .running_job_ids()
            .await?)
    }

    async fn cancel_orphan(&self, job_id: Uuid, remark: &str) -> anyhow::Result<bool> {
        Ok(self
            .jobs
            .cancel_orphan(job_id, remark)
            .await?)
    }
}

impl JobSource {
    fn expect_token(&self, job: &RunnableJob) -> anyhow::Result<Uuid> {
        job.claim_token
            .ok_or_else(|| anyhow::anyhow!("new-schema job {} has no claim token", job.id))
    }

    /// Assemble the storage-neutral [`RunnableJob`] view from a `job` row:
    /// resolve `owner/name`, read `bench_args` from the queued event, and the
    /// reporting surface (a PR's Check Run + comment ids, or a baseline commit
    /// check). Shared by [`claim_next`](RunnableJobStore::claim_next) (with the
    /// fresh claim token) and
    /// [`load_runnable`](RunnableJobStore::load_runnable) (read-only,
    /// `claim_token = None`).
    async fn assemble_runnable(
        &self,
        job: Job,
        claim_token: Option<Uuid>,
    ) -> anyhow::Result<RunnableJob> {
        // Resolve owner/name. The job's composite FK guarantees the repo
        // row exists, so a cache miss here is a real inconsistency.
        let repo = self
            .repos
            .lookup_repo(job.github_repo_id)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "job {} references unknown github_repo {}",
                    job.id,
                    job.github_repo_id
                )
            })?;
        let submission = self
            .jobs
            .lookup_task_submission(job.task_submission_id)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "job {} references unknown task_submission {}",
                    job.id,
                    job.task_submission_id
                )
            })?;
        let spec = self
            .jobs
            .lookup_submission_spec(job.task_spec_id)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!("job {} references unknown task_spec {}", job.id, job.task_spec_id)
            })?;
        let specs = self
            .jobs
            .lookup_submission_specs(job.task_submission_id)
            .await?;
        let submission_requested_run_count = specs
            .iter()
            .map(|spec| spec.measured_run_count())
            .sum::<i32>();
        let prior_submission_run_count = specs
            .iter()
            .filter(|candidate| candidate.spec_index < spec.spec_index)
            .map(|spec| spec.measured_run_count())
            .sum::<i32>();
        let submission_run_index = prior_submission_run_count + job.task_run_index;

        // bench_args live in the queued event's provenance detail.
        let queued = self
            .jobs
            .queued_event(job.id)
            .await?;
        let bench_args = queued
            .as_ref()
            .and_then(|e| e.detail.as_ref())
            .map(normalize_stored_value)
            .unwrap_or_default();

        // The report surface is derived from the job's axes (v10 0005): a
        // `task_kind = build_only` job has no measurement to render and reports
        // nothing (`report = none`); a `source = slack` job reports into its
        // Slack thread (no GitHub surface); PR-linked jobs report on a Check Run
        // + comment; the rest on a commit-level Check Run. The already-created
        // comment/check ids are read back so a reclaimed (or recovered) job
        // updates them rather than duplicating.
        let progress = if job.task_kind == sbgh_core::models::TaskKind::BuildOnly {
            ProgressTarget::Silent
        } else if job.source == sbgh_core::models::JobSource::Slack {
            // Provider routing belongs to the submission, independently of
            // the task-specific queued audit payload. Retain the legacy
            // SlackAdhoc fallback only for rows predating task_submission_slack.
            let identity = self
                .jobs
                .submission_slack_report_identity(job.task_submission_id)
                .await?;
            let (channel, message_ts, reporting_identity, plan_message_ts) =
                if let Some(identity) = identity {
                    (
                        identity.channel_id,
                        identity.request_message_ts,
                        identity.reporting_identity,
                        identity.report_message_ts,
                    )
                } else {
                    let (channel, message_ts, reporting_identity) = queued
                        .as_ref()
                        .and_then(|event| event.detail.as_ref())
                        .and_then(|detail| {
                            serde_json::from_value::<QueuedEventDetail>(detail.clone()).ok()
                        })
                        .and_then(|detail| match detail {
                            QueuedEventDetail::SlackAdhoc {
                                channel,
                                message_ts,
                                reporting_identity,
                                ..
                            } => Some((
                                channel.clone(),
                                message_ts.clone(),
                                reporting_identity.unwrap_or_else(|| {
                                    sbgh_slack::ReportingIdentity::for_request(
                                        "",
                                        &channel,
                                        &message_ts,
                                    )
                                    .as_str()
                                    .to_string()
                                }),
                            )),
                            _ => None,
                        })
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "Slack job {} is missing submission reporting provenance",
                                job.id
                            )
                        })?;
                    let plan_message_ts = self
                        .jobs
                        .latest_plan_message_ts(job.id)
                        .await?;
                    (channel, message_ts, reporting_identity, plan_message_ts)
                };
            ProgressTarget::Slack {
                channel,
                message_ts,
                reporting_identity,
                plan_message_ts,
            }
        } else {
            let aggregate_identity = self
                .jobs
                .submission_github_report_identity(job.task_submission_id)
                .await?;
            let check_run = match aggregate_identity.as_ref() {
                Some(identity) => identity
                    .check_run_id
                    .map(|id| (id, identity.check_run_url.clone())),
                None => {
                    self.jobs
                        .latest_check_run(job.id)
                        .await?
                }
            };
            match self
                .jobs
                .pull_request_link(job.id)
                .await?
            {
                Some(link) => {
                    let pr = self
                        .pull_requests
                        .lookup_by_id(link.github_pull_request_id)
                        .await?
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "job {} links unknown github_pull_request {}",
                                job.id,
                                link.github_pull_request_id
                            )
                        })?;
                    let comment_id = match aggregate_identity.as_ref() {
                        Some(identity) => identity.comment_id,
                        None => {
                            self.jobs
                                .latest_comment_id(job.id)
                                .await?
                        }
                    };
                    ProgressTarget::PullRequest {
                        pr_number: pr.pr_number as i64,
                        comment_id,
                        check_run_id: check_run
                            .as_ref()
                            .map(|(id, _)| *id),
                        check_run_url: check_run.and_then(|(_, url)| url),
                    }
                }
                None => ProgressTarget::CommitCheck {
                    check_run_id: check_run.map(|(id, _)| id),
                },
            }
        };

        Ok(RunnableJob {
            id: job.id,
            task_submission_id: job.task_submission_id,
            task_spec_id: job.task_spec_id,
            task_run_index: job.task_run_index,
            requested_run_count: spec.requested_run_count,
            submission_requested_run_count,
            submission_run_index,
            baseline_calibration_id: spec.baseline_calibration_id,
            submission_artifact_prefix: submission.artifact_prefix,
            repository: format!("{}/{}", repo.owner, repo.name),
            commit: job
                .git_commit_hash
                .unwrap_or_default(),
            git_ref_display: job.git_ref_display,
            git_ref_kind: job.git_ref_kind,
            installation_id: job.github_installation_id,
            task_kind: job.task_kind,
            build_target: job.build_target,
            workload_key: job.workload_key,
            bench_args,
            progress,
            claim_token,
        })
    }
}

/// Turn the daemon forensics `summary` into the new-schema outcome
/// companions: always a [`JobResult`] (carrying the archived `run.json`
/// content when readable + the archive dir), and a [`JobMetric`] when
/// `run.json` parsed with the full promoted-metric set.
pub(crate) async fn extract_outcome(
    job_id: Uuid,
    summary: &serde_json::Value,
    store: &dyn ArtifactStore,
) -> (JobResult, Option<JobMetric>) {
    let dir = archive_dir(summary).unwrap_or_default();
    // Resolve the run.json store **key** (Decision 0002) to a local path, then
    // read it once: stored raw as `run_json` and (if fully populated) promoted
    // to a `job_metric`.
    let run_json_path = match summary
        .get("run_json_archived_path")
        .and_then(|v| v.as_str())
    {
        Some(key) => store.get(key).await.ok(),
        None => None,
    };
    let bytes = run_json_path.and_then(|p| std::fs::read(p).ok());
    let run_json = bytes
        .as_deref()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(b).ok());
    let metric = bytes
        .as_deref()
        .and_then(RunResult::from_bytes)
        .and_then(|r| metric_from_run(job_id, &r));
    (
        JobResult {
            job_id,
            run_json,
            archive_dir: dir,
            created_at: Utc::now(),
        },
        metric,
    )
}

fn archive_dir(summary: &serde_json::Value) -> Option<String> {
    summary
        .get("archive_dir")
        .and_then(|v| v.as_str())
        .map(String::from)
}

pub(crate) fn baseline_calibration_id(summary: &serde_json::Value) -> Option<i64> {
    summary
        .get("baseline_calibration_id")
        .and_then(|v| v.as_i64())
}

/// Map a parsed `run.json` to the typed `job_metric` row. Returns `None`
/// unless EVERY promoted metric is present — the columns are `NOT NULL`,
/// so a partial run.json gets a `job_result` (raw) but no `job_metric`.
/// Also reused (roadmap-v7) to build the PR run's metric for the vs-baseline
/// comparison, so the comment's delta is on the same numbers we persist.
pub fn metric_from_run(job_id: Uuid, run: &RunResult) -> Option<JobMetric> {
    let data = run.run_data()?;
    let summary = data.summary.as_ref()?;
    Some(JobMetric {
        job_id,
        envelope_duration_us: secs_to_us(run.duration_secs?),
        replay_duration_us: secs_to_us(data.duration_secs?),
        total_duration_us: summary.total_duration_us? as i64,
        setup_duration_us: summary.setup_duration_us? as i64,
        execution_duration_us: summary.execution_duration_us? as i64,
        commit_duration_us: summary.commit_duration_us? as i64,
        clarity_runtime: summary.clarity_runtime? as i64,
        transactions: summary.transactions? as i64,
        read_length: summary.read_length? as i64,
        write_length: summary.write_length? as i64,
        measured_blocks: data.measured_blocks? as i64,
        warmup_blocks: data.warmup_blocks? as i64,
        created_at: Utc::now(),
    })
}

/// Seconds (f64) → microseconds (i64), clamped at 0 (the column has a
/// `CHECK >= 0`; a negative/NaN duration is nonsensical anyway).
fn secs_to_us(secs: f64) -> i64 {
    if secs.is_finite() && secs > 0.0 { (secs * 1_000_000.0) as i64 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metric_from_run_accepts_schema_v1_run_envelope() {
        let run = RunResult::from_bytes(
            br#"{
                "schema_version": 1,
                "success": true,
                "result_type": "run",
                "result_version": 1,
                "duration_secs": 2200.0,
                "result": {
                    "measured_entries": 4000,
                    "warmup_entries": 1000,
                    "duration_secs": 1900.0,
                    "sampled_metric_rows": 4000,
                    "mode_summary": { "mode": "range" },
                    "summary": {
                        "total_duration_us": 100000000,
                        "setup_duration_us": 9000000,
                        "execution_duration_us": 72000000,
                        "commit_duration_us": 18000000,
                        "transactions": 12345,
                        "clarity_runtime": 9876543,
                        "write_length": 89000000,
                        "read_length": 245000000
                    }
                }
            }"#,
        )
        .unwrap();
        let job_id = Uuid::new_v4();

        let metric = metric_from_run(job_id, &run).unwrap();

        assert_eq!(metric.job_id, job_id);
        assert_eq!(metric.envelope_duration_us, 2_200_000_000);
        assert_eq!(metric.replay_duration_us, 1_900_000_000);
        assert_eq!(metric.measured_blocks, 4000);
        assert_eq!(metric.warmup_blocks, 1000);
        assert_eq!(metric.transactions, 12345);
        assert_eq!(metric.execution_duration_us, 72_000_000);
        assert_eq!(metric.commit_duration_us, 18_000_000);
    }

    #[test]
    fn metric_from_run_ignores_non_run_schema_v1_envelopes() {
        let run = RunResult::from_bytes(
            br#"{
                "schema_version": 1,
                "success": false,
                "result_type": "error",
                "result_version": 0,
                "duration_secs": 1.0,
                "error": "bad args"
            }"#,
        )
        .unwrap();

        assert!(metric_from_run(Uuid::new_v4(), &run).is_none());
    }
}
