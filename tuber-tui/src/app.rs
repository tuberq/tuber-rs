use crate::buried;
use crate::theme::Background;
use std::time::{Duration, Instant};
use tuber_lib::model::{Snapshot, TubeStats};

/// How long a command result stays on screen.
const STATUS_TTL: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortMode {
    Name,
    Size,
}

impl SortMode {
    pub fn next(self) -> Self {
        match self {
            SortMode::Name => SortMode::Size,
            SortMode::Size => SortMode::Name,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SortMode::Name => "name",
            SortMode::Size => "size",
        }
    }
}

/// What a prompt is collecting. The prompt machinery — buffer editing, Esc,
/// Enter — is identical for all of them; only parsing and wording differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptKind {
    /// A pause duration, parsed by [`parse_duration`].
    Pause,
    /// A kick bound, parsed by [`parse_count`].
    Kick,
    /// A flush scope, parsed by [`parse_scope`].
    Flush,
    /// As `Kick`, but of all the jobs the buried-jobs view lists.
    KickBuried,
}

/// What can be done to the job that's open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobAct {
    Kick,
    Delete,
}

pub enum Mode {
    Normal,
    /// Asking whether to do `act` to job `id` of `tube`.
    Confirm {
        act: JobAct,
        tube: String,
        id: u64,
    },
    /// Awaiting input for `tube`. `buf` is the raw keyed input.
    Prompt {
        kind: PromptKind,
        tube: String,
        buf: String,
    },
}

pub struct Status {
    pub msg: String,
    pub error: bool,
    pub at: Instant,
    /// The server it is about, as an index into [`App::servers`]. A command's
    /// result can land after you have switched away, and then has to say whose
    /// it is.
    pub server: usize,
}

/// What the cursor is on.
///
/// An enum rather than an `Option<String>` because the server's totals row is
/// selectable like a tube, and a tube may legitimately be named "server" — so
/// the row cannot be identified by a sentinel name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selection {
    Tube(String),
    /// The totals row below the last tube. Selecting it turns the detail pane
    /// over to the server, which is why there is no separate server page: the
    /// cursor already says what the pane should describe.
    Server,
}

impl Selection {
    /// The tube's name, or `None` when the cursor is on the server row.
    pub fn tube_name(&self) -> Option<&str> {
        match self {
            Selection::Tube(name) => Some(name),
            Selection::Server => None,
        }
    }

    /// What the row is called on screen. Read by both the chart's totals row and
    /// the detail pane's heading, so the two cannot come to call it different
    /// things.
    pub fn label(&self) -> &str {
        match self {
            Selection::Tube(name) => name,
            Selection::Server => "server",
        }
    }
}

/// One server being watched: what it last reported, and where the cursor is on
/// it. Every server is polled all the time, not just the one on screen, so a
/// switch shows rates at once and the server list can flag trouble on a server
/// you are not looking at.
pub struct Server {
    /// The address we dialled, as resolved from the argument or the address
    /// env vars (`tuber_lib::ADDR_ENV_VARS`).
    ///
    /// Worth holding because it is the only identity of the server the *client*
    /// is sure of: `stats` reports the server's own `hostname`, which inside a
    /// container is the container ID, so it answers "which box is this" rather
    /// than "which server am I watching".
    pub addr: String,
    pub current: Option<Snapshot>,
    pub previous: Option<Snapshot>,
    pub error: Option<String>,
    /// Whether polling has stopped over `error`, which trying again won't fix.
    pub gave_up: bool,
    /// Selection is held by tube *name*, never row index: the list re-sorts
    /// on every poll and an index would slide onto a different tube.
    ///
    /// Per server, because tube names are: a cursor on `covers` here means
    /// nothing on a server with no such tube.
    pub selected: Option<Selection>,
}

impl Server {
    fn new(addr: String) -> Self {
        Self {
            addr,
            current: None,
            previous: None,
            error: None,
            gave_up: false,
            selected: None,
        }
    }
}

