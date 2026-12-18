//! `tuber-cli put` and what it says about an `idp:` dedup.

mod common;

use common::{scripted_server, tuber_cli};
use std::process::Output;

fn put(replies: &[&'static [u8]]) -> Output {
    let server = scripted_server(replies);
    tuber_cli(&server, &["put", "--tube", "splat.maintenance", "--idempotent", "rollup", "{}"], b"")
}

/// A dedup that finds its job buried leaves it so on tuber up to 0.31.0, and on
/// a newer one if its body can't be read: nothing is queued, and nothing runs
/// until that job is kicked or deleted. Run from cron, a put like that drops
/// its work every time; the JSON on stdout says so, but a job that sends stdout
/// to /dev/null mails nothing unless stderr does too.
#[test]
fn a_dedup_against_a_buried_job_warns_on_stderr() {
    let out = put(&[b"USING splat.maintenance\r\n", b"INSERTED 47101 BURIED 1024\r\n"]);
    // Still a success: the key did its job.
    assert!(out.status.success(), "status: {:?}", out.status);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"duplicate\": true"), "stdout: {stdout}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("warning") && stderr.contains("buried job 47101"),
        "no warning on stderr: {stderr:?}"
    );
}

/// Tuber after 0.31.0 kicks the buried job instead. Its work runs, but it had
/// failed, and it runs with the body it had rather than this put's.
#[test]
fn a_dedup_that_kicked_a_buried_job_warns_on_stderr() {
    // With a priority when this put was the more urgent, and without.
    for (reply, raised_pri) in
        [(&b"INSERTED 47101 KICKED\r\n"[..], None), (b"INSERTED 47101 KICKED 1024\r\n", Some(1024))]
    {
        let out = put(&[b"USING splat.maintenance\r\n", reply]);
        assert!(out.status.success(), "status: {:?}", out.status);
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(json["id"], 47101);
        assert_eq!(json["duplicate"], true);
        assert_eq!(json["state"], "KICKED");
        assert_eq!(json["raised_pri"].as_u64(), raised_pri);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("warning") && stderr.contains("buried job 47101, and kicked it"),
            "no warning on stderr: {stderr:?}"
        );
        assert!(!stderr.contains("nothing"), "it will run: {stderr:?}");
    }
}

#[test]
fn other_dedups_and_fresh_puts_are_quiet() {
    for reply in [&b"INSERTED 47101 READY\r\n"[..], b"INSERTED 47102\r\n"] {
        let out = put(&[b"USING splat.maintenance\r\n", reply]);
        assert!(out.status.success(), "status: {:?}", out.status);
        assert!(out.stderr.is_empty(), "stderr: {:?}", String::from_utf8_lossy(&out.stderr));
    }
}

/// A dedup whose put was more urgent than the job it matched raises that job's
/// priority, and tuber says to what: `INSERTED <id> <state> <pri>`.
#[test]
fn a_dedup_that_raised_the_priority_says_so() {
    let out = put(&[b"USING splat.maintenance\r\n", b"INSERTED 47101 READY 10\r\n"]);
    assert!(out.status.success(), "status: {:?}", out.status);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        json,
        serde_json::json!({ "id": 47101, "duplicate": true, "state": "READY", "raised_pri": 10 })
    );
}

fn put_with(args: &[&str], replies: &[&'static [u8]]) -> (Output, Vec<String>) {
    let server = scripted_server(replies);
    let out = tuber_cli(&server, &[&["put"], args].concat(), b"");
    (out, server.transcript())
}

/// In `idp:series:123` the last colon starts a TTL, so tuber would read key
/// `series` with a 123s TTL. --idempotent-ttl is how to give a TTL, so a colon
/// in the key is refused rather than misread.
#[test]
fn an_idempotency_key_with_a_colon_is_refused() {
    let (out, sent) = put_with(
        &["--idempotent", "series:123", "x"],
        &[b"USING default\r\n", b"INSERTED 1\r\n"],
    );
    assert_eq!(out.status.code(), Some(2), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(!sent.iter().any(|l| l.starts_with("put")), "sent: {sent:?}");
}

/// --concurrency has no flag of its own for the limit, so `key:N` gives one.
#[test]
fn a_concurrency_key_may_carry_its_limit() {
    let (out, sent) = put_with(
        &["--concurrency", "user-42:3", "--idempotent", "k", "--idempotent-ttl", "60", "x"],
        &[b"USING default\r\n", b"INSERTED 1\r\n"],
    );
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(sent[1], "put 65536 0 120 1 idp:k:60 con:user-42:3");
}

/// With no --priority a put takes 65536, as tuber-ruby, beaneater, `tuber put`
/// and a schedule file's entries do, so a job put by hand queues alongside
/// theirs rather than ahead of them.
#[test]
fn a_put_without_a_priority_takes_65536() {
    let (out, sent) = put_with(&["x"], &[b"USING default\r\n", b"INSERTED 1\r\n"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(sent[1], "put 65536 0 120 1");
}
