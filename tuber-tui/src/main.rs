mod app;
mod buried;
mod job;
mod theme;
mod ui;

use app::{
    flush_target, format_secs, kick_target, parse_count, parse_duration, parse_scope, plural, App,
    FlushScope, JobAct, Mode, PromptKind,
};
use clap::Parser;
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind};
use futures::StreamExt;
use ratatui::DefaultTerminal;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Notify};
use tuber_lib::client::{BuriedFilter, TuberClient};
use tuber_lib::model::{BuriedJob, Snapshot};

#[derive(Parser)]
#[command(name = "tuber-tui", version, about = "TUI dashboard for tuber job queue")]
struct Cli {
    /// Server addresses, one per server to watch; ←/→ or 1-9 switch between
    /// them. Each is [host][:port], unix:<path>, or
    /// http[s]://host[:port][/path] for tuber's --http-port or a proxy in
    /// front of it [default: $TUBER_URLS, a list; else $TUBER_URL,
    /// $TUBER_ADDR, $BEANSTALKD_URL, then localhost:11300]
    #[arg(value_name = "HOST")]
    hosts: Vec<String>,

    /// Server address, as tuber-cli takes it; the same as HOST, and may be
    /// repeated
    #[arg(short, long, value_name = "ADDR", conflicts_with = "hosts")]
    addr: Vec<String>,

    /// Poll interval in seconds
    #[arg(short, long, default_value = "1.5", value_parser = parse_interval)]
    interval: Duration,
}

/// A poll interval: a positive number of seconds, at most a day.
fn parse_interval(s: &str) -> Result<Duration, String> {
    let secs: f64 = s.parse().map_err(|_| format!("{s:?} is not a number of seconds"))?;
    if !(secs > 0.0 && secs <= 86_400.0) {
        return Err(format!("{s} is not a number of seconds between 0 and 86400"));
    }
    Ok(Duration::from_secs_f64(secs))
}

impl Cli {
    /// The addresses as given, in order. Empty when none was, which leaves the
    /// choice to the environment.
    fn addrs(self) -> Vec<String> {
        match self.addr.is_empty() {
            true => self.hosts,
            false => self.addr,
        }
    }
}

/// The env var listing several servers to watch at once, read before the
/// single-server ones in [`tuber_lib::ADDR_ENV_VARS`]. tuber-tui's alone: the
/// other clients talk to one server, and `TUBER_URL` keeps meaning one address
/// to all of them.
const ADDRS_ENV_VAR: &str = "TUBER_URLS";

/// The servers to watch, each address completed as tuber-cli completes one.
/// Never empty.
///
/// The addresses given, else those `listed` (the value of [`ADDRS_ENV_VAR`]),
/// else the one server the single-server env vars name. A list with nothing in
/// it is passed over as a blank single-server var is.
fn resolve_addrs(given: Vec<String>, listed: Option<String>) -> Vec<String> {
    let addrs = match given.is_empty() {
        true => listed.as_deref().map(split_addrs).unwrap_or_default(),
        false => given,
    };
    match addrs.is_empty() {
        true => vec![tuber_lib::server_addr(None)],
        false => addrs.iter().map(|a| tuber_lib::resolve_addr(Some(a))).collect(),
    }
}

/// The addresses in a list, separated by commas, whitespace or both. No
/// address holds either, so `a,b`, `a b` and `a, b` all mean the same two.
fn split_addrs(list: &str) -> Vec<String> {
    list.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|a| !a.is_empty())
        .map(str::to_string)
        .collect()
}

/// What the background tasks report. A server's messages carry its index in
/// [`App::servers`], since every server is polled at once.
enum PollMsg {
    Snapshot(usize, Box<Snapshot>),
    Error(usize, String),
    /// An error polling has stopped over.
    GaveUp(usize, String),
    Status { server: usize, msg: String, error: bool },
    /// What the buried-jobs view asked for, why that failed, or that the
    /// server can't list jobs at all.
    Buried(buried::Request, Vec<BuriedJob>),
    BuriedError(buried::Request, String),
    NoListJobs(buried::Request),
    /// What the opened job `id` holds, or why that couldn't be fetched.
    Contents { server: usize, id: u64, contents: Result<Vec<u8>, String> },
    /// The system appearance changed, and the terminal is taken to have
    /// followed it.
    Background(theme::Background),
}

/// A server command a keypress asked for.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Pause { tube: String, delay: u32 },
    Kick { tube: String, bound: u32 },
    KickBuried { tube: String, bound: u32, reason: Option<String> },
    /// One job of `tube`, if it's still buried.
    Job { act: JobAct, tube: String, id: u64 },
    Flush { tube: String, scope: FlushScope },
}

impl Command {
    /// The tube the command acts on, for error reporting.
    fn tube(&self) -> &str {
        match self {
            Command::Pause { tube, .. }
            | Command::Kick { tube, .. }
            | Command::KickBuried { tube, .. }
            | Command::Job { tube, .. }
            | Command::Flush { tube, .. } => tube,
        }
    }
}

/// What a keypress asked for. Commands are returned rather than issued inline
/// so key handling stays synchronous and testable.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    None,
    Quit,
    Run(Command),
    /// Fetch the contents of this job.
    Peek(u64),
}

fn handle_key(app: &mut App, key: KeyEvent) -> Action {
    // The prompt swallows everything, including `q` — otherwise typing a
    // duration could quit the app.
    match app.mode {
        Mode::Prompt { .. } => return handle_prompt_key(app, key),
        Mode::Confirm { .. } => return handle_confirm_key(app, key),
        Mode::Normal => {}
    }
    if app.buried.is_some() {
        return handle_buried_key(app, key);
    }

    match key.code {
        KeyCode::Char('q') => Action::Quit,
        KeyCode::Up | KeyCode::Char('k') => {
            app.move_selection(-1);
            Action::None
        }
        KeyCode::Down | KeyCode::Char('j') => {
            app.move_selection(1);
            Action::None
        }
        // Reached only outside a prompt, which swallows every key above: a
        // prompt belongs to the server it was opened on.
        KeyCode::Left | KeyCode::Char('h') => {
            app.cycle_server(-1);
            Action::None
        }
        KeyCode::Right | KeyCode::Char('l') => {
            app.cycle_server(1);
            Action::None
        }
        // Numbered as in the server list, from 1.
        KeyCode::Char(c @ '1'..='9') => {
            app.switch_server(c as usize - '1' as usize);
            Action::None
        }
        KeyCode::Char('s') => {
            app.cycle_sort();
            Action::None
        }
        KeyCode::Char('e') => {
            app.toggle_hide_empty();
            Action::None
        }
        KeyCode::Char('p') => {
            open_prompt(app, PromptKind::Pause);
            Action::None
        }
        // Shift-K: lowercase `k` is the vim-style cursor movement above.
        KeyCode::Char('K') => {
            open_prompt(app, PromptKind::Kick);
            Action::None
        }
        KeyCode::Char('f') => {
            open_prompt(app, PromptKind::Flush);
            Action::None
        }
        KeyCode::Char('b') => {
            open_buried(app);
            Action::None
        }
        KeyCode::Char('u') => {
            let target = app.selected_tube().map(|t| (t.name.clone(), t.is_paused()));
            match target {
                Some((tube, true)) => Action::Run(Command::Pause { tube, delay: 0 }),
                Some((tube, false)) => {
                    app.set_status(format!("{tube} is not paused"), false);
                    Action::None
                }
                None => {
                    // Reachable by resting the cursor on the totals row, where
                    // silence would read as a broken key rather than as a
                    // command with nothing to act on.
                    app.set_status(no_tube_reason(app), true);
                    Action::None
                }
            }
        }
        _ => Action::None,
    }
}

