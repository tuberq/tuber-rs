use crate::addr::{Addr, HttpAddr};
use crate::error::{Error, Result};
use crate::http;
use crate::model::{BuriedJob, ConStats, GroupStats, IdpStats, JobStats, RateStats, ServerStats, Snapshot, TubeStats};
use crate::name::{check_name, check_reason, check_tag};
use crate::parse::parse_yaml_list;
use crate::schedule::{self, ScheduleEntry, ScheduleStats, ScheduleSyncError, SyncResult};
use std::future::Future;
use std::io;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

/// How long [`TuberClient::connect`] waits to connect, and then for each reply.
/// A reserve that asks the server to wait gets that long on top.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Outcome of a `put`. When `existing_state` is `Some`, an `idp:` key matched
/// a job that was already there: no job was added, `id` is that job's id, and
/// the state is where it currently sits (`READY`, `BURIED`, `DELETED`, …).
/// `KICKED` (tuber after 0.31.0) means it was buried and this put kicked it, so
/// it runs again, with its own body.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PutResult {
    pub id: u64,
    pub existing_state: Option<String>,
    /// When an `idp:` key matched a job less urgent than this put: that job's
    /// priority, raised to this put's. `None` when nothing was raised.
    pub raised_pri: Option<u32>,
    /// The server buried the new job on arrival, as beanstalkd does when it
    /// is out of memory (`BURIED <id>`). The job exists, and runs once kicked.
    pub buried: bool,
}

impl PutResult {
    /// True when the put was deduplicated against an existing job.
    pub fn is_duplicate(&self) -> bool {
        self.existing_state.is_some()
    }
}

/// One job of a [`put_batch`](TuberClient::put_batch): what a
/// [`put_tagged`](TuberClient::put_tagged) takes. Each job carries its own,
/// as on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchJob<'a> {
    pub priority: u32,
    pub delay: u32,
    pub ttr: u32,
    pub body: &'a [u8],
    /// Extension tags, as [`put_tagged`](TuberClient::put_tagged) takes them.
    pub tags: &'a [String],
}

impl BatchJob<'_> {
    /// `<pri> <delay> <ttr> <bytes> [tags]`: a `put` line without its verb
    /// or CRLF.
    fn line(&self) -> String {
        let mut line = format!("{} {} {} {}", self.priority, self.delay, self.ttr, self.body.len());
        for tag in self.tags {
            line.push(' ');
            line.push_str(tag);
        }
        line
    }

    /// What this job adds to a `put-batch` frame: its line, its body and both
    /// CRLFs. Measured against [`PutBatchLimits::frame_bytes`].
    pub fn frame_len(&self) -> usize {
        self.line().len() + self.body.len() + 4
    }
}

/// What one `put-batch` may hold, from the server's `stats`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PutBatchLimits {
    /// Most jobs in one batch: `max-put-batch`.
    pub jobs: usize,
    /// Largest frame, every job's [`frame_len`](BatchJob::frame_len)
    /// together: `max-put-batch-bytes`.
    pub frame_bytes: usize,
    /// Largest body: `max-job-size`. A batch holding a bigger one is refused
    /// whole, with [`Error::JobTooBig`].
    pub body_bytes: usize,
}

/// What a [`put_batch`](TuberClient::put_batch) did. The server tries the
/// jobs in order and stops at the first it refuses, so what got in is always
/// the batch's first jobs.
#[derive(Debug)]
#[non_exhaustive]
pub struct PutBatch {
    /// One result per job put, in order: the batch's first `put.len()` jobs.
    pub put: Vec<PutResult>,
    /// Why job `put.len()` was refused (`OutOfMemory`, `Draining`, …), if
    /// one was. The jobs after it weren't tried.
    pub refused: Option<Error>,
}

/// Parse a `put` reply. `INSERTED <id>` is a fresh insert; a trailing state
/// (`INSERTED <id> <state> [<pri>]`) means an `idp:` key matched an existing
/// job and no job was added. `BURIED <id>` is a fresh insert buried on
/// arrival. `None` for any other reply.
fn parse_inserted(line: &str) -> Option<PutResult> {
    let (buried, rest) = match line.split_once(' ')? {
        ("INSERTED", rest) => (false, rest),
        ("BURIED", rest) => (true, rest),
        _ => return None,
    };
    let mut fields = rest.split_whitespace();
    let id: u64 = fields.next()?.parse().ok()?;
    // BURIED's trailing fields, if any, aren't a dedup's.
    let (existing_state, raised_pri) = match buried {
        true => (None, None),
        false => (fields.next().map(str::to_string), fields.next().map(str::parse).transpose().ok()?),
    };
    Some(PutResult { id, existing_state, raised_pri, buried })
}

/// A reserved or peeked job. The body is bytes, exactly as put: tuber doesn't
/// require text, so neither does this.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub id: u64,
    pub body: Vec<u8>,
}

impl Job {
    /// The body as text, if it is UTF-8.
    pub fn body_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.body).ok()
    }
}

/// What a reserve came back with. Only [`Job`](Self::Job) holds a
/// reservation; the others are answers, not failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reserved {
    Job(Job),
    /// `TIMED_OUT`: no job became ready within the timeout.
    TimedOut,
    /// `DEADLINE_SOON`: a job this connection holds is within a second of
    /// its TTR. Nothing was reserved: finish, touch or release that job first.
    DeadlineSoon,
}

impl Reserved {
    /// The job, if one was reserved.
    pub fn job(self) -> Option<Job> {
        match self {
            Self::Job(job) => Some(job),
            _ => None,
        }
    }
}

/// How `reserve` chooses among the watched tubes, for this connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReserveMode {
    /// The most urgent job across every watched tube. The default.
    Fifo,
    /// A tube chosen at random in proportion to its watch weight, then its
    /// most urgent job.
    Weighted,
    /// As `Weighted`, but sharing worker time rather than job count: each
    /// tube's weight is divided by how long its jobs take to run.
    WeightedFair,
}

impl ReserveMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Fifo => "fifo",
            Self::Weighted => "weighted",
            Self::WeightedFair => "weighted-fair",
        }
    }
}

/// The longest body a reply may announce: tuber's ceiling on a job's size,
/// which `-z` can't raise. A longer one is a protocol error rather than an
/// allocation.
const MAX_BODY: usize = 1 << 30;

/// The most commands sent in one write. A server that isn't read from stops
/// reading, so a write too big for the sockets' buffers would leave each end
/// waiting on the other.
const PIPELINE: usize = 100;

/// The most `con:` keys a snapshot asks about, and the most `rate:` keys. A
/// server holds up to 10,000 of each, too many to ask for on every poll.
const SNAPSHOT_KEYS: usize = 100;

/// The most jobs [`TuberClient::list_buried`] lists at once.
pub const MAX_LIST_JOBS: u32 = 1000;

/// Which of a tube's buried jobs to list. The default is the first
/// [`MAX_LIST_JOBS`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BuriedFilter<'a> {
    /// The most to list, 1 to [`MAX_LIST_JOBS`], which is also the default.
    pub limit: Option<u32>,
    /// Only those buried after this time, in RFC 3339 with a zone:
    /// `2026-12-15T14:00:00Z`. To page through them all, give the last job's
    /// [`buried_at`](crate::model::BuriedJob::buried_at), until a page is
    /// empty. That works even if the job has since been kicked.
    pub after: Option<&'a str>,
    /// Only those buried for exactly this reason.
    pub reason: Option<&'a str>,
}

/// The largest weight [`TuberClient::watch_weighted`] takes.
pub const MAX_WATCH_WEIGHT: u32 = 9999;

/// How long closing a connection may take. Over TLS it says goodbye first,
/// which a stuck connection never takes.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// What a connection runs over: TCP, a Unix socket, or TLS.
trait Stream: AsyncRead + AsyncWrite + Send + Sync + Unpin {}
impl<S: AsyncRead + AsyncWrite + Send + Sync + Unpin> Stream for S {}

/// Boxed, so that a [`TuberClient`] is one type whatever it runs over.
type Connection = BufReader<Box<dyn Stream>>;

fn connection(stream: impl Stream + 'static) -> Connection {
    BufReader::new(Box::new(stream))
}

/// One connection to tuber.
///
/// Errors are [`Error`]s: tuber's refusals leave the connection usable, and
/// an I/O, timeout or framing error closes it (see [`Error::is_fatal`]).
pub struct TuberClient {
    stream: Connection,
    addr: Addr,
    /// Set by a fatal error. The socket has been shut, and every call fails
    /// with [`Error::Closed`] without sending anything.
    closed: bool,
    /// How long a command may take; `None` waits as long as it takes.
    timeout: Option<Duration>,
    /// When the command in flight gives up, set as it is sent.
    deadline: Option<tokio::time::Instant>,
    /// The server's `put-batch` limits once asked: `Some(None)` for a server
    /// without it.
    batch_limits: Option<Option<PutBatchLimits>>,
}

impl TuberClient {
    /// Connect to `addr`, waiting at most [`DEFAULT_TIMEOUT`] to connect and
    /// then for each reply.
    ///
    /// `addr` is one of:
    ///
    /// - `host:port`: the queue's port
    /// - `unix:<path>`: a Unix socket
    /// - `http://host[:port][/path]`: tuber's `--http-port`, or a proxy in
    ///   front of it. The port is 80 unless given, and the path `/tuber`
    /// - `https://host[:port][/path]`: a proxy that adds TLS, port 443 unless
    ///   given. It needs this crate's `tls` feature. `SSL_CERT_FILE` names the
    ///   authorities to trust instead of the public ones
    ///
    /// [`Error::will_persist`] says whether trying again could help.
    pub async fn connect(addr: &str) -> Result<Self> {
        Self::connect_with_timeout(addr, Some(DEFAULT_TIMEOUT)).await
    }

    /// [`connect`](Self::connect), waiting at most `timeout` to connect and
    /// then for each reply; `None` waits as long as it takes.
    pub async fn connect_with_timeout(addr: &str, timeout: Option<Duration>) -> Result<Self> {
        let deadline = timeout.map(|t| tokio::time::Instant::now() + t);
        let addr = Addr::parse(addr)?;
        // The deadline covers TLS and the upgrade too.
        let stream = within(deadline, dial(&addr)).await.unwrap_or(Err(Error::Timeout))?;
        Ok(Self {
            stream,
            addr,
            closed: false,
            timeout,
            deadline: None,
            batch_limits: None,
        })
    }

