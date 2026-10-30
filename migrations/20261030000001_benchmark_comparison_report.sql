-- Freeze terminal comparison inputs and values before provider publication.
CREATE TABLE benchmark_comparison_report (
    task_submission_id uuid PRIMARY KEY REFERENCES task_submission(id) ON DELETE CASCADE,
    comparison_snapshot jsonb NOT NULL CHECK (jsonb_typeof(comparison_snapshot) = 'object')
);