/// How many rows Page Up and Page Down move the buried-jobs view's cursor.
const PAGE: isize = 10;

/// Open the list of the selected tube's buried jobs.
fn open_buried(app: &mut App) {
    match app.selected_tube() {
        Some(tube) if tube.current_jobs_buried == 0 => {
            app.set_status(format!("{} has no buried jobs", tube.name), false);
        }
        Some(tube) => app.buried = Some(buried::View::new(tube.name.clone())),
        None => app.set_status(no_tube_reason(app), true),
    }
}

/// The keys of the buried-jobs view. The ones that change server work as they
/// do elsewhere, and close it.
fn handle_buried_key(app: &mut App, key: KeyEvent) -> Action {
    let Some(view) = &mut app.buried else {
        return Action::None;
    };
    if view.open.is_some() {
        return handle_job_key(app, key);
    }
    match key.code {
        KeyCode::Char('q') => return Action::Quit,
        KeyCode::Esc | KeyCode::Char('b') => app.buried = None,
        KeyCode::Up | KeyCode::Char('k') => view.move_cursor(-1),
        KeyCode::Down | KeyCode::Char('j') => view.move_cursor(1),
        KeyCode::PageUp => view.move_cursor(-PAGE),
        KeyCode::PageDown => view.move_cursor(PAGE),
        KeyCode::Home => view.move_cursor(isize::MIN),
        KeyCode::End => view.move_cursor(isize::MAX),
        KeyCode::Enter => match app.open_job() {
            Some(id) => return Action::Peek(id),
            None => app.set_status("No job selected".to_string(), false),
        },
        KeyCode::Char('r') => {
            if let Err(why) = view.toggle_reason() {
                app.set_status(why, false);
            }
        }
        // One job, as with a job open. Kicking that one comes back to this
        // list, so if `K` took all of it, `K` and Enter pressed for one job and
        // again for the next would kick the first and then all the rest.
        KeyCode::Char('K') => app.ask_about_job(JobAct::Kick),
        KeyCode::Char('A') => {
            let tube = view.tube.clone();
            match app.kickable().map(buried::Kickable::all) {
                None => app.set_status("No list of jobs to kick yet".to_string(), false),
                Some(0) => app.set_status("No jobs left to kick".to_string(), false),
                // Not prefilled, unlike the tube's own kick, so that Enter
                // alone can't kick a list that was being gone through one by one.
                Some(_) => {
                    app.mode = Mode::Prompt { kind: PromptKind::KickBuried, tube, buf: String::new() };
                }
            }
        }
        KeyCode::Left | KeyCode::Char('h') => app.cycle_server(-1),
        KeyCode::Right | KeyCode::Char('l') => app.cycle_server(1),
        KeyCode::Char(c @ '1'..='9') => app.switch_server(c as usize - '1' as usize),
        _ => {}
    }
    Action::None
}

/// The keys of a job opened from that view. Esc goes back to the list rather
/// than to the tubes.
fn handle_job_key(app: &mut App, key: KeyEvent) -> Action {
    let Some(view) = &mut app.buried else {
        return Action::None;
    };
    let scroll = |delta| view.open.iter().for_each(|open| open.scroll(delta));
    match key.code {
        KeyCode::Char('q') => return Action::Quit,
        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('b') => view.open = None,
        KeyCode::Up | KeyCode::Char('k') => scroll(-1),
        KeyCode::Down | KeyCode::Char('j') => scroll(1),
        KeyCode::PageUp => scroll(-PAGE),
        KeyCode::PageDown => scroll(PAGE),
        KeyCode::Home => scroll(isize::MIN),
        KeyCode::End => scroll(isize::MAX),
        KeyCode::Char('K') => app.ask_about_job(JobAct::Kick),
        KeyCode::Char('d') => app.ask_about_job(JobAct::Delete),
        KeyCode::Left | KeyCode::Char('h') => app.cycle_server(-1),
        KeyCode::Right | KeyCode::Char('l') => app.cycle_server(1),
        KeyCode::Char(c @ '1'..='9') => app.switch_server(c as usize - '1' as usize),
        _ => {}
    }
    Action::None
}

/// The keys while asking whether to kick or delete a job. Saying yes closes
/// the job, so that the list is there to go on with: the cursor moves to the
/// next job when this one leaves it.
fn handle_confirm_key(app: &mut App, key: KeyEvent) -> Action {
    let Mode::Confirm { act, tube, id } = &app.mode else {
        return Action::None;
    };
    let yes = match act {
        JobAct::Kick => key.code == KeyCode::Enter,
        JobAct::Delete => matches!(key.code, KeyCode::Char('y' | 'Y')),
    };
    if yes {
        let command = Command::Job { act: *act, tube: tube.clone(), id: *id };
        app.mode = Mode::Normal;
        if let Some(view) = &mut app.buried {
            view.open = None;
        }
        return Action::Run(command);
    }
    if key.code == KeyCode::Esc {
        app.mode = Mode::Normal;
    }
    Action::None
}

/// Why a tube command has nothing to act on. The server's totals row takes the
/// cursor like a tube, so this has to name that case rather than claim nothing
/// is selected while something visibly is.
fn no_tube_reason(app: &App) -> String {
    if app.server_selected() {
        "The server row is selected \u{2014} move to a tube first".to_string()
    } else {
        "No tube selected".to_string()
    }
}

/// Open a prompt against the selected tube, refusing early when there is
/// nothing for it to do — a kick prompt on a tube with no buried or delayed
/// jobs can only ever report "kicked 0", and a flush prompt on an empty tube
/// has nothing to delete in either scope.
fn open_prompt(app: &mut App, kind: PromptKind) {
    let Some(tube) = app.selected_tube() else {
        app.set_status(no_tube_reason(app), true);
        return;
    };
    let (available, _) = kick_target(tube.current_jobs_buried, tube.current_jobs_delayed);
    // Read before the shadow below ends the borrow of the snapshot.
    let total = tube.current_total();
    let tube = tube.name.clone();

    // One match owns what each kind does, so the refusal and the prefill — both
    // of them facts about Kick — are read together rather than ten lines apart.
    // The kick bound is prefilled with everything one kick can move, so the
    // common case, clearing the whole backlog, is Shift-K then Enter.
    let buf = match kind {
        PromptKind::Pause => String::new(),
        PromptKind::Kick if available == 0 => {
            app.set_status(format!("{tube} has no buried or delayed jobs"), false);
            return;
        }
        PromptKind::Kick => available.to_string(),
        PromptKind::Flush if total == 0 => {
            app.set_status(format!("{tube} is empty"), false);
            return;
        }
        // No prefill, deliberately: typing the scope word is the act of
        // consent for a command with no undo. A tube with jobs but none
        // buried still opens, since `all` may be what is wanted.
        PromptKind::Flush => String::new(),
        PromptKind::KickBuried => unreachable!("opened from the buried-jobs view, on its own list"),
    };
    app.mode = Mode::Prompt { kind, tube, buf };
}

