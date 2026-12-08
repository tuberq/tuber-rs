//! `put-batch`: many jobs a command, from the arguments or stdin's lines,
//! within the server's limits, stopping at the first job tuber refuses and
//! always saying which jobs went in.

mod common;

use common::{scripted_server, tuber_cli, FakeServer};
use std::process::Output;

/// `OK <bytes>` and the YAML, as the server frames a stats reply.
fn ok(yaml: &str) -> &'static [u8] {
    Box::leak(format!("OK {}\r\n{yaml}\r\n", yaml.len()).into_bytes().into_boxed_slice())
}

/// tuber 0.18.0's stats, with `put-batch` limits of `jobs` and `bytes`, and a
/// `max-job-size` of `body`.
fn stats(jobs: u32, bytes: u32, body: u32) -> &'static [u8] {
    ok(&format!("---\nmax-job-size: {body}\nmax-put-batch: {jobs}\nmax-put-batch-bytes: {bytes}\n"))
}

fn json(out: &Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)))
}

fn put_batch(server: &FakeServer, args: &[&str], stdin: &[u8]) -> (serde_json::Value, Output) {
    let mut argv = vec!["put-batch"];
    argv.extend_from_slice(args);
    let out = tuber_cli(server, &argv, stdin);
    (json(&out), out)
}

/// Batches are cut at the server's job limit, and every job gets the same
/// fields and tags.
#[test]
fn arguments_go_in_batches_of_the_servers_size() {
    let server = scripted_server(&[
        stats(2, 16_777_216, 65_536),
        b"USING work\r\n",
        b"INSERTED_BATCH 2\r\nINSERTED 1\r\nINSERTED 2\r\n",
        b"INSERTED_BATCH 1\r\nINSERTED 3\r\n",
    ]);
    let (v, out) = put_batch(&server, &["--tube", "work", "--priority", "5", "--group", "g1", "a", "b", "c"], b"");
    assert!(out.status.success(), "{:?}: {}", out.status, String::from_utf8_lossy(&out.stderr));
    assert_eq!(v, serde_json::json!({ "put": 3, "jobs": [{ "id": 1 }, { "id": 2 }, { "id": 3 }] }));
    assert_eq!(
        server.transcript(),
        [
            "stats",
            "use work",
            "put-batch 2 42",
            "5 0 120 1 grp:g1\r\na\r\n5 0 120 1 grp:g1\r\nb\r\n",
            "put-batch 1 21",
            "5 0 120 1 grp:g1\r\nc\r\n",
        ]
    );
}

/// A line of stdin is a job: its ending isn't part of the body, CRLF or
/// LF, and an empty line is no job at all.
#[test]
fn each_line_of_stdin_is_a_job() {
    let server = scripted_server(&[
        stats(1000, 16_777_216, 65_536),
        b"USING default\r\n",
        b"INSERTED_BATCH 3\r\nINSERTED 7\r\nINSERTED 8\r\nINSERTED 9\r\n",
    ]);
    let (v, out) = put_batch(&server, &[], b"one\r\n\ntwo\nthree\n");
    assert!(out.status.success(), "{:?}: {}", out.status, String::from_utf8_lossy(&out.stderr));
    assert_eq!(v["put"], 3);
    let sent = server.transcript();
    assert_eq!(sent[3], "65536 0 120 3\r\none\r\n65536 0 120 3\r\ntwo\r\n65536 0 120 5\r\nthree\r\n");
}

/// The last line needn't end in a newline to be a job.
#[test]
fn a_last_line_without_its_newline_is_a_job() {
    let server = scripted_server(&[
        stats(1000, 16_777_216, 65_536),
        b"USING default\r\n",
        b"INSERTED_BATCH 1\r\nINSERTED 7\r\n",
    ]);
    let (v, out) = put_batch(&server, &[], b"only");
    assert!(out.status.success(), "{:?}: {}", out.status, String::from_utf8_lossy(&out.stderr));
    assert_eq!(v["put"], 1);
    assert_eq!(server.transcript()[3], "65536 0 120 4\r\nonly\r\n");
}