pub struct App {
    /// The servers, in the order they were given. Never empty. A server's
    /// place in this list is its number in the server list and its number key.
    pub servers: Vec<Server>,
    /// The one on screen, as an index into `servers`.
    pub active: usize,
    // The view's settings, shared by every server: switching servers should
    // not also change how the list is sorted or filtered.
    pub sort: SortMode,
    pub mode: Mode,
    /// The list of one tube's buried jobs, while it's open in place of the
    /// tubes. The tube is one of the server on screen.
    pub buried: Option<buried::View>,
    pub hide_empty: bool,
    pub status: Option<Status>,
    /// Light or dark, for the band behind the selected row. Kept current by
    /// main as the theme changes.
    pub background: Background,
}

impl App {
    /// An app watching `addrs`, the first on screen.
    ///
    /// # Panics
    ///
    /// When `addrs` is empty: there is always a server on screen.
    pub fn new(addrs: Vec<String>) -> Self {
        assert!(!addrs.is_empty(), "an app needs a server to watch");
        Self {
            servers: addrs.into_iter().map(Server::new).collect(),
            active: 0,
            sort: SortMode::Name,
            mode: Mode::Normal,
            buried: None,
            // Empty tubes are hidden by default: on a real server most tubes
            // are empty most of the time, and they crowd out the ones doing
            // work. Paused tubes stay visible even at zero — see pinned.
            hide_empty: true,
            status: None,
            background: Background::default(),
        }
    }

    /// The server on screen.
    pub fn server(&self) -> &Server {
        &self.servers[self.active]
    }

    pub fn server_mut(&mut self) -> &mut Server {
        &mut self.servers[self.active]
    }

    /// Record server `index`'s latest snapshot. An index past the list is
    /// ignored.
    pub fn update(&mut self, index: usize, snapshot: Snapshot) {
        let Some(server) = self.servers.get_mut(index) else {
            return;
        };
        server.previous = server.current.take();
        server.current = Some(snapshot);
        // A command's snapshot can still land once polling has stopped, and
        // nothing will follow it.
        if !server.gave_up {
            server.error = None;
        }
        // The cursor is only reconciled on screen; a server out of view gets
        // its turn when it is switched to.
        if index == self.active {
            self.reconcile_selection();
        }
    }

    pub fn set_error(&mut self, index: usize, msg: String) {
        if let Some(server) = self.servers.get_mut(index) {
            server.error = Some(msg);
        }
    }

    /// Record that server `index` won't be polled any more, and why.
    pub fn give_up(&mut self, index: usize, msg: String) {
        if let Some(server) = self.servers.get_mut(index) {
            server.error = Some(msg);
            server.gave_up = true;
        }
    }

    /// Put server `index` on screen. An index past the list does nothing, so
    /// a number key with no server behind it is simply ignored.
    pub fn switch_server(&mut self, index: usize) {
        if index < self.servers.len() && index != self.active {
            self.active = index;
            self.buried = None;
            self.reconcile_selection();
        }
    }

    /// Step through the servers, wrapping at either end.
    pub fn cycle_server(&mut self, delta: isize) {
        let len = self.servers.len() as isize;
        let next = (self.active as isize + delta).rem_euclid(len) as usize;
        self.switch_server(next);
    }

    /// A message about the server on screen.
    pub fn set_status(&mut self, msg: String, error: bool) {
        self.set_status_for(self.active, msg, error);
    }

    /// A message about server `index`, which may not be the one on screen by
    /// the time it arrives.
    pub fn set_status_for(&mut self, server: usize, msg: String, error: bool) {
        self.status = Some(Status {
            msg,
            error,
            at: Instant::now(),
            server,
        });
    }

    /// The current status message, if one is set and still fresh.
    pub fn live_status(&self) -> Option<&Status> {
        self.status.as_ref().filter(|s| s.at.elapsed() < STATUS_TTL)
    }

    /// Point the cursor at the first visible tube if it currently points at
    /// nothing, or at a tube that has vanished or been filtered out.
    ///
    /// The server row is always a valid target, so a cursor resting there is
    /// never disturbed — and it is where the cursor lands when there are no
    /// tubes to point at, rather than nowhere.
    pub fn reconcile_selection(&mut self) {
        if self.server().selected == Some(Selection::Server) {
            return;
        }
        // Scoped so the borrow ends before `selected` is assigned; only the one
        // replacement name is cloned, not every visible tube's name.
        let replacement = {
            let tubes = self.visible_tubes();
            match self.index_of_selected(&tubes) {
                Some(_) => None,
                None => Some(match tubes.first() {
                    Some(t) => Selection::Tube(t.name.clone()),
                    None => Selection::Server,
                }),
            }
        };
        if let Some(selection) = replacement {
            self.server_mut().selected = Some(selection);
        }
    }

