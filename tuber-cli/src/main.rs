use anyhow::Context;
use clap::{Parser, Subcommand};
use std::fmt;
use std::io::{Read, Write};
use std::process::ExitCode;
use tuber_lib::client::MAX_LIST_JOBS;
use tuber_lib::schedule::{validate_sync, ScheduleEntry};
use tuber_lib::{check_name, check_reason, tag, BuriedFilter, Job, PutResult, Reserved, TuberClient};

mod put_batch;
mod schedule_file;

#[derive(Parser)]
#[command(name = "tuber-cli", version, about = "CLI for tuber/beanstalkd job queue")]
struct Cli {
    /// Server address: [host][:port], unix:<path>, or
    /// http[s]://host[:port][/path] for tuber's --http-port or a proxy in
    /// front of it [default: $TUBER_URL, $TUBER_ADDR, $BEANSTALKD_URL, then
    /// localhost:11300]
    #[arg(short, long, global = true, value_name = "ADDR")]
    addr: Option<String>,

    /// Output format
    #[arg(short, long, global = true, default_value = "json")]
    format: OutputFormat,

    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, clap::ValueEnum)]
enum OutputFormat {
    Json,
    Text,
}

/// A state whose jobs can be listed. It has to be given, as it does to tuber,
/// so that another can be added.
#[derive(Clone, Copy, clap::ValueEnum)]
enum ListedState {
    Buried,
}

#[derive(Subcommand)]
enum Command {
    /// Show server statistics
    Stats,

    /// List all tubes
    ListTubes,

    /// Show statistics for a specific tube
    StatsTube {
        /// Tube name
        name: String,
    },

    /// Put a job into a tube
    Put {
        /// Job body (reads from stdin if not provided). Bytes, as given: it
        /// need not be text.
        body: Option<std::ffi::OsString>,

        /// Tube to use (default: "default")
        #[arg(long, default_value = "default")]
        tube: String,

        /// Job priority (0 is highest; the default is tuber-ruby's)
        #[arg(long, default_value_t = schedule_file::DEFAULT_PRI)]
        priority: u32,

        /// Delay in seconds before job becomes ready
        #[arg(long, default_value_t = schedule_file::DEFAULT_DELAY)]
        delay: u32,

        /// Time-to-run in seconds
        #[arg(long, default_value_t = schedule_file::DEFAULT_TTR)]
        ttr: u32,

        /// Idempotency key: drop the put if a live job with this key exists in
        /// the tube. Letters, digits and - + / ; . $ _ ( ): no colon, which
        /// tuber would read as the start of a TTL.
        #[arg(long)]
        idempotent: Option<String>,

        /// Seconds the --idempotent key stays reserved (default: job lifetime)
        #[arg(long, requires = "idempotent")]
        idempotent_ttl: Option<u32>,

        /// Add the job to a named group (for fan-out/fan-in)
        #[arg(long)]
        group: Option<String>,

        /// Hold the job until the named group completes
        #[arg(long)]
        after: Option<String>,

        /// Concurrency key: at most one job with this key runs at once, or N
        /// as key:N
        #[arg(long)]
        concurrency: Option<String>,
    },

