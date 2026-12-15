//! An async client for [tuber](https://github.com/tuberq/tuber), the
//! beanstalkd-compatible work queue, and its extensions: idempotent puts,
//! groups, concurrency limits and recurring schedules.
//!
//! ```no_run
//! use tuber_lib::{tag, Reserved, TuberClient};
//!
//! # async fn handle(_body: &[u8]) -> Result<(), ()> { Ok(()) }
//! # async fn run() -> tuber_lib::Result<()> {
//! let mut client = TuberClient::connect("localhost:11300").await?;
//!
//! // Produce
//! client.use_tube("emails").await?;
//! let tags = [tag::idp("welcome-42")?, tag::concurrency_limit("user-42", 3)?];
//! let put = client.put_tagged(1024, 0, 120, b"send welcome", &tags).await?;
//!
//! // Consume
//! client.watch_only("emails").await?;
//! loop {
//!     match client.reserve_with_timeout(5).await? {
//!         Reserved::Job(job) => match handle(&job.body).await {
//!             Ok(()) => client.delete(job.id).await?,
//!             Err(_) => client.release(job.id, 1024, 30).await?,
//!         },
//!         Reserved::TimedOut => continue,
//!         // A job this connection holds is about to run out of TTR.
//!         Reserved::DeadlineSoon => _ = client.touch_all().await?,
//!     }
//! }
//! # }
//! ```
//!
//! [`TuberClient::connect`] takes `host:port`, `unix:<path>`, or an `http://`
//! or `https://` URL: tuber's `--http-port`, or a proxy in front of it.
//! `https://` needs this crate's `tls` feature.
//!
//! Errors are [`Error`]s. Tuber's refusals leave the connection usable; an
//! I/O error, a timeout or a reply the client can't read closes it (see
//! [`Error::is_fatal`]).

mod addr;
pub mod client;
mod error;
mod http;
pub mod model;
mod name;
pub mod parse;
pub mod schedule;
#[cfg(feature = "tls")]
mod tls;

pub use addr::{Addr, HttpAddr};
pub use client::{
    BatchJob, BuriedFilter, Job, PutBatch, PutBatchLimits, PutResult, ReserveMode, Reserved, TuberClient,
};
pub use name::{check_name, check_reason, tag};
pub use error::{Error, Result};

const DEFAULT_HOST: &str = "localhost";
const DEFAULT_PORT: &str = "11300";

/// Complete an address as a person gives it.
///
/// - `None` or empty -> `"localhost:11300"`
/// - `":1234"` -> `"localhost:1234"`
/// - `"myhost"` -> `"myhost:11300"`
/// - `"myhost:1234"` -> `"myhost:1234"`
/// - `"http://myhost"` -> `"http://myhost:80"`
/// - `"https://myhost"` -> `"https://myhost:443"`
/// - `"unix:/run/tuber.sock"` as it is
///
/// One that can't be used is left for [`TuberClient::connect`] to refuse.
pub fn resolve_addr(input: Option<&str>) -> String {
    let input = input.unwrap_or("").trim();
    if input.is_empty() {
        return format!("{DEFAULT_HOST}:{DEFAULT_PORT}");
    }
    if input.starts_with(':') {
        return format!("{DEFAULT_HOST}{input}");
    }
    if input.contains(':') {
        return Addr::parse(input).map_or_else(|_| input.to_string(), |addr| addr.to_string());
    }
    format!("{input}:{DEFAULT_PORT}")
}

/// Env vars that name the server, most preferred first. `TUBER_URL` is what
/// the Ruby gem reads, `TUBER_ADDR` what tuber-cli/tuber-tui read before they
/// adopted `TUBER_URL`, and `BEANSTALKD_URL` the beanstalkd convention.
/// Despite the names, each holds a bare `[host][:port]` or `unix:<path>`, or
/// else an `http://` or `https://` URL.
pub const ADDR_ENV_VARS: [&str; 3] = ["TUBER_URL", "TUBER_ADDR", "BEANSTALKD_URL"];

/// The server to dial: `flag` if given, else the first non-empty var in
/// [`ADDR_ENV_VARS`], normalized by [`resolve_addr`].
pub fn server_addr(flag: Option<&str>) -> String {
    server_addr_with(flag, |var| std::env::var(var).ok())
}

fn server_addr_with(flag: Option<&str>, env: impl Fn(&str) -> Option<String>) -> String {
    let from_env = ADDR_ENV_VARS
        .iter()
        .find_map(|var| env(var).filter(|v| !v.trim().is_empty()));
    resolve_addr(flag.or(from_env.as_deref()))
}

#[cfg(test)]
mod tests {
    use super::{resolve_addr, server_addr_with};

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn server_addr_prefers_flag_then_env_in_order() {
        let all = env(&[
            ("TUBER_URL", "url:1"),
            ("TUBER_ADDR", "addr:2"),
            ("BEANSTALKD_URL", "bs:3"),
        ]);
        assert_eq!(server_addr_with(Some("flag:0"), &all), "flag:0");
        assert_eq!(server_addr_with(None, &all), "url:1");
        let no_url = env(&[("TUBER_ADDR", "addr:2"), ("BEANSTALKD_URL", "bs:3")]);
        assert_eq!(server_addr_with(None, &no_url), "addr:2");
        let only_bs = env(&[("BEANSTALKD_URL", "bs:3")]);
        assert_eq!(server_addr_with(None, &only_bs), "bs:3");
        let none = env(&[]);
        assert_eq!(server_addr_with(None, &none), "localhost:11300");
    }

    #[test]
    fn server_addr_skips_blank_vars_and_normalizes_what_it_finds() {
        let blank_url = env(&[("TUBER_URL", "  "), ("TUBER_ADDR", ":1234")]);
        assert_eq!(server_addr_with(None, &blank_url), "localhost:1234");
        let host_only = env(&[("TUBER_URL", "q.internal")]);
        assert_eq!(server_addr_with(None, &host_only), "q.internal:11300");
    }

    #[test]
    fn resolve_addr_gives_a_url_its_port_and_leaves_a_socket_alone() {
        for (given, completed) in [
            ("http://q.internal", "http://q.internal:80"),
            (" https://q.internal/ ", "https://q.internal:443"),
            ("http://q:8080/client1/tuber", "http://q:8080/client1/tuber"),
            ("unix:tmp/tuber.sock", "unix:tmp/tuber.sock"),
            // Refused by `connect`, which says why.
            ("beanstalk://q:11300", "beanstalk://q:11300"),
        ] {
            assert_eq!(resolve_addr(Some(given)), completed);
        }
    }
}