    pub fn toggle_hide_empty(&mut self) {
        self.hide_empty = !self.hide_empty;
        self.reconcile_selection();
    }

    pub fn cycle_sort(&mut self) {
        self.sort = self.sort.next();
    }

    /// Total tubes the server reported, before any filtering.
    pub fn tube_count(&self) -> usize {
        self.server().current.as_ref().map_or(0, |snap| snap.tubes.len())
    }

    /// Tubes matching `keep`, in display order.
    fn filtered_tubes(&self, keep: impl Fn(&TubeStats) -> bool) -> Vec<&TubeStats> {
        let Some(snap) = &self.server().current else {
            return Vec::new();
        };
        let mut tubes: Vec<&TubeStats> = snap.tubes.iter().filter(|t| keep(t)).collect();
        self.sort_tubes(&mut tubes);
        tubes
    }

    /// Tubes shown in the chart. Single source of truth for both rendering and
    /// cursor movement, so the two cannot disagree — callers should compute
    /// this once per frame and pass the slice down.
    pub fn visible_tubes(&self) -> Vec<&TubeStats> {
        self.filtered_tubes(|t| !self.hide_empty || pinned(t) || self.tube_active(t))
    }

    /// Holding jobs now, or having moved any since the last poll.
    ///
    /// This pins a tube that drained a moment ago onto the screen for a poll or
    /// two. It used to select the timing table's rows, which was deliberately
    /// *not* a subset of the chart's — a just-drained tube was absent from the
    /// chart while its percentiles were still the most interesting thing on
    /// screen. Now that the timing detail is a pane for the *selected* tube,
    /// unreachable means uninspectable, so the same predicate has to keep the
    /// tube selectable instead.
    fn tube_active(&self, tube: &TubeStats) -> bool {
        if tube.current_total() > 0 {
            return true;
        }
        match self.previous_tube(&tube.name) {
            Some(prev) => {
                tube.total_reserves > prev.total_reserves || tube.cmd_delete > prev.cmd_delete
            }
            None => false,
        }
    }

    fn sort_tubes(&self, tubes: &mut [&TubeStats]) {
        match self.sort {
            SortMode::Name => tubes.sort_by(|a, b| a.name.cmp(&b.name)),
            SortMode::Size => tubes.sort_by_key(|t| std::cmp::Reverse(t.current_total())),
        }
    }

    /// Row of the cursor within an already-computed visible list. The single
    /// encoding of "the cursor is on a real row" — callers that already hold
    /// the list should use this rather than recomputing it.
    pub fn index_of_selected(&self, tubes: &[&TubeStats]) -> Option<usize> {
        let name = self.server().selected.as_ref()?.tube_name()?;
        tubes.iter().position(|t| t.name == name)
    }

    /// True when the cursor is on the server's totals row.
    pub fn server_selected(&self) -> bool {
        self.server().selected == Some(Selection::Server)
    }

    /// Move the cursor over the visible tubes and the server row below them,
    /// which is one list as far as navigation is concerned — pressing down past
    /// the last tube lands on the totals rather than stopping.
    pub fn move_selection(&mut self, delta: isize) {
        let next = {
            let tubes = self.visible_tubes();
            // The server row is the last position, so the list is never empty.
            let server_row = tubes.len() as isize;
            let current = match self.server().selected {
                Some(Selection::Server) => server_row,
                _ => self.index_of_selected(&tubes).unwrap_or(0) as isize,
            };
            match (current + delta).clamp(0, server_row) {
                row if row == server_row => Selection::Server,
                row => Selection::Tube(tubes[row as usize].name.clone()),
            }
        };
        self.server_mut().selected = Some(next);
    }

    /// A tube's stats from the latest snapshot.
    pub fn tube_by_name(&self, name: &str) -> Option<&TubeStats> {
        self.server().current.as_ref()?.tubes.iter().find(|t| t.name == name)
    }