    /// Put many jobs, up to 1000 a command, with put-batch (tuber 0.18.0)
    ///
    /// Each argument is a job's body, or with none, each line of stdin is,
    /// and empty lines are skipped. Every job gets the same fields and tags.
    /// Lines are sent in batches as they're read, within the server's
    /// limits, so a file piped in goes in a few commands while lines written
    /// slowly go as they come.
    ///
    /// The first job tuber refuses stops the run, and the jobs after it
    /// aren't sent: `refused` is tuber's reply, and `refused_at` the line or
    /// argument, counting from 1, that nothing from was put. A line over the
    /// server's max-job-size stops it as JOB_TOO_BIG, unsent. Against
    /// beanstalkd or a tuber without put-batch, nothing is put
    /// (UNKNOWN_COMMAND): use put for each job.
    PutBatch {
        /// Job bodies (one per line of stdin if none are given)
        bodies: Vec<std::ffi::OsString>,

        /// Tube to use (default: "default")
        #[arg(long, default_value = "default")]
        tube: String,

        /// Job priority (0 is highest; the default is tuber-ruby's)
        #[arg(long, default_value_t = schedule_file::DEFAULT_PRI)]
        priority: u32,

        /// Delay in seconds before the jobs become ready
        #[arg(long, default_value_t = schedule_file::DEFAULT_DELAY)]
        delay: u32,

        /// Time-to-run in seconds
        #[arg(long, default_value_t = schedule_file::DEFAULT_TTR)]
        ttr: u32,

        /// Add every job to a named group (for fan-out/fan-in)
        #[arg(long)]
        group: Option<String>,

        /// Hold every job until the named group completes
        #[arg(long)]
        after: Option<String>,

        /// Concurrency key the jobs share: at most one runs at once, or N as
        /// key:N
        #[arg(long)]
        concurrency: Option<String>,
    },

    /// Reserve the next available job
    Reserve {
        /// Timeout in seconds (0 = return immediately if no job)
        #[arg(long, default_value = "0")]
        timeout: u32,

        /// Tube to watch
        #[arg(long)]
        tube: Option<String>,
    },

    /// Reserve up to <count> jobs in a single command
    ReserveBatch {
        /// Maximum number of jobs to reserve (1-1000)
        count: u32,

        /// Seconds to wait for at least one job (omit or 0 = return immediately)
        #[arg(long)]
        timeout: Option<u32>,

        /// Tube to watch
        #[arg(long)]
        tube: Option<String>,
    },

    /// Delete a job by ID
    Delete {
        /// Job ID
        id: u64,
    },

    /// Kick buried or delayed jobs
    Kick {
        /// Maximum number of jobs to kick
        #[arg(default_value = "1")]
        bound: u32,

        /// Tube to use
        #[arg(long, default_value = "default")]
        tube: String,
    },

    /// Kick one specific buried or delayed job back to ready
    KickJob {
        /// Job ID
        id: u64,
    },

    /// Kick a tube's buried jobs, oldest bury first, never its delayed ones (tuber 0.31.0)
    ///
    /// With --reason, only those buried for exactly that: once a bug is fixed,
    /// the jobs it failed can be tried again and the rest left buried.
    KickBuried {
        /// Tube name
        tube: String,

        /// Maximum number of jobs to kick
        #[arg(default_value = "1")]
        count: u32,

        /// Only jobs buried for this reason, as list-jobs shows it
        #[arg(long)]
        reason: Option<String>,
    },