/// Destructures the mode once, so the buffer being read on Enter is the same
/// one the character keys wrote to. Takes the whole `App` because a flush reads
/// the live snapshot to decide whether Enter has anything to act on.
fn handle_prompt_key(app: &mut App, key: KeyEvent) -> Action {
    let Mode::Prompt { kind, tube, buf } = &mut app.mode else {
        return Action::None;
    };
    match key.code {
        KeyCode::Esc => {
            app.mode = Mode::Normal;
            Action::None
        }
        KeyCode::Enter => {
            // Copied out so the borrow of `app.mode` ends before the snapshot
            // is read.
            let (kind, tube, buf) = (*kind, tube.clone(), buf.clone());
            match prompt_command(app, kind, &tube, &buf) {
                Some(command) => {
                    app.mode = Mode::Normal;
                    Action::Run(command)
                }
                // No status message: it would linger after Esc, and the prompt
                // already flags the bad input inline while it is being typed.
                None => Action::None,
            }
        }
        KeyCode::Backspace => {
            buf.pop();
            Action::None
        }
        KeyCode::Char(c) if buf.len() < 8 => {
            buf.push(c);
            Action::None
        }
        _ => Action::None,
    }
}

/// What Enter on a prompt asks the server to do, or `None` when it would ask
/// for nothing — bad input, or a command whose count is already zero, as the
/// latest snapshot has it.
///
/// Every kind refuses a no-op, the rule `parse_count` already encodes for kick:
/// Enter on a prompt should always do something, and the hint on screen has
/// said `= nothing to delete` all along.
fn prompt_command(app: &App, kind: PromptKind, tube: &str, buf: &str) -> Option<Command> {
    let stats = app.tube_by_name(tube);
    let tube = tube.to_string();
    match kind {
        PromptKind::Pause => parse_duration(buf).map(|delay| Command::Pause { tube, delay }),
        PromptKind::Kick => parse_count(buf).map(|bound| Command::Kick { tube, bound }),
        PromptKind::Flush => {
            let scope = parse_scope(buf)?;
            (flush_target(scope, stats?) > 0).then_some(Command::Flush { tube, scope })
        }
        PromptKind::KickBuried => {
            let bound = parse_count(buf)?;
            let reason = app.buried.as_ref()?.reason.clone();
            (app.kickable()?.all() > 0).then_some(Command::KickBuried { tube, bound, reason })
        }
    }
}

/// Run a command and describe what it did. `kick` acts on the connection's
/// *used* tube rather than taking one as an argument, which is why commands get
/// their own connection: doing this on the poller's would leave it reserving
/// from whichever tube was last kicked.
async fn run_command(client: &mut TuberClient, command: &Command) -> tuber_lib::Result<String> {
    match command {
        Command::Pause { tube, delay } => {
            client.pause_tube(tube, *delay).await?;
            Ok(match delay {
                0 => format!("{tube} unpaused"),
                d => format!("{tube} paused for {}", format_secs(*d as u64)),
            })
        }
        Command::Kick { tube, bound } => {
            client.use_tube(tube).await?;
            let kicked = client.kick(*bound).await?;
            Ok(format!(
                "{tube}: kicked {kicked} job{}",
                plural(kicked as usize)
            ))
        }
        Command::KickBuried { tube, bound, reason } => {
            let kicked = client.kick_buried(tube, *bound, reason.as_deref()).await?;
            let why = reason.as_ref().map(|reason| format!(" buried for {reason}")).unwrap_or_default();
            Ok(format!("{tube}: kicked {kicked} job{}{why}", plural(kicked as usize)))
        }
        // Asked of the server, as the list can be seconds old: the job may have
        // been kicked since, and a delete would take it from under its worker.
        Command::Job { act, tube, id } => {
            match client.stats_job(*id).await {
                Ok(job) if job.state == "buried" => {}
                Ok(_) | Err(tuber_lib::Error::NotFound) => return Ok(job::no_longer_buried(*id)),
                Err(e) => return Err(e),
            }
            let done = match act {
                JobAct::Kick => client.kick_job(*id).await.map(|()| "kicked"),
                JobAct::Delete => client.delete(*id).await.map(|()| "deleted"),
            };
            match done {
                Ok(done) => Ok(format!("{tube}: {done} job {id}")),
                Err(tuber_lib::Error::NotFound) => Ok(job::no_longer_buried(*id)),
                Err(e) => Err(e),
            }
        }
        // Both flushes name their tube in the command, so neither needs a
        // `use`. A server without the extension answers UNKNOWN_COMMAND, which
        // the client raises as an error and `spawn_command` shows in red.
        Command::Flush { tube, scope } => {
            let (flushed, what) = match scope {
                FlushScope::Buried => (client.flush_buried(tube).await?, "buried "),
                FlushScope::All => (client.flush_tube(tube).await?, ""),
            };
            Ok(format!(
                "{tube}: flushed {flushed} {what}job{}",
                plural(flushed as usize)
            ))
        }
    }
}

/// Issue a command to server `server` on its own short-lived connection, then
/// refresh from the same connection so the result shows immediately instead of
/// waiting out the poll interval. `done` is told too, for the buried-jobs view.
fn spawn_command(server: usize, addr: String, command: Command, done: Arc<Notify>, tx: mpsc::Sender<PollMsg>) {
    tokio::spawn(async move {
        let result: tuber_lib::Result<(String, Snapshot)> = async {
            let mut client = TuberClient::connect(&addr).await?;
            let msg = run_command(&mut client, &command).await?;
            done.notify_one();
            Ok((msg, client.fetch_snapshot().await?))
        }
        .await;

        let (msg, error) = match result {
            Ok((msg, snap)) => {
                let _ = tx.send(PollMsg::Snapshot(server, Box::new(snap))).await;
                (msg, false)
            }
            Err(e) => (format!("{}: {e}", command.tube()), true),
        };
        let _ = tx.send(PollMsg::Status { server, msg, error }).await;
    });
}

/// Fetch what job `id` holds. Once is enough, as a job's contents never change.
fn spawn_peek(server: usize, addr: String, id: u64, tx: mpsc::Sender<PollMsg>) {
    tokio::spawn(async move {
        let job = async { TuberClient::connect(&addr).await?.peek(id).await }.await;
        let contents = match job {
            Ok(job) => Ok(job.body),
            Err(tuber_lib::Error::NotFound) => Err("This job has been deleted".to_string()),
            Err(e) => Err(format!("Can't fetch them: {e}")),
        };
        let _ = tx.send(PollMsg::Contents { server, id, contents }).await;
    });
}

/// How long the poller waits to connect again to a server that didn't answer.
const RETRY_DELAY: Duration = Duration::from_secs(2);

/// Poll server `server` at `addr` every `interval`, reconnecting when the
/// connection fails, until the app goes away or an error comes that
/// reconnecting won't fix: a proxy that refuses us, or an address that can't
/// work.
fn spawn_poller(server: usize, addr: String, interval: Duration, tx: mpsc::Sender<PollMsg>) {
    tokio::spawn(async move {
        loop {
            let mut answered = false;
            let (msg, gave_up) = match TuberClient::connect(&addr).await {
                Ok(mut client) => loop {
                    match client.fetch_snapshot().await {
                        Ok(snap) => {
                            answered = true;
                            if tx.send(PollMsg::Snapshot(server, Box::new(snap))).await.is_err() {
                                return;
                            }
                        }
                        Err(e) => break (e.to_string(), e.will_persist()),
                    }
                    tokio::time::sleep(interval).await;
                },
                Err(e) => (format!("Connect failed: {e}"), e.will_persist()),
            };
            let report = match gave_up {
                true => PollMsg::GaveUp(server, msg),
                false => PollMsg::Error(server, msg),
            };
            if tx.send(report).await.is_err() || gave_up {
                return;
            }
            // One that had been answering is worth trying at once. One that
            // connects but never answers would otherwise be tried in a spin.
            if !answered {
                tokio::time::sleep(RETRY_DELAY).await;
            }
        }
    });
}

