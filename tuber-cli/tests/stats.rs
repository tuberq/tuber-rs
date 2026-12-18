//! tuber 0.17.0-dev.4 counts jobs put back because the connection holding
//! them closed: a worker that died or quit mid-job. That and a TTR timeout
//! are the two ways a job goes back without its worker saying so, so the
//! JSON carries the one beside the other, at each level.

mod common;

use common::{scripted_server, tuber_cli};

/// `OK <bytes>` and the YAML, as the server frames a stats reply.
fn ok(yaml: &str) -> &'static [u8] {
    Box::leak(format!("OK {}\r\n{yaml}\r\n", yaml.len()).into_bytes().into_boxed_slice())
}

fn stats_json(yaml: &str, args: &[&str]) -> serde_json::Value {
    let out = tuber_cli(&scripted_server(&[ok(yaml)]), args, b"");
    assert!(out.status.success(), "{:?}: {}", out.status, String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)))
}

#[test]
fn stats_carries_job_disconnects() {
    let v = stats_json("---\njob-timeouts: 2\njob-disconnects: 5\n", &["stats"]);
    assert_eq!(v["job_timeouts"], 2);
    assert_eq!(v["job_disconnects"], 5);
}

#[test]
fn stats_tube_carries_total_disconnects() {
    let v = stats_json(
        "---\nname: \"emails\"\ntotal-timeouts: 1\ntotal-disconnects: 3\n",
        &["stats-tube", "emails"],
    );
    assert_eq!(v["total_timeouts"], 1);
    assert_eq!(v["total_disconnects"], 3);
}

#[test]
fn stats_job_carries_disconnects() {
    let v = stats_json(
        "---\nid: 7\ntube: \"emails\"\nstate: \"ready\"\ntimeouts: 0\ndisconnects: 2\n",
        &["stats-job", "7"],
    );
    assert_eq!(v["timeouts"], 0);
    assert_eq!(v["disconnects"], 2);
}

/// tuber 0.18.0 counts its batch commands and reports their limits. A
/// client checks `max_put_batch` before sending a `put-batch`, so it has to
/// survive the trip through the JSON.
#[test]
fn stats_carries_batch_counters_and_limits() {
    let v = stats_json(
        "---\ncmd-put: 3000\ncmd-put-batch: 3\ncmd-reserve-batch: 7\ncmd-delete-batch: 2\n\
         max-put-batch: 1000\nmax-put-batch-bytes: 16777216\nmax-reserve-batch: 1000\n\
         max-delete-batch: 1000\n",
        &["stats"],
    );
    assert_eq!(v["cmd_put"], 3000);
    assert_eq!(v["cmd_put_batch"], 3);
    assert_eq!(v["cmd_reserve_batch"], 7);
    assert_eq!(v["cmd_delete_batch"], 2);
    assert_eq!(v["max_put_batch"], 1000);
    assert_eq!(v["max_put_batch_bytes"], 16_777_216);
    assert_eq!(v["max_reserve_batch"], 1000);
    assert_eq!(v["max_delete_batch"], 1000);
}

/// Servers before tuber 0.17.0-dev.4, and beanstalkd, don't count them.
/// The key is still there, as 0, as `current_jobs_held` is.
#[test]
fn a_server_that_does_not_count_them_reads_zero() {
    let v = stats_json("---\nid: 7\ntube: \"emails\"\nstate: \"ready\"\ntimeouts: 1\n", &["stats-job", "7"]);
    assert_eq!(v["disconnects"], 0);
}

/// A stat this client has no field for is passed on, so a newer server's show
/// up. `time-ready-within` and the like become objects, in the server's order.
#[test]
fn stats_it_does_not_know_are_passed_on() {
    let tube = "---\nname: \"emails\"\ntotal-jobs: 7\nlongest-time-ready: 12\ntime-ready-p95: 0.25\n\
                time-ready-within: {0.5: 2, 5: 4, 10: 6, 30: 7}\ntime-reserved-groups: {}\n";
    let v = stats_json(tube, &["stats-tube", "emails"]);
    assert_eq!(v["total_jobs"], 7);
    assert_eq!(v["longest_time_ready"], 12);
    assert_eq!(v["time_ready_p95"], 0.25);
    assert_eq!(v["time_ready_within"]["30"], 7);
    assert_eq!(v["time_reserved_groups"], serde_json::json!({}));

    let v = stats_json("---\nid: 7\nstate: ready\ntime-ready: 3\nrate-key: \"12345\"\n", &["stats-job", "7"]);
    assert_eq!(v["time_ready"], 3);
    assert_eq!(v["rate_key"], "12345", "quoted, so text");

    let v = stats_json("---\nuptime: 5\nconnections-refused: 2\n", &["stats"]);
    assert_eq!(v["uptime"], 5);
    assert_eq!(v["connections_refused"], 2);

    let raw = |format: &str| {
        let args = ["--format", format, "stats-tube", "emails"];
        String::from_utf8(tuber_cli(&scripted_server(&[ok(tube)]), &args, b"").stdout).unwrap()
    };
    let json = raw("json");
    assert!(
        json.contains("\"time_ready_within\": {\n    \"0.5\": 2,\n    \"5\": 4,\n    \"10\": 6,\n    \"30\": 7\n  }"),
        "{json}"
    );
    // A field sent twice is one some readers of JSON refuse.
    assert_eq!(json.matches("total_jobs").count(), 1, "{json}");
    let text = raw("text");
    assert!(text.contains("time_ready_within:\n  0.5: 2\n  5: 4\n  10: 6\n  30: 7\n"), "{text}");
}