    /// List a tube's buried jobs: when, why, and each job's counts (tuber 0.31.0)
    ///
    /// Oldest bury first, and without the jobs' bodies: `peek <id>` gives one.
    /// It lists up to 1000 at once. For the next page, give the last job's
    /// buried_at as --after, until a page is empty.
    ListJobs {
        /// Tube name
        tube: String,

        /// The state to list. buried is the only one tuber lists.
        state: ListedState,

        /// The most jobs to list
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=MAX_LIST_JOBS as i64))]
        limit: Option<u32>,

        /// Only jobs buried after this time, such as 2026-12-15T14:00:00Z
        #[arg(long, value_name = "TIME")]
        after: Option<String>,

        /// Only jobs buried for this reason, such as Net::ReadTimeout
        #[arg(long)]
        reason: Option<String>,
    },

    /// Reserve one specific job by ID, ignoring tube and watch list
    ReserveJob {
        /// Job ID
        id: u64,
    },

    /// Enter drain mode: reject new puts, let in-flight work finish
    Drain,

    /// Leave drain mode and resume accepting puts
    Undrain,

    /// Peek at a job by ID
    Peek {
        /// Job ID
        id: u64,
    },

    /// Peek at the next ready job in a tube.
    ///
    /// Stateless: --tube is required (no implicit "use" state from prior commands).
    PeekReady {
        /// Tube to use
        #[arg(long, default_value = "default")]
        tube: String,
    },

    /// Peek at the next buried job in a tube
    PeekBuried {
        /// Tube to use
        #[arg(long, default_value = "default")]
        tube: String,
    },

    /// Peek at the next delayed job in a tube
    PeekDelayed {
        /// Tube to use
        #[arg(long, default_value = "default")]
        tube: String,
    },

    /// Show statistics for a job
    StatsJob {
        /// Job ID
        id: u64,
    },

    /// Show statistics for a job group
    StatsGroup {
        /// Group name
        name: String,
    },

    /// List the unfinished job groups (tuber 0.23.0)
    ListGroups,

    /// Show a concurrency key's limit, and its reserved and ready jobs (tuber 0.22.0)
    StatsCon {
        /// Concurrency key
        key: String,
    },

    /// List the concurrency keys with settings in the server (tuber 0.22.0)
    ///
    /// Only those: a key that jobs name isn't listed until con-set gives it a
    /// limit or interval, though stats-con shows it.
    ListCons,

    /// Show a rate key's interval and ready jobs (tuber 0.24.0)
    StatsRate {
        /// Rate key
        key: String,
    },

    /// List the rate keys with an interval (tuber 0.24.0)
    ListRates,

    /// Show the job an idempotency key names in a tube (tuber 0.23.0)
    ///
    /// Its state is "deleted" while the key's TTL outlasts the job. Exits 3,
    /// NOT_FOUND, when a put with the key would queue a new job.
    StatsIdp {
        /// Tube name
        tube: String,

        /// Idempotency key
        key: String,
    },

    /// Delete all jobs in a tube
    FlushTube {
        /// Tube name
        tube: String,
    },

    /// Delete all buried jobs in a tube (ready/delayed/reserved untouched)
    FlushBuried {
        /// Tube name
        tube: String,
    },

    /// Delete multiple jobs by ID
    DeleteBatch {
        /// Job IDs
        #[arg(required = true)]
        ids: Vec<u64>,
    },

    /// Pause a tube for a number of seconds
    Pause {
        /// Tube name
        tube: String,

        /// Pause duration in seconds
        #[arg(long)]
        delay: u32,
    },

    /// List recurring schedule entries, as owner and name
    ListSchedules {
        /// Only this owner's entries
        #[arg(long)]
        owner: Option<String>,
    },

    /// Show one schedule entry: its spec, next fires, last result and counters
    StatsSchedule {
        /// The app that owns the entry
        owner: String,

        /// Entry name
        name: String,
    },

    /// Replace an owner's whole recurring schedule with the entries in a file.
    ///
    /// The file is a JSON array of entries (see README). On success the
    /// owner's entries are exactly those: any it had that the file leaves
    /// out are deleted, so always sync the complete set. If tuber refuses
    /// one entry, nothing changes and the previous schedule keeps running.
    ScheduleSync {
        /// The app's name for its set of entries
        owner: String,

        /// JSON file of entries, or - for stdin
        file: String,

        /// Allow an empty file, which deletes every entry the owner has
        #[arg(long)]
        allow_empty: bool,
    },
}

/// Exit codes, one per kind of outcome, so a script can tell "no such job"
/// from "no server". Clap's own usage errors exit 2 as well.
mod exit {
    pub const OTHER: u8 = 1;
    /// Bad arguments, refused before anything was sent.
    pub const USAGE: u8 = 2;
    /// `NOT_FOUND`, or a `delete-batch` id that was.
    pub const NOT_FOUND: u8 = 3;
    /// A reserve that got no job: `TIMED_OUT` or `DEADLINE_SOON`.
    pub const NO_JOB: u8 = 4;
    /// Tuber refused the command: `DRAINING`, `OUT_OF_MEMORY`, a schedule
    /// entry, …
    pub const REFUSED: u8 = 5;
    /// No server, or it stopped answering or made no sense.
    pub const UNREACHABLE: u8 = 6;
}

/// A failure the CLI itself decides on, rather than one the client reports.
#[derive(Debug)]
enum Failure {
    /// A reserve that got no job, with tuber's reply.
    NoJob(&'static str),
    /// Arguments that can't be acted on.
    Usage(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Failure::NoJob(reply) => reply,
            Failure::Usage(msg) => msg,
        })
    }
}