    /// The selected tube's stats, if the cursor is on one. `None` when it is on
    /// the server row, which is what makes the tube commands refuse there.
    pub fn selected_tube(&self) -> Option<&TubeStats> {
        self.tube_by_name(self.server().selected.as_ref()?.tube_name()?)
    }

    /// Calculate rate (per second) of a cumulative counter between snapshots.
    pub fn rate(&self, current_val: u64, previous_val: u64) -> f64 {
        if let (Some(cur), Some(prev)) = (&self.server().current, &self.server().previous) {
            let elapsed = cur.fetched_at.duration_since(prev.fetched_at).as_secs_f64();
            if elapsed > 0.0 {
                return (current_val.saturating_sub(previous_val)) as f64 / elapsed;
            }
        }
        0.0
    }

    fn previous_tube(&self, name: &str) -> Option<&TubeStats> {
        self.server()
            .previous
            .as_ref()
            .and_then(|snap| snap.tubes.iter().find(|t| t.name == name))
    }

    /// Get the previous total job count for a tube by name.
    pub fn previous_tube_total(&self, name: &str) -> Option<u64> {
        self.previous_tube(name).map(|t| t.current_total())
    }

    /// Whether the tube is short of workers: since the last poll it has had a
    /// job that could start, and no worker free to take it. The server counts
    /// those seconds from 0.26.0, once a second, so polls closer together than
    /// that can miss some.
    pub fn short_of_workers(&self, tube: &TubeStats) -> bool {
        let seconds = |tube: &TubeStats| tube.number("time_short_of_workers");
        match (seconds(tube), self.previous_tube(&tube.name).and_then(seconds)) {
            (Some(now), Some(before)) => now > before,
            _ => false,
        }
    }

    /// Get rates for server-level throughput counters.
    pub fn server_rates(&self) -> ServerRates {
        let (Some(cur), Some(prev)) = (&self.server().current, &self.server().previous) else {
            return ServerRates::default();
        };
        let (cur, prev) = (&cur.server, &prev.server);
        ServerRates {
            puts: self.rate(cur.cmd_put, prev.cmd_put),
            reserves: self.rate(
                cur.cmd_reserve + cur.cmd_reserve_with_timeout,
                prev.cmd_reserve + prev.cmd_reserve_with_timeout,
            ),
            deletes: self.rate(cur.cmd_delete, prev.cmd_delete),
            timeouts: self.rate(cur.job_timeouts, prev.job_timeouts),
            disconnects: self.rate(cur.job_disconnects, prev.job_disconnects),
            refused_memory: self.rate(cur.puts_refused_memory, prev.puts_refused_memory),
            refused_storage: self.rate(cur.puts_refused_storage, prev.puts_refused_storage),
        }
    }
}

/// Server-wide counters as per-second rates over the last poll. Named rather
/// than a tuple: so many figures of one type are too easy to read in the
/// wrong order.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ServerRates {
    pub puts: f64,
    pub reserves: f64,
    pub deletes: f64,
    pub timeouts: f64,
    pub disconnects: f64,
    /// Jobs refused `OUT_OF_MEMORY` and `OUT_OF_STORAGE` (tuber 0.28.0).
    pub refused_memory: f64,
    pub refused_storage: f64,
}

/// Reasons a tube stays on screen even when empty tubes are hidden, beyond
/// holding jobs or having just moved some — which is `tube_active`'s question.
/// Kept separate so visibility policy can grow without overloading what "empty"
/// means: a paused tube at zero is exactly what the badge exists to show.
fn pinned(tube: &TubeStats) -> bool {
    tube.is_paused()
}

/// Parse a pause duration. Bare numbers are seconds, matching
/// `tuber-cli pause --delay`; `m` and `h` suffixes scale from there.
/// `0` is valid and means unpause.
pub fn parse_duration(input: &str) -> Option<u32> {
    let s = input.trim();
    let last = s.chars().last()?;
    let (digits, multiplier) = match last {
        's' | 'S' => (&s[..s.len() - 1], 1u32),
        'm' | 'M' => (&s[..s.len() - 1], 60),
        'h' | 'H' => (&s[..s.len() - 1], 3600),
        _ => (s, 1),
    };
    let n: u32 = digits.trim().parse().ok()?;
    n.checked_mul(multiplier)
}