/// The keys' stats, from a tuber 0.24.0: a limit and how much of it is in use,
/// or a pace.
#[test]
fn stats_con_and_stats_rate_show_a_keys_settings() {
    // `running` is an older tuber's name for `reserved`.
    for reserved in ["reserved", "running"] {
        let v = stats_json(
            &format!(
                "---\nkey: \"shopify\"\nlimit: 4\nlimit-set: true\ninterval: 0\ninterval-left: 0\n\
                 {reserved}: 1\nready: 2\n"
            ),
            &["stats-con", "shopify"],
        );
        assert_eq!(
            v,
            serde_json::json!({
                "key": "shopify", "limit": 4, "limit_set": true, "interval": 0, "interval_left": 0,
                "reserved": 1, "ready": 2,
            })
        );
    }
    let v = stats_json(
        "---\nkey: \"shopify\"\ninterval: 60000\ninterval-left: 59999\nready: 2\n",
        &["stats-rate", "shopify"],
    );
    assert_eq!(
        v,
        serde_json::json!({ "key": "shopify", "interval": 60000, "interval_left": 59999, "ready": 2 })
    );
}

#[test]
fn stats_idp_shows_the_job_a_key_names() {
    let v = stats_json(
        "---\ntube: \"emails\"\nkey: \"welcome-42\"\nid: 5\nstate: ready\ncooldown-left: 0\n",
        &["stats-idp", "emails", "welcome-42"],
    );
    assert_eq!(
        v,
        serde_json::json!({
            "tube": "emails", "key": "welcome-42", "id": 5, "state": "ready", "cooldown_left": 0,
        })
    );
}

/// Names alone, as `list-tubes` gives them, and a key of digits is still one.
#[test]
fn the_key_and_group_lists_are_arrays_of_names() {
    for command in ["list-cons", "list-rates", "list-groups"] {
        let v = stats_json("---\n- shopify\n- 12345\n", &[command]);
        assert_eq!(v, serde_json::json!(["shopify", "12345"]), "{command}");
        assert_eq!(stats_json("---\n", &[command]), serde_json::json!([]), "{command}");
    }
}

/// A server too old for one says so, as it does for any other command.
#[test]
fn a_server_without_keys_refuses_the_query() {
    let out = tuber_cli(&scripted_server(&[b"UNKNOWN_COMMAND\r\n"]), &["list-rates"], b"");
    assert_eq!(out.status.code(), Some(5));
    assert!(String::from_utf8_lossy(&out.stderr).contains("UNKNOWN_COMMAND"));
}

/// tuber 0.34.1 names a group's buried jobs, which hold up its `aft:` jobs,
/// and counts the groups held up so in `stats`. An older tuber's group has no
/// list, and reads as none.
#[test]
fn stats_group_names_the_buried_jobs_holding_it_up() {
    let yaml = "---\nname: \"batch-1\"\nready: 0\nreserved: 0\ndelayed: 0\nburied: 2\n\
                buried-jobs: [42, 57]\nwaiting-jobs: 3\n";
    let v = stats_json(yaml, &["stats-group", "batch-1"]);
    assert_eq!(v["buried_jobs"], serde_json::json!([42, 57]));
    assert_eq!(v["waiting_jobs"], 3);

    let older = "---\nname: \"batch-1\"\nready: 0\nreserved: 0\ndelayed: 0\nburied: 2\nwaiting-jobs: 3\n";
    assert_eq!(stats_json(older, &["stats-group", "batch-1"])["buried_jobs"], serde_json::json!([]));

    let v = stats_json("---\ntotal-jobs: 120\ntotal-jobs-created: 30577\ncurrent-groups-stuck: 1\n", &["stats"]);
    assert_eq!((v["total_jobs"].clone(), v["total_jobs_created"].clone()), (120.into(), 30577.into()));
    assert_eq!(v["current_groups_stuck"], 1);
}