    /// Change how long each later command may take; `None` waits as long as
    /// it takes. A reply that misses its deadline is [`Error::Timeout`], and
    /// closes the connection.
    pub fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.timeout = timeout;
    }

    pub async fn stats(&mut self) -> Result<ServerStats> {
        self.send_line("stats").await?;
        let body = self.read_ok_body().await?;
        Ok(ServerStats::from_yaml(&body))
    }

    pub async fn list_tubes(&mut self) -> Result<Vec<String>> {
        self.send_line("list-tubes").await?;
        let body = self.read_ok_body().await?;
        Ok(parse_yaml_list(&body))
    }

    pub async fn stats_tube(&mut self, tube: &str) -> Result<TubeStats> {
        check_name("tube name", tube)?;
        self.send_line(&format!("stats-tube {tube}")).await?;
        let body = self.read_ok_body().await?;
        Ok(TubeStats::from_yaml(&body))
    }

    /// The server's stats, its tubes', and its keys' with settings.
    ///
    /// Two round trips: one for the server and its lists, and one for
    /// everything on them, or a few more past [`PIPELINE`] of those.
    pub async fn fetch_snapshot(&mut self) -> Result<Snapshot> {
        let commands = ["stats", "list-tubes", "list-cons", "list-rates"].map(String::from);
        let mut replies = self.ask_all(&commands).await?.into_iter();
        let mut next = || replies.next().expect("a reply to each command");
        let server = ServerStats::from_yaml(&next()?);
        // A name only a laxer server would list, which this client won't
        // send, is left out.
        let names = |yaml: &str| -> Vec<String> {
            parse_yaml_list(yaml).into_iter().filter(|n| check_name("name", n).is_ok()).collect()
        };
        let tubes = names(&next()?);
        // Refused by beanstalkd, and by a tuber too old to have them.
        let mut cons = names(&next().unwrap_or_default());
        let mut rates = names(&next().unwrap_or_default());
        let mut keys_omitted = 0;
        for keys in [&mut cons, &mut rates] {
            // The server's order is a hash map's, and changes as keys come
            // and go.
            keys.sort();
            keys_omitted += keys.len().saturating_sub(SNAPSHOT_KEYS);
            keys.truncate(SNAPSHOT_KEYS);
        }

        let commands: Vec<String> = [("stats-tube", &tubes), ("stats-con", &cons), ("stats-rate", &rates)]
            .into_iter()
            .flat_map(|(command, names)| names.iter().map(move |name| format!("{command} {name}")))
            .collect();
        let mut replies = self.ask_all(&commands).await?.into_iter();
        let mut snapshot = Snapshot::new(server, Vec::new());
        for reply in replies.by_ref().take(tubes.len()) {
            match reply {
                Ok(yaml) => snapshot.tubes.push(TubeStats::from_yaml(&yaml)),
                // Emptied, and so gone, since list-tubes named it.
                Err(Error::NotFound) => {}
                Err(e) => return Err(e),
            }
        }
        // A key refused is left out whatever the reason: the tubes are what a
        // snapshot is for.
        snapshot.cons = replies.by_ref().take(cons.len()).flatten().map(|yaml| ConStats::from_yaml(&yaml)).collect();
        snapshot.rates = replies.flatten().map(|yaml| RateStats::from_yaml(&yaml)).collect();
        snapshot.keys_omitted = keys_omitted;
        // Busiest first, so a caller that takes the head of the list gets the
        // tubes worth looking at. Callers that want another order re-sort.
        snapshot.tubes.sort_by_key(|t| std::cmp::Reverse(t.total_jobs));
        Ok(snapshot)
    }

    /// Switch to a tube for subsequent put commands.
    /// Sends: `use <tube>\r\n` — expects: `USING <tube>\r\n`
    pub async fn use_tube(&mut self, tube: &str) -> Result<String> {
        check_name("tube name", tube)?;
        self.send_line(&format!("use {tube}")).await?;
        self.read_using().await
    }

    /// Put a job into the currently used tube.
    /// Sends: `put <pri> <delay> <ttr> <bytes>\r\n<data>\r\n` — expects: `INSERTED <id>\r\n`
    pub async fn put(&mut self, priority: u32, delay: u32, ttr: u32, data: &[u8]) -> Result<u64> {
        Ok(self.put_tagged(priority, delay, ttr, data, &[]).await?.id)
    }

    /// Put a job with tuber extension tags appended to the `put` line, e.g.
    /// `idp:<key>[:<ttl>]` (idempotent put), `grp:<name>` (job group),
    /// `aft:<group>` (run after a group completes), `con:<key>` (concurrency
    /// limit). Tags are passed through verbatim, but one that is empty or holds
    /// whitespace is refused before anything is sent, since it would split the
    /// line.
    ///
    /// Note on `idp:` keys — the LAST colon separates key from TTL, so
    /// `idp:series:123` means key `series` with a 123s TTL, not key
    /// `series:123`. Use dashes or dots in keys instead.
    ///
    /// Sends: `put <pri> <delay> <ttr> <bytes> [tags...]\r\n<data>\r\n`
    ///
    /// Expects `INSERTED <id>\r\n` for a fresh job, or `INSERTED <id> <state>
    /// [<pri>]\r\n` when an `idp:` key matched — in which case nothing was
    /// enqueued and the id is the *existing* job's. See [`PutResult`].
    ///
    /// [`Error::InternalError`] means the job wasn't queued, but may come back
    /// after a tuber restart: retry with an `idp:` key.
    pub async fn put_tagged(
        &mut self,
        priority: u32,
        delay: u32,
        ttr: u32,
        data: &[u8],
        tags: &[String],
    ) -> Result<PutResult> {
        let mut cmd = format!("put {} {} {} {}", priority, delay, ttr, data.len());
        for tag in tags {
            check_tag(tag)?;
            cmd.push(' ');
            cmd.push_str(tag);
        }
        cmd.push_str("\r\n");
        // One buffer, so the job goes out in one write.
        let mut frame = cmd.into_bytes();
        frame.extend_from_slice(data);
        frame.extend_from_slice(b"\r\n");
        self.send(&frame).await?;
        let line = self.read_line().await?;
        match parse_inserted(&line) {
            Some(put) => Ok(put),
            None => Err(self.refusal(line).await),
        }
    }

    /// The server's `put-batch` limits, or `None` when it has no `put-batch`:
    /// beanstalkd, or tuber before 0.18.0. Read from `stats` the first time,
    /// then remembered for the connection.
    pub async fn put_batch_limits(&mut self) -> Result<Option<PutBatchLimits>> {
        if let Some(limits) = self.batch_limits {
            return Ok(limits);
        }
        let stats = self.stats().await?;
        let limits = (stats.max_put_batch > 0).then_some(PutBatchLimits {
            jobs: stats.max_put_batch as usize,
            frame_bytes: stats.max_put_batch_bytes as usize,
            body_bytes: stats.max_job_size as usize,
        });
        self.batch_limits = Some(limits);
        Ok(limits)
    }

    /// Put `jobs` into the currently used tube with one `put-batch` command
    /// (tuber 0.18.0): one round trip, and under `--sync-interval 0` one
    /// fsync, for up to [`PutBatchLimits::jobs`] of them. They go in as if
    /// put one after another, and the server stops at the first it refuses:
    /// see [`PutBatch`].
    ///
    /// beanstalkd and older tubers would read the jobs as commands, so this
    /// asks [`put_batch_limits`](Self::put_batch_limits) first, and on a
    /// server without `put-batch` sends nothing and returns
    /// [`Error::UnknownCommand`]. A batch past the limits is
    /// [`Error::InvalidInput`], also unsent.
    ///
    /// An `Err` that is one of tuber's refusals (`BadFormat`, `JobTooBig` for
    /// a body over [`PutBatchLimits::body_bytes`], …) refused the batch whole,
    /// and nothing was put. [`Error::InternalError`] means none of the jobs
    /// will run but some may come back after a tuber restart, as for a `put`:
    /// retry with `idp:` keys.
    ///
    /// Sends: `put-batch <count> <bytes>\r\n` then per job
    /// `<pri> <delay> <ttr> <bytes> [tags...]\r\n<data>\r\n`
    ///
    /// Expects: `INSERTED_BATCH <n>\r\n` then n replies as `put`'s, the last
    /// of them a refusal when there were fewer than the jobs sent
    pub async fn put_batch(&mut self, jobs: &[BatchJob<'_>]) -> Result<PutBatch> {
        if jobs.is_empty() {
            return Err(Error::InvalidInput("put-batch needs at least one job".into()));
        }
        let mut frame = Vec::new();
        for job in jobs {
            for tag in job.tags {
                check_tag(tag)?;
            }
            frame.extend_from_slice(job.line().as_bytes());
            frame.extend_from_slice(b"\r\n");
            frame.extend_from_slice(job.body);
            frame.extend_from_slice(b"\r\n");
        }
        let Some(limits) = self.put_batch_limits().await? else {
            return Err(Error::UnknownCommand);
        };
        if jobs.len() > limits.jobs || frame.len() > limits.frame_bytes {
            return Err(Error::InvalidInput(format!(
                "a put-batch of {} jobs in {} bytes is past the server's limit of {} jobs in {} bytes",
                jobs.len(),
                frame.len(),
                limits.jobs,
                limits.frame_bytes
            )));
        }
        // One buffer, so the batch goes out in one write.
        let mut cmd = format!("put-batch {} {}\r\n", jobs.len(), frame.len()).into_bytes();
        cmd.extend_from_slice(&frame);
        self.send(&cmd).await?;

        let line = self.read_line().await?;
        let Some(n) = line.strip_prefix("INSERTED_BATCH ") else {
            return Err(self.refusal(line).await);
        };
        let n: u64 = self.parse_field(n, &line).await?;
        // Every job tried gets a reply, and the first is always tried.
        if n == 0 || n > jobs.len() as u64 {
            let msg = format!("{line:?} to a put-batch of {} jobs", jobs.len());
            return Err(self.protocol(msg).await);
        }
        let mut put = Vec::with_capacity(n as usize);
        let mut refused = None;
        for i in 1..=n {
            let reply = self.read_line().await?;
            match (parse_inserted(&reply), Error::from_reply(&reply)) {
                (Some(result), _) => put.push(result),
                // The batch stops at a refusal, so only the last can be one.
                (None, Some(e)) if i == n => refused = Some(e),
                _ => return Err(self.protocol(format!("unexpected reply {reply:?} in a put-batch")).await),
            }
        }
        if refused.is_none() && put.len() < jobs.len() {
            let msg = format!("{line:?} to a put-batch of {} jobs, none refused", jobs.len());
            return Err(self.protocol(msg).await);
        }
        Ok(PutBatch { put, refused })
    }

    /// Reserve the next job from the watched tubes, waiting as long as it
    /// takes. Only [`Reserved::DeadlineSoon`] ends the wait without a job.
    /// Sends: `reserve\r\n` — expects: `RESERVED <id> <bytes>\r\n<data>\r\n`
    pub async fn reserve(&mut self) -> Result<Reserved> {
        self.send_line("reserve").await?;
        // No deadline: the reply comes when a job does.
        self.deadline = None;
        self.read_reserved().await
    }

    /// Reserve the next job from the watched tubes, waiting up to `timeout`
    /// seconds; 0 returns at once.
    /// Sends: `reserve-with-timeout <seconds>\r\n` — expects:
    /// `RESERVED <id> <bytes>\r\n<data>\r\n`, `TIMED_OUT` or `DEADLINE_SOON`
    pub async fn reserve_with_timeout(&mut self, timeout: u32) -> Result<Reserved> {
        self.send_line(&format!("reserve-with-timeout {timeout}")).await?;
        self.wait_longer(timeout);
        self.read_reserved().await
    }

    /// Reserve one specific job by ID, regardless of tube or watch list. The
    /// job must be ready, delayed, or buried — not already reserved.
    /// Sends: `reserve-job <id>\r\n` — expects: `RESERVED <id> <bytes>\r\n<data>\r\n`
    pub async fn reserve_job(&mut self, id: u64) -> Result<Job> {
        self.send_line(&format!("reserve-job {id}")).await?;
        self.read_job_response("RESERVED").await
    }

    /// Reserve up to `count` jobs in a single command. With `timeout = Some(n)`
    /// where `n > 0`, blocks up to `n` seconds for at least one job to appear;
    /// `None` or `Some(0)` returns immediately (possibly empty). Reserves from
    /// the watch list, so use [`watch_only`](Self::watch_only) to target a tube.
    /// [`Error::DeadlineSoon`] means a job already held is about to run out of
    /// TTR: [`touch_all`](Self::touch_all), then reserve again.
    /// Sends: `reserve-batch <count> [timeout]\r\n`
    /// Expects: `RESERVED_BATCH <n>\r\n` then n × `RESERVED <id> <bytes>\r\n<data>\r\n`
    pub async fn reserve_batch(&mut self, count: u32, timeout: Option<u32>) -> Result<Vec<Job>> {
        let cmd = match timeout {
            Some(t) => format!("reserve-batch {count} {t}"),
            None => format!("reserve-batch {count}"),
        };
        self.send_line(&cmd).await?;
        self.wait_longer(timeout.unwrap_or(0));
        let line = self.read_line().await?;
        if line == "DEADLINE_SOON" {
            return Err(Error::DeadlineSoon);
        }
        let Some(n) = line.strip_prefix("RESERVED_BATCH ") else {
            return Err(self.refusal(line).await);
        };
        let n: u64 = self.parse_field(n, &line).await?;
        // tuber never sends more than were asked for. A count past that can't
        // be trusted, as a capacity least of all.
        if n > u64::from(count) {
            return Err(self.protocol(format!("{line:?}: asked for {count}")).await);
        }
        let mut jobs = Vec::new();
        for _ in 0..n {
            // Every job is read, whatever its body: one left on the wire
            // would be read as the next command's reply.
            let line = self.read_line().await?;
            jobs.push(self.read_job_body("RESERVED", &line).await?);
        }
        Ok(jobs)
    }

    /// Add a tube to the watch set for subsequent reserves.
    /// Sends: `watch <tube>\r\n` — expects: `WATCHING <count>\r\n`
    pub async fn watch(&mut self, tube: &str) -> Result<u64> {
        check_name("tube name", tube)?;
        self.send_line(&format!("watch {tube}")).await?;
        self.read_u64_response("WATCHING").await
    }

    /// Watch a tube with a weight, for the weighted [`ReserveMode`]s: a tube
    /// of weight 6 is chosen three times as often as one of weight 2. Tubes
    /// watched without one weigh 1. Weights run 1 to [`MAX_WATCH_WEIGHT`].
    /// Sends: `watch <tube> <weight>\r\n` — expects: `WATCHING <count>\r\n`
    pub async fn watch_weighted(&mut self, tube: &str, weight: u32) -> Result<u64> {
        check_name("tube name", tube)?;
        if !(1..=MAX_WATCH_WEIGHT).contains(&weight) {
            return Err(Error::InvalidInput(format!(
                "watch weight {weight} is outside 1 to {MAX_WATCH_WEIGHT}"
            )));
        }
        self.send_line(&format!("watch {tube} {weight}")).await?;
        self.read_u64_response("WATCHING").await
    }

    /// The tubes this connection watches.
    /// Sends: `list-tubes-watched\r\n` — expects: `OK <bytes>\r\n<yaml>\r\n`
    pub async fn list_tubes_watched(&mut self) -> Result<Vec<String>> {
        self.send_line("list-tubes-watched").await?;
        let body = self.read_ok_body().await?;
        Ok(parse_yaml_list(&body))
    }

    /// The tube this connection puts into.
    /// Sends: `list-tube-used\r\n` — expects: `USING <tube>\r\n`
    pub async fn list_tube_used(&mut self) -> Result<String> {
        self.send_line("list-tube-used").await?;
        self.read_using().await
    }

    /// Choose how this connection's reserves pick among its watched tubes.
    /// Sends: `reserve-mode <mode>\r\n` — expects: `RESERVE_MODE <mode>\r\n`,
    /// or `USING <mode>\r\n` from tuber 0.30.0 and others before the change
    pub async fn reserve_mode(&mut self, mode: ReserveMode) -> Result<()> {
        self.send_line(&format!("reserve-mode {}", mode.as_str())).await?;
        let line = self.read_line().await?;
        match line.strip_prefix("RESERVE_MODE ").or_else(|| line.strip_prefix("USING ")) {
            Some(set) if set == mode.as_str() => Ok(()),
            _ => Err(self.refusal(line).await),
        }
    }

    /// Remove a tube from the watch set.
    /// Sends: `ignore <tube>\r\n` — expects: `WATCHING <count>\r\n`
    /// ([`Error::NotIgnored`] if it was the last)
    pub async fn ignore(&mut self, tube: &str) -> Result<u64> {
        check_name("tube name", tube)?;
        self.send_line(&format!("ignore {tube}")).await?;
        self.read_u64_response("WATCHING").await
    }

    /// Watch only `tube` for subsequent reserves: watch it, then ignore every
    /// other tube the connection watches, `default` included. `reserve` and
    /// `reserve-batch` pull from the watch list — not the used tube — so this
    /// is how you target a specific tube for reserving.
    pub async fn watch_only(&mut self, tube: &str) -> Result<()> {
        self.watch(tube).await?;
        for other in self.list_tubes_watched().await? {
            if other != tube {
                self.ignore(&other).await?;
            }
        }
        Ok(())
    }

    /// Delete a job by ID.
    /// Sends: `delete <id>\r\n` — expects: `DELETED\r\n`
    pub async fn delete(&mut self, id: u64) -> Result<()> {
        self.send_line(&format!("delete {id}")).await?;
        self.expect_response("DELETED").await
    }

    /// Kick at most `bound` buried or delayed jobs in the currently used tube.
    /// Sends: `kick <bound>\r\n` — expects: `KICKED <count>\r\n`
    pub async fn kick(&mut self, bound: u32) -> Result<u64> {
        self.send_line(&format!("kick {bound}")).await?;
        self.read_u64_response("KICKED").await
    }

    /// Kick one specific buried or delayed job back to ready.
    /// Sends: `kick-job <id>\r\n` — expects: `KICKED\r\n`
    pub async fn kick_job(&mut self, id: u64) -> Result<()> {
        self.send_line(&format!("kick-job {id}")).await?;
        self.expect_response("KICKED").await
    }

    /// Kick at most `count` of a tube's buried jobs, oldest bury first, and
    /// with a `reason` only those buried for exactly that (tuber 0.31.0).
    /// Unlike [`kick`](Self::kick), it never kicks delayed jobs.
    /// Sends: `kick-buried <tube> <count> [reason=<name>]\r\n` — expects:
    /// `KICKED <count>\r\n`
    pub async fn kick_buried(&mut self, tube: &str, count: u32, reason: Option<&str>) -> Result<u64> {
        check_name("tube name", tube)?;
        let mut command = format!("kick-buried {tube} {count}");
        if let Some(reason) = reason {
            check_reason(reason)?;
            command.push_str(&format!(" reason={reason}"));
        }
        self.send_line(&command).await?;
        self.read_u64_response("KICKED").await
    }

    /// A tube's buried jobs, oldest bury first, up to [`MAX_LIST_JOBS`] at
    /// once (tuber 0.31.0). A tube that doesn't exist has none.
    /// [`Error::BadFormat`] means `filter.after` isn't a time tuber can read:
    /// the rest is checked here.
    /// Sends: `list-jobs <tube> buried [limit=<n>] [after=<time>] [reason=<name>]\r\n`
    /// — expects: `OK <bytes>\r\n<yaml>\r\n`
    pub async fn list_buried(&mut self, tube: &str, filter: &BuriedFilter<'_>) -> Result<Vec<BuriedJob>> {
        check_name("tube name", tube)?;
        let mut command = format!("list-jobs {tube} buried");
        if let Some(limit) = filter.limit {
            if !(1..=MAX_LIST_JOBS).contains(&limit) {
                return Err(Error::InvalidInput(format!("can't list {limit} jobs: it's 1 to {MAX_LIST_JOBS} at once")));
            }
            command.push_str(&format!(" limit={limit}"));
        }
        if let Some(after) = filter.after {
            if after.is_empty() || !after.bytes().all(|b| b.is_ascii_graphic()) {
                return Err(Error::InvalidInput(format!("invalid time {after:?}")));
            }
            command.push_str(&format!(" after={after}"));
        }
        if let Some(reason) = filter.reason {
            check_reason(reason)?;
            command.push_str(&format!(" reason={reason}"));
        }
        self.send_line(&command).await?;
        let body = self.read_ok_body().await?;
        let mut jobs = Vec::new();
        for line in parse_yaml_list(&body) {
            match BuriedJob::from_line(&line) {
                Some(job) => jobs.push(job),
                // Skipping it would hide a job.
                None => return Err(self.protocol(format!("unexpected line in a list of jobs: {line:?}")).await),
            }
        }
        Ok(jobs)
    }

    /// Enter drain mode: new `put`s are rejected with `DRAINING` while
    /// in-flight work is allowed to finish. Server-wide and persistent until
    /// [`undrain`](Self::undrain). Also triggered by `SIGUSR1`.
    /// Sends: `drain\r\n` — expects: `DRAINING\r\n`
    pub async fn drain(&mut self) -> Result<()> {
        self.send_line("drain").await?;
        self.expect_response("DRAINING").await
    }

    /// Leave drain mode and resume accepting `put`s. Idempotent.
    /// Sends: `undrain\r\n` — expects: `NOT_DRAINING\r\n`
    pub async fn undrain(&mut self) -> Result<()> {
        self.send_line("undrain").await?;
        self.expect_response("NOT_DRAINING").await
    }

    /// Peek at a job by ID without reserving it.
    /// Sends: `peek <id>\r\n` — expects: `FOUND <id> <bytes>\r\n<data>\r\n`
    pub async fn peek(&mut self, id: u64) -> Result<Job> {
        self.send_line(&format!("peek {id}")).await?;
        self.read_job_response("FOUND").await
    }

    /// Peek at the next ready job in the currently used tube.
    pub async fn peek_ready(&mut self) -> Result<Job> {
        self.send_line("peek-ready").await?;
        self.read_job_response("FOUND").await
    }

    /// Peek at the next buried job in the currently used tube.
    pub async fn peek_buried(&mut self) -> Result<Job> {
        self.send_line("peek-buried").await?;
        self.read_job_response("FOUND").await
    }

    /// Peek at the next delayed job in the currently used tube.
    pub async fn peek_delayed(&mut self) -> Result<Job> {
        self.send_line("peek-delayed").await?;
        self.read_job_response("FOUND").await
    }

    /// Peek at a job this connection holds reserved.
    pub async fn peek_reserved(&mut self) -> Result<Job> {
        self.send_line("peek-reserved").await?;
        self.read_job_response("FOUND").await
    }

    /// Show statistics for a job by ID.
    /// Sends: `stats-job <id>\r\n` — expects: `OK <bytes>\r\n<yaml>\r\n`
    pub async fn stats_job(&mut self, id: u64) -> Result<JobStats> {
        self.send_line(&format!("stats-job {id}")).await?;
        let body = self.read_ok_body().await?;
        Ok(JobStats::from_yaml(&body))
    }

    /// Show statistics for a job group.
    /// Sends: `stats-group <name>\r\n` — expects: `OK <bytes>\r\n<yaml>\r\n`
    pub async fn stats_group(&mut self, name: &str) -> Result<GroupStats> {
        check_name("group name", name)?;
        self.send_line(&format!("stats-group {name}")).await?;
        let body = self.read_ok_body().await?;
        Ok(GroupStats::from_yaml(&body))
    }

    /// The groups with jobs not yet deleted, or `aft:` jobs waiting on them
    /// (tuber 0.23.0).
    /// Sends: `list-groups\r\n` — expects: `OK <bytes>\r\n<yaml>\r\n`
    pub async fn list_groups(&mut self) -> Result<Vec<String>> {
        self.send_line("list-groups").await?;
        let body = self.read_ok_body().await?;
        Ok(parse_yaml_list(&body))
    }

    /// A `con:` key's limit, and how many of its jobs are reserved and ready
    /// (tuber 0.22.0).
    /// Sends: `stats-con <key>\r\n` — expects: `OK <bytes>\r\n<yaml>\r\n`
    /// ([`Error::NotFound`] for a key with no settings and no jobs)
    pub async fn stats_con(&mut self, key: &str) -> Result<ConStats> {
        check_name("concurrency key", key)?;
        self.send_line(&format!("stats-con {key}")).await?;
        let body = self.read_ok_body().await?;
        Ok(ConStats::from_yaml(&body))
    }

    /// The `con:` keys with settings of their own, from `con-set` (tuber
    /// 0.22.0). A key only its jobs name isn't one, though [`stats_con`]
    /// knows it.
    /// Sends: `list-cons\r\n` — expects: `OK <bytes>\r\n<yaml>\r\n`
    ///
    /// [`stats_con`]: Self::stats_con
    pub async fn list_cons(&mut self) -> Result<Vec<String>> {
        self.send_line("list-cons").await?;
        let body = self.read_ok_body().await?;
        Ok(parse_yaml_list(&body))
    }

    /// A `rate:` key's interval, and how many of its jobs are ready (tuber
    /// 0.24.0).
    /// Sends: `stats-rate <key>\r\n` — expects: `OK <bytes>\r\n<yaml>\r\n`
    /// ([`Error::NotFound`] for a key with no interval and no jobs)
    pub async fn stats_rate(&mut self, key: &str) -> Result<RateStats> {
        check_name("rate key", key)?;
        self.send_line(&format!("stats-rate {key}")).await?;
        let body = self.read_ok_body().await?;
        Ok(RateStats::from_yaml(&body))
    }

    /// The `rate:` keys with an interval (tuber 0.24.0).
    /// Sends: `list-rates\r\n` — expects: `OK <bytes>\r\n<yaml>\r\n`
    pub async fn list_rates(&mut self) -> Result<Vec<String>> {
        self.send_line("list-rates").await?;
        let body = self.read_ok_body().await?;
        Ok(parse_yaml_list(&body))
    }

    /// The job an `idp:` key names in a tube, which a put with the key would
    /// be dropped for (tuber 0.23.0).
    /// Sends: `stats-idp <tube> <key>\r\n` — expects: `OK <bytes>\r\n<yaml>\r\n`
    /// ([`Error::NotFound`] when a put with the key would queue a job)
    pub async fn stats_idp(&mut self, tube: &str, key: &str) -> Result<IdpStats> {
        check_name("tube name", tube)?;
        check_name("idempotency key", key)?;
        self.send_line(&format!("stats-idp {tube} {key}")).await?;
        let body = self.read_ok_body().await?;
        Ok(IdpStats::from_yaml(&body))
    }

    /// Flush all jobs from a tube.
    /// Sends: `flush-tube <tube>\r\n` — expects: `FLUSHED <count>\r\n`
    pub async fn flush_tube(&mut self, tube: &str) -> Result<u64> {
        check_name("tube name", tube)?;
        self.send_line(&format!("flush-tube {tube}")).await?;
        self.read_u64_response("FLUSHED").await
    }

    /// Flush only the buried jobs from a tube; ready, delayed, and reserved
    /// jobs are left untouched.
    /// Sends: `flush-buried <tube>\r\n` — expects: `FLUSHED <count>\r\n`
    pub async fn flush_buried(&mut self, tube: &str) -> Result<u64> {
        check_name("tube name", tube)?;
        self.send_line(&format!("flush-buried {tube}")).await?;
        self.read_u64_response("FLUSHED").await
    }

    /// Delete multiple jobs in a single command.
    /// Sends: `delete-batch <id1> <id2> ...\r\n` — expects: `DELETED_BATCH <deleted> <not_found>\r\n`
    pub async fn delete_batch(&mut self, ids: &[u64]) -> Result<(u64, u64)> {
        if ids.is_empty() {
            return Err(Error::InvalidInput("delete-batch needs at least one id".into()));
        }
        let id_strs: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
        self.send_line(&format!("delete-batch {}", id_strs.join(" "))).await?;
        let line = self.read_line().await?;
        let Some(rest) = line.strip_prefix("DELETED_BATCH ") else {
            return Err(self.refusal(line).await);
        };
        match rest.split_once(' ') {
            Some((deleted, not_found)) => {
                let deleted = self.parse_field(deleted, &line).await?;
                let not_found = self.parse_field(not_found, &line).await?;
                Ok((deleted, not_found))
            }
            None => Err(self.protocol(format!("unexpected reply {line:?}")).await),
        }
    }

    /// Put a job this connection holds back in its tube, to run again, at
    /// `priority` and after `delay` seconds: how a worker gives up on a job
    /// for now without burying it. [`Error::NotFound`] if this connection
    /// doesn't hold it. [`Error::Buried`] when beanstalkd couldn't queue the
    /// job, for want of memory above all, and buried it: it runs again only
    /// once it's kicked, and this connection no longer holds it.
    /// Sends: `release <id> <pri> <delay>\r\n` — expects: `RELEASED\r\n`
    pub async fn release(&mut self, id: u64, priority: u32, delay: u32) -> Result<()> {
        self.send_line(&format!("release {id} {priority} {delay}")).await?;
        let line = self.read_line().await?;
        match line.as_str() {
            "RELEASED" => Ok(()),
            "BURIED" => Err(Error::Buried),
            _ => Err(self.refusal(line).await),
        }
    }

    /// Bury a reserved job.
    /// Sends: `bury <id> <priority>\r\n` — expects: `BURIED\r\n`
    pub async fn bury(&mut self, id: u64, priority: u32) -> Result<()> {
        self.send_line(&format!("bury {id} {priority}")).await?;
        self.expect_response("BURIED").await
    }

    /// Bury a reserved job, and say why, as one word: an error's type, say.
    /// `list_buried` and `kick_buried` can then pick out the jobs that failed
    /// the same way.
    ///
    /// Tuber before 0.31.0 and beanstalkd take no reason, so there the job is
    /// buried without it, at the cost of a second round trip. A reason that
    /// isn't one ([`check_reason`]) is refused before anything is sent, and
    /// the job is still reserved.
    /// Sends: `bury <id> <priority> reason=<name>\r\n` — expects: `BURIED\r\n`
    pub async fn bury_with_reason(&mut self, id: u64, priority: u32, reason: &str) -> Result<()> {
        check_reason(reason)?;
        self.send_line(&format!("bury {id} {priority} reason={reason}")).await?;
        match self.expect_response("BURIED").await {
            Err(Error::BadFormat) => self.bury(id, priority).await,
            buried => buried,
        }
    }

    /// Reset the TTR timer on a single reserved job.
    /// Sends: `touch <id>\r\n` — expects: `TOUCHED\r\n`
    pub async fn touch(&mut self, id: u64) -> Result<()> {
        self.send_line(&format!("touch {id}")).await?;
        self.expect_response("TOUCHED").await
    }

    /// Extend the TTR deadline of every job this connection currently holds,
    /// and return how many that was. Takes no ids — jobs already deleted,
    /// released, buried, or lost to TTR simply aren't in the reserved set.
    /// Each job keeps its own TTR; deadlines move individually.
    ///
    /// This is the heartbeat for [`reserve_batch`](Self::reserve_batch)
    /// workers: TTR starts on all N jobs at once but they're processed
    /// serially, so long batches need this or the tail expires. A count lower
    /// than expected means jobs timed out and went back to the queue — nothing
    /// else reports that.
    ///
    /// Sends: `touch-all\r\n` — expects: `TOUCHED_ALL <n>\r\n`
    pub async fn touch_all(&mut self) -> Result<u64> {
        self.send_line("touch-all").await?;
        self.read_u64_response("TOUCHED_ALL").await
    }

    /// Pause a tube for `delay` seconds.
    /// Sends: `pause-tube <tube> <delay>\r\n` — expects: `PAUSED\r\n`
    pub async fn pause_tube(&mut self, tube: &str, delay: u32) -> Result<()> {
        check_name("tube name", tube)?;
        self.send_line(&format!("pause-tube {tube} {delay}")).await?;
        self.expect_response("PAUSED").await
    }

    /// The recurring schedule entries held, as `(owner, name)` pairs: all of
    /// them, or `owner`'s.
    /// Sends: `list-schedules [<owner>]\r\n` — expects: `OK <bytes>\r\n<yaml>\r\n`
    pub async fn list_schedules(&mut self, owner: Option<&str>) -> Result<Vec<(String, String)>> {
        match owner {
            Some(owner) => {
                check_name("schedule owner", owner)?;
                self.send_line(&format!("list-schedules {owner}")).await?;
            }
            None => self.send_line("list-schedules").await?,
        }
        let body = self.read_ok_body().await?;
        Ok(parse_yaml_list(&body)
            .iter()
            .filter_map(|l| l.split_once(' '))
            .map(|(owner, name)| (owner.to_string(), name.to_string()))
            .collect())
    }

    /// One schedule entry's definition, next fires, last fire and counters.
    /// Sends: `stats-schedule <owner> <name>\r\n` — expects: `OK <bytes>\r\n<yaml>\r\n`
    /// ([`Error::NotFound`] for no such entry)
    pub async fn stats_schedule(&mut self, owner: &str, name: &str) -> Result<ScheduleStats> {
        check_name("schedule owner", owner)?;
        check_name("schedule name", name)?;
        self.send_line(&format!("stats-schedule {owner} {name}")).await?;
        let body = self.read_ok_body().await?;
        Ok(ScheduleStats::from_yaml(&body))
    }

    /// Replace `owner`'s recurring schedule with `entries`, in one step.
    ///
    /// - **Always the complete set.** On commit the owner's entries become
    ///   exactly these: one not sent is deleted.
    /// - **An empty set deletes them all**, so it is refused unless
    ///   `allow_empty` is set. An app whose config failed to load must not
    ///   wipe its schedule.
    /// - **Sync at boot, not on reconnect.** During a rolling deploy an old
    ///   process re-syncing would put back what the new release removed.
    ///
    /// Every entry is checked before anything is sent. If tuber refuses one,
    /// the sync is aborted and the error names it; the owner's previous set
    /// keeps running. If the connection drops partway, tuber discards what was
    /// staged: re-run the whole sync on a new connection, which is safe, since
    /// an identical set changes nothing. Never resume one partway.
    ///
    /// A refusal from tuber comes back as [`Error::ScheduleSync`]. Nothing
    /// changed unless its [`is_live`](ScheduleSyncError::is_live) says the
    /// commit took but couldn't be written to disk.
    ///
    /// Sends: `schedule-begin <owner>`, a `schedule-put` per entry framed like
    /// `put`, then `schedule-commit` — expects: `SYNCED <added> <changed>
    /// <removed> <unchanged>\r\n`
    pub async fn sync_schedules(
        &mut self,
        owner: &str,
        entries: &[ScheduleEntry],
        allow_empty: bool,
    ) -> Result<SyncResult> {
        schedule::validate_sync(owner, entries, allow_empty)?;

        self.send_line(&format!("schedule-begin {owner}")).await?;
        let line = self.read_line().await?;
        if line != format!("SYNCING {owner}") {
            return Err(self.sync_refusal(owner, None, line).await);
        }

        for entry in entries {
            self.send(&schedule::frame(entry)).await?;
            let line = self.read_line().await?;
            if line != "STAGED" {
                // The refusal has already doomed the commit; abort now rather
                // than leave the staged set open on a connection the caller
                // may go on using. Best effort: a connection that fails here
                // has discarded the staged set anyway, and the refusal is
                // what the caller needs to hear.
                if self.send_line("schedule-abort").await.is_ok() {
                    match self.read_line().await.as_deref() {
                        Ok("ABORTED" | "NOT_SYNCING") | Err(_) => {}
                        // Not a state this client can know the connection is in.
                        Ok(other) => _ = self.protocol(format!("{other:?} to schedule-abort")).await,
                    }
                }
                return Err(self.sync_refusal(owner, Some(&entry.name), line).await);
            }
        }

        self.send_line("schedule-commit").await?;
        let line = self.read_line().await?;
        match SyncResult::parse(&line) {
            Some(result) => Ok(result),
            None => Err(self.sync_refusal(owner, None, line).await),
        }
    }

    /// The error for a sync reply that isn't the one expected. Tuber refuses a
    /// sync in one word, which is reported against the owner and entry; any
    /// other reply, and `EXPECTED_CRLF`, closes the connection as it would for
    /// any command.
    async fn sync_refusal(&mut self, owner: &str, entry: Option<&str>, line: String) -> Error {
        let one_word = !line.is_empty() && line.bytes().all(|b| b.is_ascii_uppercase() || b == b'_');
        if !one_word || Error::from_reply(&line).is_some_and(|e| e.is_fatal()) {
            return self.refusal(line).await;
        }
        Error::ScheduleSync(ScheduleSyncError {
            owner: owner.to_string(),
            entry: entry.map(str::to_string),
            status: line,
            // The abort after a refused entry may have closed it.
            closed: self.closed,
        })
    }

    /// Expect a single-word response (e.g. "DELETED", "BURIED", "PAUSED").
    async fn expect_response(&mut self, expected: &str) -> Result<()> {
        let line = self.read_line().await?;
        if line == expected {
            Ok(())
        } else {
            Err(self.refusal(line).await)
        }
    }

    /// Read a response with a prefix and trailing u64 (e.g. "KICKED 5").
    async fn read_u64_response(&mut self, prefix: &str) -> Result<u64> {
        let line = self.read_line().await?;
        match line.strip_prefix(prefix).and_then(|s| s.strip_prefix(' ')) {
            Some(n) => self.parse_field(n, &line).await,
            None => Err(self.refusal(line).await),
        }
    }

    /// Read a reserve's reply: a job, or the reason there isn't one.
    async fn read_reserved(&mut self) -> Result<Reserved> {
        let line = self.read_line().await?;
        match line.as_str() {
            "TIMED_OUT" => Ok(Reserved::TimedOut),
            "DEADLINE_SOON" => Ok(Reserved::DeadlineSoon),
            _ => Ok(Reserved::Job(self.read_job_body("RESERVED", &line).await?)),
        }
    }

    /// Read a response with a job body (RESERVED/FOUND): `<PREFIX> <id> <bytes>\r\n<data>\r\n`
    async fn read_job_response(&mut self, prefix: &str) -> Result<Job> {
        let line = self.read_line().await?;
        self.read_job_body(prefix, &line).await
    }

    /// Read the body that `line`, a `<PREFIX> <id> <bytes>` header, announces.
    /// Any other line is the command's refusal.
    async fn read_job_body(&mut self, prefix: &str, line: &str) -> Result<Job> {
        let Some(header) = line.strip_prefix(prefix).and_then(|s| s.strip_prefix(' ')) else {
            return Err(self.refusal(line.to_string()).await);
        };
        let Some((id, bytes)) = header.split_once(' ') else {
            return Err(self.protocol(format!("unexpected reply {line:?}")).await);
        };
        let id: u64 = self.parse_field(id, line).await?;
        let bytes: usize = self.parse_field(bytes, line).await?;
        let body = self.read_body(bytes).await?;
        Ok(Job { id, body })
    }

    /// Ask for several YAML replies at once rather than waiting on each, which
    /// over a network is nearly all the time they take. Gives each command's
    /// reply or refusal, in order. Every reply is read before this returns, so
    /// a refusal leaves the connection in step.
    async fn ask_all(&mut self, commands: &[String]) -> Result<Vec<Result<String>>> {
        let mut replies = Vec::with_capacity(commands.len());
        for commands in commands.chunks(PIPELINE) {
            self.send_line(&commands.join("\r\n")).await?;
            for _ in commands {
                match self.read_ok_body().await {
                    Err(e) if e.is_fatal() => return Err(e),
                    reply => replies.push(reply),
                }
            }
        }
        Ok(replies)
    }

    async fn read_ok_body(&mut self) -> Result<String> {
        let line = self.read_line().await?;
        let Some(bytes) = line.strip_prefix("OK ") else {
            return Err(self.refusal(line).await);
        };
        let bytes: usize = self.parse_field(bytes, &line).await?;
        let body = self.read_body(bytes).await?;
        match String::from_utf8(body) {
            Ok(body) => Ok(body),
            Err(_) => Err(self.protocol("a YAML reply that isn't UTF-8".to_string()).await),
        }
    }

    /// Read a `bytes`-long body and the CRLF that must follow it. The buffer
    /// grows as the bytes arrive, so a length is never allocated on the
    /// server's word alone.
    async fn read_body(&mut self, bytes: usize) -> Result<Vec<u8>> {
        if bytes > MAX_BODY {
            return Err(self.protocol(format!("a {bytes}-byte body, past any job's size")).await);
        }
        let mut body = Vec::with_capacity(bytes.min(64 * 1024) + 2);
        let deadline = self.deadline;
        let read = {
            let mut rest = (&mut self.stream).take(bytes as u64 + 2);
            within(deadline, rest.read_to_end(&mut body)).await
        };
        if self.io(read).await? != bytes + 2 {
            return Err(self.eof("connection closed mid-body").await);
        }
        if !body.ends_with(b"\r\n") {
            return Err(self.protocol(format!("no CRLF after a {bytes}-byte body")).await);
        }
        body.truncate(bytes);
        Ok(body)
    }

    /// Read a `USING <tube>` reply, as `use` and `list-tube-used` give.
    async fn read_using(&mut self) -> Result<String> {
        let line = self.read_line().await?;
        match line.strip_prefix("USING ") {
            Some(name) => Ok(name.to_string()),
            None => Err(self.refusal(line).await),
        }
    }

    /// Parse a number out of a reply. One that doesn't parse is a reply this
    /// client can't follow, so it closes the connection.
    async fn parse_field<T: std::str::FromStr>(&mut self, field: &str, line: &str) -> Result<T> {
        match field.parse() {
            Ok(n) => Ok(n),
            Err(_) => Err(self.protocol(format!("unexpected reply {line:?}")).await),
        }
    }

    /// The error for a reply that isn't the one expected: tuber's refusal, if
    /// it is one. Any other reply may carry a body this client won't read, so
    /// it is a protocol error, and closes the connection.
    async fn refusal(&mut self, line: String) -> Error {
        match Error::from_reply(&line) {
            // EXPECTED_CRLF: tuber has closed its end.
            Some(e) if e.is_fatal() => self.close(e).await,
            Some(e) => e,
            None if line.starts_with("HTTP/") => {
                let msg = format!("{} answered {line:?}: that's an HTTP port, so give it as http://{0}", self.addr);
                self.close(Error::WrongPort(msg)).await
            }
            None => self.protocol(format!("unexpected reply {line:?}")).await,
        }
    }

    async fn protocol(&mut self, msg: String) -> Error {
        self.close(Error::Protocol(msg)).await
    }

    /// Give up on the connection after `err`: shut it, so tuber hands back
    /// any job it held, and refuse every later call.
    async fn close(&mut self, err: Error) -> Error {
        self.closed = true;
        if tokio::time::timeout(CLOSE_TIMEOUT, self.stream.shutdown()).await.is_err() {
            // Drops the socket, which closes it whatever is stuck.
            self.stream = connection(tokio::io::empty());
        }
        err
    }

    /// Send one command, already framed, and start the clock on its reply.
    async fn send(&mut self, frame: &[u8]) -> Result<()> {
        if self.closed {
            return Err(Error::Closed);
        }
        self.deadline = self.timeout.map(|t| tokio::time::Instant::now() + t);
        let sent = async {
            self.stream.write_all(frame).await?;
            self.stream.flush().await
        };
        let sent = within(self.deadline, sent).await;
        self.io(sent).await
    }

    /// The result of a read or write against the reply deadline. One that
    /// failed or missed it closes the connection.
    async fn io<T>(&mut self, outcome: Option<io::Result<T>>) -> Result<T> {
        match outcome {
            Some(Ok(v)) => Ok(v),
            Some(Err(e)) => Err(self.close(Error::Io(e)).await),
            None => Err(self.close(Error::Timeout).await),
        }
    }

    /// The connection closed before a whole reply arrived.
    async fn eof(&mut self, what: &str) -> Error {
        let eof = io::Error::new(io::ErrorKind::UnexpectedEof, what);
        self.close(Error::Io(eof)).await
    }

    /// Allow `secs` more for the reply to a command that asked the server to
    /// wait that long.
    fn wait_longer(&mut self, secs: u32) {
        self.deadline = self.deadline.map(|d| d + Duration::from_secs(secs.into()));
    }

    async fn send_line(&mut self, line: &str) -> Result<()> {
        self.send(format!("{line}\r\n").as_bytes()).await
    }

    /// Read one reply line, without its line ending.
    async fn read_line(&mut self) -> Result<String> {
        let mut line = Vec::new();
        let read = within(self.deadline, self.stream.read_until(b'\n', &mut line)).await;
        self.io(read).await?;
        if !line.ends_with(b"\n") {
            return Err(self.eof("connection closed").await);
        }
        line.pop();
        if line.ends_with(b"\r") {
            line.pop();
        }
        match String::from_utf8(line) {
            Ok(line) => Ok(line),
            Err(_) => Err(self.protocol("a reply line that isn't UTF-8".to_string()).await),
        }
    }
}