/// Parse a kick bound: a plain count of jobs. Zero is rejected — `kick 0` is a
/// no-op, and Enter on a prompt should always do something.
pub fn parse_count(input: &str) -> Option<u32> {
    let n: u32 = input.trim().parse().ok()?;
    (n > 0).then_some(n)
}

/// What a single `kick` would act on: how many jobs, and which state they are
/// in. The server kicks buried jobs whenever the tube has any and only falls
/// through to delayed once there are none — one state per command, never both,
/// so a bound past the buried count does *not* spill into the delayed jobs.
/// This is therefore the ceiling on what any one kick can move.
pub fn kick_target(buried: u64, delayed: u64) -> (u64, &'static str) {
    match buried {
        0 => (delayed, "delayed"),
        buried => (buried, "buried"),
    }
}

/// What `kick <bound>` will actually move: `12 buried`, `5 delayed`, or
/// `nothing to kick`. The prompt's only feedback, and worth spelling out
/// because the state being kicked is not something the bound alone tells you.
pub fn kick_plan(bound: u32, available: u64, state: &str) -> String {
    match available.min(bound as u64) {
        0 => "nothing to kick".to_string(),
        n => format!("{n} {state}"),
    }
}

/// Which jobs a flush throws away: only the buried ones (`flush-buried`), or
/// every job in the tube (`flush-tube`, which takes reserved jobs too).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushScope {
    Buried,
    All,
}

/// Parse a flush scope: `buried` or `all`, case-insensitive, and any prefix of
/// either — they differ at the first letter, so `b` and `a` are unambiguous.
/// The empty buffer is rejected before the prefix test, which would otherwise
/// match it against both.
pub fn parse_scope(input: &str) -> Option<FlushScope> {
    let s = input.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    if "buried".starts_with(&s) {
        return Some(FlushScope::Buried);
    }
    if "all".starts_with(&s) {
        return Some(FlushScope::All);
    }
    None
}

/// How many jobs a flush of `scope` would delete right now. The one count that
/// opening the prompt, the hint and Enter all read, so they cannot disagree.
pub fn flush_target(scope: FlushScope, tube: &TubeStats) -> u64 {
    match scope {
        FlushScope::Buried => tube.current_jobs_buried,
        FlushScope::All => tube.current_total(),
    }
}

/// What Enter will delete: `delete 23 buried`, `delete 1943 jobs (12 reserved)`
/// or `nothing to delete`. Reserved jobs are called out for `all` because
/// flushing takes them out from under a worker that is still running them —
/// the one consequence of this command that the total alone does not show.
pub fn flush_plan(scope: FlushScope, tube: &TubeStats) -> String {
    let n = flush_target(scope, tube);
    if n == 0 {
        return "nothing to delete".to_string();
    }
    match scope {
        FlushScope::Buried => format!("delete {n} buried"),
        FlushScope::All => {
            let jobs = format!("delete {n} job{}", plural(n as usize));
            match tube.current_jobs_reserved {
                0 => jobs,
                reserved => format!("{jobs} ({reserved} reserved)"),
            }
        }
    }
}

/// Pluralising suffix for a count. Here rather than in `ui.rs` so the command
/// results in `main.rs` can reach it too.
pub fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// Compact duration for the pause badge: `45s`, `12m`, `2h5m`.
pub fn format_secs(secs: u64) -> String {
    if secs < 60 {
        return format!("{secs}s");
    }
    // Minutes round up. Asking for 5m and immediately seeing "PAUSED 4m"
    // because three seconds elapsed reads as though it was short-changed.
    let mins = secs.div_ceil(60);
    if mins < 60 {
        format!("{mins}m")
    } else {
        let (hours, rem) = (mins / 60, mins % 60);
        if rem == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h{rem}m")
        }
    }
}

/// Fixtures shared by the unit tests in this crate's other modules. `ui.rs`
/// keeps its own richer tubes; these are the minimum a key handler needs.
#[cfg(test)]
pub mod test_support {
    use super::*;
    use tuber_lib::model::ServerStats;

    pub fn tube(name: &str, ready: u64, reserved: u64, delayed: u64, buried: u64) -> TubeStats {
        TubeStats::from_yaml(&format!(
            "name: {name}\n\
             current-jobs-ready: {ready}\n\
             current-jobs-reserved: {reserved}\n\
             current-jobs-delayed: {delayed}\n\
             current-jobs-buried: {buried}\n",
        ))
    }