/// The least time between one list of buried jobs and the next. Tuber searches
/// every buried job for a reason that few have, and serves nobody else
/// meanwhile: 8 ms with 200,000 buried.
const BURIED_INTERVAL: Duration = Duration::from_secs(3);

/// Keeps the buried-jobs view's list up to date until it's dropped.
struct BuriedWatcher {
    request: buried::Request,
    task: tokio::task::AbortHandle,
}

impl Drop for BuriedWatcher {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Ask the server at `addr` for `request` every `interval`, and whenever
/// `refresh` says a command has just changed things.
fn spawn_buried_watcher(
    request: buried::Request,
    addr: String,
    interval: Duration,
    refresh: Arc<Notify>,
    tx: mpsc::Sender<PollMsg>,
) -> BuriedWatcher {
    let wanted = request.clone();
    let task = tokio::spawn(async move {
        let filter = BuriedFilter { reason: wanted.reason.as_deref(), ..Default::default() };
        loop {
            let err = match TuberClient::connect(&addr).await {
                Ok(mut client) => loop {
                    match client.list_buried(&wanted.tube, &filter).await {
                        Ok(jobs) => {
                            if tx.send(PollMsg::Buried(wanted.clone(), jobs)).await.is_err() {
                                return;
                            }
                        }
                        Err(e) => break e,
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(interval) => {}
                        _ = refresh.notified() => {}
                    }
                },
                Err(e) => e,
            };
            let unknown = matches!(err, tuber_lib::Error::UnknownCommand);
            let report = match unknown {
                true => PollMsg::NoListJobs(wanted.clone()),
                false => PollMsg::BuriedError(wanted.clone(), err.to_string()),
            };
            if tx.send(report).await.is_err() || unknown || err.will_persist() {
                return;
            }
            tokio::time::sleep(RETRY_DELAY).await;
        }
    });
    BuriedWatcher { request, task: task.abort_handle() }
}

/// Watch the system appearance, and report each change from `current`.
///
/// Only changes are sent, so a redraw happens when the theme flips rather than
/// every time the appearance is checked.
fn spawn_appearance_watcher(mut current: theme::Background, tx: mpsc::Sender<PollMsg>) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(theme::APPEARANCE_POLL).await;
            let Some(background) = theme::os_appearance().await else {
                continue;
            };
            if background != current {
                current = background;
                if tx.send(PollMsg::Background(background)).await.is_err() {
                    return;
                }
            }
        }
    });
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Everything that can refuse the arguments does so here, before the
    // terminal is taken over.
    let cli = Cli::parse();
    let interval = cli.interval;
    let addrs = resolve_addrs(cli.addrs(), std::env::var(ADDRS_ENV_VAR).ok());

    // try_init enters raw mode and the alternate screen, and installs a panic
    // hook that undoes both; restore undoes them on every other way out.
    // Without a terminal (cron, a pipe) it fails, where init would panic.
    let mut terminal = ratatui::try_init().map_err(|e| {
        // Raw mode may be on if the alternate screen was what failed.
        let _ = crossterm::terminal::disable_raw_mode();
        anyhow::anyhow!("tuber-tui needs a terminal: {e}")
    })?;
    // Asked after try_init, so a run with no terminal has already failed and
    // nothing is sent to one that is not there. Asked before `run`, because
    // once crossterm is reading input it would take the reply for keypresses.
    let terminal_background = theme::ask_terminal();
    let result = run(&mut terminal, addrs, interval, terminal_background).await;
    ratatui::restore();
    result
}

