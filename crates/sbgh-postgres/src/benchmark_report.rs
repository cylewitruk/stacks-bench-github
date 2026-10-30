//! Versioned storage codec for terminal comparison snapshots.

use sbgh_core::benchmark_report::BenchmarkComparisonSnapshot;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// First version of the frozen report envelope.
#[derive(Serialize, Deserialize)]
struct Envelope {
    /// Explicit storage format version, independent of the API DTO.
    version: u32,
    /// Immutable evaluation, including an unavailable result.
    report: BenchmarkComparisonSnapshot,
}

/// Encode the current storage version.
pub fn encode(report: BenchmarkComparisonSnapshot) -> anyhow::Result<Value> {
    Ok(serde_json::to_value(Envelope { version: 1, report })?)
}

/// Decode the supported storage version; reject unknown or malformed payloads.
pub fn decode(value: Value) -> anyhow::Result<BenchmarkComparisonSnapshot> {
    anyhow::ensure!(
        value
            .get("version")
            .and_then(Value::as_u64)
            == Some(1),
        "unsupported benchmark comparison snapshot version"
    );
    Ok(serde_json::from_value::<Envelope>(value)?.report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comparison_outcomes_round_trip_without_contradictory_fields() {
        for report in [
            BenchmarkComparisonSnapshot::NotApplicable,
            BenchmarkComparisonSnapshot::Unavailable { reason: "No baseline".into() },
        ] {
            assert_eq!(decode(encode(report.clone()).unwrap()).unwrap(), report);
        }
        // Pin the v1 table shape so future required fields need an explicit decoder change.
        let v1 = serde_json::json!({"version":1,"report":{"status":"tables","tables":[{
            "baseline":{"reference":"main","samples":1,"requested":1},
            "candidate":{"reference":"candidate","samples":1,"requested":1},
            "headline":"provisional", "rows":[{"label":"Execution + commit",
                "baseline_us":100.0,"candidate_us":92.0,"delta_us":-8.0,"delta_pct":-8.0}]
        }]}});
        let snapshot = decode(v1).unwrap();
        assert_eq!(snapshot.tables()[0].rows[0].delta_us, Some(-8.0));
        assert_eq!(decode(encode(snapshot.clone()).unwrap()).unwrap(), snapshot);
        for invalid in [
            serde_json::json!({"version":2,"report":{"status":"not_applicable"}}),
            serde_json::json!({"version":1,"report":{"status":"unavailable"}}),
            serde_json::json!({"version":1,"report":{"status":"tables","tables":[],"reason":"contradiction"}}),
            serde_json::json!([]),
        ] {
            assert!(decode(invalid).is_err());
        }
    }
}