    pub fn app_with(tubes: Vec<TubeStats>) -> App {
        let mut app = App::new(vec!["test:11300".to_string()]);
        app.update(0, Snapshot::new(ServerStats::from_yaml("version: tuber 0.14.2\n"), tubes));
        app
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuber_lib::model::ServerStats;

    /// The server's count of seconds only says a tube is short of workers
    /// while it grows.
    #[test]
    fn a_tube_is_short_of_workers_while_its_count_grows() {
        let mut app = test_support::app_with(Vec::new());
        let mut poll = |seconds: Option<f64>| {
            let count = seconds.map(|s| format!("time-short-of-workers: {s:.3}\n")).unwrap_or_default();
            let tube = TubeStats::from_yaml(&format!("name: \"q\"\ncurrent-jobs-ready: 1\n{count}"));
            app.update(0, Snapshot::new(ServerStats::from_yaml("version: tuber\n"), vec![tube]));
            app.short_of_workers(app.tube_by_name("q").unwrap())
        };
        assert!(!poll(Some(40.0)), "nothing to compare with");
        assert!(poll(Some(41.0)));
        assert!(poll(Some(42.5)));
        assert!(!poll(Some(42.5)));
        assert!(!poll(Some(0.0)), "the server restarted");
        assert!(poll(Some(1.0)));
        assert!(!poll(None), "an older server");
        assert!(!poll(None));
    }

    #[test]
    fn bare_numbers_are_seconds() {
        assert_eq!(parse_duration("30"), Some(30));
        assert_eq!(parse_duration("0"), Some(0));
        assert_eq!(parse_duration(" 90 "), Some(90));
    }

    #[test]
    fn suffixes_scale() {
        assert_eq!(parse_duration("45s"), Some(45));
        assert_eq!(parse_duration("5m"), Some(300));
        assert_eq!(parse_duration("2h"), Some(7200));
        assert_eq!(parse_duration("2H"), Some(7200));
        assert_eq!(parse_duration("5 m"), Some(300));
    }

    #[test]
    fn rejects_junk() {
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("   "), None);
        assert_eq!(parse_duration("abc"), None);
        assert_eq!(parse_duration("m"), None);
        assert_eq!(parse_duration("-5"), None);
        assert_eq!(parse_duration("1.5m"), None);
        // Would overflow u32 seconds.
        assert_eq!(parse_duration("9999999h"), None);
    }

    #[test]
    fn formats_compactly() {
        assert_eq!(format_secs(0), "0s");
        assert_eq!(format_secs(45), "45s");
        assert_eq!(format_secs(3600), "1h");
    }

    #[test]
    fn minutes_round_up_so_a_fresh_pause_shows_what_was_asked_for() {
        // pause-time-left is already a few seconds down by the time the badge
        // renders; a 5m pause must not immediately read as 4m.
        assert_eq!(format_secs(297), "5m");
        assert_eq!(format_secs(300), "5m");
        assert_eq!(format_secs(747), "13m");
        assert_eq!(format_secs(3916), "1h6m");
        // Carrying into the next hour must not produce "1h60m".
        assert_eq!(format_secs(7150), "2h");
    }

    #[test]
    fn counts_are_positive_integers() {
        assert_eq!(parse_count("1"), Some(1));
        assert_eq!(parse_count(" 250 "), Some(250));
        // Unlike a pause duration, 0 does nothing at all.
        assert_eq!(parse_count("0"), None);
        assert_eq!(parse_count(""), None);
        assert_eq!(parse_count("-1"), None);
        assert_eq!(parse_count("5m"), None);
        assert_eq!(parse_count("1.5"), None);
    }

    /// Verified against tuber 0.13.0: a tube with 3 buried and 5 delayed given
    /// `kick 5` replies `KICKED 3`. The bound does not spill into the delayed
    /// jobs, so neither may the plan.
    #[test]
    fn kick_targets_buried_while_any_remain() {
        assert_eq!(kick_target(42, 3), (42, "buried"));
        assert_eq!(kick_target(0, 3), (3, "delayed"));
        assert_eq!(kick_target(0, 0), (0, "delayed"));
    }