/// The server stops at the first job it refuses, and so does the run: the
/// jobs after it are never sent. `refused_at` is the line nothing from was
/// put, counting the empty one skipped, so `tail -n +4` resumes the file.
#[test]
fn a_refused_job_stops_the_run_and_says_where() {
    let server = scripted_server(&[
        stats(2, 16_777_216, 65_536),
        b"USING default\r\n",
        b"INSERTED_BATCH 2\r\nINSERTED 1\r\nINSERTED 2\r\n",
        b"INSERTED_BATCH 1\r\nOUT_OF_MEMORY\r\n",
    ]);
    let (v, out) = put_batch(&server, &[], b"a\n\nb\nc\nd\ne\n");
    assert_eq!(out.status.code(), Some(5), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        v,
        serde_json::json!({
            "put": 2,
            "jobs": [{ "id": 1 }, { "id": 2 }],
            "refused": "OUT_OF_MEMORY",
            "refused_at": 4,
        })
    );
    // Two batches, and nothing after the refusal.
    assert_eq!(server.transcript().iter().filter(|l| l.starts_with("put-batch")).count(), 2);
}

/// A batch refused whole put none of its jobs, so the run stops at its
/// first.
#[test]
fn a_batch_refused_whole_stops_at_its_first_job() {
    let server = scripted_server(&[
        stats(2, 16_777_216, 65_536),
        b"USING default\r\n",
        b"INSERTED_BATCH 2\r\nINSERTED 1\r\nINSERTED 2\r\n",
        b"DRAINING\r\n",
    ]);
    let (v, out) = put_batch(&server, &["a", "b", "c", "d"], b"");
    assert_eq!(out.status.code(), Some(5));
    assert_eq!((v["put"].as_u64(), &v["refused"], &v["refused_at"]), (Some(2), &"DRAINING".into(), &3.into()));
}

/// tuber refuses a whole batch for one body over its max-job-size, without
/// saying which. The jobs before it are put, and the run stops at it,
/// without sending it.
#[test]
fn a_line_over_the_job_size_stops_the_run_unsent() {
    let server = scripted_server(&[
        stats(1000, 16_777_216, 5),
        b"USING default\r\n",
        b"INSERTED_BATCH 1\r\nINSERTED 1\r\n",
    ]);
    let (v, out) = put_batch(&server, &[], b"short\ntoo long\nlater\n");
    assert_eq!(out.status.code(), Some(5));
    assert_eq!(
        v,
        serde_json::json!({ "put": 1, "jobs": [{ "id": 1 }], "refused": "JOB_TOO_BIG", "refused_at": 2 })
    );
    assert_eq!(server.transcript()[3], "65536 0 120 5\r\nshort\r\n");
}

/// beanstalkd would answer put-batch UNKNOWN_COMMAND and then read the jobs
/// as commands, so against a server whose stats don't offer it, nothing is
/// sent, not even the `use`.
#[test]
fn a_server_without_put_batch_is_sent_nothing() {
    let server = scripted_server(&[ok("---\nversion: 1.13\n")]);
    let out = tuber_cli(&server, &["put-batch", "delete 1"], b"");
    assert_eq!(out.status.code(), Some(5));
    assert!(out.stdout.is_empty(), "{}", String::from_utf8_lossy(&out.stdout));
    let err: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["error"], "UNKNOWN_COMMAND", "{err}");
    assert_eq!(server.transcript(), ["stats"]);
}

/// The connection lost part way: the jobs already put are still reported,
/// so a retry knows not to send them again, and the exit says the server
/// went away.
#[test]
fn a_run_cut_off_still_reports_what_went_in() {
    let server = scripted_server(&[
        stats(1, 16_777_216, 65_536),
        b"USING default\r\n",
        b"INSERTED_BATCH 1\r\nINSERTED 1\r\n",
    ]);
    let (v, out) = put_batch(&server, &["a", "b"], b"");
    assert_eq!(out.status.code(), Some(6), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(v, serde_json::json!({ "put": 1, "jobs": [{ "id": 1 }] }));
    let err: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["error"], "UNREACHABLE", "{err}");
}
