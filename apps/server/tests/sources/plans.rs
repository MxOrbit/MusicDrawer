use musicdrawer::domain::sources::Source;
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) fn source_config<const N: usize>(
    directory: &str,
    grace_seconds: u64,
    plans: [Value; N],
) -> Value {
    json!({
        "directory": directory,
        "enabled": true,
        "grace_seconds": grace_seconds,
        "ignore": [],
        "plans": &plans[..],
    })
}

pub(super) fn plan<const N: usize>(id: &str, steps: [Value; N]) -> Value {
    // Set the daily trigger a few minutes in the past. Tests can use Run now
    // without racing the background scheduler at a particular time of day.
    let minute = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        / 60
        + 24 * 60
        - 2)
        % (24 * 60);
    let time = format!("{:02}:{:02}", minute / 60, minute % 60);
    json!({
        "id": id,
        "name": id,
        "enabled": true,
        "steps": &steps[..],
        "triggers": [{
            "id": "daily",
            "enabled": true,
            "schedule": {"kind": "daily", "time": time, "timezone": "UTC"},
            "overrides": [],
        }],
    })
}

pub(super) fn inline_step(id: &str, config: Value, mode: &str) -> Value {
    json!({"id": id, "task": {"kind": "inline", "config": config}, "mode": mode})
}

pub(super) fn run_path(source: &Source, plan: &str, trigger: &str) -> String {
    format!(
        "/api/sources/{}/plans/{plan}/triggers/{trigger}/run?revision={}",
        source.id, source.revision
    )
}