impl std::error::Error for Failure {}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let format = cli.format.clone();
    match run(cli).await {
        Ok(code) => code,
        Err(err) => report(&format, &err),
    }
}

/// Report `err` on stderr, as JSON or a line of text, and return its exit
/// code. Never a backtrace: the message is the whole story.
fn report(format: &OutputFormat, err: &anyhow::Error) -> ExitCode {
    let (error, code) = classify(err);
    let message = format!("{err:#}");
    let line = match format {
        OutputFormat::Json => serde_json::json!({ "error": error, "message": message }).to_string(),
        OutputFormat::Text => format!("Error: {message}"),
    };
    // Nothing more to do if stderr is gone too.
    let _ = writeln!(std::io::stderr().lock(), "{line}");
    ExitCode::from(code)
}

/// The `error` word a failure reports, and its exit code: tuber's own reply
/// where there is one, so it reads as it does in tuber's docs.
fn classify(err: &anyhow::Error) -> (&str, u8) {
    use tuber_lib::Error as E;
    if let Some(failure) = err.downcast_ref::<Failure>() {
        return match failure {
            Failure::NoJob(reply) => (reply, exit::NO_JOB),
            Failure::Usage(_) => ("INVALID_INPUT", exit::USAGE),
        };
    }
    let Some(err) = err.downcast_ref::<E>() else {
        return ("ERROR", exit::OTHER);
    };
    if let Some(reply) = err.reply() {
        let code = match err {
            E::NotFound => exit::NOT_FOUND,
            E::DeadlineSoon => exit::NO_JOB,
            _ => exit::REFUSED,
        };
        return (reply, code);
    }
    match err {
        E::InvalidInput(_) => ("INVALID_INPUT", exit::USAGE),
        E::Io(_) => ("UNREACHABLE", exit::UNREACHABLE),
        E::Timeout => ("NO_REPLY", exit::UNREACHABLE),
        E::NotUpgraded { .. } => ("NOT_UPGRADED", exit::UNREACHABLE),
        E::WrongPort(_) => ("WRONG_PORT", exit::UNREACHABLE),
        E::Protocol(_) | E::Closed => ("PROTOCOL_ERROR", exit::UNREACHABLE),
        E::ScheduleSync(e) => (&e.status, exit::REFUSED),
        _ => ("ERROR", exit::OTHER),
    }
}

/// What a command sends beyond its arguments, built and checked before
/// connecting. A put's body is read after: from stdin it may be a long time
/// coming, and with no server up the put should fail at once.
enum Input {
    None,
    Put { tags: Vec<String> },
    Sync(Vec<ScheduleEntry>),
}