    #[test]
    fn kick_plan_reports_the_state_it_will_move() {
        let (avail, state) = kick_target(42, 3);
        assert_eq!(kick_plan(5, avail, state), "5 buried");
        assert_eq!(kick_plan(42, avail, state), "42 buried");
        // A bound past the buried count still only kicks the buried jobs.
        assert_eq!(kick_plan(1000, avail, state), "42 buried");

        let (avail, state) = kick_target(0, 10);
        assert_eq!(kick_plan(7, avail, state), "7 delayed");
    }

    #[test]
    fn kick_plan_says_so_when_there_is_nothing_to_do() {
        let (avail, state) = kick_target(0, 0);
        assert_eq!(kick_plan(u32::MAX, avail, state), "nothing to kick");
    }

    #[test]
    fn scopes_accept_unambiguous_prefixes() {
        assert_eq!(parse_scope("buried"), Some(FlushScope::Buried));
        assert_eq!(parse_scope("b"), Some(FlushScope::Buried));
        assert_eq!(parse_scope("BU"), Some(FlushScope::Buried));
        assert_eq!(parse_scope(" buried "), Some(FlushScope::Buried));
        assert_eq!(parse_scope("all"), Some(FlushScope::All));
        assert_eq!(parse_scope("a"), Some(FlushScope::All));
        assert_eq!(parse_scope("Al"), Some(FlushScope::All));
    }

    #[test]
    fn scopes_reject_anything_else() {
        // `"buried".starts_with("")` is true, so the empty buffer has to be
        // turned away before the prefix test runs.
        assert_eq!(parse_scope(""), None);
        assert_eq!(parse_scope("   "), None);
        assert_eq!(parse_scope("x"), None);
        assert_eq!(parse_scope("buriedx"), None);
        assert_eq!(parse_scope("ball"), None);
    }

    #[test]
    fn flush_target_counts_what_the_scope_deletes() {
        let tube = test_support::tube("q", 5, 12, 3, 23);
        assert_eq!(flush_target(FlushScope::Buried, &tube), 23);
        // Every state, reserved included.
        assert_eq!(flush_target(FlushScope::All, &tube), 43);
    }

    /// tuber's flush-tube sweeps held jobs too, so `all` has to count them.
    #[test]
    fn flush_all_counts_held_jobs() {
        let tube = TubeStats::from_yaml("name: q\ncurrent-jobs-ready: 2\ncurrent-jobs-held: 7\n");
        assert_eq!(flush_target(FlushScope::All, &tube), 9);
        assert_eq!(flush_plan(FlushScope::All, &tube), "delete 9 jobs");
    }

    #[test]
    fn flush_plan_names_the_pile_it_deletes() {
        let tube = test_support::tube("q", 1908, 12, 0, 23);
        assert_eq!(flush_plan(FlushScope::Buried, &tube), "delete 23 buried");
        // Reserved is called out because flushing pulls those jobs out from
        // under a worker that is still running them.
        assert_eq!(
            flush_plan(FlushScope::All, &tube),
            "delete 1943 jobs (12 reserved)"
        );
    }

    #[test]
    fn flush_plan_mentions_reserved_only_when_there_are_some() {
        assert_eq!(
            flush_plan(FlushScope::All, &test_support::tube("q", 4, 0, 0, 0)),
            "delete 4 jobs"
        );
        assert_eq!(
            flush_plan(FlushScope::All, &test_support::tube("q", 1, 0, 0, 0)),
            "delete 1 job"
        );
    }

    #[test]
    fn flush_plan_says_so_when_there_is_nothing_to_delete() {
        let ready_only = test_support::tube("q", 5, 0, 0, 0);
        assert_eq!(
            flush_plan(FlushScope::Buried, &ready_only),
            "nothing to delete"
        );
        let empty = test_support::tube("q", 0, 0, 0, 0);
        assert_eq!(flush_plan(FlushScope::All, &empty), "nothing to delete");
    }

    #[test]
    fn sort_mode_cycles_back_to_name() {
        assert_eq!(SortMode::Name.next(), SortMode::Size);
        assert_eq!(SortMode::Name.next().next(), SortMode::Name);
    }
}
