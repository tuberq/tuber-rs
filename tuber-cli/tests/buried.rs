//! tuber 0.31.0 says why each job was buried, lists a tube's buried jobs, and
//! kicks only those buried for one reason.

mod common;

use common::{scripted_server, tuber_cli, FakeServer};
use std::process::Output;

/// `OK <bytes>` and a list of `lines`.
fn list(lines: &[String]) -> &'static [u8] {
    let yaml: String = std::iter::once("---\n".to_string()).chain(lines.iter().map(|l| format!("- {l}\n"))).collect();
    Box::leak(format!("OK {}\r\n{yaml}\r\n", yaml.len()).into_bytes().into_boxed_slice())
}

/// `n` jobs' lines, buried a second apart.
fn jobs(n: usize) -> Vec<String> {
    (1..=n)
        .map(|id| {
            let at = format!("2026-12-15T14:{:02}:{:02}.5Z", id / 60, id % 60);
            format!("{id} tube=emails pri=100 ttr=120 age=90 buried-at={at} bury-reason=KeyError reserves=3 buries=1")
        })
        .collect()
}

fn ran(server: &FakeServer, args: &[&str]) -> Output {
    let out = tuber_cli(server, args, b"");
    assert!(out.status.success(), "{:?}: {}", out.status, String::from_utf8_lossy(&out.stderr));
    out
}

#[test]
fn list_jobs_gives_each_jobs_time_reason_and_counts() {
    let mut lines = jobs(1);
    lines.push("57 tube=emails buried-at=2026-12-15T14:05:40Z group=2026".to_string());
    let server = scripted_server(&[list(&lines)]);
    let args = ["list-jobs", "emails", "buried", "--limit", "2", "--after", "2026-12-15T14:00:00Z", "--reason", "KeyError"];
    let out = ran(&server, &args);
    assert!(out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 2);
    assert_eq!((&v[0]["id"], &v[0]["reserves"], &v[0]["buries"]), (&1.into(), &3.into(), &1.into()));
    assert_eq!(v[0]["buried_at"], "2026-12-15T14:00:01.5Z");
    assert_eq!(v[0]["bury_reason"], "KeyError");
    // Always there, so `.bury_reason` never depends on the job.
    assert_eq!(v[1].get("bury_reason"), Some(&serde_json::Value::Null));
    assert_eq!(v[1]["group"], "2026");
    assert_eq!(
        server.transcript(),
        ["list-jobs emails buried limit=2 after=2026-12-15T14:00:00Z reason=KeyError"]
    );
}

/// The server lists 1000 at most, which looks like the whole list. One cut
/// short by --limit was asked for.
#[test]
fn a_list_the_server_cut_short_says_so() {
    let out = ran(&scripted_server(&[list(&jobs(1000))]), &["list-jobs", "emails", "buried"]);
    let warning = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(warning.contains("there may be more") && warning.contains("--after 2026-12-15T14:16:40.5Z"), "{warning}");
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap().as_array().unwrap().len(), 1000);

    for (n, args) in [(999, &["list-jobs", "emails", "buried"][..]), (1000, &["list-jobs", "emails", "buried", "--limit", "1000"])] {
        let out = ran(&scripted_server(&[list(&jobs(n))]), args);
        assert!(out.stderr.is_empty(), "{n}: {}", String::from_utf8_lossy(&out.stderr));
    }
}

#[test]
fn kick_buried_kicks_by_reason() {
    for (args, sent) in [
        (&["kick-buried", "emails", "1000", "--reason", "Net::ReadTimeout"][..], "kick-buried emails 1000 reason=Net::ReadTimeout"),
        (&["kick-buried", "emails"], "kick-buried emails 1"),
    ] {
        let server = scripted_server(&[b"KICKED 12\r\n"]);
        let out = ran(&server, args);
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v, serde_json::json!({ "kicked": 12, "tube": "emails" }));
        assert_eq!(server.transcript(), [sent]);
    }
}

/// What can be checked here is refused before anything is sent. A time can't
/// be, so tuber's BAD_FORMAT says what it was about.
#[test]
fn a_bad_filter_says_what_is_wrong() {
    for args in [
        &["kick-buried", "emails", "5", "--reason", "timed out"][..],
        &["list-jobs", "emails", "buried", "--reason", "Net::"],
        &["list-jobs", "two words", "buried"],
        &["list-jobs", "emails", "buried", "--limit", "1001"],
        &["list-jobs", "emails", "ready"],
        &["list-jobs", "emails"],
    ] {
        let server = scripted_server(&[]);
        let out = tuber_cli(&server, args, b"");
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        assert!(server.transcript().is_empty(), "{args:?} was sent");
    }

    let out = tuber_cli(&scripted_server(&[b"BAD_FORMAT\r\n"]), &["list-jobs", "emails", "buried", "--after", "yesterday"], b"");
    assert_eq!(out.status.code(), Some(5));
    let err: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["error"], "BAD_FORMAT");
    assert!(err["message"].as_str().unwrap().contains("--after takes a time with a zone"), "{err}");
}