/// Refuse here what would be refused anyway, before connecting: a bad
/// argument then exits 2 whether a server is up or not, and sends nothing,
/// not even a `use`. The client checks each name again as it sends it, so a
/// command missing here is still refused, only after connecting.
fn prepare(command: &Command) -> anyhow::Result<Input> {
    match command {
        Command::StatsTube { name: tube }
        | Command::Kick { tube, .. }
        | Command::PeekReady { tube }
        | Command::PeekBuried { tube }
        | Command::PeekDelayed { tube }
        | Command::FlushTube { tube }
        | Command::FlushBuried { tube }
        | Command::Pause { tube, .. }
        | Command::Reserve { tube: Some(tube), .. }
        | Command::ReserveBatch { tube: Some(tube), .. } => check_name("tube name", tube)?,
        Command::KickBuried { tube, reason, .. } | Command::ListJobs { tube, reason, .. } => {
            check_name("tube name", tube)?;
            reason.as_deref().map_or(Ok(()), check_reason)?;
        }
        Command::StatsGroup { name } => check_name("group name", name)?,
        Command::StatsCon { key } => check_name("concurrency key", key)?,
        Command::StatsRate { key } => check_name("rate key", key)?,
        Command::StatsIdp { tube, key } => {
            check_name("tube name", tube)?;
            check_name("idempotency key", key)?;
        }
        Command::ListSchedules { owner: Some(owner) } => check_name("schedule owner", owner)?,
        Command::StatsSchedule { owner, name } => {
            check_name("schedule owner", owner)?;
            check_name("schedule name", name)?;
        }
        Command::Put { tube, idempotent, idempotent_ttl, group, after, concurrency, .. } => {
            check_name("tube name", tube)?;
            let mut tags = Vec::new();
            if let Some(key) = idempotent {
                tags.push(match idempotent_ttl {
                    Some(ttl) => tag::idp_for(key, *ttl)?,
                    None => tag::idp(key)?,
                });
            }
            tags.extend(group_tags(group, after, concurrency)?);
            return Ok(Input::Put { tags });
        }
        // No --idempotent: one key on every job would put the first and
        // dedup the rest against it.
        Command::PutBatch { tube, group, after, concurrency, .. } => {
            check_name("tube name", tube)?;
            return Ok(Input::Put { tags: group_tags(group, after, concurrency)? });
        }
        Command::ScheduleSync { owner, file, allow_empty } => {
            let json = if file == "-" {
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                buf
            } else {
                std::fs::read_to_string(file).with_context(|| format!("reading {file}"))?
            };
            let entries = schedule_file::parse(&json)?;
            if entries.is_empty() && !*allow_empty {
                let source = if file == "-" { "stdin" } else { file.as_str() };
                return Err(Failure::Usage(format!(
                    "{source} has no entries, and syncing none removes all of {owner}'s \
                     schedules; pass --allow-empty if that's meant"
                ))
                .into());
            }
            validate_sync(owner, &entries, *allow_empty)?;
            return Ok(Input::Sync(entries));
        }
        _ => {}
    }
    Ok(Input::None)
}

/// The `grp:`, `aft:` and `con:` tags of `--group`, `--after` and
/// `--concurrency`, which put and put-batch share.
fn group_tags(
    group: &Option<String>,
    after: &Option<String>,
    concurrency: &Option<String>,
) -> anyhow::Result<Vec<String>> {
    let mut tags = Vec::new();
    if let Some(g) = group {
        tags.push(tag::group(g)?);
    }
    if let Some(a) = after {
        tags.push(tag::after(a)?);
    }
    if let Some(c) = concurrency {
        tags.push(match c.rsplit_once(':') {
            Some((key, limit)) => {
                let limit = limit.parse().map_err(|_| {
                    Failure::Usage(format!("--concurrency {c}: the limit after the colon must be a number"))
                })?;
                tag::concurrency_limit(key, limit)?
            }
            None => tag::concurrency(c)?,
        });
    }
    Ok(tags)
}

async fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    let input = prepare(&cli.command)?;
    let addr = tuber_lib::server_addr(cli.addr.as_deref());
    let mut client = TuberClient::connect(&addr).await?;

    match cli.command {
        Command::Stats => {
            let stats = client.stats().await?;
            output(&cli.format, &stats)?;
        }

        Command::ListTubes => {
            let tubes = client.list_tubes().await?;
            output(&cli.format, &tubes)?;
        }

        Command::StatsTube { name } => {
            let stats = client.stats_tube(&name).await?;
            output(&cli.format, &stats)?;
        }

        Command::Put { body, tube, priority, delay, ttr, .. } => {
            let Input::Put { tags } = input else { unreachable!("prepare builds a put's tags") };
            client.use_tube(&tube).await?;
            let data = match body {
                // On Unix these are the argument's own bytes.
                Some(b) => b.into_encoded_bytes(),
                None => {
                    let mut buf = Vec::new();
                    std::io::stdin().read_to_end(&mut buf)?;
                    buf
                }
            };
            let res = client.put_tagged(priority, delay, ttr, &data, &tags).await?;
            // A dedup against a buried job is still not a failure, but that
            // job failed, and from a cron job that throws stdout away, this is
            // all that says so. Tuber after 0.31.0 kicks it. An older one
            // leaves it BURIED, as a newer one does if its body can't be read,
            // and then the put's work is dropped.
            match res.existing_state.as_deref() {
                Some("KICKED") => eprintln!(
                    "warning: idempotency key matched buried job {}, and kicked it; \
                     it will run again, with the body it had",
                    res.id
                ),
                Some("BURIED") => eprintln!(
                    "warning: idempotency key matched buried job {}; nothing was \
                     queued, and nothing will run until it is kicked or deleted",
                    res.id
                ),
                _ => {}
            }
            output(&cli.format, &put_json(&res))?;
        }

        Command::PutBatch { bodies, tube, priority, delay, ttr, .. } => {
            let Input::Put { tags } = input else { unreachable!("prepare builds a put's tags") };
            // Before reading stdin, so a server without put-batch fails at once.
            let Some(limits) = client.put_batch_limits().await? else {
                return Err(anyhow::Error::new(tuber_lib::Error::UnknownCommand)
                    .context("the server has no put-batch (beanstalkd, or tuber before 0.18.0): use put"));
            };
            client.use_tube(&tube).await?;
            let mut bodies = match bodies.is_empty() {
                true => put_batch::Bodies::stdin(),
                false => put_batch::Bodies::args(bodies),
            };
            let fields = put_batch::Fields { priority, delay, ttr, tags: &tags };
            let ran = put_batch::run(&mut client, &mut bodies, limits, &fields).await;

            let jobs: Vec<_> = ran.put.iter().map(put_json).collect();
            let mut json = serde_json::json!({ "put": jobs.len(), "jobs": jobs });
            if let Some((at, err)) = &ran.refused {
                json["refused"] = err.reply().unwrap_or("ERROR").into();
                json["refused_at"] = (*at).into();
            }
            // What went in is reported even when the run failed part way:
            // without it, a retry couldn't tell which jobs not to send again.
            output(&cli.format, &json)?;
            if let Some(err) = ran.failed {
                return Err(err);
            }
            if ran.refused.is_some() {
                return Ok(ExitCode::from(exit::REFUSED));
            }
        }

        Command::Reserve { timeout, tube } => {
            if let Some(tube) = tube {
                client.watch_only(&tube).await?;
            }
            match client.reserve_with_timeout(timeout).await? {
                Reserved::Job(job) => output(&cli.format, &job_json(&job))?,
                Reserved::TimedOut => return Err(Failure::NoJob("TIMED_OUT").into()),
                Reserved::DeadlineSoon => return Err(Failure::NoJob("DEADLINE_SOON").into()),
            }
        }

        Command::ReserveBatch { count, timeout, tube } => {
            if let Some(tube) = tube {
                client.watch_only(&tube).await?;
            }
            let jobs = client.reserve_batch(count, timeout).await?;
            let jobs: Vec<_> = jobs.iter().map(job_json).collect();
            output(&cli.format, &serde_json::json!({ "reserved": jobs.len(), "jobs": jobs }))?;
        }

        Command::Delete { id } => {
            client.delete(id).await?;
            output(&cli.format, &serde_json::json!({ "status": "deleted", "id": id }))?;
        }

        Command::Kick { bound, tube } => {
            client.use_tube(&tube).await?;
            let count = client.kick(bound).await?;
            output(&cli.format, &serde_json::json!({ "kicked": count }))?;
        }

        Command::KickJob { id } => {
            client.kick_job(id).await?;
            output(&cli.format, &serde_json::json!({ "status": "kicked", "id": id }))?;
        }

        Command::KickBuried { tube, count, reason } => {
            let kicked = client.kick_buried(&tube, count, reason.as_deref()).await?;
            output(&cli.format, &serde_json::json!({ "kicked": kicked, "tube": tube }))?;
        }

        Command::ListJobs { tube, state: ListedState::Buried, limit, after, reason } => {
            let filter = BuriedFilter { limit, after: after.as_deref(), reason: reason.as_deref() };
            let jobs = match client.list_buried(&tube, &filter).await {
                // The time is all of the command that isn't checked here.
                Err(e @ tuber_lib::Error::BadFormat) if after.is_some() => {
                    return Err(anyhow::Error::new(e)
                        .context("--after takes a time with a zone, such as 2026-12-15T14:00:00Z"));
                }
                jobs => jobs?,
            };
            output(&cli.format, &jobs)?;
            // A page cut short by --limit is what was asked for. One cut short
            // by the server looks like the whole list.
            if let (None, Some(last), true) = (limit, jobs.last(), jobs.len() >= MAX_LIST_JOBS as usize) {
                eprintln!(
                    "warning: {} jobs is the most tuber lists at once, so there may be more; \
                     for those, add --after {}",
                    jobs.len(),
                    last.buried_at
                );
            }
        }

        Command::ReserveJob { id } => {
            let job = client.reserve_job(id).await?;
            output(&cli.format, &job_json(&job))?;
        }

        Command::Drain => {
            client.drain().await?;
            output(&cli.format, &serde_json::json!({ "status": "draining" }))?;
        }

        Command::Undrain => {
            client.undrain().await?;
            output(&cli.format, &serde_json::json!({ "status": "not_draining" }))?;
        }

        Command::Peek { id } => {
            let job = client.peek(id).await?;
            output(&cli.format, &job_json(&job))?;
        }

        Command::PeekReady { tube } => {
            client.use_tube(&tube).await?;
            let job = client.peek_ready().await?;
            output(&cli.format, &job_json(&job))?;
        }

        Command::PeekBuried { tube } => {
            client.use_tube(&tube).await?;
            let job = client.peek_buried().await?;
            output(&cli.format, &job_json(&job))?;
        }

        Command::PeekDelayed { tube } => {
            client.use_tube(&tube).await?;
            let job = client.peek_delayed().await?;
            output(&cli.format, &job_json(&job))?;
        }

        Command::StatsJob { id } => {
            let stats = client.stats_job(id).await?;
            output(&cli.format, &stats)?;
        }

        Command::StatsGroup { name } => {
            let stats = client.stats_group(&name).await?;
            output(&cli.format, &stats)?;
        }

        Command::ListGroups => {
            let groups = client.list_groups().await?;
            output(&cli.format, &groups)?;
        }

        Command::StatsCon { key } => {
            let stats = client.stats_con(&key).await?;
            output(&cli.format, &stats)?;
        }

        Command::ListCons => {
            let keys = client.list_cons().await?;
            output(&cli.format, &keys)?;
        }

        Command::StatsRate { key } => {
            let stats = client.stats_rate(&key).await?;
            output(&cli.format, &stats)?;
        }

        Command::ListRates => {
            let keys = client.list_rates().await?;
            output(&cli.format, &keys)?;
        }

        Command::StatsIdp { tube, key } => {
            let stats = client.stats_idp(&tube, &key).await?;
            output(&cli.format, &stats)?;
        }

        Command::FlushTube { tube } => {
            let count = client.flush_tube(&tube).await?;
            output(&cli.format, &serde_json::json!({ "flushed": count, "tube": tube }))?;
        }

        Command::FlushBuried { tube } => {
            let count = client.flush_buried(&tube).await?;
            output(&cli.format, &serde_json::json!({ "flushed": count, "tube": tube }))?;
        }

        Command::DeleteBatch { ids } => {
            let (deleted, not_found) = client.delete_batch(&ids).await?;
            output(&cli.format, &serde_json::json!({ "deleted": deleted, "not_found": not_found }))?;
            if not_found > 0 {
                return Ok(ExitCode::from(exit::NOT_FOUND));
            }
        }

        Command::Pause { tube, delay } => {
            client.pause_tube(&tube, delay).await?;
            output(&cli.format, &serde_json::json!({ "status": "paused", "tube": tube, "delay": delay }))?;
        }

        Command::ListSchedules { owner } => {
            let entries = client.list_schedules(owner.as_deref()).await?;
            let entries: Vec<_> = entries
                .into_iter()
                .map(|(owner, name)| serde_json::json!({ "owner": owner, "name": name }))
                .collect();
            output(&cli.format, &entries)?;
        }

        Command::StatsSchedule { owner, name } => {
            let stats = client.stats_schedule(&owner, &name).await?;
            output(&cli.format, &stats)?;
        }

        Command::ScheduleSync { owner, allow_empty, .. } => {
            let Input::Sync(entries) = input else { unreachable!("prepare reads a sync's entries") };
            let result = client.sync_schedules(&owner, &entries, allow_empty).await?;
            output(
                &cli.format,
                &serde_json::json!({
                    "owner": owner,
                    "added": result.added,
                    "changed": result.changed,
                    "removed": result.removed,
                    "unchanged": result.unchanged,
                }),
            )?;
        }
    }

    Ok(ExitCode::SUCCESS)
}