/// Connect to `addr`, up to where the protocol starts.
async fn dial(addr: &Addr) -> Result<Connection> {
    // "Connection refused" alone doesn't say by what.
    let named = |e: io::Error| Error::Io(io::Error::new(e.kind(), format!("{addr}: {e}")));
    match addr {
        Addr::Tcp(host_port) => Ok(connection(dial_tcp(host_port).await.map_err(named)?)),
        #[cfg(unix)]
        Addr::Unix(path) => Ok(connection(tokio::net::UnixStream::connect(path).await.map_err(named)?)),
        #[cfg(not(unix))]
        Addr::Unix(_) => Err(Error::InvalidInput(format!("{addr}: no Unix sockets on this system"))),
        Addr::Http(http) => {
            #[cfg(not(feature = "tls"))]
            if http.tls {
                return Err(Error::InvalidInput(format!("{addr}: built without TLS (tuber-lib's `tls` feature)")));
            }
            let tcp = dial_tcp(&http.host_port()).await.map_err(named)?;
            let mut stream = secure(tcp, http).await.map_err(named)?;
            http::upgrade(&mut stream, http).await?;
            Ok(stream)
        }
    }
}

async fn dial_tcp(host_port: &str) -> io::Result<TcpStream> {
    let stream = TcpStream::connect(host_port).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

/// `tcp`, in TLS if the address asks for it.
async fn secure(tcp: TcpStream, addr: &HttpAddr) -> io::Result<Connection> {
    #[cfg(feature = "tls")]
    if addr.tls {
        return Ok(connection(crate::tls::connect(tcp, &addr.host).await?));
    }
    debug_assert!(!addr.tls, "refused by `dial`");
    Ok(connection(tcp))
}

/// Run `f` to completion, or until `deadline`: `None` when it missed it.
async fn within<F: Future>(deadline: Option<tokio::time::Instant>, f: F) -> Option<F::Output> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, f).await.ok(),
        None => Some(f.await),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fresh_insert() {
        let r = parse_inserted("INSERTED 42").unwrap();
        assert_eq!(r.id, 42);
        assert_eq!(r.existing_state, None);
        assert!(!r.is_duplicate());
    }

    #[test]
    fn parses_idempotent_duplicate() {
        let r = parse_inserted("INSERTED 1 READY").unwrap();
        assert_eq!(r.id, 1);
        assert_eq!(r.existing_state.as_deref(), Some("READY"));
        assert!(r.is_duplicate());
    }

    /// A buried duplicate carries a trailing priority: `INSERTED <id> BURIED <pri>`.
    #[test]
    fn parses_duplicate_with_priority() {
        let r = parse_inserted("INSERTED 7 BURIED 1024").unwrap();
        assert_eq!(r.id, 7);
        assert_eq!(r.existing_state.as_deref(), Some("BURIED"));
        assert_eq!(r.raised_pri, Some(1024));
        assert_eq!(parse_inserted("INSERTED 7 READY").unwrap().raised_pri, None);
    }

    /// `delete-batch` with no ids is a malformed command, not a no-op.
    #[tokio::test]
    async fn an_empty_delete_batch_sends_nothing() {
        let (addr, server) = converse(&[]).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        let err = c.delete_batch(&[]).await.unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
        drop(c);
        assert!(server.await.unwrap().is_empty());
    }

    /// A put that would close a cycle of groups waiting on each other is
    /// refused with two words, `BAD_FORMAT CYCLE`. It is one of tuber's
    /// refusals, not a reply the client can't read, so the connection stays.
    #[tokio::test]
    async fn a_put_refused_as_a_cycle_leaves_the_connection_usable() {
        let (addr, server) = converse(&[b"BAD_FORMAT CYCLE", b"INSERTED 2"]).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        let tags = ["grp:x".to_string(), "aft:y".to_string()];
        let err = c.put_tagged(0, 0, 60, b"a", &tags).await.unwrap_err();
        assert!(matches!(err, Error::Cycle), "{err:?}");
        assert_eq!(err.reply(), Some("BAD_FORMAT CYCLE"));
        assert!(!err.is_fatal(), "{err:?}");
        assert_eq!(err.to_string(), "BAD_FORMAT CYCLE");
        assert_eq!(c.put(0, 0, 60, b"b").await.unwrap(), 2);
        drop(c);
        server.await.unwrap();
    }

    #[test]
    fn rejects_non_inserted_replies() {
        for line in ["DRAINING", "BAD_FORMAT", "EXPECTED_CRLF", "JOB_TOO_BIG", "INSERTED", "BURIED"] {
            assert!(parse_inserted(line).is_none(), "{line} should be an error");
        }
    }

    /// A one-connection server that answers the n-th command with
    /// `replies[n]`, and hangs up on a command past the last. Its handle
    /// yields every line it was sent, with a `put`'s or `schedule-put`'s body
    /// as the line after it, so it resolves once the client hangs up too.
    async fn converse(replies: &[&[u8]]) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let replies: Vec<Vec<u8>> = replies.iter().map(|r| r.to_vec()).collect();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut r = BufReader::new(r);
            let mut sent = Vec::new();
            let mut replies = replies.into_iter();
            loop {
                let mut line = String::new();
                // A client that hangs up on a reply it hasn't read all of
                // resets the connection, which is hanging up too.
                if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                    break;
                }
                let line = line.trim_end().to_string();
                // `<bytes>` is put's 5th word and schedule-put's 7th, each
                // body then CRLF; put-batch's 3rd, a frame with its CRLFs.
                let bytes_at = match line.split_whitespace().next() {
                    Some("put") => Some((4, 2)),
                    Some("schedule-put") => Some((6, 2)),
                    Some("put-batch") => Some((2, 0)),
                    _ => None,
                };
                if let Some((i, crlf)) = bytes_at {
                    let n: usize = line.split_whitespace().nth(i).unwrap().parse().unwrap();
                    let mut body = vec![0u8; n + crlf];
                    r.read_exact(&mut body).await.unwrap();
                    body.truncate(n);
                    sent.push(line);
                    sent.push(String::from_utf8(body).unwrap());
                } else {
                    sent.push(line);
                }
                // Out of replies, hang up rather than leave the client waiting
                // on one, but go on reading so the handle reports what it sent.
                match replies.next() {
                    Some(reply) => {
                        w.write_all(&reply).await.unwrap();
                        w.write_all(b"\r\n").await.unwrap();
                    }
                    None => w.shutdown().await.unwrap(),
                }
            }
            sent
        });
        (addr, server)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_unix_socket_carries_the_protocol() {
        let path = std::env::temp_dir().join(format!("tuber-rs-{}.sock", std::process::id()));
        let addr = format!("unix:{}", path.display());
        let Err(missing) = TuberClient::connect(&addr).await else { panic!("nothing listens yet") };
        assert!(missing.to_string().starts_with(&addr), "{missing}");

        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            stream.write_all(b"USING emails\r\n").await.unwrap();
            line
        });
        let mut client = TuberClient::connect(&addr).await.unwrap();
        client.use_tube("emails").await.unwrap();
        assert_eq!(server.await.unwrap(), "use emails\r\n");
        std::fs::remove_file(&path).unwrap();
    }

    /// Takes writes, never answers, and never finishes closing: TLS to a peer
    /// that has stopped reading.
    struct Stuck {
        /// Held while the socket would be open.
        _open: std::sync::Arc<()>,
    }

    impl AsyncRead for Stuck {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    impl AsyncWrite for Stuck {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<io::Result<usize>> {
            std::task::Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_that_will_not_close_is_dropped() {
        let open = std::sync::Arc::new(());
        let mut client = TuberClient {
            stream: connection(Stuck { _open: open.clone() }),
            addr: Addr::Tcp("q:1".into()),
            closed: false,
            timeout: Some(Duration::from_secs(5)),
            deadline: None,
            batch_limits: None,
        };
        let began = tokio::time::Instant::now();
        assert!(matches!(client.stats().await, Err(Error::Timeout)));
        assert!(began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());
        assert_eq!(std::sync::Arc::strong_count(&open), 1, "the socket is still open");
    }

    fn entry(name: &str, spec: &str) -> ScheduleEntry {
        ScheduleEntry {
            name: name.into(),
            tube: "splat.maintenance".into(),
            pri: 1024,
            delay: 0,
            ttr: 120,
            tags: vec!["con:maintenance".into()],
            spec: spec.into(),
            body: b"{}".to_vec(),
        }
    }

    fn sync_error(err: &Error) -> &ScheduleSyncError {
        match err {
            Error::ScheduleSync(e) => e,
            other => panic!("not a ScheduleSyncError: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_sync_is_begin_puts_commit() {
        let (addr, server) = converse(&[b"SYNCING splat", b"STAGED", b"STAGED", b"SYNCED 1 1 2 0"]).await;
        let mut client = TuberClient::connect(&addr).await.unwrap();
        let set = [entry("rollup", "5 * * * *"), entry("retention", "0 2 * * * Australia/Melbourne")];
        let result = client.sync_schedules("splat", &set, false).await.unwrap();
        assert_eq!(result, SyncResult { added: 1, changed: 1, removed: 2, unchanged: 0 });
        drop(client);
        assert_eq!(
            server.await.unwrap(),
            [
                "schedule-begin splat",
                "schedule-put rollup splat.maintenance 1024 0 120 2 con:maintenance 5 * * * *",
                "{}",
                "schedule-put retention splat.maintenance 1024 0 120 2 con:maintenance 0 2 * * * Australia/Melbourne",
                "{}",
                "schedule-commit",
            ]
        );
    }

    /// A refused line dooms the commit, so the rest of the set is not sent: the
    /// sync is aborted on the spot, and the error names the entry.
    #[tokio::test]
    async fn a_refused_entry_aborts_the_sync_and_is_named() {
        let (addr, server) = converse(&[b"SYNCING splat", b"STAGED", b"BAD_SCHEDULE", b"ABORTED"]).await;
        let mut client = TuberClient::connect(&addr).await.unwrap();
        let set = [
            entry("rollup", "5 * * * *"),
            entry("retention", "0 2 * * * Australia/Melborne"),
            entry("never_sent", "@daily"),
        ];
        let err = client.sync_schedules("splat", &set, false).await.unwrap_err();
        let e = sync_error(&err);
        assert_eq!((e.entry.as_deref(), e.status.as_str()), (Some("retention"), "BAD_SCHEDULE"));
        assert!(!e.is_live());
        assert!(!err.is_fatal(), "the abort was answered ABORTED: {err:?}");
        drop(client);
        let sent = server.await.unwrap();
        assert_eq!(sent.last().map(String::as_str), Some("schedule-abort"));
        assert!(!sent.iter().any(|l| l.contains("never_sent")), "sent past the refusal: {sent:?}");
        assert!(!sent.iter().any(|l| l == "schedule-commit"), "committed: {sent:?}");
    }

    /// The refusal is what the caller needs to hear. A connection that drops
    /// before the abort is answered has discarded the staged set anyway, so
    /// losing it must not swap the entry's name for "connection closed". The
    /// connection is gone all the same, and the error says so.
    #[tokio::test]
    async fn a_refusal_is_reported_even_if_the_abort_fails() {
        // No reply scripted for schedule-abort: the server hangs up instead.
        let (addr, _server) = converse(&[b"SYNCING splat", b"BAD_SCHEDULE"]).await;
        let mut client = TuberClient::connect(&addr).await.unwrap();
        let err = client
            .sync_schedules("splat", &[entry("retention", "0 2 * * * Australia/Melborne")], false)
            .await
            .unwrap_err();
        let e = sync_error(&err);
        assert_eq!((e.entry.as_deref(), e.status.as_str()), (Some("retention"), "BAD_SCHEDULE"));
        assert!(err.is_fatal(), "the connection closed under the abort: {err:?}");
        assert!(matches!(client.stats().await.unwrap_err(), Error::Closed));
    }

    /// A sync's refusals are tuber's one-word replies. Anything else is a
    /// reply this client can't follow, and EXPECTED_CRLF means tuber has hung
    /// up: either way the connection is done, as for any other command.
    #[tokio::test]
    async fn a_sync_reply_that_is_no_refusal_closes_the_connection() {
        let cases: [&[&[u8]]; 4] = [
            &[b"OK 12"],
            &[b"SYNCING splat", b"STAGED 1"],
            &[b"SYNCING splat", b"EXPECTED_CRLF"],
            &[b"SYNCING splat", b"STAGED", b"SYNCED 1 2"],
        ];
        for replies in cases {
            let (addr, _server) = converse(replies).await;
            let mut client = TuberClient::connect(&addr).await.unwrap();
            let err = client
                .sync_schedules("splat", &[entry("rollup", "5 * * * *")], false)
                .await
                .unwrap_err();
            assert!(err.is_fatal(), "{replies:?}: {err:?}");
            assert!(matches!(client.stats().await.unwrap_err(), Error::Closed), "{replies:?}");
        }
    }

    /// The abort after a refused entry is answered `ABORTED`. Any other
    /// answer leaves the connection in a state the client can't know, so it
    /// is closed, but the refusal is still what the caller hears, marked
    /// fatal so a caller that goes by `is_fatal()` reconnects.
    #[tokio::test]
    async fn an_abort_answered_oddly_closes_the_connection() {
        let (addr, _server) = converse(&[b"SYNCING splat", b"BAD_SCHEDULE", b"OK 12"]).await;
        let mut client = TuberClient::connect(&addr).await.unwrap();
        let err = client
            .sync_schedules("splat", &[entry("retention", "0 2 * * * Australia/Melborne")], false)
            .await
            .unwrap_err();
        let e = sync_error(&err);
        assert_eq!((e.entry.as_deref(), e.status.as_str()), (Some("retention"), "BAD_SCHEDULE"));
        assert!(err.is_fatal(), "closed after an odd abort: {err:?}");
        assert!(err.to_string().ends_with("(the connection to tuber is closed)"), "{err}");
        assert!(matches!(client.stats().await.unwrap_err(), Error::Closed));
    }

    #[tokio::test]
    async fn a_commit_internal_error_is_live() {
        let (addr, _server) = converse(&[b"SYNCING splat", b"STAGED", b"INTERNAL_ERROR"]).await;
        let mut client = TuberClient::connect(&addr).await.unwrap();
        let err = client
            .sync_schedules("splat", &[entry("rollup", "5 * * * *")], false)
            .await
            .unwrap_err();
        let e = sync_error(&err);
        assert_eq!((e.entry.as_deref(), e.status.as_str()), (None, "INTERNAL_ERROR"));
        assert!(e.is_live());
    }

    #[tokio::test]
    async fn an_old_server_says_it_has_no_schedules() {
        let (addr, _server) = converse(&[b"UNKNOWN_COMMAND"]).await;
        let mut client = TuberClient::connect(&addr).await.unwrap();
        let err = client
            .sync_schedules("splat", &[entry("rollup", "5 * * * *")], false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no recurring schedules"), "{err}");
    }

    /// An invalid entry is refused before anything goes on the wire: the server
    /// here would fail the test by hanging up on the first command.
    #[tokio::test]
    async fn an_invalid_set_sends_nothing() {
        let (addr, server) = converse(&[]).await;
        let mut client = TuberClient::connect(&addr).await.unwrap();
        let bad = [entry("rollup", "5 * * * *\r\nflush-tube splat.maintenance")];
        let err = client.sync_schedules("splat", &bad, false).await.unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
        let err = client.sync_schedules("splat", &[], false).await.unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
        drop(client);
        assert!(server.await.unwrap().is_empty());
    }

    fn assert_refused<T: std::fmt::Debug>(what: &str, result: Result<T>) {
        let err = result.expect_err(what);
        assert!(matches!(err, Error::InvalidInput(_)), "{what}: {err:?}");
    }

    /// A name with a CRLF in it ends the command early and sends the rest as
    /// one of its own: `stats-tube default\r\nflush-tube victim` empties
    /// `victim`. So every name and tag is checked before anything goes on the
    /// wire; the server here would fail the test by hanging up on the first
    /// command.
    #[tokio::test]
    async fn a_name_that_could_smuggle_a_command_sends_nothing() {
        let (addr, server) = converse(&[]).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        let long = "a".repeat(201);
        for bad in ["default\r\nflush-tube victim", "two words", "", "-leading", long.as_str()] {
            assert_refused(&format!("stats-tube {bad:?}"), c.stats_tube(bad).await);
            assert_refused(&format!("use {bad:?}"), c.use_tube(bad).await);
            assert_refused(&format!("watch {bad:?}"), c.watch(bad).await);
            assert_refused(&format!("ignore {bad:?}"), c.ignore(bad).await);
            assert_refused(&format!("watch_only {bad:?}"), c.watch_only(bad).await);
            assert_refused(&format!("stats-group {bad:?}"), c.stats_group(bad).await);
            assert_refused(&format!("stats-con {bad:?}"), c.stats_con(bad).await);
            assert_refused(&format!("stats-rate {bad:?}"), c.stats_rate(bad).await);
            assert_refused(&format!("stats-idp {bad:?}"), c.stats_idp(bad, "key").await);
            assert_refused(&format!("stats-idp of {bad:?}"), c.stats_idp("tube", bad).await);
            assert_refused(&format!("flush-tube {bad:?}"), c.flush_tube(bad).await);
            assert_refused(&format!("flush-buried {bad:?}"), c.flush_buried(bad).await);
            assert_refused(&format!("pause-tube {bad:?}"), c.pause_tube(bad, 0).await);
        }
        drop(c);
        assert!(server.await.unwrap().is_empty());
    }

    /// Tags go on the `put` line, so one with a space or a CRLF in it can add a
    /// tag the caller never asked for, or end the line and start another.
    #[tokio::test]
    async fn a_tag_that_could_break_the_put_line_sends_nothing() {
        let (addr, server) = converse(&[]).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        for bad in ["grp:a\r\nflush-tube victim", "grp:a aft:b", "idp:key\0", "", "con:\x7f"] {
            assert_refused(&format!("tag {bad:?}"), c.put_tagged(0, 0, 60, b"{}", &[bad.to_string()]).await);
        }
        drop(c);
        assert!(server.await.unwrap().is_empty());
    }

    /// A job body is bytes, not text. Refusing one that isn't UTF-8 lost its
    /// id with the job still reserved, and left the batch's later jobs on the
    /// wire for the next command to read as its reply.
    #[tokio::test]
    async fn a_body_that_is_not_utf8_is_returned_as_bytes() {
        let (addr, _server) = converse(&[
            b"RESERVED_BATCH 3\r\nRESERVED 1 1\r\n\xff\r\nRESERVED 2 3\r\nok1\r\nRESERVED 3 3\r\nok2",
            b"OK 4\r\n---\n",
        ])
        .await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        let jobs = c.reserve_batch(3, None).await.unwrap();
        let got: Vec<(u64, &[u8])> = jobs.iter().map(|j| (j.id, j.body.as_ref())).collect();
        assert_eq!(got, [(1, &b"\xff"[..]), (2, b"ok1"), (3, b"ok2")]);
        // The connection is still in step: stats reads its own reply.
        c.stats().await.unwrap();
    }

    /// tuber never returns more jobs than were asked for. A count past that is
    /// a reply this client can't trust, and was taken as a capacity: 99999999999
    /// asked for terabytes and aborted, u64::MAX panicked.
    #[tokio::test]
    async fn a_batch_count_past_the_one_asked_for_is_a_protocol_error() {
        for bad in [
            &b"RESERVED_BATCH 99999999999"[..],
            b"RESERVED_BATCH 18446744073709551615",
            b"RESERVED_BATCH 11",
        ] {
            let (addr, server) = converse(&[bad, b"OK 4\r\n---\n"]).await;
            let mut c = TuberClient::connect(&addr).await.unwrap();
            let what = String::from_utf8_lossy(bad);
            let err = c.reserve_batch(10, None).await.unwrap_err();
            assert!(matches!(err, Error::Protocol(_)), "{what}: {err:?}");
            let err = c.stats().await.unwrap_err();
            assert!(matches!(err, Error::Closed), "{what}: the next command ran: {err:?}");
            drop(c);
            assert_eq!(server.await.unwrap(), ["reserve-batch 10"], "{what}");
        }
    }

    /// Tubes come and go between `list-tubes` and the `stats-tube` that
    /// follows: one emptied in that gap answers NOT_FOUND. The snapshot leaves
    /// it out rather than failing whole, which the TUI showed as a lost
    /// connection.
    #[tokio::test]
    async fn a_tube_that_vanishes_mid_snapshot_is_left_out() {
        let (addr, server) = converse(&[
            b"OK 4\r\n---\n",
            b"OK 33\r\n---\n- default\n- gone\n- two words\n",
            b"OK 4\r\n---\n",
            b"OK 4\r\n---\n",
            b"OK 18\r\n---\nname: default\n",
            b"NOT_FOUND",
        ])
        .await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        let snap = c.fetch_snapshot().await.unwrap();
        let names: Vec<&str> = snap.tubes.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["default"]);
        drop(c);
        // A name a laxer server lists but this client won't send is skipped
        // too, without asking.
        assert_eq!(
            server.await.unwrap(),
            ["stats", "list-tubes", "list-cons", "list-rates", "stats-tube default", "stats-tube gone"]
        );
    }

    /// The TUI took a round trip for each tube, so 22 tubes a quarter of a
    /// second away were polled every seven seconds rather than every 1.5. This
    /// server answers nothing until it has been sent a whole round, so a
    /// client that asks one at a time never hears back.
    #[tokio::test]
    async fn a_snapshot_takes_two_round_trips() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut lines = BufReader::new(r).lines();
            let tubes = "---\n- a\n- b\n- c\n";
            for round in [
                vec![ok("---\n"), ok(tubes), ok("---\n- api\n"), ok("---\n- api\n")],
                vec![ok("---\nname: a\n"), ok("---\nname: b\n"), ok("---\nname: c\n"), ok("---\nkey: api\n"), ok("---\nkey: api\n")],
            ] {
                for _ in &round {
                    lines.next_line().await.unwrap();
                }
                for reply in round {
                    w.write_all(&reply).await.unwrap();
                    w.write_all(b"\r\n").await.unwrap();
                }
            }
        });
        let mut c = TuberClient::connect_with_timeout(&addr, Some(Duration::from_secs(2))).await.unwrap();
        let snap = c.fetch_snapshot().await.unwrap();
        assert_eq!((snap.tubes.len(), snap.cons.len(), snap.rates.len()), (3, 1, 1));
    }

    /// More tubes than go in one write, so each write's replies have to be
    /// read before the next.
    #[tokio::test]
    async fn a_snapshot_of_many_tubes_is_asked_for_in_parts() {
        let names: Vec<String> = (0..2 * PIPELINE + 5).map(|i| format!("t{i}")).collect();
        let list: String = names.iter().map(|n| format!("- {n}\n")).collect();
        let mut replies = vec![ok("---\n"), ok(&format!("---\n{list}")), ok("---\n"), ok("---\n")];
        replies.extend(names.iter().map(|n| ok(&format!("---\nname: {n}\n"))));
        let replies: Vec<&[u8]> = replies.iter().map(Vec::as_slice).collect();
        let (addr, _server) = converse(&replies).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        let snap = c.fetch_snapshot().await.unwrap();
        let mut got: Vec<&str> = snap.tubes.iter().map(|t| t.name.as_str()).collect();
        let mut expected: Vec<&str> = names.iter().map(String::as_str).collect();
        got.sort();
        expected.sort();
        assert_eq!(got, expected);
    }

    /// Any refusal but a tube or key that went away still fails the snapshot,
    /// and only once every reply is read: the next command gets its own.
    #[tokio::test]
    async fn a_refused_snapshot_leaves_the_connection_in_step() {
        let (addr, _server) = converse(&[
            b"OK 4\r\n---\n",
            b"OK 12\r\n---\n- a\n- b\n",
            b"UNKNOWN_COMMAND",
            b"UNKNOWN_COMMAND",
            b"INTERNAL_ERROR",
            b"OK 12\r\n---\nname: b\n",
            b"USING after",
        ])
        .await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        let err = c.fetch_snapshot().await.unwrap_err();
        assert!(matches!(err, Error::InternalError), "{err:?}");
        assert_eq!(c.list_tube_used().await.unwrap(), "after");
    }

    /// `OK <bytes>` and the YAML, less the CRLF that `converse` adds.
    fn ok(yaml: &str) -> Vec<u8> {
        format!("OK {}\r\n{yaml}", yaml.len()).into_bytes()
    }

    /// A snapshot of a server with no tubes that gives `key_replies` to what
    /// it's asked after `list-tubes`, and the commands that was.
    async fn key_snapshot(key_replies: &[Vec<u8>]) -> (Snapshot, Vec<String>) {
        let mut replies = vec![ok("---\n"), ok("---\n")];
        replies.extend_from_slice(key_replies);
        // And a command after the snapshot, which a reply left unread would
        // have answered.
        replies.push(b"USING after".to_vec());
        let replies: Vec<&[u8]> = replies.iter().map(Vec::as_slice).collect();
        let (addr, server) = converse(&replies).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        let snap = c.fetch_snapshot().await.unwrap();
        assert_eq!(c.list_tube_used().await.unwrap(), "after");
        drop(c);
        let mut sent = server.await.unwrap();
        assert_eq!(sent.pop().as_deref(), Some("list-tube-used"));
        (snap, sent.split_off(2))
    }

    /// The server lists its keys in a hash map's order, and one may lose its
    /// settings before it's asked about.
    #[tokio::test]
    async fn a_snapshot_has_the_keys_with_settings_by_name() {
        let (snap, sent) = key_snapshot(&[
            ok("---\n- shopify\n- gone\n- 12345\n"),
            ok("---\n- shopify\n"),
            ok("---\nkey: \"12345\"\nlimit: 0\nlimit-set: true\ninterval: 0\ninterval-left: 0\nrunning: 1\nready: 7\n"),
            b"NOT_FOUND".to_vec(),
            ok("---\nkey: \"shopify\"\nlimit: 4\nlimit-set: true\ninterval: 0\ninterval-left: 0\nrunning: 1\nready: 2\n"),
            ok("---\nkey: \"shopify\"\ninterval: 60000\ninterval-left: 59999\nready: 2\n"),
        ])
        .await;
        assert_eq!(
            sent,
            ["list-cons", "list-rates", "stats-con 12345", "stats-con gone", "stats-con shopify", "stats-rate shopify"]
        );
        let cons: Vec<_> = snap.cons.iter().map(|c| (c.key.as_str(), c.limit, c.reserved, c.ready)).collect();
        assert_eq!(cons, [("12345", 0, 1, 7), ("shopify", 4, 1, 2)]);
        assert!(snap.cons[0].limit_set);
        let rates: Vec<_> =
            snap.rates.iter().map(|r| (r.key.as_str(), r.interval, r.interval_left, r.ready)).collect();
        assert_eq!(rates, [("shopify", 60_000, 59_999, 2)]);
        assert_eq!(snap.keys_omitted, 0);
    }

    /// tuber before 0.24.0 has no `rate:` keys, and beanstalkd neither kind.
    /// The TUI watches both, so the snapshot only goes without them.
    #[tokio::test]
    async fn a_server_without_keys_still_gives_a_snapshot() {
        let unknown = || b"UNKNOWN_COMMAND".to_vec();
        let (snap, sent) = key_snapshot(&[unknown(), unknown()]).await;
        assert!(snap.cons.is_empty() && snap.rates.is_empty());
        assert_eq!(sent, ["list-cons", "list-rates"]);

        let (snap, sent) =
            key_snapshot(&[ok("---\n- shopify\n"), unknown(), ok("---\nkey: \"shopify\"\nlimit: 4\n")]).await;
        assert_eq!((snap.cons.len(), snap.rates.len()), (1, 0));
        assert_eq!(sent, ["list-cons", "list-rates", "stats-con shopify"]);

        // Nor does one that lists a key and then won't say anything about it.
        let (snap, _) =
            key_snapshot(&[ok("---\n- shopify\n"), ok("---\n- shopify\n"), b"INTERNAL_ERROR".to_vec(), b"BAD_FORMAT".to_vec()]).await;
        assert!(snap.cons.is_empty() && snap.rates.is_empty());
    }

    /// A server may hold 10,000 keys, and the TUI asks every second or so.
    #[tokio::test]
    async fn a_snapshot_asks_about_a_limited_number_of_keys() {
        let list: String = (0..SNAPSHOT_KEYS + 5).map(|i| format!("- k{i:04}\n")).collect();
        let mut replies = vec![ok(&format!("---\n{list}")), ok("---\n")];
        replies.extend((0..SNAPSHOT_KEYS).map(|i| ok(&format!("---\nkey: \"k{i:04}\"\nlimit: 1\n"))));
        let (snap, sent) = key_snapshot(&replies).await;
        assert_eq!(snap.cons.len(), SNAPSHOT_KEYS);
        assert_eq!(snap.keys_omitted, 5);
        assert_eq!(sent.len(), 2 + SNAPSHOT_KEYS);
    }

    /// The key and group queries of tuber 0.22.0 to 0.24.0, with replies from
    /// a 0.24.0 server.
    #[tokio::test]
    async fn the_key_and_group_queries_frame_and_parse() {
        let replies = [
            ok("---\nkey: \"user-9\"\nlimit: 1\nlimit-set: false\ninterval: 500\ninterval-left: 20\nrunning: 0\nready: 1\n"),
            ok("---\n- 12345\n- shopify\n"),
            ok("---\nkey: \"shopify\"\ninterval: 60000\ninterval-left: 59999\nready: 2\n"),
            ok("---\n- shopify\n"),
            ok("---\n- import\n"),
            ok("---\ntube: \"covers\"\nkey: \"k1\"\nid: 5\nstate: deleted\ncooldown-left: 40\n"),
            b"NOT_FOUND".to_vec(),
        ];
        let replies: Vec<&[u8]> = replies.iter().map(Vec::as_slice).collect();
        let (addr, server) = converse(&replies).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();

        let con = c.stats_con("user-9").await.unwrap();
        assert_eq!((con.key.as_str(), con.limit, con.limit_set), ("user-9", 1, false));
        assert_eq!((con.interval, con.interval_left, con.reserved, con.ready), (500, 20, 0, 1));
        assert_eq!(c.list_cons().await.unwrap(), ["12345", "shopify"]);
        let rate = c.stats_rate("shopify").await.unwrap();
        assert_eq!((rate.key.as_str(), rate.interval, rate.interval_left, rate.ready), ("shopify", 60_000, 59_999, 2));
        assert_eq!(c.list_rates().await.unwrap(), ["shopify"]);
        assert_eq!(c.list_groups().await.unwrap(), ["import"]);
        let idp = c.stats_idp("covers", "k1").await.unwrap();
        assert_eq!((idp.tube.as_str(), idp.key.as_str(), idp.id), ("covers", "k1", 5));
        assert_eq!((idp.state.as_str(), idp.cooldown_left), ("deleted", 40));
        assert!(matches!(c.stats_idp("covers", "new").await, Err(Error::NotFound)));

        drop(c);
        assert_eq!(
            server.await.unwrap(),
            [
                "stats-con user-9",
                "list-cons",
                "stats-rate shopify",
                "list-rates",
                "list-groups",
                "stats-idp covers k1",
                "stats-idp covers new",
            ]
        );
    }

    /// TIMED_OUT and DEADLINE_SOON are answers, not failures: no job came in
    /// time, or one this connection holds is about to run out of TTR.
    #[tokio::test]
    async fn a_reserve_that_gets_no_job_is_not_an_error() {
        let (addr, _server) = converse(&[b"TIMED_OUT", b"DEADLINE_SOON"]).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        assert_eq!(c.reserve_with_timeout(1).await.unwrap(), Reserved::TimedOut);
        assert_eq!(c.reserve_with_timeout(1).await.unwrap(), Reserved::DeadlineSoon);
    }

    /// A batch worker waiting on `reserve-batch` is told DEADLINE_SOON when a
    /// job it holds is about to run out of TTR. That is its cue to touch-all,
    /// on the same connection: closing it would hand back every job it holds.
    #[tokio::test]
    async fn a_batch_reserve_told_deadline_soon_keeps_the_connection() {
        let (addr, _server) = converse(&[b"DEADLINE_SOON", b"TOUCHED_ALL 3"]).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        let err = c.reserve_batch(10, Some(5)).await.unwrap_err();
        assert_eq!(err.reply(), Some("DEADLINE_SOON"), "{err:?}");
        assert!(!err.is_fatal(), "{err:?}");
        assert_eq!(c.touch_all().await.unwrap(), 3);
    }

    /// beanstalkd answers a put it couldn't queue for want of memory
    /// `BURIED <id>`: the job exists, buried, and the id is the caller's only
    /// handle on it.
    #[tokio::test]
    async fn a_put_buried_on_arrival_keeps_its_id() {
        let (addr, _server) = converse(&[b"BURIED 7"]).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        let put = c.put_tagged(0, 0, 60, b"x", &[]).await.unwrap();
        assert_eq!(put.id, 7);
        assert!(put.buried && !put.is_duplicate(), "{put:?}");
    }

    /// A reply the client can't frame leaves it not knowing where the next
    /// one starts, so the connection is done with: the next command fails
    /// without being sent, rather than reading leftovers as its reply.
    #[tokio::test]
    async fn a_framing_error_closes_the_connection() {
        for bad in [
            &b"RESERVED 1 x"[..],              // no length
            b"RESERVED 1 3\r\nabcXY",            // no CRLF after the body
            b"OK 5\r\nhello",                    // a body where a job was expected
        ] {
            let (addr, server) = converse(&[bad, b"OK 4\r\n---\n"]).await;
            let mut c = TuberClient::connect(&addr).await.unwrap();
            let what = String::from_utf8_lossy(bad);
            let err = c.reserve_with_timeout(0).await.unwrap_err();
            assert!(matches!(err, Error::Protocol(_)), "{what}: {err:?}");
            let err = c.stats().await.unwrap_err();
            assert!(matches!(err, Error::Closed), "{what}: the next command ran: {err:?}");
            drop(c);
            assert_eq!(server.await.unwrap(), ["reserve-with-timeout 0"], "{what}");
        }
    }

    /// A server that accepts the connection and then says nothing: up, but
    /// wedged, or not tuber.
    async fn silent_server() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        addr
    }

    /// A server that stops answering must not hang its client forever: a
    /// `tuber-cli stats` from cron would never exit.
    #[tokio::test]
    async fn a_silent_server_times_out() {
        let mut c = TuberClient::connect(&silent_server().await).await.unwrap();
        // From here the clock jumps to the next timer whenever nothing else
        // can run, so a timeout of any length takes no real time.
        tokio::time::pause();
        let reply = tokio::time::timeout(std::time::Duration::from_secs(3600), c.stats()).await;
        let err = reply.expect("still waiting after an hour").unwrap_err();
        assert!(matches!(err, Error::Timeout), "{err:?}");
        // A reply may yet arrive; reading it as the next command's would be
        // wrong, so the connection is done with.
        assert!(matches!(c.stats().await.unwrap_err(), Error::Closed));
    }

    /// A server that answers its first command `reply`, but only after
    /// `delay`.
    async fn slow_server(delay: std::time::Duration, reply: &'static [u8]) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut line = String::new();
            BufReader::new(r).read_line(&mut line).await.unwrap();
            tokio::time::sleep(delay).await;
            w.write_all(reply).await.unwrap();
            std::future::pending::<()>().await;
        });
        addr
    }

    /// The timeout is for the server's own work: a reserve that asks it to
    /// wait gets that long on top. Real time, not a paused clock: one jumps
    /// ahead before the server has read the command.
    #[tokio::test]
    async fn a_reserve_may_wait_as_long_as_it_asked_to() {
        let second = std::time::Duration::from_secs(1);
        let addr = slow_server(second, b"TIMED_OUT\r\n").await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        c.set_timeout(Some(std::time::Duration::from_millis(200)));
        assert_eq!(c.reserve_with_timeout(1).await.unwrap(), Reserved::TimedOut);

        let addr = slow_server(second, b"RESERVED_BATCH 0\r\n").await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        c.set_timeout(Some(std::time::Duration::from_millis(200)));
        assert_eq!(c.reserve_batch(10, Some(1)).await.unwrap(), []);
    }

    #[tokio::test]
    async fn a_blocking_reserve_waits_for_a_job() {
        let addr = slow_server(std::time::Duration::from_secs(1), b"RESERVED 9 2\r\nhi\r\n").await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        c.set_timeout(Some(std::time::Duration::from_millis(200)));
        let job = c.reserve().await.unwrap().job().unwrap();
        assert_eq!((job.id, job.body.as_slice()), (9, &b"hi"[..]));
    }

    /// `RESERVE_MODE <mode>`, or an older tuber's `USING <mode>`. A reply that
    /// names another mode isn't an answer to this.
    #[tokio::test]
    async fn reserve_mode_takes_either_reply() {
        let (addr, server) =
            converse(&[b"RESERVE_MODE weighted", b"USING weighted-fair", b"BAD_FORMAT", b"RESERVE_MODE fifo"]).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        c.reserve_mode(ReserveMode::Weighted).await.unwrap();
        c.reserve_mode(ReserveMode::WeightedFair).await.unwrap();
        assert!(matches!(c.reserve_mode(ReserveMode::Fifo).await.unwrap_err(), Error::BadFormat));
        assert!(matches!(c.reserve_mode(ReserveMode::Weighted).await.unwrap_err(), Error::Protocol(_)));
        drop(c);
        server.await.unwrap();
    }

    /// Each part of the filter goes in the command only if it's given, and
    /// what tuber would refuse isn't sent.
    #[tokio::test]
    async fn buried_jobs_are_listed_and_kicked_by_reason() {
        let list = "---\n- 42 tube=emails buried-at=2026-12-15T14:03:11.4Z bury-reason=KeyError\n\
                    - 57 tube=emails buried-at=2026-12-15T14:05:40Z\n";
        let ok = format!("OK {}\r\n{list}", list.len());
        let (addr, server) =
            converse(&[ok.as_bytes(), b"OK 4\r\n---\n", b"KICKED 12", b"KICKED 3", b"UNKNOWN_COMMAND"]).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        let jobs = c.list_buried("emails", &BuriedFilter::default()).await.unwrap();
        let read: Vec<_> = jobs.iter().map(|j| (j.id, j.bury_reason.as_deref())).collect();
        assert_eq!(read, [(42, Some("KeyError")), (57, None)]);
        let page = BuriedFilter { limit: Some(20), after: Some(&jobs[1].buried_at), reason: Some("Net::ReadTimeout") };
        assert_eq!(c.list_buried("emails", &page).await.unwrap(), []);
        assert_eq!(c.kick_buried("emails", 1000, Some("KeyError")).await.unwrap(), 12);
        assert_eq!(c.kick_buried("emails", 3, None).await.unwrap(), 3);

        for (what, filter) in [
            ("limit 0", BuriedFilter { limit: Some(0), ..Default::default() }),
            ("limit 1001", BuriedFilter { limit: Some(1001), ..Default::default() }),
            ("a time with a space", BuriedFilter { after: Some("2026-12-15 14:00"), ..Default::default() }),
            ("a message for a reason", BuriedFilter { reason: Some("timed out"), ..Default::default() }),
        ] {
            assert_refused(what, c.list_buried("emails", &filter).await);
        }
        assert_refused("a bad reason", c.kick_buried("emails", 1, Some("a\r\nflush-tube emails")).await);
        assert_refused("a bad reason", c.bury_with_reason(1, 0, "timed out").await);

        // Tuber before 0.31.0.
        let err = c.list_buried("emails", &BuriedFilter::default()).await.unwrap_err();
        assert!(matches!(err, Error::UnknownCommand), "{err:?}");
        drop(c);
        assert_eq!(
            server.await.unwrap(),
            [
                "list-jobs emails buried",
                "list-jobs emails buried limit=20 after=2026-12-15T14:05:40Z reason=Net::ReadTimeout",
                "kick-buried emails 1000 reason=KeyError",
                "kick-buried emails 3",
                "list-jobs emails buried",
            ]
        );
    }

    /// A job that failed has to be buried whatever the server is, so one that
    /// takes no reason gets the bury without it.
    #[tokio::test]
    async fn a_bury_with_a_reason_falls_back_to_one_without() {
        let (addr, server) = converse(&[b"BURIED", b"BAD_FORMAT", b"BURIED", b"NOT_FOUND"]).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        c.bury_with_reason(5, 100, "KeyError").await.unwrap();
        c.bury_with_reason(6, 100, "KeyError").await.unwrap();
        assert!(matches!(c.bury_with_reason(7, 100, "KeyError").await.unwrap_err(), Error::NotFound));
        drop(c);
        assert_eq!(
            server.await.unwrap(),
            ["bury 5 100 reason=KeyError", "bury 6 100 reason=KeyError", "bury 6 100", "bury 7 100 reason=KeyError"]
        );
    }

    /// The worker's commands: finish a job by releasing it, steer reserves by
    /// weight and mode, and look at what this connection holds and watches.
    #[tokio::test]
    async fn the_worker_commands_frame_and_parse() {
        let (addr, server) = converse(&[
            b"RELEASED",
            b"NOT_FOUND",
            b"USING weighted",
            b"WATCHING 2",
            b"FOUND 5 2\r\nhi",
            b"OK 23\r\n---\n- default\n- emails\n",
            b"USING emails",
        ])
        .await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        c.release(5, 1024, 30).await.unwrap();
        assert!(matches!(c.release(6, 0, 0).await.unwrap_err(), Error::NotFound));
        c.reserve_mode(ReserveMode::Weighted).await.unwrap();
        assert_eq!(c.watch_weighted("emails", 5).await.unwrap(), 2);
        assert_eq!(c.peek_reserved().await.unwrap(), Job { id: 5, body: b"hi".to_vec() });
        assert_eq!(c.list_tubes_watched().await.unwrap(), ["default", "emails"]);
        assert_eq!(c.list_tube_used().await.unwrap(), "emails");
        drop(c);
        assert_eq!(
            server.await.unwrap(),
            [
                "release 5 1024 30",
                "release 6 0 0",
                "reserve-mode weighted",
                "watch emails 5",
                "peek-reserved",
                "list-tubes-watched",
                "list-tube-used",
            ]
        );
    }

    /// beanstalkd answers a release it couldn't queue for want of memory
    /// `BURIED`: the job is buried rather than ready, and the connection fine.
    /// Its own error, as beanstalkd can answer a release `OUT_OF_MEMORY` too,
    /// and then there's no buried job to kick.
    #[tokio::test]
    async fn a_release_buried_for_want_of_memory_is_buried() {
        let (addr, _server) = converse(&[b"BURIED", b"TOUCHED_ALL 0"]).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        let err = c.release(5, 0, 0).await.unwrap_err();
        assert!(matches!(err, Error::Buried), "{err:?}");
        assert_eq!((err.reply(), err.is_fatal()), (Some("BURIED"), false));
        assert_eq!(c.touch_all().await.unwrap(), 0);
    }

    /// A weight outside 1..=9999 is refused before it is sent, as tuber would.
    #[tokio::test]
    async fn a_watch_weight_out_of_range_sends_nothing() {
        let (addr, server) = converse(&[]).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        for weight in [0, 10_000] {
            assert_refused(&format!("weight {weight}"), c.watch_weighted("emails", weight).await);
        }
        drop(c);
        assert!(server.await.unwrap().is_empty());
    }

    /// A body length is the server's word, and a lying or broken server
    /// once made the client allocate it whole: `FOUND 1 99999999999` asked
    /// for 100 GB and aborted. A length past tuber's 1 GiB job limit is a
    /// protocol error, and one at the top of u64 can't wrap the `+ 2` for
    /// the CRLF.
    #[tokio::test]
    async fn a_body_length_past_any_job_is_refused_not_allocated() {
        for reply in [&b"FOUND 1 99999999999"[..], b"FOUND 1 18446744073709551615", b"OK 99999999999"] {
            let (addr, _server) = converse(&[reply]).await;
            let mut c = TuberClient::connect(&addr).await.unwrap();
            let what = String::from_utf8_lossy(reply);
            let err = if reply.starts_with(b"OK") {
                c.stats().await.map(|_| ()).unwrap_err()
            } else {
                c.peek(1).await.map(|_| ()).unwrap_err()
            };
            assert!(matches!(err, Error::Protocol(_)), "{what}: {err:?}");
        }
    }

    /// tuber closes the connection after EXPECTED_CRLF, so the client must
    /// count it as closed rather than send the next command into it.
    #[tokio::test]
    async fn expected_crlf_closes_the_connection() {
        let (addr, server) = converse(&[b"EXPECTED_CRLF", b"OK 4\r\n---\n"]).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        let err = c.put(0, 0, 60, b"x").await.unwrap_err();
        assert!(matches!(err, Error::ExpectedCrlf) && err.is_fatal(), "{err:?}");
        assert!(matches!(c.stats().await.unwrap_err(), Error::Closed));
        drop(c);
        assert_eq!(server.await.unwrap(), ["put 0 0 60 1", "x"]);
    }

    /// `watch_only` is "reserve from this tube and no other". On a client
    /// that watched other tubes before, ignoring only `default` left them
    /// watched.
    #[tokio::test]
    async fn watch_only_ignores_every_other_tube() {
        let (addr, server) = converse(&[
            b"WATCHING 3",
            b"OK 29\r\n---\n- default\n- old\n- emails\n",
            b"WATCHING 2",
            b"WATCHING 1",
        ])
        .await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        c.watch_only("emails").await.unwrap();
        drop(c);
        assert_eq!(
            server.await.unwrap(),
            ["watch emails", "list-tubes-watched", "ignore default", "ignore old"]
        );
    }

    #[tokio::test]
    async fn lists_schedules_as_owner_name_pairs() {
        let (addr, server) = converse(&[b"OK 37\r\n---\n- splat rollup\n- splat retention\n"]).await;
        let mut client = TuberClient::connect(&addr).await.unwrap();
        let list = client.list_schedules(Some("splat")).await.unwrap();
        assert_eq!(
            list,
            [("splat".into(), "rollup".into()), ("splat".into(), "retention".into())]
        );
        drop(client);
        assert_eq!(server.await.unwrap(), ["list-schedules splat"]);
    }

    /// A stats reply giving `put-batch` limits of `jobs` and `bytes`, and a
    /// `max-job-size` of 100.
    fn batch_stats(jobs: u32, bytes: u32) -> Vec<u8> {
        let yaml = format!("---\nmax-job-size: 100\nmax-put-batch: {jobs}\nmax-put-batch-bytes: {bytes}\n");
        format!("OK {}\r\n{yaml}", yaml.len()).into_bytes()
    }

    fn batch_job<'a>(body: &'a [u8], tags: &'a [String]) -> BatchJob<'a> {
        BatchJob { priority: 10, delay: 0, ttr: 60, body, tags }
    }

    /// One command, one write: each job's line with its own fields and tags,
    /// then its body. A dedup is a put, as for `put`.
    #[tokio::test]
    async fn a_put_batch_frames_every_job_and_reads_each_reply() {
        let stats = batch_stats(1000, 16_777_216);
        let (addr, server) =
            converse(&[&stats, b"INSERTED_BATCH 3\r\nINSERTED 41\r\nINSERTED 9 READY\r\nINSERTED 43"]).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        let grp = ["grp:b1".to_string()];
        let jobs = [
            batch_job(b"one", &grp),
            BatchJob { priority: 5, delay: 30, ttr: 120, body: b"", tags: &[] },
            batch_job(b"three", &grp),
        ];
        let frame_len: usize = jobs.iter().map(BatchJob::frame_len).sum();
        let done = c.put_batch(&jobs).await.unwrap();

        assert_eq!(done.put.iter().map(|p| p.id).collect::<Vec<_>>(), [41, 9, 43]);
        assert!(done.put[1].is_duplicate());
        assert!(done.refused.is_none());
        drop(c);
        let frame = "10 0 60 3 grp:b1\r\none\r\n5 30 120 0\r\n\r\n10 0 60 5 grp:b1\r\nthree\r\n";
        assert_eq!(frame.len(), frame_len);
        assert_eq!(server.await.unwrap(), ["stats", &format!("put-batch 3 {frame_len}"), frame]);
    }

    /// The server stops at the first job it refuses. What got in is the
    /// batch's first jobs, and the refusal says why the next one didn't.
    #[tokio::test]
    async fn a_put_batch_stops_at_the_first_job_refused() {
        let stats = batch_stats(1000, 16_777_216);
        let (addr, _server) = converse(&[&stats, b"INSERTED_BATCH 2\r\nINSERTED 41\r\nOUT_OF_MEMORY"]).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        let jobs = [batch_job(b"a", &[]), batch_job(b"b", &[]), batch_job(b"c", &[])];
        let done = c.put_batch(&jobs).await.unwrap();
        assert_eq!(done.put.len(), 1);
        assert!(matches!(done.refused, Some(Error::OutOfMemory)), "{:?}", done.refused);
    }

    /// A frame refused whole puts nothing, and the connection goes on: the
    /// frame's length told the server where the next command starts.
    #[tokio::test]
    async fn a_put_batch_refused_whole_leaves_the_connection_usable() {
        let stats = batch_stats(1000, 16_777_216);
        let (addr, server) = converse(&[&stats, b"JOB_TOO_BIG", b"INSERTED_BATCH 1\r\nINSERTED 7"]).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        let err = c.put_batch(&[batch_job(b"too big", &[])]).await.unwrap_err();
        assert!(matches!(err, Error::JobTooBig), "{err:?}");
        let done = c.put_batch(&[batch_job(b"ok", &[])]).await.unwrap();
        assert_eq!(done.put[0].id, 7);
        drop(c);
        let sent = server.await.unwrap();
        // The limits were asked once, for both batches.
        assert_eq!(sent.iter().filter(|l| *l == "stats").count(), 1, "{sent:?}");
    }

    /// beanstalkd answers put-batch UNKNOWN_COMMAND and then reads the frame
    /// as commands, so a body could run as one. Nothing is sent to a server
    /// whose stats don't offer put-batch.
    #[tokio::test]
    async fn a_put_batch_sends_nothing_to_a_server_without_it() {
        let (addr, server) = converse(&[b"OK 18\r\n---\nversion: 1.13\n"]).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        assert_eq!(c.put_batch_limits().await.unwrap(), None);
        let err = c.put_batch(&[batch_job(b"delete 1", &[])]).await.unwrap_err();
        assert!(matches!(err, Error::UnknownCommand), "{err:?}");
        drop(c);
        assert_eq!(server.await.unwrap(), ["stats"]);
    }

    /// Too many jobs, too big a frame, a tag that would break the line, or
    /// no jobs at all: refused before the batch is sent.
    #[tokio::test]
    async fn a_put_batch_past_the_limits_is_refused_unsent() {
        let stats = batch_stats(2, 40);
        let (addr, server) = converse(&[&stats]).await;
        let mut c = TuberClient::connect(&addr).await.unwrap();
        let three = [batch_job(b"a", &[]), batch_job(b"b", &[]), batch_job(b"c", &[])];
        assert!(matches!(c.put_batch(&three).await, Err(Error::InvalidInput(_))));
        let big = [batch_job(&[b'x'; 30], &[])];
        assert!(matches!(c.put_batch(&big).await, Err(Error::InvalidInput(_))));
        let bad_tag = ["grp:two words".to_string()];
        assert!(matches!(c.put_batch(&[batch_job(b"a", &bad_tag)]).await, Err(Error::InvalidInput(_))));
        assert!(matches!(c.put_batch(&[]).await, Err(Error::InvalidInput(_))));
        drop(c);
        assert_eq!(server.await.unwrap(), ["stats"]);
    }

    /// Replies this client can't square with the batch it sent: more than
    /// the jobs, none at all, fewer with no refusal, or a refusal before the
    /// last. Each closes the connection.
    #[tokio::test]
    async fn a_put_batch_reply_that_does_not_fit_the_batch_is_a_protocol_error() {
        for bad in [
            &b"INSERTED_BATCH 3\r\nINSERTED 1\r\nINSERTED 2\r\nINSERTED 3"[..],
            b"INSERTED_BATCH 0",
            b"INSERTED_BATCH 1\r\nINSERTED 1",
            b"INSERTED_BATCH 2\r\nDRAINING\r\nINSERTED 2",
            b"INSERTED_BATCH 2\r\nINSERTED 1\r\nUSING x",
        ] {
            let stats = batch_stats(1000, 16_777_216);
            let (addr, _server) = converse(&[&stats, bad, b"OK 4\r\n---\n"]).await;
            let mut c = TuberClient::connect(&addr).await.unwrap();
            let what = String::from_utf8_lossy(bad);
            let err = c.put_batch(&[batch_job(b"a", &[]), batch_job(b"b", &[])]).await.unwrap_err();
            assert!(matches!(err, Error::Protocol(_)), "{what}: {err:?}");
            assert!(matches!(c.stats().await, Err(Error::Closed)), "{what}: the next command ran");
        }
    }
}
