# 0088 — Benchmark Comparison Values and Timing Breakdown

- **id:** `0088-benchmark-comparison-values`
- **status:** `shipped`
- **review:** Claude signed off (user-provided review; reviewer did not rerun tests)
- **priority:** `medium`
- **depends_on:** `0066-task-aware-reporting`
- **relates_to:** `0028-results-summary-restructure`,
  `0039-multi-variant-benchmark-comparisons`
- **source:** user-requested benchmark reporting improvements (2026-10-30)

**Problem:** Comparison reports emphasize percentage change without consistently
showing baseline and candidate values together. Existing persisted setup,
execution and commit timings can explain where a change occurred, but comparison
aggregation primarily exposes execution + commit.

**Scope:** Extend the existing comparison tables with baseline → candidate
values, absolute differences and percentage changes. Keep execution + commit as
the headline; show setup, execution and commit separately, with totals and
clearly labeled per-measured-entry averages where meaningful. Cover PR baseline
comparisons and multi-variant submissions through shared comparison data and
consistent GitHub/Slack rendering. Reuse formatting from `0028` when available;
its wider layout redesign and `0039` host qualification are not prerequisites.

**Acceptance:**

- Both providers show baseline/candidate refs and commits, units, values and
  signed deltas for comparable timings; a fixture such as 100 s → 92 s renders
  −8 s and −8%, with the same result in the report API.
- Repeated runs compare like-for-like aggregates on both sides and expose
  completed/requested clean repetitions and variability. Per-entry averages
  identify their denominator and do not conflate entries with blocks or
  independent repetitions.
- Missing/partial metrics, zero baselines and incompatible workloads remain
  explicit; unavailable values never become zero or a misleading percentage.
  Existing comparability and confidence checks remain intact; component timing
  deltas do not inherit an unsupported confidence claim from the headline.
- Aggregation and provider-rendering tests cover single and multiple candidates,
  repeated runs, missing data and unit/sign consistency. Reports remain bounded
  and reconstruct consistently from durable state after daemon restart.

**Deferred / non-goals:** New resource instrumentation belongs to `0089`.
No portal, per-block/per-transaction drilldown (`0029`), automatic reruns, or
change to benchmark scheduling or baseline selection.

## Delivered (v38, 2026-10-30)

GitHub comments/checks and Slack reports now share comparison tables showing
baseline → candidate values, signed absolute/percentage changes, setup,
execution, commit, combined totals and combined time per measured entry.
Repeated runs use means and show clean sample counts, requested repetitions,
measured-entry denominators and combined sample standard deviation. Existing
headline confidence checks remain; component deltas are descriptive.

Comparison data is frozen on first terminal publication in Postgres and exposed
through the report API, preserving selected revisions and values across retries
and daemon restarts. Provider output is capped at four comparisons; the API
retains all candidates. Missing/incompatible metrics and zero baselines are
explicit. Existing artifact links and GitHub local-investigation instructions
remain available.

## Validation

- `just build --no-sccache` passed.
- `just lint --no-sccache` passed without a worktree exclusion workaround.
- `just test --no-sccache --failures` passed: 1,133 tests, 26 skipped.
- Focused comparison/orphaned-head run passed: 39 tests.
- Tests cover aggregation, units/signs, missing metrics, zero baselines,
  incompatible workloads, multiple candidates, both provider renderers, API
  roundtrips, immutable Postgres reconstruction and GitHub terminal replay
  without current-ref lookups.

## Deployment and Follow-Ups

Implementation and local validation are complete; no deployment or live
GitHub/Slack canary was performed. The daemon applies the additive
`20261030000001_benchmark_comparison_report.sql` and
`20261030000002_fleet_projection_retry.sql` migrations at startup. Comparison
storage uses an object-only `comparison_snapshot` column; the separate fleet
migration adds `worker_attempt_event.projection_retry_after`. Historical reports
have `comparison: null`; there is no backfill. Resource instrumentation remains
in `0089`.

The retry budget intentionally starts at terminal-event receipt. If the daemon
first reaches an event after 20 minutes, a temporary lookup failure settles it
immediately. This bounds delay after outages/backlogs without adding another
persisted retry clock.

## Review Corrections (2026-10-30)

- Restored GitHub baseline repository/date, commit and diff links, direction and
  provisional-confidence guidance. Provenance is frozen with the comparison;
  diff links use the candidate commit rather than a moving branch.
- Kept individual-run metrics alongside aggregate tables in both providers,
  including measured/warmup counts, transactions, Clarity costs and I/O lengths.
  GitHub warns prominently about interrupted measurements; Slack now includes
  that warning too. Individual results are labeled separately from run means.
- Added a versioned persistence envelope. Missing required data and unsupported
  versions produce explicit errors; contradictory enum fields are rejected.
  No compatibility decoder is retained for the never-deployed array draft.
- Replaced the table/flag/reason fields with one optional enum: tables,
  unavailable with a reason, or not applicable. All outcomes survive restart;
  routine single-variant reports do not display an unavailable warning.
- Preserve GitHub HTTP statuses and type deleted PR head repositories as settled
  outcomes. Temporary lookup failures return the event to the pending queue with
  a durable 30-second delay; no retry sleeps hold the projection loop. Each
  request has a 10-second timeout, within a 20-minute budget anchored to the
  terminal event's database receipt time. Continued failure after expiry freezes
  an unavailable result. Storage failures still retry before publication.
  Comparison persistence is a required store method.
- Defined entries as measured replay items, standardized change-column minus
  signs and moved single-run comparison tests onto production aggregation.

Regression coverage includes both providers with nonempty tables and interrupted
run details, frozen cross-repository provenance in GitHub comments/checks,
provider/save failures before publication, unavailable-result replay, canonical
Postgres reads of frozen outcomes, deadline expiry/timeouts, real adapter HTTP
status conversion, and strict API decoding. Coordinator tests prove that a
failed comparison yields to another job in the same batch, deferred events stay
out of the ready batch after restart, and the original receipt time controls
both recovery and eventual unavailable publication.

The separately requested naming-scanner fix belongs in its own commit:
`justfile`, `scripts/check-task-submission-names.py`, and
`scripts/test-task-submission-names.py`. It prunes nested Git checkouts by their
`.git` marker and includes a regression test in normal lint. No commits were
created or staged during this implementation.

GitHub provenance appears once in the linked line; diff links use bare immutable
SHAs. The first live GitHub canary should verify this link for a same-network fork.
Slack puts interrupted measurements before the other run metrics and labels
individual-run details only when comparison tables are present.