/// A put's outcome as JSON: the job's id, and what else the reply said.
fn put_json(res: &PutResult) -> serde_json::Value {
    let mut json = serde_json::json!({ "id": res.id });
    // idp: key matched -- nothing was enqueued, id is the existing job.
    if let Some(state) = &res.existing_state {
        json["duplicate"] = true.into();
        json["state"] = state.as_str().into();
    }
    if let Some(pri) = res.raised_pri {
        json["raised_pri"] = pri.into();
    }
    // beanstalkd out of memory: queued, but buried until kicked.
    if res.buried {
        json["buried"] = true.into();
    }
    json
}

/// A job as JSON: its body as a string when it is UTF-8, and otherwise as
/// `body_base64`, since a JSON string can't hold arbitrary bytes.
fn job_json(job: &Job) -> serde_json::Value {
    match job.body_str() {
        Some(body) => serde_json::json!({ "id": job.id, "body": body }),
        None => serde_json::json!({ "id": job.id, "body_base64": base64(&job.body) }),
    }
}

/// Standard base64, padded (RFC 4648 §4).
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, &b)| n | (b as u32) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn output(format: &OutputFormat, value: &impl serde::Serialize) -> anyhow::Result<()> {
    let mut out = std::io::stdout().lock();
    let written = match format {
        OutputFormat::Json => writeln!(out, "{}", serde_json::to_string_pretty(value)?),
        OutputFormat::Text => {
            // Render as compact JSON for text mode — structured types get pretty-printed
            let v = serde_json::to_value(value)?;
            print_text(&mut out, &v, 0)
        }
    }
    .and_then(|()| out.flush());
    match written {
        // The reader went away (`tuber-cli … | head`). The command itself has
        // already run, so this ends the output, not the command: callers like
        // delete-batch still choose the exit status.
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        other => Ok(other?),
    }
}