async fn run(
    terminal: &mut DefaultTerminal,
    addrs: Vec<String>,
    interval: Duration,
    terminal_background: Option<theme::Background>,
) -> anyhow::Result<()> {
    // Room for a poll from each server before a sender has to wait.
    let (tx, mut rx) = mpsc::channel::<PollMsg>(4 * addrs.len());

    let (background, follow_os) =
        theme::starting_point(terminal_background, theme::os_appearance().await);
    if follow_os {
        spawn_appearance_watcher(background, tx.clone());
    }

    for (server, addr) in addrs.iter().enumerate() {
        spawn_poller(server, addr.clone(), interval, tx.clone());
    }

    let mut app = App::new(addrs);
    app.background = background;
    let mut event_stream = EventStream::new();
    let command_done = Arc::new(Notify::new());
    let mut buried_watcher: Option<BuriedWatcher> = None;

    // Initial render
    terminal.draw(|f| ui::render(f, &app))?;

    loop {
        tokio::select! {
            Some(msg) = rx.recv() => {
                match msg {
                    PollMsg::Snapshot(server, snap) => app.update(server, *snap),
                    PollMsg::Error(server, e) => app.set_error(server, e),
                    PollMsg::GaveUp(server, e) => app.give_up(server, e),
                    PollMsg::Status { server, msg, error } => app.set_status_for(server, msg, error),
                    PollMsg::Buried(request, jobs) => app.set_buried(&request, jobs),
                    PollMsg::BuriedError(request, e) => app.set_buried_error(&request, e),
                    PollMsg::NoListJobs(request) => app.refuse_buried(&request),
                    PollMsg::Contents { server, id, contents } => app.set_contents(server, id, contents),
                    PollMsg::Background(background) => app.background = background,
                }
                terminal.draw(|f| ui::render(f, &app))?;
            }
            Some(Ok(event)) = event_stream.next() => {
                // Only redraw for events that can change the frame. Key release
                // and repeat events arrive on some terminals and would
                // otherwise cost a full render each.
                let redraw = match event {
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        match handle_key(&mut app, key) {
                            Action::Quit => break,
                            // The server on screen: a prompt cannot be carried
                            // to another, so it is the one the command was
                            // asked of.
                            Action::Run(command) => spawn_command(
                                app.active,
                                app.server().addr.clone(),
                                command,
                                command_done.clone(),
                                tx.clone(),
                            ),
                            Action::Peek(id) => {
                                spawn_peek(app.active, app.server().addr.clone(), id, tx.clone());
                            }
                            Action::None => {}
                        }
                        true
                    }
                    // The chart/stats split is derived from the frame height,
                    // so a resize must re-render.
                    Event::Resize(_, _) => true,
                    _ => false,
                };
                if redraw {
                    terminal.draw(|f| ui::render(f, &app))?;
                }
            }
        }

        // Watch the list that's on screen, and no other.
        let wanted = app.buried_request();
        if buried_watcher.as_ref().map(|w| &w.request) != wanted.as_ref() {
            buried_watcher = wanted.map(|request| {
                let addr = app.servers[request.server].addr.clone();
                let every = interval.max(BURIED_INTERVAL);
                spawn_buried_watcher(request, addr, every, command_done.clone(), tx.clone())
            });
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use app::test_support::{app_with, tube};
    use app::{FlushScope, Selection};
    use crossterm::event::KeyModifiers;

    fn cli_addrs(args: &[&str]) -> Result<Vec<String>, clap::Error> {
        Cli::try_parse_from(std::iter::once("tuber-tui").chain(args.iter().copied())).map(|c| c.addrs())
    }

    /// `Duration::from_secs_f64` panics on a negative, NaN or huge interval,
    /// and did so with the terminal already in raw mode and the alternate
    /// screen. Such a value is refused while parsing, before the terminal is
    /// touched.
    #[test]
    fn an_interval_that_is_not_a_positive_time_is_refused() {
        for bad in ["-1", "NaN", "inf", "0", "1e300"] {
            let parsed = Cli::try_parse_from(["tuber-tui", &format!("--interval={bad}")]);
            assert!(parsed.is_err(), "--interval={bad} was accepted");
        }
        let parsed = Cli::try_parse_from(["tuber-tui", "--interval=0.5"]).unwrap();
        assert_eq!(parsed.interval, Duration::from_millis(500));
    }

    /// `-a`/`--addr` is how tuber-cli takes the address, so it works here too,
    /// beside the bare HOST.
    #[test]
    fn the_address_is_a_bare_host_or_addr_as_in_tuber_cli() {
        assert_eq!(cli_addrs(&[]).unwrap(), Vec::<String>::new());
        assert_eq!(cli_addrs(&["hetz01:11331"]).unwrap(), ["hetz01:11331"]);
        assert_eq!(cli_addrs(&["--addr", "hetz01:11331"]).unwrap(), ["hetz01:11331"]);
        assert_eq!(cli_addrs(&["-a", ":11301", "-i", "0.5"]).unwrap(), [":11301"]);
    }

    /// Several servers, in the order given: that order is their numbering.
    #[test]
    fn several_servers_keep_their_order() {
        assert_eq!(cli_addrs(&["hetz02", "hetz01", "-i", "2"]).unwrap(), ["hetz02", "hetz01"]);
        assert_eq!(cli_addrs(&["-a", "hetz02", "--addr", "hetz01"]).unwrap(), ["hetz02", "hetz01"]);
    }

    #[test]
    fn a_host_and_addr_together_are_refused() {
        let err = cli_addrs(&["hetz01:11331", "--addr", "hetz01:11300"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    fn strings(addrs: &[&str]) -> Vec<String> {
        addrs.iter().map(|a| a.to_string()).collect()
    }

    /// Each address is completed as tuber-cli would complete it.
    #[test]
    fn every_given_address_is_resolved() {
        assert_eq!(
            resolve_addrs(strings(&["hetz01", ":11301"]), None),
            ["hetz01:11300", "localhost:11301"]
        );
        assert_eq!(resolve_addrs(Vec::new(), None).len(), 1, "no address still means one server");
    }

    /// `TUBER_URLS` stands in for the arguments, in its own order, and the
    /// arguments win when there are both.
    #[test]
    fn tuber_urls_lists_the_servers_when_none_are_given() {
        let listed = Some("misc01:11300,hetz01".to_string());
        assert_eq!(resolve_addrs(Vec::new(), listed.clone()), ["misc01:11300", "hetz01:11300"]);
        assert_eq!(resolve_addrs(strings(&["staging"]), listed), ["staging:11300"]);
    }

    #[test]
    fn a_list_may_use_commas_spaces_or_both() {
        for list in ["a,b", "a b", "a, b", " a ,\tb, ", "a,,b"] {
            assert_eq!(split_addrs(list), ["a", "b"], "{list:?}");
        }
    }

    /// Set but empty is passed over, as a blank `TUBER_URL` is.
    #[test]
    fn a_blank_tuber_urls_falls_through() {
        for blank in ["", "  ", " , ,"] {
            assert_eq!(resolve_addrs(Vec::new(), Some(blank.to_string())).len(), 1, "{blank:?}");
        }
    }

    /// Two servers with different tubes, the first on screen.
    fn two_servers() -> App {
        let mut app = App::new(vec!["hetz01:11300".to_string(), "hetz02:11300".to_string()]);
        for (server, name) in [(0, "q"), (1, "other")] {
            app.update(
                server,
                Snapshot::new(
                    tuber_lib::model::ServerStats::from_yaml("version: tuber 0.18.0\n"),
                    vec![tube(name, 0, 0, 0, 3)],
                ),
            );
        }
        app
    }

    #[test]
    fn arrows_and_vim_keys_switch_servers_and_wrap() {
        let mut app = two_servers();
        for (key, expected) in [
            (KeyCode::Right, 1),
            (KeyCode::Right, 0),
            (KeyCode::Left, 1),
            (KeyCode::Char('h'), 0),
            (KeyCode::Char('l'), 1),
        ] {
            assert_eq!(press(&mut app, key), Action::None);
            assert_eq!(app.active, expected, "after {key:?}");
        }
    }

    #[test]
    fn number_keys_jump_to_a_server_and_ignore_missing_ones() {
        let mut app = two_servers();
        press(&mut app, KeyCode::Char('2'));
        assert_eq!(app.active, 1);
        press(&mut app, KeyCode::Char('1'));
        assert_eq!(app.active, 0);
        press(&mut app, KeyCode::Char('9'));
        assert_eq!(app.active, 0, "there is no ninth server");
    }

    /// The cursor is the server's own: each lands on its own first tube, and
    /// keeps its place across a switch.
    #[test]
    fn each_server_keeps_its_own_cursor() {
        let mut app = two_servers();
        assert_eq!(app.server().selected, Some(Selection::Tube("q".to_string())));
        press(&mut app, KeyCode::Down);
        assert_eq!(app.server().selected, Some(Selection::Server));
        press(&mut app, KeyCode::Right);
        assert_eq!(app.server().selected, Some(Selection::Tube("other".to_string())));
        press(&mut app, KeyCode::Left);
        assert_eq!(app.server().selected, Some(Selection::Server), "lost its place");
    }

    /// A prompt is for the server it was opened on, so it cannot be carried to
    /// another: ← and → are just keys it does not take.
    #[test]
    fn an_open_prompt_pins_the_server() {
        let mut app = two_servers();
        press(&mut app, KeyCode::Char('K'));
        assert!(prompt(&app).is_some(), "the kick prompt did not open");
        for key in [KeyCode::Right, KeyCode::Left, KeyCode::Char('2')] {
            press(&mut app, key);
            assert_eq!(app.active, 0, "{key:?} switched servers under a prompt");
        }
    }

    /// A poll from a server out of view updates that server and nothing on
    /// screen.
    #[test]
    fn a_snapshot_lands_on_its_own_server() {
        let mut app = two_servers();
        app.update(
            1,
            Snapshot::new(
                tuber_lib::model::ServerStats::from_yaml("version: tuber 0.18.0\n"),
                vec![tube("fresh", 1, 0, 0, 0)],
            ),
        );
        assert_eq!(app.tube_by_name("q").map(|t| t.name.as_str()), Some("q"));
        assert!(app.tube_by_name("fresh").is_none(), "server 2's tube is on screen");
        app.set_error(1, "Connect failed".to_string());
        assert!(app.server().error.is_none(), "server 2's error is on screen");
        assert!(app.servers[1].error.is_some());
    }

    /// A one-connection-at-a-time server that answers whatever it's sent with
    /// `answer` and hangs up, counting the connections.
    async fn answering(answer: &'static [u8]) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = count.clone();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = stream.read(&mut [0; 4096]).await;
                let _ = stream.write_all(answer).await;
            }
        });
        (addr, count)
    }

    /// A refusal that will stand ends the polling, rather than knocking on a
    /// proxy's door every two seconds; the address's own mistakes do too.
    #[tokio::test]
    async fn polling_stops_on_an_error_that_will_persist() {
        let (proxy, _) = answering(b"HTTP/1.1 401 Unauthorized\r\n\r\n").await;
        let (http_port, _) = answering(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
        let (queue_port, _) = answering(b"UNKNOWN_COMMAND\r\n").await;
        for (addr, says) in [
            (format!("http://{proxy}"), "401 Unauthorized"),
            (http_port, "give it as http://"),
            (format!("http://{queue_port}"), "give it as 127.0.0.1:"),
            ("beanstalk://q:11300".to_string(), "expected host:port"),
        ] {
            let (tx, mut rx) = mpsc::channel(4);
            spawn_poller(0, addr.clone(), Duration::from_millis(1), tx);
            match rx.recv().await {
                Some(PollMsg::GaveUp(0, msg)) => assert!(msg.contains(says), "{addr}: {msg}"),
                _ => panic!("{addr}: polling goes on"),
            }
            assert!(rx.recv().await.is_none(), "{addr}: the poller is still there");
        }
    }

    /// A server that takes connections and then fails each is tried again
    /// after a wait, as one that refuses them is, and not in a spin.
    #[tokio::test]
    async fn a_server_that_only_hangs_up_is_not_polled_in_a_spin() {
        for (answer, scheme) in [(&b""[..], ""), (b"HTTP/1.1 503 Service Unavailable\r\n\r\n", "http://")] {
            let (addr, connections) = answering(answer).await;
            let (tx, mut rx) = mpsc::channel(4);
            spawn_poller(0, format!("{scheme}{addr}"), Duration::from_millis(1), tx);
            assert!(matches!(rx.recv().await, Some(PollMsg::Error(0, _))));
            let more = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await;
            assert!(more.is_err(), "tried again at once");
            assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    /// A plain press. `handle_key` is only ever reached for `KeyEventKind::Press`
    /// — the filter is in the select loop — so the default kind is right here.
    fn press(app: &mut App, code: KeyCode) -> Action {
        handle_key(app, KeyEvent::new(code, KeyModifiers::NONE))
    }

    /// Type a buffer into an open prompt, one character at a time.
    fn type_in(app: &mut App, text: &str) {
        for c in text.chars() {
            press(app, KeyCode::Char(c));
        }
    }

    /// The open prompt's kind, tube and buffer. `None` in Normal mode.
    fn prompt(app: &App) -> Option<(PromptKind, String, String)> {
        match &app.mode {
            Mode::Prompt { kind, tube, buf } => Some((*kind, tube.clone(), buf.clone())),
            Mode::Normal | Mode::Confirm { .. } => None,
        }
    }

    fn status(app: &App) -> (String, bool) {
        let s = app.status.as_ref().expect("a status was set");
        (s.msg.clone(), s.error)
    }

    /// A tube holding work in every state, with the cursor on it.
    fn app_on_tube() -> App {
        let mut app = app_with(vec![tube("q", 5, 12, 3, 23)]);
        app.server_mut().selected = Some(Selection::Tube("q".to_string()));
        app
    }

    #[test]
    fn flush_refuses_the_server_row() {
        let mut app = app_on_tube();
        app.server_mut().selected = Some(Selection::Server);
        assert_eq!(press(&mut app, KeyCode::Char('f')), Action::None);
        assert!(prompt(&app).is_none(), "no prompt on the server row");
        assert!(status(&app).1, "the refusal is an error");
    }

    #[test]
    fn flush_refuses_a_tube_with_no_jobs() {
        let mut app = app_with(vec![tube("q", 0, 0, 0, 0)]);
        app.server_mut().selected = Some(Selection::Tube("q".to_string()));
        assert_eq!(press(&mut app, KeyCode::Char('f')), Action::None);
        assert!(prompt(&app).is_none());
        // Not an error: the key worked, there is simply nothing to delete.
        assert_eq!(status(&app), ("q is empty".to_string(), false));
    }

    #[test]
    fn flush_opens_an_empty_prompt() {
        let mut app = app_on_tube();
        press(&mut app, KeyCode::Char('f'));
        assert_eq!(
            prompt(&app),
            Some((PromptKind::Flush, "q".to_string(), String::new())),
            "the scope word is the deliberate act, so nothing is prefilled"
        );
    }

    #[test]
    fn typing_all_flushes_the_whole_tube() {
        let mut app = app_on_tube();
        press(&mut app, KeyCode::Char('f'));
        type_in(&mut app, "all");
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Action::Run(Command::Flush {
                tube: "q".to_string(),
                scope: FlushScope::All,
            })
        );
        assert!(prompt(&app).is_none(), "the prompt closes on a command");
    }

    #[test]
    fn a_bare_b_flushes_the_buried_jobs() {
        let mut app = app_on_tube();
        press(&mut app, KeyCode::Char('f'));
        type_in(&mut app, "b");
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Action::Run(Command::Flush {
                tube: "q".to_string(),
                scope: FlushScope::Buried,
            })
        );
    }

    #[test]
    fn enter_does_nothing_until_the_scope_names_jobs_that_exist() {
        // A tube with jobs but none buried still opens the prompt, since `all`
        // may be what is wanted — but `buried` there can only report 0.
        let mut app = app_with(vec![tube("q", 5, 0, 3, 0)]);
        app.server_mut().selected = Some(Selection::Tube("q".to_string()));

        for buf in ["", "x", "b"] {
            press(&mut app, KeyCode::Char('f'));
            type_in(&mut app, buf);
            assert_eq!(press(&mut app, KeyCode::Enter), Action::None, "buf {buf:?}");
            assert!(
                prompt(&app).is_some(),
                "the prompt stays open on {buf:?} so it can be corrected"
            );
            press(&mut app, KeyCode::Esc);
        }
    }

    #[test]
    fn esc_closes_the_flush_prompt() {
        let mut app = app_on_tube();
        press(&mut app, KeyCode::Char('f'));
        assert_eq!(press(&mut app, KeyCode::Esc), Action::None);
        assert!(prompt(&app).is_none());
    }

    fn buried_job(id: u64, reason: &str) -> BuriedJob {
        BuriedJob::from_line(&format!("{id} tube=q buried-at=2026-12-15T14:03:11Z bury-reason={reason}")).unwrap()
    }

    /// The buried-jobs view open on `q`, listing three jobs, two of them
    /// buried for `KeyError`.
    fn app_on_buried() -> App {
        let mut app = app_on_tube();
        assert_eq!(press(&mut app, KeyCode::Char('b')), Action::None);
        let request = app.buried_request().expect("b opened no view");
        assert_eq!((request.server, request.tube.as_str(), &request.reason), (0, "q", &None));
        app.set_buried(&request, vec![buried_job(1, "KeyError"), buried_job(2, "Timeout"), buried_job(3, "KeyError")]);
        app
    }

    #[test]
    fn b_opens_the_buried_jobs_of_a_tube_that_has_some() {
        let mut app = app_on_buried();
        press(&mut app, KeyCode::Esc);
        assert!(app.buried.is_none(), "Esc left it open");
        press(&mut app, KeyCode::Char('b'));
        press(&mut app, KeyCode::Char('b'));
        assert!(app.buried.is_none(), "b left it open");

        app.server_mut().selected = Some(Selection::Server);
        press(&mut app, KeyCode::Char('b'));
        assert!(app.buried.is_none() && status(&app).1, "the server row has no jobs of its own");

        let mut app = app_with(vec![tube("q", 5, 0, 0, 0)]);
        press(&mut app, KeyCode::Char('b'));
        assert!(app.buried.is_none());
        assert_eq!(status(&app), ("q has no buried jobs".to_string(), false));
    }

    /// What's listed is what `A` kicks: all the tube's buried jobs, or once the
    /// list is narrowed, only those with its reason.
    #[test]
    fn kicking_them_all_takes_what_is_listed() {
        let kick = |app: &mut App| {
            press(app, KeyCode::Char('A'));
            let (kind, _, buf) = prompt(app).expect("no prompt");
            assert_eq!((kind, buf.as_str()), (PromptKind::KickBuried, ""));
            assert_eq!(press(app, KeyCode::Enter), Action::None, "Enter alone kicked some");
            let listed = app.kickable().unwrap().all();
            type_in(app, &listed.to_string());
            press(app, KeyCode::Enter)
        };
        let mut app = app_on_buried();
        let all = Command::KickBuried { tube: "q".to_string(), bound: 3, reason: None };
        assert_eq!(kick(&mut app), Action::Run(all));

        press(&mut app, KeyCode::Char('r'));
        let same = Command::KickBuried { tube: "q".to_string(), bound: 2, reason: Some("KeyError".to_string()) };
        assert_eq!(kick(&mut app), Action::Run(same));
        assert!(app.buried.is_some(), "the view closed, so there's no seeing what's left");

        // Esc closes the prompt first, and the view after.
        press(&mut app, KeyCode::Char('A'));
        press(&mut app, KeyCode::Esc);
        assert!(prompt(&app).is_none() && app.buried.is_some());
    }

    /// `K` is the same key with a job open and on the list, where you are again
    /// after using it. So it has to mean the same: one job, the one in hand.
    #[test]
    fn k_kicks_one_job_wherever_it_is_pressed() {
        let mut app = app_on_buried();
        let request = app.buried_request().unwrap();
        let mut left = vec![buried_job(1, "KeyError"), buried_job(2, "Timeout"), buried_job(3, "KeyError")];
        press(&mut app, KeyCode::Enter);
        while let Some(id) = left.first().map(|job| job.id) {
            assert_eq!(press(&mut app, KeyCode::Char('K')), Action::None, "{id} without asking");
            assert!(prompt(&app).is_none(), "asked how many");
            let one = Command::Job { act: JobAct::Kick, tube: "q".to_string(), id };
            assert_eq!(press(&mut app, KeyCode::Enter), Action::Run(one));
            left.remove(0);
            app.set_buried(&request, left.clone());
        }
        press(&mut app, KeyCode::Char('K'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(status(&app), ("No job selected".to_string(), false));
    }

    /// With nothing listed there's nothing to count, so nothing to ask.
    #[test]
    fn there_is_no_kicking_a_list_that_is_empty_or_not_here_yet() {
        let mut app = app_on_buried();
        let request = app.buried_request().unwrap();
        press(&mut app, KeyCode::Char('A'));
        type_in(&mut app, "3");
        app.set_buried(&request, Vec::new());
        assert_eq!(press(&mut app, KeyCode::Enter), Action::None, "they went while the prompt was open");
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('A'));
        assert!(prompt(&app).is_none());

        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('b'));
        for key in ['A', 'K'] {
            press(&mut app, KeyCode::Char(key));
            assert!(matches!(app.mode, Mode::Normal), "nothing is listed yet");
        }
    }

    /// The keys that act on a tube are for the list of them, where there's a
    /// cursor to say which.
    #[test]
    fn the_buried_jobs_have_their_own_keys() {
        let mut app = app_on_buried();
        for key in ['f', 'p', 'u', 's', 'e'] {
            assert_eq!(press(&mut app, KeyCode::Char(key)), Action::None);
            assert!(prompt(&app).is_none() && app.buried.is_some(), "{key}");
        }
        assert!(app.hide_empty && app.sort == app::SortMode::Name);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.buried.as_ref().unwrap().selected_job().unwrap().id, 2);
        assert_eq!(app.server().selected, Some(Selection::Tube("q".to_string())), "the tubes' cursor moved");
        assert_eq!(press(&mut app, KeyCode::Char('q')), Action::Quit);
    }

    /// Enter opens the job under the cursor, and Esc goes back a step at a
    /// time: to the list, with the cursor where it was, then to the tubes.
    #[test]
    fn enter_opens_a_job_and_esc_goes_back_to_the_list() {
        for back in [KeyCode::Esc, KeyCode::Enter, KeyCode::Char('b')] {
            let mut app = app_on_buried();
            press(&mut app, KeyCode::Down);
            assert_eq!(press(&mut app, KeyCode::Enter), Action::Peek(2));
            // These move or narrow the list, and it isn't on screen.
            for key in [KeyCode::Char('r'), KeyCode::Down, KeyCode::End] {
                assert_eq!(press(&mut app, key), Action::None);
            }
            assert_eq!(press(&mut app, back), Action::None);
            let view = app.buried.as_ref().expect("the list closed too");
            assert!(view.open.is_none() && view.reason.is_none(), "{back:?}");
            assert_eq!(view.selected_job().unwrap().id, 2);
            press(&mut app, KeyCode::Esc);
            assert!(app.buried.is_none());
        }
        let mut app = app_on_buried();
        press(&mut app, KeyCode::Enter);
        assert_eq!(press(&mut app, KeyCode::Char('q')), Action::Quit);
    }

    /// The job on screen is the one kicked or deleted, wherever it is in the
    /// list, and the list is back for the next.
    #[test]
    fn an_open_job_can_be_kicked_or_deleted() {
        for (key, yes, act) in [
            (KeyCode::Char('K'), KeyCode::Enter, JobAct::Kick),
            (KeyCode::Char('d'), KeyCode::Char('y'), JobAct::Delete),
        ] {
            let mut app = app_on_buried();
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Enter);
            assert_eq!(press(&mut app, key), Action::None, "{act:?} without asking");
            assert!(matches!(app.mode, Mode::Confirm { .. }));
            press(&mut app, KeyCode::Esc);
            assert!(matches!(app.mode, Mode::Normal));
            assert!(app.buried.as_ref().unwrap().open.is_some(), "Esc closed the job too");

            press(&mut app, key);
            let command = Command::Job { act, tube: "q".to_string(), id: 2 };
            assert_eq!(press(&mut app, yes), Action::Run(command));
            assert!(matches!(app.mode, Mode::Normal));
            assert!(app.buried.as_ref().unwrap().open.is_none());

            let request = app.buried_request().unwrap();
            app.set_buried(&request, vec![buried_job(1, "KeyError"), buried_job(3, "KeyError")]);
            assert_eq!(app.buried.as_ref().unwrap().selected_job().unwrap().id, 3, "not on to the next job");
        }
    }

    /// Enter is what opened the job, so one press too many mustn't delete it.
    #[test]
    fn only_y_deletes_a_job() {
        let mut app = app_on_buried();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('d'));
        for key in [KeyCode::Enter, KeyCode::Char('d'), KeyCode::Char('q'), KeyCode::Char('2'), KeyCode::Right] {
            assert_eq!(press(&mut app, key), Action::None, "{key:?}");
            assert!(matches!(app.mode, Mode::Confirm { .. }), "{key:?}");
        }
        // And there's no deleting from the list, where you can't see what it is.
        let mut app = app_on_buried();
        assert_eq!(press(&mut app, KeyCode::Char('d')), Action::None);
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn a_job_that_is_no_longer_buried_is_left_alone() {
        let mut app = app_on_buried();
        press(&mut app, KeyCode::Enter);
        let request = app.buried_request().unwrap();
        app.set_buried(&request, vec![buried_job(2, "Timeout")]);
        for key in ['K', 'd'] {
            press(&mut app, KeyCode::Char(key));
            assert!(matches!(app.mode, Mode::Normal), "{key}");
            assert_eq!(status(&app), ("Job 1 is no longer buried".to_string(), false));
        }
    }

    /// What's on screen can be seconds old, so the server has the last word
    /// on whether the job is still buried.
    #[tokio::test]
    async fn a_job_is_kicked_or_deleted_only_if_it_is_still_buried() {
        let run = |act, state: &'static str, reply: &'static str| async move {
            let (addr, mut sent) = replying(move |command| match command.split(' ').next() {
                Some("stats-job") if state.is_empty() => "NOT_FOUND\r\n".to_string(),
                Some("stats-job") => {
                    let stats = format!("---\nid: 42\nstate: {state}\n");
                    format!("OK {}\r\n{stats}\r\n", stats.len())
                }
                _ => reply.to_string(),
            })
            .await;
            let mut client = TuberClient::connect(&addr).await.unwrap();
            let command = Command::Job { act, tube: "q".to_string(), id: 42 };
            let said = run_command(&mut client, &command).await.map_err(|e| e.to_string());
            drop(client);
            let mut commands = Vec::new();
            while let Some(command) = sent.recv().await.filter(|command| command != "hung up") {
                commands.push(command);
            }
            (said, commands)
        };
        let gone = Ok("Job 42 is no longer buried".to_string());

        let (said, sent) = run(JobAct::Kick, "buried", "KICKED\r\n").await;
        assert_eq!((said, sent[1].as_str()), (Ok("q: kicked job 42".to_string()), "kick-job 42"));
        let (said, sent) = run(JobAct::Delete, "buried", "DELETED\r\n").await;
        assert_eq!((said, sent[1].as_str()), (Ok("q: deleted job 42".to_string()), "delete 42"));
        // It went between the one command and the other.
        assert_eq!(run(JobAct::Delete, "buried", "NOT_FOUND\r\n").await.0, gone);

        for state in ["ready", "reserved", "delayed", ""] {
            for act in [JobAct::Kick, JobAct::Delete] {
                let (said, sent) = run(act, state, "DELETED\r\n").await;
                assert_eq!(said, gone, "{act:?} {state}");
                assert_eq!(sent, ["stats-job 42"], "{act:?} {state}");
            }
        }
    }

    #[test]
    fn enter_on_an_empty_list_opens_nothing() {
        let mut app = app_on_buried();
        let request = app.buried_request().unwrap();
        app.set_buried(&request, Vec::new());
        assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
        assert!(app.buried.as_ref().unwrap().open.is_none());
        assert_eq!(status(&app), ("No job selected".to_string(), false));
    }

    /// The view is of one server's tube, so it doesn't follow to another.
    #[test]
    fn switching_server_closes_the_buried_jobs() {
        for key in [KeyCode::Right, KeyCode::Char('2')] {
            let mut app = two_servers();
            press(&mut app, KeyCode::Char('b'));
            assert!(app.buried.is_some());
            press(&mut app, KeyCode::Char('1'));
            assert!(app.buried.is_some(), "it was already on 1");
            press(&mut app, key);
            assert!(app.active == 1 && app.buried.is_none(), "{key:?}");
        }
    }

    /// As [`replying`], with the one reply to everything.
    async fn listing(reply: &'static str) -> (String, mpsc::UnboundedReceiver<String>) {
        replying(move |_| reply.to_string()).await
    }

    /// Answers each command on each connection as `reply` says, and reports it.
    async fn replying(
        reply: impl Fn(&str) -> String + Clone + Send + 'static,
    ) -> (String, mpsc::UnboundedReceiver<String>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (sent, received) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (sent, reply) = (sent.clone(), reply.clone());
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    while stream.read_line(&mut line).await.unwrap_or(0) > 0 {
                        let answer = reply(line.trim_end());
                        let _ = sent.send(line.trim_end().to_string());
                        line.clear();
                        let _ = stream.write_all(answer.as_bytes()).await;
                    }
                    let _ = sent.send("hung up".to_string());
                });
            }
        });
        (addr, received)
    }

    /// The list is asked for at once, and again when a command has changed
    /// things rather than when the interval is up. The asking ends with the
    /// view.
    #[tokio::test]
    async fn the_list_is_refreshed_after_a_command_and_stops_with_the_view() {
        let (addr, mut sent) = listing("OK 20\r\n---\n- 42 tube=emails\r\n").await;
        let (tx, mut rx) = mpsc::channel(4);
        let refresh = Arc::new(Notify::new());
        let request = buried::Request { server: 0, tube: "emails".to_string(), reason: Some("KeyError".to_string()) };
        let watcher = spawn_buried_watcher(request.clone(), addr, Duration::from_secs(3600), refresh.clone(), tx);
        for _ in 0..2 {
            match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                Ok(Some(PollMsg::Buried(answered, jobs))) => assert_eq!((answered, jobs[0].id), (request.clone(), 42)),
                _ => panic!("no list"),
            }
            assert_eq!(sent.recv().await.unwrap(), "list-jobs emails buried reason=KeyError");
            refresh.notify_one();
        }
        assert!(rx.recv().await.is_some());
        assert_eq!(sent.recv().await.unwrap(), "list-jobs emails buried reason=KeyError");
        drop(watcher);
        assert_eq!(sent.recv().await.unwrap(), "hung up");
        assert!(rx.recv().await.is_none(), "still asking");
    }

    /// An older tuber, or beanstalkd, won't have it the next time either.
    #[tokio::test]
    async fn a_server_that_cannot_list_jobs_is_asked_once() {
        let (addr, mut sent) = listing("UNKNOWN_COMMAND\r\n").await;
        let (tx, mut rx) = mpsc::channel(4);
        let request = buried::Request { server: 0, tube: "emails".to_string(), reason: None };
        let _watcher = spawn_buried_watcher(request.clone(), addr, Duration::from_millis(1), Arc::default(), tx);
        assert!(matches!(rx.recv().await, Some(PollMsg::NoListJobs(refused)) if refused == request));
        assert!(rx.recv().await.is_none(), "still asking");
        assert_eq!(sent.recv().await.unwrap(), "list-jobs emails buried");
        assert_eq!(sent.recv().await.unwrap(), "hung up");
    }

    #[tokio::test]
    async fn a_job_is_fetched_by_its_id() {
        for (reply, expected) in [
            ("FOUND 42 5\r\nhe\r\nl\r\n", Ok(b"he\r\nl".to_vec())),
            ("NOT_FOUND\r\n", Err("This job has been deleted".to_string())),
        ] {
            let (addr, mut sent) = listing(reply).await;
            let (tx, mut rx) = mpsc::channel(4);
            spawn_peek(3, addr, 42, tx);
            match rx.recv().await {
                Some(PollMsg::Contents { server: 3, id: 42, contents }) => assert_eq!(contents, expected),
                _ => panic!("no contents"),
            }
            assert_eq!(sent.recv().await.unwrap(), "peek 42");
            assert_eq!(sent.recv().await.unwrap(), "hung up");
        }
    }
}