fn print_text(
    out: &mut impl Write,
    value: &serde_json::Value,
    indent: usize,
) -> std::io::Result<()> {
    let pad = " ".repeat(indent);
    match value {
        serde_json::Value::Object(map) => {
            let mut fields: Vec<_> = map.iter().collect();
            // Seconds, as a stat's `within` counts have: 5 comes before 10.
            fields.sort_by(|(a, _), (b, _)| match (a.parse::<f64>(), b.parse::<f64>()) {
                (Ok(a), Ok(b)) => a.total_cmp(&b),
                _ => a.cmp(b),
            });
            for (k, v) in fields {
                match v {
                    serde_json::Value::Object(_) | serde_json::Value::Array(_) => {
                        writeln!(out, "{pad}{k}:")?;
                        print_text(out, v, indent + 2)?;
                    }
                    _ => writeln!(out, "{pad}{k}: {}", format_value(v))?,
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                match item {
                    serde_json::Value::Object(_) | serde_json::Value::Array(_) => {
                        writeln!(out, "{pad}-")?;
                        print_text(out, item, indent + 2)?;
                    }
                    _ => writeln!(out, "{pad}- {}", format_value(item))?,
                }
            }
        }
        _ => writeln!(out, "{pad}{}", format_value(value))?,
    }
    Ok(())
}

fn format_value(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Null => "null".to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::base64;

    #[test]
    fn base64_matches_rfc_4648() {
        for (raw, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(raw.as_bytes()), encoded, "{raw:?}");
        }
        assert_eq!(base64(b"\xff\x00a"), "/wBh");
    }
}
