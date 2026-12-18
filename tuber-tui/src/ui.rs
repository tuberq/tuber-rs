use crate::buried;
use crate::app::{
    JobAct,
    flush_plan, format_secs, kick_plan, kick_target, parse_count, parse_duration, parse_scope,
    plural, App, Mode, PromptKind, Selection, Server, ServerRates,
};
use crate::theme::Background;
use std::collections::BTreeMap;
use tuber_lib::Addr;
use tuber_lib::model::{ConStats, RateStats, ServerStats, Snapshot, TubeStats};
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

/// Rows the server totals footer occupies: the rule, and the totals row itself.
const FOOTER_ROWS: usize = 2;
/// Tube rows the chart keeps before it will spend any on the footer. Reserving
/// the footer unconditionally left a short frame showing totals and no tubes.
const ROWS_BEFORE_FOOTER: usize = 2;
/// Chart rows consumed by its own chrome: bottom border, column header line,
/// and the footer.
const CHART_OVERHEAD: usize = 2 + FOOTER_ROWS;
/// The frame's last row: key hints, or the open prompt, or a command's result.
const KEY_ROW: u16 = 1;
/// Tube rows the chart keeps even when the timing table wants more space.
const CHART_MIN_ROWS: usize = 4;
/// Stats panel rows that are always present: top border and the two
/// server-wide summary lines. Everything below them is the selected tube's
/// detail, which is budgeted separately.
const STATS_FIXED: usize = 3;
/// Width of the dim label starting each detail line.
const DETAIL_LABEL: usize = 9;
/// Columns a `con:` or `rate:` key's name keeps in the server's detail,
/// however narrow the terminal.
const MIN_KEY_NAME: usize = 8;
/// What separates the top bar's fields. Wider than the detail pane's middot
/// because the bar's fields are whole clauses rather than value-and-unit pairs.
const BAR_SEP: &str = " | ";
/// Most of the space below the top bar the chart may claim before the timing
/// table gets a look in.
const CHART_MAX_SHARE: (usize, usize) = (2, 3);
/// Width of the selection cursor column.
const CURSOR_WIDTH: u16 = 1;
/// The band behind the selected row on a dark terminal. The cursor alone marks
/// which row is selected but not which numbers belong to it: on a long list the
/// eye loses its place on the way from the name across to `buried`. A band
/// carries it the whole way.
///
/// Fixed RGB rather than an ANSI colour, which the terminal's theme would pick:
/// `DarkGray` is the dim placeholders' own colour, so they would vanish into
/// it. A slate a step lighter than the usual dark themes keeps every state
/// colour legible.
///
/// The text with no colour of its own (the name and the total) is fixed too.
/// This is also the band used when the terminal would not say what it is, and
/// on an undetected light theme the theme's dark text would sit on a dark band.
const DARK_BAND: Style = Style::new()
    .fg(Color::Rgb(220, 223, 228))
    .bg(Color::Rgb(62, 68, 82));
/// The band on a light terminal. The dark one is unreadable there: a light
/// theme darkens its green and yellow to read on white, and on slate they all
/// but disappear. A pale blue-grey is cool enough to stand out from a warm
/// off-white background, and from the size bar's grey track. The theme's own
/// text colour is kept, since it was made for a light background.
const LIGHT_BAND: Style = Style::new().bg(Color::Rgb(214, 222, 236));

/// The band for the selected row, given what the terminal is.
pub(crate) fn band(background: Background) -> Style {
    match background {
        Background::Dark => DARK_BAND,
        Background::Light => LIGHT_BAND,
    }
}
/// Space between the blocks of a chart row.
const GAP: usize = 2;
/// Width of one job-state count column. `format_number` never needs more than
/// six columns, and the widest state header ("buried") is six as well.
const COUNT_WIDTH: usize = 6;
/// Width of the total column, and of the trend chevron that qualifies it —
/// reserved even on the first poll, when there is no previous total to compare
/// against, so the columns after it do not shift once one arrives.
const TOTAL_WIDTH: usize = 7;
const TREND_WIDTH: usize = 2;
/// Width of the trailing time column: a separating space and the six of
/// `format_duration` and `format_age`. It used to be nine, holding `(  2.4s)` — the brackets were standing in
/// for the column label it did not have.
const TIME_WIDTH: usize = 7;
/// Bounds on the size bar. The cap is deliberately well short of the terminal
/// width: the counts carry the precision, so the bar only has to say roughly how
/// big and roughly what mix, and twenty cells over six decades of jobs says that
/// clearly. Letting it stretch would spread a row back across the screen, which
/// is the sprawl this layout exists to undo. Below the floor it cannot show a
/// proportion at all, and the width goes to the counts instead.
const BAR_MAX: usize = 20;
const BAR_MIN: usize = 6;
/// Shortest the name column is allowed to get before the row simply overflows.
/// Below this a truncated name identifies nothing, so there is no point trading
/// further width for it.
const NAME_MIN: usize = 6;
/// Longest the name column may grow to. Past this a name is buying width from
/// the columns that carry the numbers, which is the wrong trade.
const NAME_MAX: usize = 20;
/// Width the pause badge needs — ` PAUSED 12m` and a column's slack — held back
/// from the bar only while some visible tube is actually paused.
const PAUSE_RESERVE: usize = 12;

/// The job states a tube reports, in bar order: header label, the same state
/// spelled out, and colour. The colour is used for the header, the count and the
/// bar fill, which is what lets the header line double as the legend.
///
/// The long name is here rather than in a parallel array because the two are
/// only ever indexed together: the chart's headers are abbreviated to fit a
/// six-column field, and the detail pane's running text is not.
///
/// Urgent is the one colour spelled out in RGB: there is no ANSI orange, and it
/// has to sit between ready's green and reserved's yellow without reading as
/// either. Darker than a plain orange so it survives a light background — full
/// #FFA500 on white is about a 2:1 contrast, which the header line loses.
const STATES: [(&str, &str, Color); 6] = [
    ("ready", "ready", Color::Green),
    ("urgnt", "urgent", Color::Rgb(217, 119, 6)),
    ("resvd", "reserved", Color::Yellow),
    ("delay", "delayed", Color::Blue),
    ("held", "held", Color::Magenta),
    ("buried", "buried", Color::Red),
];

/// One count per state, in [`STATES`]' order.
type Counts = [u64; STATES.len()];

/// Counts indexed to match [`STATES`].
///
/// Ready is net of urgent: `current-jobs-urgent` is a subset of
/// `current-jobs-ready`, so the two columns would otherwise double-count it and
/// stop summing to the total. Written once and fed by both callers below, so a
/// tube's columns and the server's cannot come to disagree about that.
fn state_counts(
    ready: u64,
    urgent: u64,
    reserved: u64,
    delayed: u64,
    held: u64,
    buried: u64,
) -> Counts {
    [
        ready.saturating_sub(urgent),
        urgent,
        reserved,
        delayed,
        held,
        buried,
    ]
}

/// A tube's counts.
fn tube_counts(tube: &TubeStats) -> Counts {
    state_counts(
        tube.current_jobs_ready,
        tube.current_jobs_urgent,
        tube.current_jobs_reserved,
        tube.current_jobs_delayed,
        tube.current_jobs_held,
        tube.current_jobs_buried,
    )
}

/// The server's own totals.
///
/// Deliberately the server's figures rather than the sum of the rows on screen:
/// the chart hides empty tubes and scrolls, so a column sum would change as you
/// navigate, which is useless for the number you are watching. `current-jobs-urgent`
/// is on the wire in the global stats — it was simply never parsed.
fn server_counts(server: &ServerStats) -> Counts {
    state_counts(
        server.current_jobs_ready,
        server.current_jobs_urgent,
        server.current_jobs_reserved,
        server.current_jobs_delayed,
        server.current_jobs_held,
        server.current_jobs_buried,
    )
}

/// How many rows the totals footer gets in a chart body of `body` rows.
///
/// The tubes are the point of the chart, so the footer only claims its rows
/// while the list keeps a couple of its own. `split_bottom` budgets against
/// [`CHART_OVERHEAD`] and the renderer asks this, so the two agree about the
/// chrome by construction rather than by both counting to four.
fn footer_rows(body: usize) -> usize {
    match body >= FOOTER_ROWS + ROWS_BEFORE_FOOTER {
        true => FOOTER_ROWS,
        false => 0,
    }
}

/// Split the space below the top bar between the tube chart and the Stats
/// panel. The chart is the primary widget and is served first; the panel takes
/// what is left over. Returns `(bottom_height, detail_rows)`.
///
/// This used to be the other way round — the panel asked for one row per tube
/// as a fixed `Length`, so on a short terminal it consumed the screen and
/// squeezed the chart to its minimum.
///
/// `detail_lines` is how many lines the selected tube's detail wants. Unlike the
/// timing table this replaced, a partial pane is still worth showing: the lines
/// are ordered so that the ones that survive a squeeze are the ones you would
/// have read first.
fn split_bottom(avail: usize, visible_tubes: usize, detail_lines: usize) -> (usize, usize) {
    let chart_floor = CHART_MIN_ROWS + CHART_OVERHEAD;

    // The chart is served first, but it cannot claim the whole screen just
    // because it has a lot of tubes — it scrolls, so it does not need a row
    // per tube. It takes at most its share, then the timing table gets the rest.
    let (share_num, share_den) = CHART_MAX_SHARE;
    let chart_cap = (avail * share_num / share_den).max(chart_floor);
    let chart_want = (visible_tubes + CHART_OVERHEAD).clamp(chart_floor, chart_cap);

    // The chart never gives up its floor, so this is a hard ceiling.
    let ceiling = avail.saturating_sub(chart_floor);
    if ceiling < STATS_FIXED {
        return (ceiling, 0);
    }

    // Budget the tube's heading row up front, so `rows` is decided once rather
    // than computed against one limit and then re-clamped against another.
    let budget = avail
        .saturating_sub(chart_want)
        .min(ceiling)
        .saturating_sub(STATS_FIXED + 1);
    let rows = detail_lines.min(budget);
    (STATS_FIXED + usize::from(rows > 0) + rows, rows)
}

pub fn render(frame: &mut Frame, app: &App) {
    let area = frame.area();

    // Built before the layout so the bar's height follows its content: a server
    // reporting no storage limits at all has nothing for the second line, and a
    // row of blanks is worse than no row.
    let top_lines = top_bar_lines(app);
    let top_height = (top_lines.len() + 2) as u16;

    // In place of the tubes and the pane, which describe the list of tubes.
    if let Some(view) = &app.buried {
        let [top, body, keys] = Layout::vertical([
            Constraint::Length(top_height),
            Constraint::Min(0),
            Constraint::Length(KEY_ROW),
        ])
        .areas(area);
        render_top_bar(frame, app, top, top_lines);
        buried::render(frame, app, view, body);
        render_key_row(frame, app, keys, 0);
        return;
    }

    // Computed once per frame and passed down. Recomputing it in each panel
    // would re-filter and re-sort, and would make the chart and the detail pane
    // agree on what is selected only by coincidence rather than by construction.
    let visible = app.visible_tubes();

    // Derived once from the two snapshots and passed to both consumers, which
    // cannot then report different figures for the same interval.
    let rates = app.server_rates();

    // The pane's content decides its height, so it is built before the layout
    // rather than after — the lines are the measurement. Which set of lines
    // depends only on where the cursor is; there is no mode to be in, which is
    // why this is one match on the selection rather than a probe per case.
    let detail = match &app.server().selected {
        Some(Selection::Server) => match app.server().current.as_ref() {
            Some(snap) => server_detail_lines(snap, rates, area.width as usize),
            None => Vec::new(),
        },
        Some(Selection::Tube(_)) => match app.selected_tube() {
            Some(tube) => tube_detail_lines(tube, app.short_of_workers(tube)),
            None => Vec::new(),
        },
        None => Vec::new(),
    };

    let (bottom_height, detail_rows) = split_bottom(
        area.height.saturating_sub(top_height + KEY_ROW) as usize,
        visible.len(),
        detail.len(),
    );

    let chunks = Layout::vertical([
        Constraint::Length(top_height),              // top bar
        Constraint::Min(CHART_MIN_ROWS as u16),      // tube chart
        Constraint::Length(bottom_height as u16),    // bottom panel
        Constraint::Length(KEY_ROW),                 // keys, prompts, results
    ])
    .split(area);

    // Derived from the list rather than recounted, so the number can never
    // disagree with what was actually filtered out.
    let hidden = app.tube_count().saturating_sub(visible.len());

    render_top_bar(frame, app, chunks[0], top_lines);
    render_tube_chart(frame, app, chunks[1], &visible);
    render_bottom_panel(frame, app, chunks[2], rates, detail, detail_rows);
    render_key_row(frame, app, chunks[3], hidden);
}

/// The last row of the frame: the key hints, or the prompt while one is open,
/// or a command's result while it is fresh. One row with one job — what you
/// can do, or what you are doing. The prompt and the result used to be drawn
/// over the last line of the Stats pane, hiding it for as long as they showed.
///
/// A prompt or a result displaces the hints rather than sharing the row with
/// them: in a prompt the only keys are Enter and Esc, which it names itself,
/// and a result is gone again in a few seconds.
fn render_key_row(frame: &mut Frame, app: &App, area: Rect, hidden: usize) {
    let line = match &app.mode {
        Mode::Prompt { kind, tube, buf } => prompt_line(app, *kind, tube, buf),
        Mode::Confirm { act, id, .. } => confirm_line(*act, *id),
        Mode::Normal => match app.live_status() {
            Some(status) => {
                let style = if status.error {
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Green)
                };
                // A result from a server you have since switched away from
                // says whose it is; on its own server that goes without saying.
                let whose = match status.server < app.servers.len() {
                    true if status.server != app.active => {
                        format!("{}: ", server_label(app, status.server))
                    }
                    _ => String::new(),
                };
                Line::from(vec![Span::styled(format!(" {whose}{}", status.msg), style)])
            }
            None => match &app.buried {
                Some(view) => match &view.open {
                    Some(open) => crate::job::key_hints(view, open, area.width),
                    None => buried::key_hints(view, area.width),
                },
                None => key_hints(
                    app.sort.label(),
                    hidden,
                    app.hide_empty,
                    app.selected_tube().map(|tube| tube.current_jobs_buried > 0),
                    app.servers.len() > 1,
                    area.width,
                ),
            },
        },
    };
    frame.render_widget(Paragraph::new(vec![line]), area);
}

/// One key hint: the key, what it does, and what is left of that when the row
/// is short of room.
#[derive(Clone)]
pub(crate) struct Hint {
    key: &'static str,
    /// Dimmed, except for any state it reports, which is in the normal colour —
    /// the same dim-label, plain-value idiom as [`labelled`].
    label: Vec<Span<'static>>,
    /// The state alone, for a squeezed row. Empty for a key with no state.
    terse: Vec<Span<'static>>,
    /// The first to go when the row is too wide.
    optional: bool,
}

impl Hint {
    /// A key that needs no label.
    pub(crate) fn key(key: &'static str) -> Self {
        Self { key, label: Vec::new(), terse: Vec::new(), optional: false }
    }
}

pub(crate) fn dim(text: &str) -> Span<'static> {
    Span::styled(text.to_string(), Style::default().fg(Color::DarkGray))
}

/// A key and what it does.
pub(crate) fn hint(key: &'static str, label: &str, optional: bool) -> Hint {
    Hint { label: vec![dim(label)], optional, ..Hint::key(key) }
}

/// The key hints for the list of tubes, in the widest form that fits `width`.
///
/// Only the keys that do something where the cursor is: off a tube (`tube` is
/// `None`), `p`, `u`, `K` and `f` can only answer that there is no tube, so they
/// are left out; `b` only on a tube that has buried jobs, which is what `tube`
/// says; and `←→` only when `servers` says there is more than one to switch
/// between.
///
/// The sort and the hidden count ride on the keys that change them. They were
/// the chart's title, whose row this one replaces, so the footer costs the
/// layout nothing.
fn key_hints(
    sort: &str,
    hidden: usize,
    hide_empty: bool,
    tube: Option<bool>,
    servers: bool,
    width: u16,
) -> Line<'static> {
    let mut hints = vec![Hint::key("\u{2191}\u{2193}")];
    // Only with somewhere to switch to. The number keys go unmentioned: the
    // server list numbers its servers, which says it for them.
    if servers {
        hints.push(hint("\u{2190}\u{2192}", " server", false));
    }
    if let Some(buried) = tube {
        hints.push(hint("p", " pause", false));
        hints.push(hint("u", " unpause", true));
        hints.push(hint("K", " kick", false));
        hints.push(hint("f", " flush", false));
        if buried {
            hints.push(hint("b", " buried", false));
        }
    }
    hints.push(Hint {
        label: vec![dim(" sort: "), Span::raw(sort.to_string())],
        terse: vec![Span::raw(format!(" {sort}"))],
        ..Hint::key("s")
    });
    // Says what the key will do next, not what state we are in.
    hints.push(match (hide_empty, hidden) {
        (false, _) => hint("e", " hide empty", false),
        (true, 0) => hint("e", " show empty", false),
        (true, n) => Hint {
            label: vec![dim(" show "), Span::raw(n.to_string()), dim(" empty")],
            terse: vec![Span::raw(format!(" {n} hidden"))],
            ..Hint::key("e")
        },
    });
    hints.push(hint("q", " quit", false));
    fit_hints(&hints, width)
}

/// `hints` as a line, in the widest form that fits `width`.
///
/// Letting ratatui chop the row mid-word would lose a whole key rather than the
/// least important one, so hints are dropped deliberately instead: `u` first,
/// since a paused tube already wears a badge; then the labels, keeping the
/// state; then the state.
pub(crate) fn fit_hints(hints: &[Hint], width: u16) -> Line<'static> {
    // (labels, terse state, optional hints), widest first.
    let forms = [(true, false, true), (true, false, false), (false, true, false), (false, false, false)];
    let render = |&(labels, terse, optional): &(bool, bool, bool)| -> Vec<Span<'static>> {
        let mut spans = Vec::new();
        for h in hints.iter().filter(|h| optional || !h.optional) {
            spans.push(Span::raw(if spans.is_empty() { " " } else { "  " }));
            spans.push(Span::styled(h.key, Style::default().add_modifier(Modifier::BOLD)));
            if labels {
                spans.extend(h.label.iter().cloned());
            } else if terse {
                spans.extend(h.terse.iter().cloned());
            }
        }
        spans
    };
    let width_of = |spans: &[Span]| spans.iter().map(|s| s.content.chars().count()).sum::<usize>();
    // The barest form is the fallback, so there is always an answer.
    let spans = forms
        .iter()
        .map(render)
        .find(|spans| width_of(spans) <= width as usize)
        .unwrap_or_else(|| render(&forms[forms.len() - 1]));
    Line::from(spans)
}

/// The prompt's badge: what Enter is about to do.
fn badge(text: &'static str, colour: Color) -> Span<'static> {
    Span::styled(text, Style::default().fg(Color::Black).bg(colour).add_modifier(Modifier::BOLD))
}

/// The row that asks whether to do `act` to job `id`. A delete takes `y`, as
/// Enter is what opened the job and is easily pressed once too often.
fn confirm_line(act: JobAct, id: u64) -> Line<'static> {
    let (badge, ask, key) = match act {
        JobAct::Kick => (badge(" Kick ", Color::Cyan), format!(" job {id}?"), "Enter"),
        JobAct::Delete => (badge(" Delete ", Color::Red), format!(" job {id}? There's no undo."), "y"),
    };
    Line::from(vec![badge, Span::raw(ask), dim(&format!("   {key} confirm  Esc cancel"))])
}

/// One prompt row: a coloured badge, what is being asked, the buffer with a
/// cursor, and a hint reading back what Enter will do.
fn prompt_line(app: &App, kind: PromptKind, tube: &str, buf: &str) -> Line<'static> {
    let (what, colour, ask) = match kind {
        PromptKind::Pause => (" Pause ", Color::Yellow, "for"),
        PromptKind::Kick | PromptKind::KickBuried => (" Kick ", Color::Cyan, "up to"),
        // Red, alone among the three: this is the one prompt whose Enter
        // destroys jobs, and there is no undo for it.
        PromptKind::Flush => (" Flush ", Color::Red, "delete"),
    };

    let mut spans = vec![
        badge(what, colour),
        Span::raw(format!(" {tube} {ask}: ")),
        // Reset, not White: what you have typed has to be the most legible thing
        // on the line, and White is invisible on a light terminal.
        Span::styled(
            buf.to_string(),
            Style::default().fg(Color::Reset).add_modifier(Modifier::BOLD),
        ),
        Span::styled("\u{2588}", Style::default().fg(Color::DarkGray)),
    ];

    // The hint is the only feedback on bad input — Enter on something
    // unparseable is a deliberate no-op, so this must say why.
    let (hint, hint_style) = match kind {
        PromptKind::Pause => match parse_duration(buf) {
            Some(0) => ("  = unpause now".to_string(), Color::DarkGray),
            Some(secs) => (format!("  = {}", format_secs(secs as u64)), Color::DarkGray),
            None if buf.is_empty() => ("  seconds, or 5m / 2h".to_string(), Color::DarkGray),
            None => ("  not a duration".to_string(), Color::Red),
        },
        // Read live from the snapshot rather than captured when the prompt
        // opened: a poll can land mid-typing, and the plan should describe the
        // tube as it is now, not as it was.
        PromptKind::Kick => {
            let (available, state) = app
                .tube_by_name(tube)
                .map(|t| kick_target(t.current_jobs_buried, t.current_jobs_delayed))
                .unwrap_or((0, "buried"));
            match parse_count(buf) {
                Some(n) => (
                    format!("  = {}", kick_plan(n, available, state)),
                    Color::DarkGray,
                ),
                None if buf.is_empty() => {
                    (format!("  how many, of {available} {state}"), Color::DarkGray)
                }
                None => ("  not a job count".to_string(), Color::Red),
            }
        }
        // What's listed: the heading above the list says the same count.
        PromptKind::KickBuried => {
            let reason = app.buried.as_ref().and_then(|view| view.reason.as_deref());
            match (parse_count(buf), app.kickable()) {
                (Some(n), Some(kickable)) => {
                    (format!("  = {}", buried::kick_plan(n, kickable, reason)), Color::DarkGray)
                }
                (None, _) if !buf.is_empty() => ("  not a job count".to_string(), Color::Red),
                (None, Some(kickable)) => {
                    let all = u32::try_from(kickable.all()).unwrap_or(u32::MAX);
                    (format!("  how many, of {}", buried::kick_plan(all, kickable, reason)), Color::DarkGray)
                }
                (_, None) => ("  how many".to_string(), Color::DarkGray),
            }
        }
        // Live from the snapshot for the same reason as kick, and doubly worth
        // it here: the reserved count in the `all` plan is what says workers
        // are about to lose jobs mid-run.
        PromptKind::Flush => match (parse_scope(buf), app.tube_by_name(tube)) {
            (Some(scope), Some(t)) => (format!("  = {}", flush_plan(scope, t)), Color::DarkGray),
            // The tube went away under the prompt; Enter is a no-op too.
            (Some(_), None) => ("  = nothing to delete".to_string(), Color::DarkGray),
            (None, _) if buf.is_empty() => ("  buried or all".to_string(), Color::DarkGray),
            (None, _) => ("  not a scope".to_string(), Color::Red),
        },
    };
    spans.push(Span::styled(hint, Style::default().fg(hint_style)));
    spans.push(Span::styled(
        "   Enter confirm  Esc cancel",
        Style::default().fg(Color::DarkGray),
    ));
    Line::from(spans)
}

fn render_top_bar(frame: &mut Frame, app: &App, area: Rect, lines: Vec<Line<'static>>) {
    let block = Block::default()
        .borders(Borders::BOTTOM)
        .title(top_bar_title(app, area.width));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// The top bar's title: the version and the server on screen, or, watching
/// more than one, the numbered list of them.
///
/// A server is called by its name (`server_name`), which says which app's
/// queue it is, where several on one host differ only by port. Without one it
/// is called by the address the client dialled, which the first line under
/// the title gives otherwise. The server's reported hostname is no use here:
/// inside a container it is the container ID.
fn top_bar_title(app: &App, width: u16) -> Line<'static> {
    let version = format!(" tuber-tui v{}", env!("CARGO_PKG_VERSION"));
    if app.servers.len() == 1 {
        let label = server_label(app, 0);
        return Line::from(match label.is_empty() {
            true => format!("{version} "),
            false => format!("{version} \u{2014} {label} "),
        });
    }

    // Narrower forms, in order: the port goes first, when every server called
    // by its address shares it and so it tells them apart from nothing; then
    // the version.
    let names: Vec<Option<String>> = (0..app.servers.len()).map(|i| server_name(app, i)).collect();
    let unnamed: Vec<&str> = app
        .servers
        .iter()
        .zip(&names)
        .filter(|(_, name)| name.is_none())
        .map(|(server, _)| server.addr.as_str())
        .collect();
    let one_port = unnamed.windows(2).all(|w| port(w[0]) == port(w[1]));
    let forms: &[(bool, bool)] = match one_port {
        // (version, port)
        true => &[(true, true), (true, false), (false, false)],
        false => &[(true, true), (false, true)],
    };
    let dim = Style::default().fg(Color::DarkGray);
    let render = |&(with_version, with_port): &(bool, bool)| -> Vec<Span<'static>> {
        let mut spans = vec![Span::raw(match with_version {
            true => format!("{version}  "),
            false => " ".to_string(),
        })];
        for (i, server) in app.servers.iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled(" \u{2502} ", dim));
            }
            let label = match &names[i] {
                Some(name) => name.clone(),
                None if with_port => server.addr.clone(),
                None => without_port(&server.addr),
            };
            // Bold says which is on screen; colour says which needs looking
            // at, wherever it is. A healthy server off screen recedes.
            let mut style = match server_alert(server) {
                Some(colour) => Style::default().fg(colour),
                None if i == app.active => Style::default(),
                None => dim,
            };
            if i == app.active {
                style = style.add_modifier(Modifier::BOLD);
            }
            spans.push(Span::styled(format!("{} ", i + 1), dim));
            spans.push(Span::styled(label, style));
        }
        spans.push(Span::raw(" "));
        spans
    };
    let width_of = |spans: &[Span]| spans.iter().map(|s| s.content.chars().count()).sum::<usize>();
    // The narrowest form is the fallback, and ratatui clips it.
    let spans = forms
        .iter()
        .map(render)
        .find(|spans| width_of(spans) <= width as usize)
        .unwrap_or_else(|| render(&forms[forms.len() - 1]));
    Line::from(spans)
}

/// An address without its port: `hetz01`, or `https://q.example.com`.
fn without_port(addr: &str) -> String {
    match (Addr::parse(addr), port(addr)) {
        (Ok(Addr::Http(http)), Some(port)) => addr.replacen(&format!("{}:{port}", http.host), &http.host, 1),
        (_, Some(port)) => addr.strip_suffix(&format!(":{port}")).unwrap_or(addr).to_string(),
        (_, None) => addr.to_string(),
    }
}

/// An address's port, if it has one: a Unix socket doesn't.
fn port(addr: &str) -> Option<String> {
    match Addr::parse(addr).ok()? {
        Addr::Tcp(addr) => addr.rsplit_once(':').map(|(_, port)| port.to_string()),
        Addr::Http(http) => Some(http.port.to_string()),
        _ => None,
    }
}

/// The longest server name the server list shows whole; a longer one is cut
/// to fit, with an ellipsis, so several still fit on one line.
const MAX_SERVER_NAME: usize = 16;

/// What the server list calls server `index`: its name, or its address.
fn server_label(app: &App, index: usize) -> String {
    server_name(app, index).unwrap_or_else(|| app.servers[index].addr.clone())
}

/// The name server `index` reports (`--name`), as the server list shows it.
/// `None` without one, before its first `stats`, or when another server
/// watched here reports the same name, so two entries never look alike: those
/// are called by their address. A disconnected server keeps the name from its
/// last `stats`, so the one in trouble is still called by it.
fn server_name(app: &App, index: usize) -> Option<String> {
    let name = reported_name(app.servers.get(index)?)?;
    let shared = app
        .servers
        .iter()
        .enumerate()
        .any(|(i, server)| i != index && reported_name(server) == Some(name));
    if shared {
        return None;
    }
    Some(elided(name, MAX_SERVER_NAME))
}

/// The name a server reported in its last `stats`, if not empty.
fn reported_name(server: &Server) -> Option<&str> {
    let name = server.current.as_ref()?.server.name.as_str();
    (!name.is_empty()).then_some(name)
}

/// The colour a server takes in the server list when something about it wants
/// looking at, or `None`. Red is an outage already: no connection, a WAL that
/// has stopped taking puts, or puts refused for want of room. Yellow is one on
/// its way: draining, or memory or disk past the top bar's warning level.
/// Worked out the same way as the top bar, so a server's name and its own bar
/// cannot disagree about it.
fn server_alert(server: &Server) -> Option<Color> {
    if server.error.is_some() {
        return Some(Color::Red);
    }
    let s = &server.current.as_ref()?.server;
    if s.binlog_failed || refusing(server) {
        return Some(Color::Red);
    }
    let usage = [memory_use(s), s.storage_in_use()]
        .into_iter()
        .flatten()
        .map(|(used, limit)| usage_colour(full_percent(used, limit)));
    let mut alert = s.draining.then_some(Color::Yellow);
    for colour in usage {
        match colour {
            Color::Red => return Some(Color::Red),
            Color::Yellow => alert = Some(Color::Yellow),
            _ => {}
        }
    }
    alert
}

/// Memory in use and the server's limit on it, when it has one. Schedule
/// entries count, as tuber charges both to `--max-jobs-size`.
fn memory_use(s: &ServerStats) -> Option<(u64, u64)> {
    (s.max_jobs_size > 0).then(|| (s.memory_in_use(), s.max_jobs_size))
}

/// Whether the server refused a put for want of memory or disk since the poll
/// before (tuber 0.28.0). Between two polls, so it goes once the refusals
/// stop; the server pane keeps the counts.
fn refusing(server: &Server) -> bool {
    match (&server.current, &server.previous) {
        (Some(cur), Some(prev)) => cur.server.puts_refused() > prev.server.puts_refused(),
        _ => false,
    }
}

/// The top bar's content.
///
/// Deliberately short. Everything that used to be here with no other home —
/// CPU, RSS, the WAL and TOAST breakdowns, the server-wide job counts — is now
/// either the chart's footer row or the server's detail pane, so the bar keeps
/// only what you would want to be interrupted by while watching something else.
/// It was three lines, the widest of them 126 columns, clipping mid-number on a
/// 94-column terminal.
fn top_bar_lines(app: &App) -> Vec<Line<'static>> {
    if let Some(err) = &app.server().error {
        return vec![
            Line::from(Span::styled(
                format!(" Error: {err}"),
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            )),
            Line::from(match app.server().gave_up {
                true => " Not trying again: fix that, then restart tuber-tui",
                false => " Reconnecting...",
            }),
        ];
    }

    let Some(snap) = &app.server().current else {
        return vec![Line::from(" Connecting...")];
    };
    let s = &snap.server;

    let server_version = if s.version.starts_with("tuber") {
        s.version.clone()
    } else {
        format!("beanstalkd {}", s.version)
    };
    // Whichever of its name and address the title doesn't show: the address
    // under a title that calls it by name, or the name when the title gives
    // the address because another server shares the name.
    let other = match (server_name(app, app.active), reported_name(app.server())) {
        (Some(_), _) => Some(app.server().addr.as_str()).filter(|addr| !addr.is_empty()),
        (None, name) => name,
    };
    let server_label = match other {
        Some(other) => format!("{server_version} \u{2014} {other}"),
        None => server_version,
    };

    let identity = join_with(
        BAR_SEP,
        vec![
            vec![Span::raw(format!(" {server_label}"))],
            vec![Span::raw(format!("up {}", format_uptime(s.uptime)))],
            vec![Span::raw(format!(
                "conns: {} (producers:{} workers:{} waiting:{})",
                s.current_connections, s.current_producers, s.current_workers, s.current_waiting
            ))],
            match s.draining {
                true => vec![Span::styled(
                    "DRAINING",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                )],
                false => Vec::new(),
            },
        ],
    );

    // Headroom: the numbers that turn into an outage if you look away. Absolute
    // figures ride along because there is room for them once the detail has gone.
    let mut headroom: Vec<Vec<Span<'static>>> = Vec::new();
    // First, so a full line clips something else off its end: every put is
    // being refused, and nothing else in the stats says so.
    if s.binlog_failed {
        headroom.push(vec![Span::styled(
            "WAL FAILED",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )]);
    }
    if refusing(app.server()) {
        headroom.push(vec![Span::styled(
            "REFUSING PUTS",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )]);
    }
    let in_use = s.memory_in_use();
    if let Some((used, limit)) = memory_use(s) {
        let pct = full_percent(used, limit);
        headroom.push(labelled(
            "Mem",
            format!("{:.1}% ({} / {})", pct, format_bytes(used), format_bytes(limit)),
            usage_colour(pct),
        ));
    } else if in_use > 0 {
        headroom.push(labelled("Mem", format_bytes(in_use), Color::Reset));
    }
    if s.toast_total_bytes > 0 {
        // Live share, not usage: a low figure is fragmentation awaiting
        // compaction, so the usual thresholds would colour it backwards.
        let pct = percent(s.toast_live_bytes, s.toast_total_bytes);
        headroom.push(labelled("TOAST", format!("{pct:.0}% live"), Color::Reset));
    }
    if let Some((used, limit)) = s.storage_in_use() {
        let pct = full_percent(used, limit);
        headroom.push(labelled(
            "Disk",
            format!("{:.1}% ({} / {})", pct, format_bytes(used), format_bytes(limit)),
            usage_colour(pct),
        ));
    }

    let mut lines = vec![Line::from(identity)];
    if !headroom.is_empty() {
        let mut spans = vec![Span::raw(" ")];
        spans.extend(join_with(BAR_SEP, headroom));
        lines.push(Line::from(spans));
    }
    lines
}

/// `Label: value`, the label dimmed and the value in `colour`.
fn labelled(label: &str, value: String, colour: Color) -> Vec<Span<'static>> {
    vec![
        Span::styled(format!("{label}: "), Style::default().fg(Color::DarkGray)),
        Span::styled(value, Style::default().fg(colour)),
    ]
}

fn render_tube_chart(frame: &mut Frame, app: &App, area: Rect, tubes: &[&TubeStats]) {
    // No title: the column labels open the chart. They are drawn in their state
    // colours, so they are the legend as well — the swatch legend this replaced
    // spent a whole row on 52 columns saying only what the headers now say in
    // passing. The sort and the hidden count the title carried are on the key
    // row, beside the keys that change them.
    let block = Block::default().borders(Borders::BOTTOM);

    if app.server().current.is_none() {
        frame.render_widget(block, area);
        return;
    }

    if tubes.is_empty() {
        let msg = if app.hide_empty {
            " No tubes with jobs (press e to show empty)"
        } else {
            " No tubes"
        };
        let p = Paragraph::new(msg).block(block);
        frame.render_widget(p, area);
        return;
    }

    let inner = block.inner(area);
    frame.render_widget(block, area);

    // First line is the column headers; the last two are the rule and the
    // server totals footer. What is left in between scrolls.
    let header_height = inner.height.min(1);
    let body = inner.height.saturating_sub(header_height);
    let footer_height = footer_rows(body as usize) as u16;
    let chart_height = body.saturating_sub(footer_height) as usize;
    let header_area = Rect {
        height: header_height,
        ..inner
    };
    let chart_area = Rect {
        y: inner.y + header_height,
        height: chart_height as u16,
        ..inner
    };

    // Scroll the window just far enough to keep the cursor on screen. Derived
    // from the selection rather than stored, so it cannot drift out of sync
    // with a list that is refiltered and resorted on every poll.
    let selected = app.index_of_selected(tubes);
    let offset = match selected {
        Some(i) if chart_height > 0 && i >= chart_height => i + 1 - chart_height,
        _ => 0,
    };

    // Everything the layout needs to know about the list, in one pass over it.
    let metrics = ChartMetrics::measure(tubes);

    // Every row carries every state, so a column's position identifies it and
    // the numbers line up both down the screen and between polls.
    let columns = active_columns();
    // Space for the pause badge is reserved only when something is actually
    // paused, so the common case keeps its full bar width.
    let (name_width, bar_width, show_time) = row_widths(
        inner.width as usize,
        metrics.max_name_len,
        column_block_width(&columns),
        if metrics.any_paused { PAUSE_RESERVE } else { 0 },
    );
    let max_total = metrics.max_total;

    let mut lines = Vec::new();
    for (row, tube) in tubes.iter().enumerate().skip(offset).take(chart_height) {
        let is_selected = selected == Some(row);
        let total = tube.current_total();
        let counts = tube_counts(tube);

        // Total leads the breakdown, so the row reads whole-then-parts: "908
        // total, made of 5 ready, 10 delayed, 893 buried". The growth chevron
        // qualifies the total it follows; queue_change_indicator yields a glyph
        // on every arm, so there is one whenever a previous total exists.
        let mut spans = row_prefix(
            is_selected,
            &tube.name,
            name_width,
            if is_selected {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            },
            total,
            if total == 0 {
                Style::default().fg(Color::DarkGray)
            } else {
                Style::default()
            },
            app.previous_tube_total(&tube.name)
                .map(|prev_total| queue_change_indicator(prev_total, total)),
        );

        // Each count carries its state's colour, so the number is its own key.
        spans.extend(count_spans(&counts, &columns, Modifier::empty()));

        if bar_width > 0 {
            spans.push(Span::raw(" ".repeat(GAP)));
            spans.extend(size_bar_spans(&counts, total, max_total, bar_width));
        }

        // Rendered even when absent so the column holds its place, as the
        // counts do.
        if show_time {
            spans.push(time_span(tube, app.short_of_workers(tube)));
        }

        if let Some(badge) = pause_badge(tube) {
            spans.push(badge);
        }

        lines.push(row_line(
            spans,
            is_selected.then(|| band(app.background)),
            inner.width as usize,
        ));
    }

    let rendered_rows = lines.len();
    let chart = Paragraph::new(lines);
    // The totals follow the last row rather than sitting at the bottom of the
    // chart's region. The region absorbs whatever the layout has spare — it is
    // the flexible one — so pinning the footer to its foot left the totals
    // stranded a dozen blank rows below the tubes they total.
    let footer_area = Rect {
        y: chart_area.y + rendered_rows as u16,
        height: footer_height,
        ..inner
    };

    frame.render_widget(chart, chart_area);

    let mut header = vec![
        Span::raw(" ".repeat(CURSOR_WIDTH as usize + name_width)),
        Span::styled(
            format!("{:>width$}", "total", width = GAP + TOTAL_WIDTH),
            Style::default().fg(Color::DarkGray),
        ),
        Span::raw(" ".repeat(TREND_WIDTH)),
    ];
    for (n, &state) in columns.iter().enumerate() {
        header.push(Span::styled(
            format!("{:>width$}", STATES[state].0, width = count_field_width(n)),
            Style::default().fg(STATES[state].2),
        ));
    }
    if bar_width > 0 {
        header.push(Span::styled(
            format!("{}{:<bar$}", " ".repeat(GAP), "size", bar = bar_width),
            Style::default().fg(Color::DarkGray),
        ));
    }
    if show_time {
        let label = match tubes.iter().any(|t| longest_wait(t).is_some()) {
            true => "wait",
            false => "ewma",
        };
        header.push(Span::styled(
            format!("{:>width$}", label, width = TIME_WIDTH),
            Style::default().fg(Color::DarkGray),
        ));
    }
    // Measured before the spans are handed over, so the scroll indicator below
    // can place itself without keeping a copy of the whole header alive.
    let header_width: usize = header.iter().map(|s| s.content.chars().count()).sum();
    frame.render_widget(Paragraph::new(vec![Line::from(header)]), header_area);

    if footer_height > 0 {
        render_totals_footer(frame, app, footer_area, &columns, name_width);
    }

    // Scroll position, when the list does not all fit. Right-aligned over the
    // header rather than inline, so it cannot push the column labels out of
    // line with the rows beneath them. A frame with no room for any row at all
    // has no range to report — it used to render "[1-0 of 2]".
    if chart_height > 0 && tubes.len() > chart_height {
        let pos = format!(
            "[{}-{} of {}] ",
            offset + 1,
            (offset + chart_height).min(tubes.len()),
            tubes.len()
        );
        // Drawn over the header, so it must only go where the header is not.
        // On a narrow terminal the labels reach the right edge and this used to
        // paint straight over `buried` — losing the column that matters most to
        // report a scroll position you can infer from the cursor anyway.
        if header_width + pos.chars().count() <= inner.width as usize {
            frame.render_widget(
                Paragraph::new(vec![Line::from(Span::styled(
                    pos,
                    Style::default().fg(Color::DarkGray),
                ))])
                .alignment(Alignment::Right),
                header_area,
            );
        }
    }
}

/// The server's totals, in the columns the rows established, under a rule that
/// spans just the numeric block.
///
/// This is the breakdown the top bar used to carry as 61 columns of
/// `jobs: 1789923 ready, 381 reserved, ...` — as a footer it costs no width at
/// all and needs no labels, because the columns above it already have them.
///
/// It takes the cursor like any other row, because it *is* selectable like any
/// other — that is what turns the detail pane over to the server. It carries no
/// bar or ewma: neither means anything for a server as a whole.
fn render_totals_footer(
    frame: &mut Frame,
    app: &App,
    area: Rect,
    columns: &[usize],
    name_width: usize,
) {
    let Some(server) = app.server().current.as_ref().map(|s| &s.server) else {
        return;
    };
    let totals = server_counts(server);

    let numeric = GAP + TOTAL_WIDTH + TREND_WIDTH + column_block_width(columns);
    frame.render_widget(
        Paragraph::new(vec![Line::from(vec![
            Span::raw(" ".repeat(CURSOR_WIDTH as usize + name_width + 1)),
            Span::styled(
                "\u{2500}".repeat(numeric.saturating_sub(1)),
                Style::default().fg(Color::DarkGray),
            ),
        ])]),
        Rect { height: 1, ..area },
    );

    let on_server = app.server_selected();
    let mut row = row_prefix(
        on_server,
        Selection::Server.label(),
        name_width,
        if on_server {
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        },
        totals.iter().sum(),
        Style::default().add_modifier(Modifier::BOLD),
        None,
    );
    row.extend(count_spans(&totals, columns, Modifier::BOLD));

    frame.render_widget(
        Paragraph::new(vec![row_line(
            row,
            on_server.then(|| band(app.background)),
            area.width as usize,
        )]),
        Rect { y: area.y + 1, height: 1, ..area },
    );
}

/// Divide a row's width between the parts that can give way, returning
/// `(name_width, bar_width, show_time)`.
///
/// The total and the count columns are never traded away: they are the only
/// numbers on the row that appear nowhere else on the screen, and clipping them
/// would take `buried` — the one that matters most — off the right edge first,
/// because it sits at the end of the block. So the bar goes, then the timing
/// suffix (which the Stats panel repeats in more detail anyway), and the name
/// truncates before either of those is allowed to push the counts off.
fn row_widths(
    width: usize,
    max_name_len: usize,
    counts_width: usize,
    pause_reserve: usize,
) -> (usize, usize, bool) {
    let core = CURSOR_WIDTH as usize + GAP + TOTAL_WIDTH + TREND_WIDTH + counts_width + pause_reserve;

    // The name identifies the row, so it is served first — but it shrinks to
    // whatever is left rather than holding its full width at the counts' expense.
    let name_width = width
        .saturating_sub(core)
        .clamp(NAME_MIN.min(max_name_len), max_name_len);

    // The bar claims only its floor at first, so that on a terminal with room
    // for one or the other the timing suffix is not starved by a bar that had
    // already grown to its cap. Once both are placed, the bar absorbs the slack.
    let mut spare = width.saturating_sub(core + name_width);
    let mut bar_width = if spare >= GAP + BAR_MIN { BAR_MIN } else { 0 };
    if bar_width > 0 {
        spare -= GAP + bar_width;
    }
    let show_time = spare >= TIME_WIDTH;
    if show_time {
        spare -= TIME_WIDTH;
    }
    if bar_width > 0 {
        bar_width = (bar_width + spare).min(BAR_MAX);
    }
    (name_width, bar_width, show_time)
}

/// The state columns, which is all of them, always.
///
/// This used to drop any state that neither the visible tubes nor the server had
/// jobs in, on the reasoning that alignment should not cost width it was not
/// using. That was the wrong axis to optimise. The columns held still down the
/// screen but moved *between polls*: a tube's last delayed job finishing removed
/// the `delay` column and shifted everything after it sideways, so on a live
/// dashboard the numbers you were reading jumped under you. Stability over time
/// is worth more than the seven columns, and all six still fit an 80-column
/// terminal with the bar at its floor, names up to 15 characters.
fn active_columns() -> Vec<usize> {
    (0..STATES.len()).collect()
}

/// What one look at the visible tubes tells the layout.
///
/// Gathered in a single pass rather than one question at a time: these three
/// answers used to cost three separate scans of the list, on every frame.
struct ChartMetrics {
    /// Widest name on screen, capped — past `NAME_MAX` a name is buying width
    /// from the columns that carry the numbers.
    max_name_len: usize,
    any_paused: bool,
    /// The busiest visible tube, which sets the bar scale so that bar lengths
    /// are comparable down the column.
    max_total: u64,
}

impl ChartMetrics {
    fn measure(tubes: &[&TubeStats]) -> Self {
        let mut metrics = ChartMetrics {
            // The totals row is a row, so its label negotiates for the name
            // column like any tube's. Left out, a list of short names sized the
            // column under "server" — which then either overflowed, pushing the
            // footer's numbers out of line with the columns they total, or
            // truncated to "s".
            max_name_len: Selection::Server.label().chars().count(),
            any_paused: false,
            max_total: 0,
        };
        for tube in tubes {
            // Counted in characters, not bytes, to match `truncate_name`.
            metrics.max_name_len = metrics.max_name_len.max(tube.name.chars().count());
            metrics.any_paused |= tube.is_paused();
            metrics.max_total = metrics.max_total.max(tube.current_total());
        }
        metrics.max_name_len = metrics.max_name_len.min(NAME_MAX);
        metrics
    }
}

/// Width of the `n`th count field, gap included. The first field carries the
/// full gap that separates it from the trend chevron; the rest sit one column
/// apart. Header and row use this same function, which is what keeps them
/// aligned.
fn count_field_width(n: usize) -> usize {
    COUNT_WIDTH + if n == 0 { GAP } else { 1 }
}

/// The count block of a chart row: one right-aligned field per active column,
/// each in its state's colour.
///
/// A state holding nothing gets a dim placeholder rather than a zero: the column
/// has to keep its place, but a screenful of zeros reads as data. Shared by the
/// tube rows and the totals footer so the two cannot drift out of alignment —
/// which is the whole point of the columns.
fn count_spans(counts: &Counts, columns: &[usize], emphasis: Modifier) -> Vec<Span<'static>> {
    columns
        .iter()
        .enumerate()
        .map(|(n, &state)| {
            let (text, style) = match counts[state] {
                0 => ("\u{00b7}".to_string(), Style::default().fg(Color::DarkGray)),
                count => (
                    format_number(count),
                    Style::default().fg(STATES[state].2).add_modifier(emphasis),
                ),
            };
            Span::styled(format!("{:>width$}", text, width = count_field_width(n)), style)
        })
        .collect()
}

/// The leading block of a chart row: cursor, right-aligned name, total, and the
/// trend column.
///
/// The trend's width is held even when there is no chevron for it — on the first
/// poll, or on the totals row — so the counts after it start in the same place
/// on every row.
fn row_prefix(
    selected: bool,
    name: &str,
    name_width: usize,
    name_style: Style,
    total: u64,
    total_style: Style,
    trend: Option<(&'static str, Color)>,
) -> Vec<Span<'static>> {
    vec![
        Span::styled(
            if selected { "\u{258c}" } else { " " },
            Style::default().fg(Color::Cyan),
        ),
        Span::styled(
            format!("{:>width$}", truncate_name(name, name_width), width = name_width),
            name_style,
        ),
        Span::styled(
            format!("{:>width$}", format_number(total), width = GAP + TOTAL_WIDTH),
            total_style,
        ),
        match trend {
            Some((chevron, colour)) => {
                Span::styled(format!(" {chevron}"), Style::default().fg(colour))
            }
            None => Span::raw(" ".repeat(TREND_WIDTH)),
        },
    ]
}

/// A chart row as a line, with `band` across all `width` columns when it is
/// the selected one.
///
/// The band is the line's style rather than each span's, so a span's own colour
/// still wins over the band's text colour. A paragraph paints a line's style
/// only under its text, though, so the row is padded out to the chart's width:
/// a band that stopped at the last column would leave the eye short of the
/// pause badge, and ragged from one row to the next.
pub(crate) fn row_line(mut spans: Vec<Span<'static>>, band: Option<Style>, width: usize) -> Line<'static> {
    let Some(band) = band else {
        return Line::from(spans);
    };
    let used: usize = spans.iter().map(Span::width).sum();
    if used < width {
        spans.push(Span::raw(" ".repeat(width - used)));
    }
    Line::from(spans).style(band)
}

/// Total width of the count block, gaps included.
fn column_block_width(columns: &[usize]) -> usize {
    (0..columns.len()).map(count_field_width).sum()
}

/// How much of a `width`-cell bar a tube fills, and how those cells divide
/// between its states.
///
/// Length is the tube's total on a log scale against the busiest visible tube,
/// so lengths are comparable down the column. The fill is split *linearly*,
/// because within one row the question is what share each state holds, and a log
/// split would answer a different one.
///
/// The bar this replaced filled the full width on every row and log-scaled the
/// segments within it, which made a tube holding one job look as busy as one
/// holding a million, and a handful of buried jobs look like a third of the
/// queue.
fn bar_cells(counts: &Counts, total: u64, max_total: u64, width: usize) -> ([usize; STATES.len()], usize) {
    let mut cells = [0usize; STATES.len()];
    if total == 0 || max_total == 0 || width == 0 {
        return (cells, 0);
    }

    // A tube with jobs always gets at least one cell — rounding it away would
    // render it identical to an empty tube.
    let scale = (total as f64 + 1.0).log10() / (max_total as f64 + 1.0).log10();
    let filled = ((scale * width as f64).round() as usize).clamp(1, width);

    // Largest remainder, so the cells add up to `filled` exactly and no state is
    // rounded up to a cell it has not earned. Deliberately no floor of one cell
    // per state: that would put back the distortion this bar exists to remove,
    // and the count columns already name every state that has jobs in it.
    let mut used = 0usize;
    let mut remainders: Vec<(f64, usize)> = Vec::new();
    for (i, &count) in counts.iter().enumerate() {
        if count == 0 {
            continue;
        }
        let exact = count as f64 / total as f64 * filled as f64;
        cells[i] = exact.floor() as usize;
        used += cells[i];
        remainders.push((exact.fract(), i));
    }
    remainders.sort_by(|a, b| b.0.total_cmp(&a.0));
    for &(_, i) in remainders.iter().take(filled - used) {
        cells[i] += 1;
    }

    (cells, filled)
}

/// The size bar: coloured fill for the jobs a tube holds, dim track for the rest
/// of the scale.
fn size_bar_spans(
    counts: &Counts,
    total: u64,
    max_total: u64,
    width: usize,
) -> Vec<Span<'static>> {
    let (cells, filled) = bar_cells(counts, total, max_total, width);
    let mut spans: Vec<Span<'static>> = cells
        .iter()
        .enumerate()
        .filter(|(_, &n)| n > 0)
        .map(|(i, &n)| {
            Span::styled("\u{2588}".repeat(n), Style::default().fg(STATES[i].2))
        })
        .collect();
    if filled < width {
        spans.push(Span::styled(
            "\u{2591}".repeat(width - filled),
            Style::default().fg(Color::DarkGray),
        ));
    }
    spans
}

/// How many seconds the tube's longest-waiting ready job has been ready. `None`
/// from a server before tuber 0.25.0, or beanstalkd, whose
/// `oldest_ready_age` isn't it: that's the age of the job next out, and an
/// urgent one put a moment ago hides all those behind it.
fn longest_wait(tube: &TubeStats) -> Option<u64> {
    tube.number("longest_time_ready").map(|secs| secs as u64)
}

/// The time at the end of a tube's row: how long its longest-waiting job has
/// waited, in yellow when the tube is short of workers. From a server that
/// doesn't say, the tube's overall processing ewma, not the bimodal pair, which
/// the detail pane splits out.
fn time_span(tube: &TubeStats, short: bool) -> Span<'static> {
    let time = match longest_wait(tube) {
        Some(secs) => (tube.current_jobs_ready > 0).then(|| format_age(secs)),
        None => (tube.current_total() > 0 && tube.processing_time_ewma > 0.0)
            .then(|| format_duration(tube.processing_time_ewma)),
    };
    let style = match short && time.is_some() {
        true => Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        false => Style::default().fg(Color::DarkGray),
    };
    Span::styled(format!("{:>width$}", time.as_deref().unwrap_or("\u{00b7}"), width = TIME_WIDTH), style)
}

/// A share of 1 as a percentage: `69%`, but `0.5%` and not `0%` or `1%`.
fn format_share(share: f64) -> String {
    match share * 100.0 {
        pct @ 1.0..=99.0 => format!("{pct:.0}%"),
        pct => format!("{pct:.1}%"),
    }
}

/// `PAUSED 12m` for a tube whose pause has not yet elapsed.
fn pause_badge(tube: &TubeStats) -> Option<Span<'static>> {
    if !tube.is_paused() {
        return None;
    }
    Some(Span::styled(
        format!(" PAUSED {}", format_secs(tube.pause_time_left)),
        Style::default().fg(Color::Black).bg(Color::Yellow).add_modifier(Modifier::BOLD),
    ))
}

fn render_bottom_panel(
    frame: &mut Frame,
    app: &App,
    area: Rect,
    rates: ServerRates,
    detail: Vec<DetailLine>,
    detail_rows: usize,
) {
    let block = Block::default().borders(Borders::TOP).title(" Stats ");

    let Some(snap) = &app.server().current else {
        frame.render_widget(block, area);
        return;
    };

    let line1 = Line::from(vec![
        Span::styled(" Throughput: ", Style::default().fg(Color::DarkGray)),
        Span::raw(format!(
            "{:.1} puts/s  {:.1} reserves/s  {:.1} deletes/s",
            rates.puts, rates.reserves, rates.deletes
        )),
        Span::styled("  (", Style::default().fg(Color::DarkGray)),
        Span::raw(format!("{} total", format_number(snap.server.jobs_created()))),
        Span::styled(")", Style::default().fg(Color::DarkGray)),
    ]);

    let (total_buried, paused_count) = snap.tubes.iter().fold((0u64, 0usize), |(b, p), t| {
        (b + t.current_jobs_buried, p + usize::from(t.is_paused()))
    });

    let buried_style = if total_buried > 0 {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Green)
    };

    let mut line2_spans = vec![
        Span::styled(" Timeouts: ", Style::default().fg(Color::DarkGray)),
        Span::raw(format!("{:.1}/s", rates.timeouts)),
        Span::styled("  Disconnects: ", Style::default().fg(Color::DarkGray)),
        Span::raw(format!("{:.1}/s", rates.disconnects)),
        Span::styled("  Buried: ", Style::default().fg(Color::DarkGray)),
        Span::styled(format!("{total_buried} total"), buried_style),
    ];

    // Groups whose `aft:` jobs wait on a buried job, and will until someone
    // kicks or deletes it (tuber 0.34.1). Absent at 0, as paused tubes are.
    let stuck = snap.server.current_groups_stuck;
    if stuck > 0 {
        line2_spans.push(Span::styled("  Stuck: ", Style::default().fg(Color::DarkGray)));
        line2_spans.push(Span::styled(
            format!("{stuck} group{}", if stuck == 1 { "" } else { "s" }),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
    }

    if paused_count > 0 {
        line2_spans.push(Span::styled("  Paused: ", Style::default().fg(Color::DarkGray)));
        line2_spans.push(Span::styled(
            format!("{paused_count} tube{}", plural(paused_count)),
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        ));
    }

    let mut text = vec![line1, Line::from(line2_spans)];

    // Whatever the cursor is on, trimmed to the rows the layout allowed. The
    // lines are already in reading order, so a truncated pane keeps its most
    // useful half rather than an arbitrary one.
    if detail_rows > 0 {
        if let Some(name) = app.server().selected.as_ref().map(Selection::label) {
            let rule = area.width as usize;
            let heading = format!(" {name} ");
            // A dropped line is worth saying so — an absent `oldest` row reads
            // as "no old jobs" rather than "no room" — but it rides the
            // heading's rule rather than taking a row of its own. Spending one
            // of two available lines on a note about the other four would be a
            // poor trade, and a row budgeted for the note is a row the pane
            // cannot use when nothing is dropped.
            let note = match detail.len() - detail_rows {
                0 => String::new(),
                n => format!(" +{n} more (resize taller) "),
            };
            let rule = rule
                .saturating_sub(heading.chars().count())
                .saturating_sub(note.chars().count());
            text.push(Line::from(vec![
                Span::styled(
                    heading,
                    Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                ),
                Span::styled("\u{2500}".repeat(rule), Style::default().fg(Color::DarkGray)),
                Span::styled(note, Style::default().fg(Color::DarkGray)),
            ]));
        }
        for line in detail.into_iter().take(detail_rows) {
            text.push(line.into_line());
        }
    }

    let p = Paragraph::new(text).block(block);
    frame.render_widget(p, area);
}

/// One row of the detail pane: a dim label and its content.
///
/// Kept as a struct rather than a finished `Line` so the pane can be built and
/// counted before the layout is decided, then rendered afterwards — the height
/// depends on the content, so the content has to come first.
struct DetailLine {
    label: &'static str,
    spans: Vec<Span<'static>>,
}

impl DetailLine {
    fn into_line(self) -> Line<'static> {
        let mut spans = vec![Span::styled(
            format!(" {:<width$}", self.label, width = DETAIL_LABEL),
            Style::default().fg(Color::DarkGray),
        )];
        spans.extend(self.spans);
        Line::from(spans)
    }
}

/// Join `parts` with a dim `sep`, dropping any that are empty.
///
/// Dropping them is the point: a fragment is omitted by building it empty, so
/// callers can list every field they might show without also having to work out
/// which separators survive.
pub(crate) fn join_with(sep: &str, parts: Vec<Vec<Span<'static>>>) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    for part in parts.into_iter().filter(|p| !p.is_empty()) {
        if !out.is_empty() {
            out.push(Span::styled(
                sep.to_string(),
                Style::default().fg(Color::DarkGray),
            ));
        }
        out.extend(part);
    }
    out
}

/// Join `parts` with a dim middot — the detail pane's separator.
fn joined(parts: Vec<Vec<Span<'static>>>) -> Vec<Span<'static>> {
    join_with(" \u{00b7} ", parts)
}

/// `value label` with the value plain and the unit dimmed. An empty label emits
/// no separator — it used to leave a stray space before the next middot.
fn pair(value: String, label: &str) -> Vec<Span<'static>> {
    let mut spans = vec![Span::raw(value)];
    if !label.is_empty() {
        spans.push(Span::styled(
            format!(" {label}"),
            Style::default().fg(Color::DarkGray),
        ));
    }
    spans
}

/// Two counts read together, such as a TTR timeout and a closed connection,
/// the two ways a reserved job goes back to the queue without its worker
/// saying so. Each that isn't 0, with its rate while it's moving, in yellow,
/// or in `moving` while it is; empty when neither has happened.
///
/// A pair shares a line. At the ends of other lines (`rates`, `commands`,
/// `clients`) the requeued pair ran past 80 columns.
fn paired_counts(counts: [(u64, f64, &str); 2], moving: Color) -> Vec<Span<'static>> {
    joined(
        counts
            .into_iter()
            .filter(|(n, _, _)| *n > 0)
            .map(|(n, rate, what)| {
                let mut text = format!("{} {what}", format_number(n));
                let mut colour = Color::Yellow;
                if rate > 0.0 {
                    text.push_str(&format!(" ({rate:.1}/s)"));
                    colour = moving;
                }
                vec![Span::styled(text, Style::default().fg(colour))]
            })
            .collect(),
    )
}

/// Everything worth knowing about one tube, in reading order — the lines that
/// survive a squeeze are the ones you would have read first.
///
/// This replaced a table of every tube's timing. A table could compare tubes but
/// had room for six columns and nothing else, which left 19 of `TubeStats`'
/// fields — the oldest job ages, the bury rate, the min/max processing times,
/// the watcher counts — parsed on every poll and never displayed.
///
/// `short` is whether it's short of workers. The times are tuber 0.25.0's, or
/// from an older server, the ones those replaced.
fn tube_detail_lines(tube: &TubeStats, short: bool) -> Vec<DetailLine> {
    let mut lines = Vec::new();
    let has_times = tube.number("time_reserved_samples").is_some();
    // `p50 · p95` of one of 0.25.0's times, if any job has been timed.
    let percentiles = |time: &str| -> Vec<Vec<Span<'static>>> {
        if tube.number(&format!("{time}_samples")).unwrap_or(0.0) == 0.0 {
            return Vec::new();
        }
        ["p50", "p95"]
            .into_iter()
            .filter_map(|p| Some(pair(format_duration(tube.number(&format!("{time}_{p}"))?), p)))
            .collect()
    };
    let counts = tube_counts(tube);

    // Jobs held, by state, in the same colours and order as the chart's columns
    // — spelled out here, where a sentence has the room the headers do not.
    let jobs = joined(
        (0..STATES.len())
            .filter(|&i| counts[i] > 0)
            .map(|i| {
                vec![
                    Span::styled(format_number(counts[i]), Style::default().fg(STATES[i].2)),
                    Span::styled(
                        format!(" {}", STATES[i].1),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]
            })
            .collect(),
    );
    lines.push(DetailLine {
        label: "jobs",
        spans: if jobs.is_empty() {
            vec![Span::styled("empty", Style::default().fg(Color::DarkGray))]
        } else {
            jobs
        },
    });

    // Run time. The kinds of job in the tube lead, if there's more than one,
    // as then the percentiles alone mislead. An older server has only the
    // bimodal pair.
    //
    // The threshold splitting fast from slow is deliberately not repeated here.
    // It is server configuration — the same value for every tube and every poll
    // — so spelling it out on each row cost twelve columns to restate a constant,
    // and the obvious compact form (`79ms < 100ms ewma > 862ms`) reads as a pair
    // of inequalities, one of which happens to be true. It belongs with the rest
    // of the server's settings.
    let mut timing: Vec<Vec<Span<'static>>> = Vec::new();
    if has_times {
        let groups = tube.run_time_groups();
        if groups.len() > 1 {
            for (median, share) in groups {
                timing.push(pair(format_duration(median), &format!("for {}", format_share(share))));
            }
        }
        timing.extend(percentiles("time_reserved"));
    } else {
        if tube.processing_time_samples_fast > 0 {
            timing.push(pair(format_duration(tube.processing_time_ewma_fast), "fast"));
        }
        if tube.processing_time_samples_slow > 0 {
            timing.push(pair(format_duration(tube.processing_time_ewma_slow), "slow"));
        }
        if tube.processing_time_p50 > 0.0 {
            timing.push(pair(format_duration(tube.processing_time_p50), "p50"));
            timing.push(pair(format_duration(tube.processing_time_p95), "p95"));
            timing.push(pair(format_duration(tube.processing_time_p99), "p99"));
        }
    }
    if !timing.is_empty() {
        lines.push(DetailLine { label: "runtime", spans: joined(timing) });
    }

    // How long work has been sitting. An age of zero means nothing in that
    // state, which the jobs line already said, so those are dropped.
    let ages = joined(
        [
            ("ready", longest_wait(tube).unwrap_or(tube.oldest_ready_age)),
            ("reserved", tube.number("longest_time_reserved").unwrap_or(0.0) as u64),
            ("delayed", tube.oldest_delayed_age),
            ("buried", tube.oldest_buried_age),
        ]
        .into_iter()
        .filter(|(_, age)| *age > 0)
        .map(|(label, age)| pair(format_age(age), label))
        .collect(),
    );
    if !ages.is_empty() {
        lines.push(DetailLine { label: "oldest", spans: ages });
    }

    // Puts an `idp:` key turned away, by the state of the job it matched. A
    // match on a buried job kicks it, so a count that keeps rising is work that
    // fails each time it's tried. Tuber up to 0.31.0 left the job buried, and
    // the work undone. That count is the one in red.
    let dedups = joined(
        [
            ("ready", tube.total_deduped_ready),
            ("reserved", tube.total_deduped_reserved),
            ("delayed", tube.total_deduped_delayed),
            ("buried", tube.total_deduped_buried),
            ("deleted", tube.total_deduped_deleted),
        ]
        .into_iter()
        .filter(|(_, n)| *n > 0)
        .map(|(label, n)| match label {
            "buried" => vec![Span::styled(
                format!("{} buried", format_number(n)),
                Style::default().fg(Color::Red),
            )],
            _ => pair(format_number(n), label),
        })
        .collect(),
    );
    if !dedups.is_empty() {
        lines.push(DetailLine { label: "dedups", spans: dedups });
    }

    // How long jobs wait for a worker; from an older server, their age when
    // they get one, and the spread behind the averages above.
    let mut queue = percentiles("time_ready");
    if short {
        queue.push(vec![Span::styled(
            "short of workers",
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        )]);
    }
    if !has_times && tube.queue_time_ewma > 0.0 {
        queue.push(pair(format_duration(tube.queue_time_ewma), "in queue"));
    }
    if !has_times && tube.processing_time_samples > 0 {
        queue.push(pair(
            format!(
                "{}\u{2013}{}",
                format_duration(tube.processing_time_min),
                format_duration(tube.processing_time_max)
            ),
            &format!("over {} runs", format_number(tube.processing_time_samples)),
        ));
    }
    if tube.bury_rate > 0.0 {
        queue.push(vec![Span::styled(
            format!("{:.2}/s buried", tube.bury_rate),
            Style::default().fg(Color::Red),
        )]);
    }
    if !queue.is_empty() {
        lines.push(DetailLine { label: "waiting", spans: joined(queue) });
    }

    // Jobs that went back to the queue without their worker saying so.
    let requeued = paired_counts(
        [(tube.total_timeouts, 0.0, "timeouts"), (tube.total_disconnects, 0.0, "disconnects")],
        Color::Yellow,
    );
    if !requeued.is_empty() {
        lines.push(DetailLine { label: "requeued", spans: requeued });
    }

    // Who is attached, and what they have done.
    let clients = joined(vec![
        pair(tube.current_using.to_string(), "using"),
        pair(tube.current_watching.to_string(), "watching"),
        pair(tube.current_waiting.to_string(), "waiting"),
        pair(format_number(tube.total_reserves), "reserves"),
    ]);
    lines.push(DetailLine { label: "clients", spans: clients });

    if tube.is_paused() {
        lines.push(DetailLine {
            label: "paused",
            spans: joined(vec![
                pair(format_secs(tube.pause_time_left), "left"),
                pair(format_secs(tube.pause), "requested"),
                pair(tube.cmd_pause_tube.to_string(), "pauses total"),
            ]),
        });
    }

    lines
}

/// Everything worth knowing about the server, in reading order — rates first,
/// then what could run out, then what has gone wrong, then trivia.
///
/// This is why there is no server page. The cursor already distinguishes a tube
/// from the totals row, so the pane it drives can describe either; a page would
/// have added a mode and a keybinding to say the same thing.
///
/// It also gives a home to the 16 `ServerStats` fields nothing rendered — the
/// WAL index range, the TOAST compaction counters, the lost and reclaimed
/// body tallies, the command totals, the host triple — and to the fast/slow
/// threshold, which is server configuration and so belongs here rather than
/// restated on every tube's runtime line.
fn server_detail_lines(snap: &Snapshot, rates: ServerRates, width: usize) -> Vec<DetailLine> {
    let server = &snap.server;
    let mut lines = Vec::new();

    lines.push(DetailLine {
        label: "rates",
        spans: joined(vec![
            pair(format!("{:.1}", rates.puts), "puts/s"),
            pair(format!("{:.1}", rates.reserves), "reserves/s"),
            pair(format!("{:.1}", rates.deletes), "deletes/s"),
        ]),
    });

    // What could run out. Percentages carry the same thresholds the top bar
    // uses, so a number that is fine there is not alarming here. Schedule
    // entries count against the same budget as job bodies, so once there are
    // any the figure is no longer just jobs, and the schedules line below
    // says how much of it is theirs.
    let in_use = server.memory_in_use();
    let in_what = match server.current_schedules {
        0 => "in jobs",
        _ => "in use",
    };
    let mut memory = vec![match server.max_jobs_size {
        0 => pair(format_bytes(in_use), in_what),
        max => {
            let pct = full_percent(in_use, max);
            vec![
                Span::styled(
                    format!("{} / {} ({:.1}%)", format_bytes(in_use), format_bytes(max), pct),
                    Style::default().fg(usage_colour(pct)),
                ),
                Span::styled(format!(" {in_what}"), Style::default().fg(Color::DarkGray)),
            ]
        }
    }];
    if server.rusage_maxrss > 0 {
        memory.push(pair(format_bytes(server.rusage_maxrss), "peak RSS"));
    }
    if server.max_job_size > 0 {
        memory.push(pair(format_bytes(server.max_job_size), "max job"));
    }
    lines.push(DetailLine { label: "memory", spans: joined(memory) });

    if server.current_schedules > 0 {
        lines.push(DetailLine {
            label: "schedule",
            spans: joined(vec![
                pair(
                    format_number(server.current_schedules),
                    if server.current_schedules == 1 { "entry" } else { "entries" },
                ),
                pair(format_bytes(server.current_schedules_size), "of memory"),
            ]),
        });
    }

    // Of what puts can use: tuber keeps a WAL segment back from its limit for
    // the deletes that free room.
    if let Some((used, limit)) = server.storage_in_use() {
        let pct = full_percent(used, limit);
        let mut disk = vec![vec![Span::styled(
            format!("{} / {} ({:.1}%)", format_bytes(used), format_bytes(limit), pct),
            Style::default().fg(usage_colour(pct)),
        )]];
        let kept = server.max_storage_bytes - limit;
        if kept > 0 {
            disk.push(pair(format_bytes(kept), "kept for deletes"));
        }
        lines.push(DetailLine { label: "disk", spans: joined(disk) });
    }

    // Jobs refused for want of room, since the server started: red while it's
    // still refusing them.
    let refused = paired_counts(
        [
            (server.puts_refused_memory, rates.refused_memory, "for memory"),
            (server.puts_refused_storage, rates.refused_storage, "for disk"),
        ],
        Color::Red,
    );
    if !refused.is_empty() {
        lines.push(DetailLine { label: "refused", spans: refused });
    }

    if server.binlog_failed {
        lines.push(DetailLine {
            label: "wal",
            spans: vec![Span::styled(
                "failed: puts refused with INTERNAL_ERROR until restart",
                Style::default().fg(Color::Red),
            )],
        });
    } else if server.binlog_enabled {
        lines.push(DetailLine {
            label: "wal",
            spans: joined(vec![
                pair(format_bytes(server.binlog_total_bytes), "written"),
                pair(
                    format!("{} file{}", server.binlog_file_count, plural(server.binlog_file_count as usize)),
                    "on disk",
                ),
                // The index range says how far replay would have to reach.
                if server.binlog_current_index > 0 {
                    pair(
                        format!("{}\u{2013}{}", server.binlog_oldest_index, server.binlog_current_index),
                        "index",
                    )
                } else {
                    Vec::new()
                },
            ]),
        });
    }

    if server.toast_segments > 0 || server.toast_total_bytes > 0 {
        let mut toast = Vec::new();
        if server.toast_total_bytes > 0 {
            let pct = percent(server.toast_live_bytes, server.toast_total_bytes);
            // Abbreviated deliberately: with every counter present this line is
            // the widest the pane produces, and it has to fit 80 columns.
            toast.push(pair(
                format!(
                    "{} / {} {:.0}% live",
                    format_bytes(server.toast_live_bytes),
                    format_bytes(server.toast_total_bytes),
                    pct
                ),
                "",
            ));
        }
        toast.push(pair(format!("{} segs", server.toast_segments), ""));
        if server.toast_compactions_total > 0 {
            toast.push(pair(format_number(server.toast_compactions_total), "compacted"));
        }
        if server.toast_bodies_migrated_total > 0 {
            toast.push(pair(format_number(server.toast_bodies_migrated_total), "migrated"));
        }
        lines.push(DetailLine { label: "toast", spans: joined(toast) });
    }

    // What the server has lost: jobs dropped at startup because their body was
    // gone, and bodies compaction found corrupt. Absent when both are zero,
    // which is the normal case, so its presence is itself the signal.
    let lost = joined(
        [
            (server.recovered_missing_bodies, "jobs, body missing"),
            (server.toast_bodies_dropped_corrupted, "bodies corrupt"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| {
            vec![Span::styled(format!("{} {what}", format_number(n)), Style::default().fg(Color::Red))]
        })
        .collect(),
    );
    if !lost.is_empty() {
        lines.push(DetailLine { label: "lost", spans: lost });
    }

    // Jobs that went back to the queue without their worker saying so. Not
    // lost, since they run again, but a worker that keeps dying or running
    // past its TTR shows up here first.
    let requeued = paired_counts(
        [
            (server.job_timeouts, rates.timeouts, "timeouts"),
            (server.job_disconnects, rates.disconnects, "disconnects"),
        ],
        Color::Yellow,
    );
    if !requeued.is_empty() {
        lines.push(DetailLine { label: "requeued", spans: requeued });
    }

    lines.extend(key_detail_lines(snap, width));

    // Bodies of deleted jobs that startup dropped. TOAST deletes are index-only
    // until compaction rewrites the segment, so every restart finds them again:
    // a count of delete volume, not damage. The orphan and stranded passes
    // differ only in whether the retained WAL still named the job.
    let reclaimed = server.reclaimed_orphan_bodies + server.reclaimed_stranded_bodies;
    if reclaimed > 0 {
        lines.push(DetailLine {
            label: "cleanup",
            spans: pair(format_number(reclaimed), "deleted bodies reclaimed at start"),
        });
    }

    lines.push(DetailLine {
        label: "clients",
        spans: joined(vec![
            pair(server.current_connections.to_string(), "connections"),
            pair(server.current_producers.to_string(), "producers"),
            pair(server.current_workers.to_string(), "workers"),
            pair(server.current_waiting.to_string(), "waiting"),
        ]),
    });

    lines.push(DetailLine {
        label: "cpu",
        spans: joined(vec![
            pair(format!("{:.2}", server.rusage_utime), "user"),
            pair(format!("{:.2}", server.rusage_stime), "system"),
        ]),
    });

    // How busy the threads and the queue's engine were over the last minute
    // (tuber 0.35.0). Past 70%, tuber's docs say another thread would help,
    // unless the engine is near 100%: every command goes through it, on one
    // thread at a time, so then batches help and threads don't. Its alert
    // takes the engine under 80% as well under 100.
    if server.threads > 0 {
        const THREADS_BUSY: u64 = 70;
        const ENGINE_NEAR_FULL: u64 = 80;
        let busy = server.threads_busy_percent > THREADS_BUSY;
        let engine_bound = busy && server.engine_busy_percent >= ENGINE_NEAR_FULL;
        let dim = Style::default().fg(Color::DarkGray);
        let warn = |on: bool| match on {
            true => Style::default().fg(Color::Yellow),
            false => Style::default(),
        };
        let mut threads = vec![
            pair(
                server.threads.to_string(),
                if server.threads == 1 { "thread" } else { "threads" },
            ),
            vec![
                Span::styled(format!("{}%", server.threads_busy_percent), warn(busy)),
                Span::styled(" busy", dim),
            ],
            vec![
                Span::styled("engine ", dim),
                Span::styled(format!("{}%", server.engine_busy_percent), warn(engine_bound)),
            ],
        ];
        if busy {
            threads.push(vec![Span::styled(
                match engine_bound {
                    true => "batches would help, not threads",
                    false => "another thread would help",
                },
                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            )]);
        }
        lines.push(DetailLine { label: "threads", spans: joined(threads) });
    }

    lines.push(DetailLine {
        label: "commands",
        spans: joined(vec![
            pair(format_number(server.cmd_put), "puts"),
            pair(
                format_number(server.cmd_reserve + server.cmd_reserve_with_timeout),
                "reserves",
            ),
            pair(format_number(server.cmd_delete), "deletes"),
        ]),
    });

    // How many of the commands were batches (tuber 0.18.0): 1 each however
    // many jobs they carried, which `commands` already counts. Named as the
    // commands, since "12 reserves" here would read as jobs. Absent until a
    // client batches, so a server that never sees one, beanstalkd included,
    // looks as it did. No batch size: `cmd-put` counts single puts too.
    let batches = joined(
        [
            (server.cmd_put_batch, "put-batch"),
            (server.cmd_reserve_batch, "reserve-batch"),
            (server.cmd_delete_batch, "delete-batch"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| pair(format_number(n), what))
        .collect(),
    );
    if !batches.is_empty() {
        lines.push(DetailLine { label: "batches", spans: batches });
    }

    lines.push(DetailLine {
        label: "tuning",
        spans: joined(vec![
            // Nothing here is split by it once the server has groups.
            match snap.tubes.iter().any(|t| t.number("time_reserved_samples").is_some()) {
                true => Vec::new(),
                false => pair(format_duration(server.processing_time_fast_threshold), "fast/slow split"),
            },
            pair(format_number(server.jobs_created()), "jobs ever"),
            if server.tcp_keepalive > 0 {
                pair(format_secs(server.tcp_keepalive), "keepalive")
            } else {
                Vec::new()
            },
        ]),
    });

    let host = joined(
        [
            server.hostname.as_str(),
            server.os.as_str(),
            server.platform.as_str(),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(|s| vec![Span::raw(s.to_string())])
        .collect(),
    );
    if !host.is_empty() {
        lines.push(DetailLine { label: "host", spans: host });
    }

    lines
}

/// A line for each key with settings, `con:` and `rate:` keys of one name
/// sharing theirs: what it allows, and what it is holding back. A worker
/// sitting idle beside ready jobs is usually one of these doing as it was
/// told, and nothing else on screen says so.
///
/// The names are in a column as wide as the longest, or as a pane `width`
/// columns wide has room for. They're cut only for want of it: an app's keys
/// tend to share a prefix, and cut short they would all look alike.
///
/// Empty from a server with no keys set, or too old to have them.
fn key_detail_lines(snap: &Snapshot, width: usize) -> Vec<DetailLine> {
    let mut by_name: BTreeMap<&str, (Option<&ConStats>, Option<&RateStats>)> = BTreeMap::new();
    for con in &snap.cons {
        by_name.entry(&con.key).or_default().0 = Some(con);
    }
    for rate in &snap.rates {
        by_name.entry(&rate.key).or_default().1 = Some(rate);
    }
    let mut keys: Vec<_> = by_name
        .into_iter()
        .map(|(name, (con, rate))| (name, con, rate, key_spans(con, rate)))
        .collect();
    // Paused keys first, so a squeezed pane drops them last: theirs are the
    // jobs that won't run until somebody does something.
    keys.sort_by_key(|(_, con, _, _)| con.is_none_or(|c| c.limit > 0));

    const GAP: &str = "  ";
    let widest = keys.iter().map(|(_, _, _, spans)| spans.iter().map(Span::width).sum()).max().unwrap_or(0);
    let room = width.saturating_sub(1 + DETAIL_LABEL + GAP.len() + widest).max(MIN_KEY_NAME);
    let longest = keys.iter().map(|(name, ..)| name.chars().count()).max().unwrap_or(0);
    let name_width = longest.min(room);
    let mut lines: Vec<DetailLine> = keys
        .into_iter()
        .map(|(name, con, rate, rest)| {
            let mut spans = vec![Span::raw(format!("{:<name_width$}{GAP}", elided(name, name_width)))];
            spans.extend(rest);
            let label = match (con, rate) {
                (Some(_), Some(_)) => "con+rate",
                (Some(_), None) => "con",
                _ => "rate",
            };
            DetailLine { label, spans }
        })
        .collect();
    if snap.keys_omitted > 0 {
        lines.push(DetailLine {
            label: "keys",
            spans: pair(format_number(snap.keys_omitted as u64), "more not shown"),
        });
    }
    lines
}

/// What a key allows and is holding back, for the `con:` key and the `rate:`
/// key of one name, or whichever of them there is.
fn key_spans(con: Option<&ConStats>, rate: Option<&RateStats>) -> Vec<Span<'static>> {
    let count = |n: u64, what: &str| pair(format_number(n), what);
    let timed = |what: &str, ms: u64| match ms {
        0 => Vec::new(),
        ms => vec![
            Span::styled(format!("{what} "), Style::default().fg(Color::DarkGray)),
            Span::raw(format_duration(ms as f64 / 1000.0)),
        ],
    };

    let mut parts = Vec::new();
    match con {
        Some(con) if con.limit == 0 => {
            let paused = Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD);
            parts.push(vec![Span::styled("PAUSED", paused)]);
            parts.push(count(con.reserved, "running"));
        }
        Some(con) => parts.push(pair(
            format!("{}/{}", format_number(con.reserved), format_number(con.limit)),
            "running",
        )),
        None => {}
    }
    // One count where the keys are on the same jobs, as a shared name says
    // they most likely are. Where they aren't, each has its own.
    match (con.map(|c| c.ready), rate.map(|r| r.ready)) {
        (Some(con), Some(rate)) if con != rate => {
            parts.push(count(con, "con ready"));
            parts.push(count(rate, "rate ready"));
        }
        (con, rate) => parts.extend(con.or(rate).map(|n| count(n, "ready"))),
    }
    // A con: key's own interval is deprecated in 0.24.0 for rate:, but before
    // it the only pace a key could have, and in force wherever it's set. A
    // job held by two waits for the longer.
    let interval = con.map_or(0, |c| c.interval).max(rate.map_or(0, |r| r.interval));
    let left = con.map_or(0, |c| c.interval_left).max(rate.map_or(0, |r| r.interval_left));
    parts.push(timed("every", interval));
    // Under a second it's a different figure by the next poll.
    parts.push(timed("next in", if left < 1000 { 0 } else { left }));
    joined(parts)
}

/// `part` as a percentage of `whole`, for the used-of-available figures the top
/// bar and the server pane both report.
fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        return 0.0;
    }
    part as f64 / whole as f64 * 100.0
}

/// How full a budget is, as tuber's `/status` has it: at 100 it takes no
/// more, so a limit of 0 is full, where [`percent`] of nothing is 0.
fn full_percent(used: u64, limit: u64) -> f64 {
    if limit == 0 {
        return 100.0;
    }
    percent(used, limit)
}

/// The colour a used-of-available percentage earns. Shared so the top bar and
/// the server pane cannot disagree about what counts as alarming.
fn usage_colour(pct: f64) -> Color {
    if pct >= 90.0 {
        Color::Red
    } else if pct >= 70.0 {
        Color::Yellow
    } else {
        Color::Green
    }
}

/// Seconds as an age: `45s`, `4m12s`, `2h5m`, `3d4h`.
///
/// Distinct from `format_secs`, which rounds minutes *up* so a fresh pause reads
/// back the duration that was asked for. Rounding an age up would overstate it,
/// and an age wants the days that a pause countdown never reaches.
fn format_age(secs: u64) -> String {
    const MIN: u64 = 60;
    const HOUR: u64 = 60 * MIN;
    const DAY: u64 = 24 * HOUR;
    match secs {
        s if s < MIN => format!("{s}s"),
        s if s < HOUR => trim_zero(s / MIN, s % MIN, 'm', 's'),
        s if s < DAY => trim_zero(s / HOUR, (s % HOUR) / MIN, 'h', 'm'),
        s => trim_zero(s / DAY, (s % DAY) / HOUR, 'd', 'h'),
    }
}

/// `4m12s`, or just `4m` when the smaller unit is zero.
fn trim_zero(big: u64, small: u64, big_unit: char, small_unit: char) -> String {
    if small == 0 {
        format!("{big}{big_unit}")
    } else {
        format!("{big}{big_unit}{small}{small_unit}")
    }
}

fn format_uptime(seconds: u64) -> String {
    let days = seconds / 86400;
    let hours = (seconds % 86400) / 3600;
    let mins = (seconds % 3600) / 60;
    if days > 0 {
        format!("{days}d {hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.1}GB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.1}MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes}B")
    }
}

/// Clip a name to `max_len` display columns.
///
/// Truncates on a character boundary, not a byte one. beanstalkd restricts tube
/// names to ASCII, so this has never mattered — but the name column now shrinks
/// to fit a narrow terminal rather than always taking its full width, so this
/// truncates far more often than it used to, and a byte slice through a
/// multibyte name from a laxer server would panic mid-frame.
fn truncate_name(name: &str, max_len: usize) -> &str {
    match name.char_indices().nth(max_len) {
        Some((byte, _)) => &name[..byte],
        None => name,
    }
}

/// A name clipped to `max_len` display columns as [`truncate_name`] does, with
/// an ellipsis to show for it.
pub(crate) fn elided(name: &str, max_len: usize) -> String {
    match name.chars().count() > max_len {
        true if max_len == 0 => String::new(),
        true => format!("{}\u{2026}", truncate_name(name, max_len - 1)),
        false => name.to_string(),
    }
}

fn queue_change_indicator(prev_total: u64, curr_total: u64) -> (&'static str, Color) {
    let diff = curr_total as i64 - prev_total as i64;
    let abs_diff = diff.unsigned_abs();
    let base = prev_total.max(curr_total).max(1) as f64;
    let change_pct = (diff as f64 / base * 100.0).abs();

    let is_slow = change_pct <= 1.0 && abs_diff <= 10;
    let is_fast = (change_pct > 10.0 || abs_diff > 100) && base > 20.0;

    match (diff.signum(), is_fast, is_slow) {
        (0, _, _)      => ("—", Color::Blue),
        (1, true, _)   => ("⇈", Color::Red),
        (1, _, true)   => ("↑", Color::Blue),
        (1, _, _)      => ("↑", Color::Yellow),
        (_, true, _)   => ("⇊", Color::Green),
        (_, _, true)   => ("↓", Color::Blue),
        _              => ("↓", Color::Green),
    }
}

/// A duration at the scale it reads best: `82ms`, `2.4s`, `13.0m`, `1.5h`.
///
/// Unpadded. All but one of its callers are running text in the detail pane,
/// and the other — the chart's time column — right-aligns it to `TIME_WIDTH`
/// along with the placeholder that stands in for it, so the column's width is
/// stated once, where the column is built.
fn format_duration(seconds: f64) -> String {
    if seconds < 1.0 {
        format!("{:.0}ms", seconds * 1000.0)
    } else if seconds < 600.0 {
        format!("{:.1}s", seconds)
    } else if seconds < 3600.0 {
        format!("{:.1}m", seconds / 60.0)
    } else {
        format!("{:.1}h", seconds / 3600.0)
    }
}

/// Never wider than six columns, which is what the count columns are sized to.
///
/// Each threshold sits just under its power of ten rather than on it, because
/// the tier below rounds to one decimal: on a boundary of 1_000_000 the value
/// 999_999 stays in the K tier and formats as "1000.0K", seven columns wide,
/// which knocks every column after it out of line.
pub(crate) fn format_number(n: u64) -> String {
    let (divisor, unit) = match n {
        // Past a thousand trillion jobs the exact figure is noise, and the field
        // it would need is not worth widening every column for.
        _ if n >= 999_950_000_000_000 => return ">999T".to_string(),
        _ if n >= 999_950_000_000 => (1e12, "T"),
        _ if n >= 999_950_000 => (1e9, "G"),
        _ if n >= 999_950 => (1e6, "M"),
        _ if n >= 1_000 => (1e3, "K"),
        _ => return n.to_string(),
    };
    format!("{:.1}{unit}", n as f64 / divisor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::time::Instant;
    use crate::app::Selection;

    /// Rows the chart is left with, given the split.
    fn chart_rows(avail: usize, bottom: usize) -> usize {
        avail.saturating_sub(bottom).saturating_sub(CHART_OVERHEAD)
    }

    /// The key row as plain text.
    /// The key row as plain text, watching one server.
    fn hints_text(sort: &str, hidden: usize, hide_empty: bool, tube: bool, width: u16) -> String {
        line_text(&key_hints(sort, hidden, hide_empty, tube.then_some(false), false, width))
    }

    fn line_text(line: &Line) -> String {
        line.spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect()
    }

    #[test]
    fn the_key_row_never_overflows_the_frame() {
        // The barest form is the keys alone; below that there is nothing left
        // to drop.
        let barest = line_text(&key_hints("name", 0, true, Some(true), true, 0)).chars().count();
        for width in 1..=120u16 {
            for sort in ["name", "size"] {
                for hidden in [0, 11, 1234] {
                    for tube in [None, Some(false), Some(true)] {
                        for servers in [true, false] {
                            let row = line_text(&key_hints(sort, hidden, true, tube, servers, width));
                            assert!(
                                row.chars().count() <= width as usize || (width as usize) < barest,
                                "width {width} hidden {hidden} tube {tube:?} servers {servers} -> {row:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn eighty_columns_offers_every_key_and_both_states() {
        let row = hints_text("name", 11, true, true, 80);
        for hint in ["p pause", "u unpause", "K kick", "f flush", "s sort: name", "e show 11 empty", "q quit"] {
            assert!(row.contains(hint), "{hint:?} missing from {row:?}");
        }
    }

    #[test]
    fn a_squeezed_key_row_drops_unpause_before_kick_and_flush() {
        let row = hints_text("size", 1234, true, true, 80);
        assert!(!row.contains("unpause"), "{row:?}");
        for hint in ["K kick", "f flush", "e show 1234 empty"] {
            assert!(row.contains(hint), "{hint:?} missing from {row:?}");
        }
        // Short of the labels, the state survives.
        let row = hints_text("size", 1234, true, true, 45);
        assert!(row.contains("s size") && row.contains("e 1234 hidden"), "{row:?}");
    }

    /// Off a tube the tube actions only refuse, so the row does not offer them.
    #[test]
    fn the_server_row_offers_no_tube_actions() {
        let row = hints_text("name", 0, true, false, 120);
        for absent in ["pause", "kick", "flush"] {
            assert!(!row.contains(absent), "{absent} offered on the server row: {row:?}");
        }
        assert!(row.contains("q quit"), "{row:?}");
    }

    /// `b` is offered where there's a list for it to open, at the cost of
    /// `unpause` on an 80-column line.
    #[test]
    fn buried_jobs_are_offered_on_a_tube_that_has_some() {
        let row = |tube, width| line_text(&key_hints("name", 11, true, tube, false, width));
        assert!(row(Some(true), 80).contains("f flush  b buried  s sort: name  e show 11 empty  q quit"));
        assert!(row(Some(true), 120).contains("u unpause"));
        assert!(!row(Some(false), 120).contains("buried"));
        assert!(!row(None, 120).contains("buried"));
    }

    /// `e` says what it will do next, not what state the list is in.
    #[test]
    fn the_empty_toggle_names_what_it_will_do() {
        assert!(hints_text("name", 3, true, true, 120).contains("e show 3 empty"));
        assert!(hints_text("name", 0, true, true, 120).contains("e show empty"));
        assert!(hints_text("name", 0, false, true, 120).contains("e hide empty"));
    }

    /// The key is the bright thing on the row and its action recedes, which
    /// reads on a light theme and a dark one alike.
    #[test]
    fn keys_are_bold_and_labels_dim() {
        let line = key_hints("name", 2, true, Some(false), false, 120);
        let key = line.spans.iter().find(|s| s.content == "K").expect("no K");
        assert!(key.style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(key.style.fg, None, "the key keeps the theme's own colour");
        let label = line.spans.iter().find(|s| s.content == " kick").expect("no kick");
        assert_eq!(label.style.fg, Some(Color::DarkGray));
        let count = line.spans.iter().find(|s| s.content == "2").expect("no hidden count");
        assert_eq!(count.style.fg, None, "the hidden count is state, not label");
    }

    /// The prompt has the last row to itself, and the Stats pane keeps all of
    /// its lines while it is open.
    #[test]
    fn a_prompt_takes_the_key_row_and_hides_nothing() {
        let mut app = app_with_selection(vec![rich_tube()], "covers");
        let before = draw_frame(&app, 130, 24);
        assert!(before.last().unwrap().contains("K kick"), "{:?}", before.last());
        app.mode = Mode::Prompt {
            kind: PromptKind::Kick,
            tube: "covers".to_string(),
            buf: "5".to_string(),
        };
        let during = draw_frame(&app, 130, 24);
        let last = during.last().unwrap();
        assert!(last.contains("Kick") && last.contains("Esc cancel"), "{last:?}");
        assert!(!last.contains("q quit"), "the hints share the row: {last:?}");
        assert_eq!(
            before[..before.len() - 1],
            during[..during.len() - 1],
            "the prompt drew over something above the key row"
        );
    }

    #[test]
    fn tall_terminal_fits_everything() {
        // 50-row terminal, 5-row top bar: 19 tubes, 6 with timing data.
        let (bottom, rows) = split_bottom(45, 19, 6);
        assert_eq!(rows, 6, "all detail lines shown");
        assert!(chart_rows(45, bottom) >= 19, "all tubes shown without scrolling");
    }

    #[test]
    fn short_terminal_keeps_the_chart_usable() {
        // 80x24 with a 5-row top bar. This is the case the old layout broke:
        // the panel took 19 rows and left the chart at its floor.
        let (bottom, rows) = split_bottom(19, 19, 6);
        assert!(
            chart_rows(19, bottom) >= 8,
            "chart got {} rows, expected it to keep the majority",
            chart_rows(19, bottom)
        );
        // A partial pane is still worth showing, unlike the timing table this
        // replaced: its lines are in reading order, so the ones that survive are
        // the ones that matter. The table needed three rows to say anything.
        assert!(rows > 0 && rows < 6, "expected a partial pane, got {rows}");
    }

    #[test]
    fn medium_terminal_splits_and_truncates() {
        let (bottom, rows) = split_bottom(29, 19, 6);
        assert!(rows > 0 && rows <= 6, "partial pane, got {rows}");
        assert!(chart_rows(29, bottom) >= 12);
    }

    #[test]
    fn a_tall_terminal_shows_the_whole_pane() {
        // Seven detail lines is the most a tube ever produces.
        let (_, rows) = split_bottom(45, 8, 7);
        assert_eq!(rows, 7, "all detail lines shown");
    }

    #[test]
    fn chart_always_keeps_its_floor() {
        for avail in 0..40 {
            let (bottom, rows) = split_bottom(avail, 30, 30);
            assert!(bottom <= avail, "bottom {bottom} exceeds avail {avail}");
            if avail >= CHART_MIN_ROWS + CHART_OVERHEAD + STATS_FIXED {
                assert!(
                    chart_rows(avail, bottom) >= CHART_MIN_ROWS,
                    "avail={avail} left the chart {} rows",
                    chart_rows(avail, bottom)
                );
            }
            // The panel must always have room for the rows it claims.
            assert!(bottom >= STATS_FIXED + usize::from(rows > 0) + rows || rows == 0);
        }
    }

    #[test]
    fn a_claimed_row_is_always_backed_by_height() {
        // The panel renders a heading row plus `rows` detail lines, so a height
        // that does not cover both would clip the pane it just reserved space
        // for. Swept rather than spot-checked: the budget arithmetic subtracts
        // in two places and an off-by-one hides easily.
        for avail in 0..200 {
            for visible in 0..60 {
                for detail in 0..8 {
                    let (height, rows) = split_bottom(avail, visible, detail);
                    assert!(height <= avail, "avail={avail} -> height {height}");
                    assert!(rows <= detail, "invented {rows} lines from {detail}");
                    if rows == 0 {
                        continue;
                    }
                    assert!(
                        height >= STATS_FIXED + 1 + rows,
                        "avail={avail} detail={detail} -> height {height} too small \
                         for a heading plus {rows} lines"
                    );
                }
            }
        }
    }

    /// The tubes from a real server, as they looked when this layout was
    /// designed — a wide spread of totals, two states used by only one tube
    /// each, and a tube whose queue is almost entirely buried.
    fn sample_tubes() -> Vec<TubeStats> {
        [
            ("book", 10_000, 0, 0, 0, 145),
            ("contributor", 1_700, 0, 0, 3, 511),
            ("covers", 1_900_000, 135, 0, 0, 184),
            ("covers-download", 191_300, 207, 0, 14, 463),
            ("maintenance", 0, 0, 1, 0, 0),
            ("series", 4, 0, 0, 1, 0),
            ("work", 5, 0, 0, 10, 893),
        ]
        .into_iter()
        .map(|(name, ready, urgent, reserved, delayed, buried)| {
            TubeStats::from_yaml(&format!(
                "name: {name}\n\
                 current-jobs-ready: {}\n\
                 current-jobs-urgent: {urgent}\n\
                 current-jobs-reserved: {reserved}\n\
                 current-jobs-delayed: {delayed}\n\
                 current-jobs-buried: {buried}\n\
                 processing-time-ewma: 2.4\n",
                ready + urgent,
            ))
        })
        .collect()
    }

    fn sample_app(tubes: Vec<TubeStats>) -> App {
        let mut app = App::new(vec!["test:11300".to_string()]);
        app.update(0, Snapshot::new(
            ServerStats::from_yaml(
                "version: tuber 0.13.0\ncurrent-jobs-ready: 2103009\n\
                 current-jobs-urgent: 342\ncurrent-jobs-reserved: 381\n\
                 current-jobs-delayed: 30\ncurrent-jobs-buried: 2196\n",
            ),
            tubes,
        ));
        app
    }

    /// Index of the column header within a rendered chart: the chart has no
    /// title, so the labels are its first row.
    const HEADER_LINE: usize = 0;

    /// Render the chart at `width` and give back the cells, styles and all.
    fn draw_chart_buffer(app: &App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                let area = frame.area();
                render_tube_chart(frame, app, area, &app.visible_tubes());
            })
            .unwrap();
        terminal.backend().buffer().clone()
    }

    /// Render the chart at `width` and give back its lines as plain text.
    fn draw_chart(app: &App, width: u16, height: u16) -> Vec<String> {
        let buffer = draw_chart_buffer(app, width, height);
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    /// The whole point of the layout: every row's numbers sit in the same
    /// columns, so a count can be read down the screen as well as across.
    #[test]
    fn counts_line_up_down_the_column() {
        let app = sample_app(sample_tubes());
        let lines = draw_chart(&app, 130, 13);
        for line in &lines {
            println!("{line}");
        }

        // Every state is in play here, reserved included — maintenance has one.
        let header = &lines[HEADER_LINE];
        for state in ["total", "ready", "urgnt", "resvd", "delay", "buried", "size"] {
            assert!(header.contains(state), "header {header:?} lacks {state}");
        }

        // Tube rows run from the header to the footer's rule. Found rather than
        // counted, so the test does not silently start asserting about the rule
        // or the totals row if the chrome changes again.
        let rule = lines
            .iter()
            .position(|l| !l.trim().is_empty() && l.trim().chars().all(|c| c == '\u{2500}'))
            .expect("no totals rule");
        let rows: Vec<Vec<char>> = lines[HEADER_LINE + 1..rule]
            .iter()
            .chain(std::iter::once(&lines[rule + 1])) // the totals row aligns too
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.chars().collect())
            .collect();
        assert!(rows.len() >= 8, "expected 7 tubes and a totals row, got {}", rows.len());
        for state in ["ready", "urgnt", "resvd", "delay", "buried"] {
            // The header is all ASCII, so a byte offset into it is a column.
            let end = header.find(state).unwrap() + state.len();
            for row in &rows {
                let cell: String = row[end - COUNT_WIDTH..end].iter().collect();
                assert!(
                    !cell.trim().is_empty(),
                    "{state} column is blank at {end} on {:?} — a placeholder was expected",
                    row.iter().collect::<String>()
                );
                // Right-aligned means the value ends exactly at the header's
                // last character, and does not run past it.
                assert_ne!(
                    row[end - 1],
                    ' ',
                    "{state} column holds {cell:?}, not flush with the header"
                );
                // Nothing may follow the value inside its own field. The
                // totals row ends at its last column, so there may be no
                // character after it at all.
                if let Some(&next) = row.get(end) {
                    assert_eq!(
                        next, ' ',
                        "{state} column {cell:?} spills past its width on {:?}",
                        row.iter().collect::<String>()
                    );
                }
            }
        }
    }

    /// The rows the app's band covers, each as its plain text. A row counts only
    /// when the band spans its full width, so a band that stopped at the last
    /// column would not be reported at all.
    fn banded_rows(app: &App, width: u16, height: u16) -> Vec<String> {
        let buffer = draw_chart_buffer(app, width, height);
        let bg = band(app.background).bg.expect("a band has a background");
        (0..height)
            .filter(|&y| (0..width).all(|x| buffer[(x, y)].bg == bg))
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim()
                    .to_string()
            })
            .collect()
    }

    /// On a long list the cursor says which row is selected but not which
    /// numbers are its own; the band carries the row across to the last column.
    #[test]
    fn the_selected_row_is_banded_edge_to_edge() {
        let mut app = app_with_selection(sample_tubes(), "covers");
        let rows = banded_rows(&app, 130, 13);
        // Exactly one row, and the right one: `covers-download` shares the
        // prefix, so the name has to be followed by its total.
        assert_eq!(rows.len(), 1, "expected one banded row, got {rows:?}");
        assert!(rows[0].starts_with("\u{258c}"), "the cursor is off the band: {:?}", rows[0]);
        assert!(rows[0].contains("covers  "), "banded the wrong row: {:?}", rows[0]);

        // The server row is selectable like a tube, so it gets the band too.
        app.server_mut().selected = Some(Selection::Server);
        let rows = banded_rows(&app, 130, 13);
        assert_eq!(rows.len(), 1, "expected one banded row, got {rows:?}");
        assert!(rows[0].contains("server"), "banded the wrong row: {:?}", rows[0]);

        // On a light terminal it is the light band, and still edge to edge.
        app.background = Background::Light;
        let rows = banded_rows(&app, 130, 13);
        assert_eq!(rows.len(), 1, "expected one banded row, got {rows:?}");
        assert!(rows[0].contains("server"), "banded the wrong row: {:?}", rows[0]);
    }

    /// The band is only a background: a count keeps its state's colour on it,
    /// which is what lets the headers stay the legend.
    #[test]
    fn the_band_keeps_the_state_colours() {
        let mut app = app_with_selection(sample_tubes(), "work");
        for (background, name_fg) in [
            // Its name has no colour of its own, so on the dark band it takes
            // the band's...
            (Background::Dark, DARK_BAND.fg.unwrap()),
            // ...and on the light one it keeps the theme's.
            (Background::Light, Color::Reset),
        ] {
            app.background = background;
            let buffer = draw_chart_buffer(&app, 130, 13);
            let y = (0..13)
                .find(|&y| Some(buffer[(0, y)].bg) == band(background).bg)
                .expect("no banded row");
            let line: String = (0..130).map(|x| buffer[(x, y)].symbol()).collect();
            // work holds 893 buried, in buried's red.
            let x = line.find("893").expect("work's buried count") as u16;
            assert_eq!(buffer[(x, y)].fg, Color::Red, "{background:?}");
            let x = line.find("work").unwrap() as u16;
            assert_eq!(buffer[(x, y)].fg, name_fg, "{background:?}");
        }
    }

    #[test]
    fn a_name_truncates_on_a_character_boundary() {
        assert_eq!(truncate_name("covers-download", 6), "covers");
        assert_eq!(truncate_name("work", 6), "work");
        assert_eq!(truncate_name("work", 4), "work");
        // Would panic on a byte slice.
        assert_eq!(truncate_name("kaffe\u{301}-jobs", 6), "kaffe\u{301}");
        assert_eq!(truncate_name("\u{4f5c}\u{696d}\u{5217}", 2), "\u{4f5c}\u{696d}");
    }

    /// A tube with every field the protocol offers, for the detail pane.
    fn rich_tube() -> TubeStats {
        TubeStats::from_yaml(
            "name: covers\ncurrent-jobs-ready: 1600000\ncurrent-jobs-urgent: 0\n\
             current-jobs-reserved: 0\ncurrent-jobs-delayed: 124\n\
             current-jobs-buried: 23\noldest-ready-age: 252\n\
             oldest-delayed-age: 63\noldest-buried-age: 183600\n\
             bury-rate: 0.02\nprocessing-time-ewma: 0.079\n\
             processing-time-ewma-fast: 0.079\nprocessing-time-samples-fast: 900000\n\
             processing-time-ewma-slow: 0.862\nprocessing-time-samples-slow: 300000\n\
             processing-time-p50: 0.100\nprocessing-time-p95: 1.3\nprocessing-time-p99: 1.6\n\
             processing-time-min: 0.008\nprocessing-time-max: 4.2\n\
             processing-time-samples: 1200000\nqueue-time-ewma: 2502.0\n\
             current-using: 3\ncurrent-watching: 5\ncurrent-waiting: 0\n\
             total-reserves: 1200000\ntotal-timeouts: 4\n",
        )
    }

    fn app_with_selection(tubes: Vec<TubeStats>, selected: &str) -> App {
        let mut app = sample_app(tubes);
        app.server_mut().selected = Some(Selection::Tube(selected.to_string()));
        app
    }

    #[test]
    fn the_flush_prompt_reads_back_what_enter_deletes() {
        let mut app = app_with_selection(vec![rich_tube()], "covers");
        // covers: 1600000 ready, 0 reserved, 124 delayed, 23 buried.
        for (buf, expected) in [
            ("bu", "= delete 23 buried"),
            ("all", "= delete 1600147 jobs"),
            ("", "buried or all"),
            ("x", "not a scope"),
        ] {
            app.mode = Mode::Prompt {
                kind: PromptKind::Flush,
                tube: "covers".to_string(),
                buf: buf.to_string(),
            };
            let frame = draw_frame(&app, 130, 24).join("\n");
            assert!(
                frame.contains(expected),
                "buffer {buf:?} should read back {expected:?}:\n{frame}"
            );
        }
    }

    /// The content of a detail-pane line, found by its label. `None` when the
    /// pane has no such line. Matches on the label's own column rather than
    /// anywhere in the text: `clients` carries a "0 waiting" count, which a
    /// substring search would mistake for the `waiting` line.
    fn detail_line(lines: &[String], label: &str) -> Option<String> {
        let prefix = format!(" {:<width$}", label, width = DETAIL_LABEL);
        lines
            .iter()
            .find(|l| l.starts_with(&prefix))
            .map(|l| l[prefix.len()..].to_string())
    }

    /// Render the whole frame and give back its lines as plain text.
    fn draw_frame(app: &App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| render(frame, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn the_pane_shows_the_selected_tube_in_full() {
        let app = app_with_selection(vec![rich_tube()], "covers");
        let lines = draw_frame(&app, 130, 24);
        let pane = lines.join("\n");

        for label in ["jobs", "runtime", "oldest", "waiting", "clients"] {
            assert!(
                detail_line(&lines, label).is_some(),
                "pane has no {label} line:\n{pane}"
            );
        }
        // Fields that had nowhere to go before the pane existed.
        for value in ["2d3h", "8ms\u{2013}4.2s", "0.02/s", "5 watching", "4 timeouts"] {
            assert!(pane.contains(value), "pane is missing {value}:\n{pane}");
        }
        // The bimodal pair leads the runtime line. The threshold that splits
        // them is server configuration and is deliberately not restated here.
        let runtime = detail_line(&lines, "runtime").unwrap();
        assert!(runtime.starts_with("79ms fast \u{00b7} 862ms slow"), "runtime reads {runtime:?}");
        assert!(!runtime.contains("100ms fast"), "threshold restated: {runtime:?}");
        // The tube's name heads the pane.
        assert!(lines.iter().any(|l| l.starts_with(" covers \u{2500}")), "no heading:\n{pane}");
    }

    /// `rich_tube` as a tuber 0.26.0 reports it, with `extra` fields.
    fn timed_tube(extra: &str) -> TubeStats {
        TubeStats::from_yaml(&format!(
            "name: covers\ncurrent-jobs-ready: 1600000\noldest-ready-age: 3\n\
             longest-time-ready: 252\nlongest-time-reserved: 12\noldest-buried-age: 183600\n\
             processing-time-ewma-fast: 0.079\nprocessing-time-samples-fast: 900000\n\
             processing-time-p50: 0.100\nprocessing-time-samples: 1200000\nqueue-time-ewma: 2502.0\n\
             time-ready-p50: 1.2\ntime-ready-p95: 241.0\ntime-ready-samples: 1200000\n\
             time-reserved-p50: 0.04\ntime-reserved-p95: 6.1\ntime-reserved-samples: 1200000\n\
             {extra}"
        ))
    }

    /// tuber 0.25.0's times take the place of those they replace.
    #[test]
    fn the_pane_shows_the_newer_times_when_the_server_has_them() {
        let pane = |extra: &str| {
            let app = app_with_selection(vec![timed_tube(extra)], "covers");
            let lines = draw_frame(&app, 80, 24);
            ["runtime", "oldest", "waiting"].map(|label| detail_line(&lines, label).unwrap_or_default())
        };
        let groups = "time-reserved-groups: {0.035: 0.689, 5.82: 0.306, 61: 0.005}\n";
        assert_eq!(
            pane(groups),
            [
                "35ms for 69% \u{00b7} 5.8s for 31% \u{00b7} 61.0s for 0.5% \u{00b7} 40ms p50 \u{00b7} 6.1s p95",
                "4m12s ready \u{00b7} 12s reserved \u{00b7} 2d3h buried",
                "1.2s p50 \u{00b7} 241.0s p95",
            ]
        );
        // One group is all the jobs, which the p50 says better.
        assert_eq!(pane("time-reserved-groups: {0.035: 1.0}\n")[0], "40ms p50 \u{00b7} 6.1s p95");
        // Nothing timed yet: no zeros.
        let none = "time-reserved-samples: 0\ntime-ready-samples: 0\ntime-reserved-groups: {}\n";
        let [runtime, _, waiting] = pane(none);
        assert_eq!((runtime.as_str(), waiting.as_str()), ("", ""));
    }

    /// Yellow, and in words in the pane: the row has no room to say it.
    #[test]
    fn a_tube_short_of_workers_is_flagged() {
        let poll = |seconds: &str| timed_tube(&format!("time-short-of-workers: {seconds}\n"));
        let mut app = app_with_selection(vec![poll("5.000")], "covers");
        let look = |app: &App| {
            let lines = draw_chart(app, 100, 15);
            let header = &lines[HEADER_LINE];
            assert!(header.contains("wait") && !header.contains("ewma"), "{header:?}");
            let row = lines.iter().position(|l| l.contains("covers")).unwrap();
            let end = lines[row].chars().count();
            assert!(lines[row].ends_with(" 4m12s"), "{:?}", lines[row]);
            assert_eq!(end, header.chars().count(), "wait isn't flush with its header");
            let yellow = draw_chart_buffer(app, 100, 15)[(end as u16 - 1, row as u16)].fg == Color::Yellow;
            let said = detail_line(&draw_frame(app, 100, 24), "waiting").unwrap().contains("short of workers");
            assert_eq!(yellow, said);
            yellow
        };
        assert!(!look(&app));
        let mut next = |seconds: &str| {
            let server = app.server().current.as_ref().unwrap().server.clone();
            app.update(0, Snapshot::new(server, vec![poll(seconds)]));
            look(&app)
        };
        assert!(next("6.000"));
        assert!(!next("6.000"));

        // With nothing waiting there's no time to colour.
        let idle = TubeStats::from_yaml("name: q\ncurrent-jobs-reserved: 1\nlongest-time-ready: 0\n");
        assert_eq!(time_span(&idle, true).content.trim(), "\u{00b7}");
        assert_eq!(time_span(&idle, true).style.fg, Some(Color::DarkGray));
    }

    #[test]
    fn the_fast_slow_split_goes_once_nothing_is_split_by_it() {
        for (tube, expected) in [(rich_tube(), true), (timed_tube(""), false)] {
            let mut app = sample_app(vec![tube]);
            app.server_mut().selected = Some(Selection::Server);
            let tuning = detail_line(&draw_frame(&app, 100, 34), "tuning").unwrap();
            assert_eq!(tuning.contains("fast/slow split"), expected, "{tuning:?}");
        }
    }

    #[test]
    fn a_small_share_is_not_rounded_away() {
        assert_eq!(format_share(0.689), "69%");
        assert_eq!(format_share(0.005), "0.5%");
        assert_eq!(format_share(0.995), "99.5%");
        assert_eq!(format_share(1.0), "100.0%");
    }

    /// beanstalkd reports none of the percentiles, ages or rates that tuber
    /// does, so most of the pane has no data to show. Those lines must be
    /// dropped rather than rendered as a row of dashes.
    #[test]
    fn the_pane_drops_lines_it_has_no_data_for() {
        let bare = TubeStats::from_yaml(
            "name: q\ncurrent-jobs-ready: 2\ncurrent-jobs-urgent: 2\ncurrent-using: 1\n",
        );
        let app = app_with_selection(vec![bare], "q");
        let lines = draw_frame(&app, 130, 24);
        let pane = lines.join("\n");

        assert!(detail_line(&lines, "jobs").is_some(), "jobs is unconditional:\n{pane}");
        assert!(detail_line(&lines, "clients").is_some(), "clients is unconditional:\n{pane}");
        for absent in ["runtime", "oldest", "dedups", "waiting"] {
            assert!(
                detail_line(&lines, absent).is_none(),
                "{absent} has no data but was rendered:\n{pane}"
            );
        }
        // Urgent is a subset of ready, so a wholly urgent tube shows no plain
        // ready count — the same netting the chart columns do.
        assert_eq!(detail_line(&lines, "jobs").unwrap(), "2 urgent");
    }

    #[test]
    fn nothing_in_the_frame_overflows_its_width() {
        let mut tubes = sample_tubes();
        tubes.push(rich_tube());
        let app = app_with_selection(tubes, "covers");
        for width in 60..=140u16 {
            for line in draw_frame(&app, width, 30) {
                assert!(
                    line.chars().count() <= width as usize,
                    "width {width} overflowed: {line:?}"
                );
            }
        }
    }

    /// The server pane produces the widest lines in the app, so it gets its own
    /// sweep — the tube-selection one above missed a `toast` line running to 94
    /// columns because it never selected the server row.
    #[test]
    fn the_server_pane_fits_eighty_columns() {
        let mut app = busy_server_app();
        app.server_mut().selected = Some(Selection::Server);
        let server = &mut app.server_mut().current.as_mut().unwrap().server;
        server.current_schedules = 10_000;
        server.current_schedules_size = 5_000_000;
        server.tcp_keepalive = 32_767;
        server.job_disconnects = 1_234_567;
        // format_number's widest figure, in each batch count.
        server.cmd_put_batch = 999_949;
        server.cmd_reserve_batch = 999_949;
        server.cmd_delete_batch = 999_949;
        // The longest threads line: two-digit threads, both at 100%, and the
        // longer of the two hints.
        server.threads = 64;
        server.threads_busy_percent = 100;
        server.engine_busy_percent = 100;
        let lines = draw_frame(&app, 80, 36);
        let pane_labels = [
            "rates", "memory", "schedule", "disk", "wal", "toast", "lost", "requeued", "cleanup", "clients",
            "batches", "tuning", "threads",
        ];
        for label in pane_labels {
            let content = detail_line(&lines, label)
                .unwrap_or_else(|| panic!("no {label} line:\n{}", lines.join("\n")));
            // The rendered line is a leading space, the label field, then this.
            let rendered = 1 + DETAIL_LABEL + content.chars().count();
            assert!(rendered <= 80, "{label} needs {rendered} columns: {content:?}");
        }
        // The fast/slow threshold has a home again, now that the runtime line
        // no longer restates it.
        assert!(
            detail_line(&lines, "tuning").unwrap().contains("100ms fast/slow split"),
            "threshold missing from the server pane"
        );
        // Fields that were parsed on every poll and rendered nowhere.
        assert!(detail_line(&lines, "wal").unwrap().contains("12\u{2013}46"), "no WAL index range");
        assert!(detail_line(&lines, "lost").unwrap().contains("2 bodies corrupt"), "no corrupt bodies");
        assert!(detail_line(&lines, "cleanup").unwrap().contains("7 deleted"), "no reclaimed bodies");
        assert!(detail_line(&lines, "commands").unwrap().contains("2.2M puts"), "no commands");
    }

    /// A `con:` key held to `limit`, and a `rate:` key, its interval in ms.
    fn con(key: &str, limit: u64, reserved: u64, ready: u64) -> ConStats {
        ConStats::from_yaml(&format!(
            "---\nkey: \"{key}\"\nlimit: {limit}\nlimit-set: true\ninterval: 0\n\
             interval-left: 0\nreserved: {reserved}\nready: {ready}\n"
        ))
    }

    fn rate(key: &str, interval: u64, left: u64, ready: u64) -> RateStats {
        RateStats::from_yaml(&format!(
            "---\nkey: \"{key}\"\ninterval: {interval}\ninterval-left: {left}\nready: {ready}\n"
        ))
    }

    /// The key lines a server's pane has, as text, for the keys `set` gives it.
    fn key_lines(set: impl FnOnce(&mut Snapshot)) -> Vec<String> {
        let mut app = busy_server_app();
        app.server_mut().selected = Some(Selection::Server);
        set(app.server_mut().current.as_mut().unwrap());
        draw_frame(&app, 80, 50)
            .into_iter()
            .filter(|l| [" con ", " rate ", " con+rate ", " keys "].iter().any(|label| l.starts_with(label)))
            .collect()
    }

    /// Why a worker sits idle beside ready jobs: the `con:` key they share is
    /// full, or the `rate:` key is waiting out its interval.
    #[test]
    fn the_server_pane_lists_the_keys_with_settings() {
        let lines = key_lines(|snap| {
            snap.cons = vec![con("shopify", 4, 4, 1500)];
            snap.rates = vec![rate("mailgun", 500, 312, 2), rate("isbndb", 60_000, 43_000, 9)];
        });
        assert_eq!(
            lines,
            [
                " rate     isbndb   9 ready \u{00b7} every 60.0s \u{00b7} next in 43.0s",
                // Under a second to go isn't worth saying: it's over by the
                // next poll.
                " rate     mailgun  2 ready \u{00b7} every 500ms",
                " con      shopify  4/4 running \u{00b7} 1.5K ready",
            ]
        );
        // Not a line about having none.
        assert!(key_lines(|_| {}).is_empty());
    }

    /// An app that holds a supplier to so many jobs at once, and so often,
    /// tends to call both keys after it, and the same jobs carry the two.
    #[test]
    fn a_con_and_a_rate_key_of_one_name_share_a_line() {
        let lines = key_lines(|snap| {
            snap.cons = vec![con("mailgun", 1, 0, 0), con("shopify", 4, 1, 2)];
            snap.rates = vec![rate("isbndb", 500, 0, 3), rate("shopify", 10_000, 9_000, 2)];
        });
        assert_eq!(
            lines,
            [
                " rate     isbndb   3 ready \u{00b7} every 500ms",
                " con      mailgun  0/1 running \u{00b7} 0 ready",
                " con+rate shopify  1/4 running \u{00b7} 2 ready \u{00b7} every 10.0s \u{00b7} next in 9.0s",
            ]
        );

        // Only a name in common, though: the two can be on different jobs.
        let lines = key_lines(|snap| {
            snap.cons = vec![con("shopify", 4, 1, 2)];
            snap.rates = vec![rate("shopify", 500, 0, 5)];
        });
        assert_eq!(
            lines,
            [" con+rate shopify  1/4 running \u{00b7} 2 con ready \u{00b7} 5 rate ready \u{00b7} every 500ms"]
        );
    }

    /// `con-set limit=0` pauses a key. "0/0 running" would not read as that,
    /// and it's the one key that never starts again by itself, so it's first.
    #[test]
    fn a_paused_key_says_so_and_comes_first() {
        let set = |snap: &mut Snapshot| snap.cons = vec![con("api", 4, 1, 0), con("shopify", 0, 1, 12)];
        let lines = key_lines(set);
        assert_eq!(
            lines,
            [
                " con      shopify  PAUSED \u{00b7} 1 running \u{00b7} 12 ready",
                " con      api      1/4 running \u{00b7} 0 ready",
            ]
        );
    }

    /// A `con:` key's own interval is deprecated, but on tuber 0.22 and 0.23
    /// it's the only kind, so what it holds back still has to be explained.
    #[test]
    fn a_con_keys_own_interval_is_shown_while_set() {
        let lines = key_lines(|snap| {
            snap.cons = vec![ConStats { interval: 500, ..con("api", 1, 0, 5) }];
        });
        assert_eq!(lines, [" con      api  0/1 running \u{00b7} 5 ready \u{00b7} every 500ms"]);
    }

    /// An app's keys share a prefix and differ at the end, which a name cut
    /// at a fixed length lost: these two read the same.
    #[test]
    fn a_key_is_named_whole_where_there_is_room() {
        let lines = key_lines(|snap| {
            snap.cons = vec![con("feedfetch-northern-press", 2, 1, 0), con("feedfetch-northern-press-au", 2, 0, 3)];
            snap.rates = vec![rate("feedfetch-northern-press-nz", 10_000, 9_000, 3)];
        });
        assert_eq!(
            lines,
            [
                " con      feedfetch-northern-press     1/2 running \u{00b7} 0 ready",
                " con      feedfetch-northern-press-au  0/2 running \u{00b7} 3 ready",
                " rate     feedfetch-northern-press-nz  3 ready \u{00b7} every 10.0s \u{00b7} next in 9.0s",
            ]
        );
    }

    #[test]
    fn the_key_lines_fit_eighty_columns() {
        let long = "customer-account-synchronisation";
        let lines = key_lines(|snap| {
            snap.cons = vec![con(long, 100, 100, 999_949)];
            snap.rates = vec![rate(long, 86_400_000, 86_399_000, 999_949)];
            snap.keys_omitted = 9_800;
        });
        assert_eq!(lines.len(), 2, "{lines:?}");
        for line in &lines {
            // The frame is 80 wide, so a line cut short loses its last unit.
            assert!(["next in 24.0h", "not shown"].iter().any(|end| line.ends_with(end)), "{line:?}");
        }
        assert!(lines[0].contains(" custome\u{2026}  "), "{:?}", lines[0]);
        assert_eq!(lines[1], " keys     9.8K more not shown");
    }

    /// A server with every optional field populated.
    fn busy_server_app() -> App {
        let server = ServerStats::from_yaml(
            "version: tuber 0.13.0\nname: gr\nuptime: 2460\nhostname: hetz01\n\
             os: Linux 6.1\nplatform: x86_64\ncurrent-connections: 105\n\
             current-producers: 68\ncurrent-workers: 35\ncurrent-waiting: 0\n\
             current-jobs-ready: 2103009\ncurrent-jobs-urgent: 342\n\
             current-jobs-reserved: 381\ncurrent-jobs-delayed: 30\n\
             current-jobs-buried: 2196\nrusage-utime: 59.76\nrusage-stime: 29.79\n\
             rusage-maxrss: 1181116006\ncurrent-jobs-size: 917901312\n\
             max-jobs-size: 1181116006\nmax-job-size: 65536\n\
             binlog-enabled: true\nbinlog-total-bytes: 470220800\n\
             binlog-file-count: 46\nbinlog-current-index: 46\nbinlog-oldest-index: 12\n\
             toast-total-bytes: 754974720\ntoast-live-bytes: 568377344\n\
             toast-segments: 12\ntoast-compactions-total: 318\n\
             toast-bodies-migrated-total: 41200\ntoast-bodies-dropped-corrupted: 2\n\
             reclaimed-orphan-bodies: 7\nmax-storage-bytes: 2147483648\n\
             cmd-put: 2200000\ncmd-reserve: 1900000\ncmd-delete: 2100000\n\
             job-timeouts: 14\ntotal-jobs: 2200000\n\
             processing-time-fast-threshold: 0.1\n",
        );
        let mut app = App::new(vec!["test:11300".to_string()]);
        app.update(0, Snapshot::new(server, sample_tubes()));
        app
    }

    /// Schedule entries are charged against `--max-jobs-size` beside job
    /// bodies, and a put is refused once the two together reach it. A figure
    /// of job bodies alone reads as headroom the server doesn't have.
    #[test]
    fn the_memory_budget_counts_schedule_entries() {
        let server = ServerStats::from_yaml(
            "version: tuber 0.16.0\ncurrent-jobs-size: 600\nmax-jobs-size: 1000\n\
             current-schedules: 9\ncurrent-schedules-size: 300\ntcp-keepalive: 60\n",
        );
        let mut app = App::new(vec!["test:11300".to_string()]);
        app.update(0, Snapshot::new(server, sample_tubes()));
        app.server_mut().selected = Some(Selection::Server);
        let lines = draw_frame(&app, 100, 34);
        let frame = lines.join("\n");

        assert!(frame.contains("Mem: 90.0%"), "top bar leaves schedules out:\n{frame}");
        let memory = detail_line(&lines, "memory").unwrap();
        assert!(memory.contains("(90.0%) in use"), "memory reads {memory:?}");
        let schedules = detail_line(&lines, "schedule")
            .unwrap_or_else(|| panic!("no schedules line:\n{frame}"));
        assert_eq!(schedules, "9 entries \u{00b7} 300B of memory");
        assert!(detail_line(&lines, "tuning").unwrap().contains("1m keepalive"), "no keepalive");
    }

    /// `total-jobs` starts again at each restart, and counts the jobs replayed
    /// with the ones put, so "jobs ever" is tuber 0.34.1's
    /// `total-jobs-created` where the server sends it.
    #[test]
    fn jobs_ever_is_the_count_a_restart_keeps() {
        let server = ServerStats::from_yaml(
            "version: tuber 0.34.1\ntotal-jobs: 120\ntotal-jobs-created: 5400000\n",
        );
        let mut app = App::new(vec!["test:11300".to_string()]);
        app.update(0, Snapshot::new(server, sample_tubes()));
        app.server_mut().selected = Some(Selection::Server);
        let lines = draw_frame(&app, 100, 34);
        let frame = lines.join("\n");
        assert!(frame.contains("(5.4M total)"), "throughput line:\n{frame}");
        let tuning = detail_line(&lines, "tuning").unwrap();
        assert!(tuning.contains("5.4M jobs ever"), "tuning reads {tuning:?}");

        // An older tuber has only `total-jobs`.
        let mut app = busy_server_app();
        app.server_mut().selected = Some(Selection::Server);
        let lines = draw_frame(&app, 100, 34);
        assert!(lines.join("\n").contains("(2.2M total)"), "{lines:#?}");
        assert!(detail_line(&lines, "tuning").unwrap().contains("2.2M jobs ever"));
    }

    /// How busy tuber 0.35.0's threads and engine were over the last minute,
    /// and past 70%, what tuber's docs say would help: another thread, or
    /// batches when the engine, which runs on one thread, is near 100%.
    #[test]
    fn the_server_pane_says_when_another_thread_would_help() {
        let threads = |threads: u64, busy: u64, engine: u64| {
            let server = ServerStats::from_yaml(&format!(
                "version: tuber 0.35.0\nthreads: {threads}\nthreads-busy-percent: {busy}\n\
                 engine-busy-percent: {engine}\n"
            ));
            let mut app = App::new(vec!["test:11300".to_string()]);
            app.update(0, Snapshot::new(server, sample_tubes()));
            app.server_mut().selected = Some(Selection::Server);
            detail_line(&draw_frame(&app, 100, 40), "threads")
        };
        let line = |t, b, e| threads(t, b, e).expect("no threads line");
        assert_eq!(line(1, 12, 3), "1 thread \u{b7} 12% busy \u{b7} engine 3%");
        // Over 70, not at it.
        assert_eq!(line(1, 70, 60), "1 thread \u{b7} 70% busy \u{b7} engine 60%");
        assert_eq!(
            line(2, 74, 31),
            "2 threads \u{b7} 74% busy \u{b7} engine 31% \u{b7} another thread would help"
        );
        assert_eq!(
            line(2, 95, 80),
            "2 threads \u{b7} 95% busy \u{b7} engine 80% \u{b7} batches would help, not threads"
        );
        // Older tubers don't say.
        let mut app = busy_server_app();
        app.server_mut().selected = Some(Selection::Server);
        assert_eq!(detail_line(&draw_frame(&app, 100, 40), "threads"), None);
    }

    /// A group whose `aft:` jobs wait on a buried job is stuck until someone
    /// kicks or deletes it, so tuber 0.34.1's count of them is in red beside
    /// the buried total, and absent at 0, as paused tubes are.
    #[test]
    fn stuck_groups_are_counted_beside_buried_jobs() {
        let stats_line = |yaml: &str| {
            let mut app = App::new(vec!["test:11300".to_string()]);
            app.update(0, Snapshot::new(ServerStats::from_yaml(yaml), sample_tubes()));
            let lines = draw_frame(&app, 120, 30);
            lines.into_iter().find(|l| l.starts_with(" Timeouts:")).expect("no second stats line")
        };
        let line = stats_line("version: tuber 0.34.1\ncurrent-groups-stuck: 2\n");
        let (buried, stuck) = (line.find("Buried:").unwrap(), line.find("Stuck: 2 groups"));
        assert!(stuck.is_some_and(|s| s > buried), "{line:?}");
        assert!(stats_line("version: tuber 0.34.1\ncurrent-groups-stuck: 1\n").contains("Stuck: 1 group"));
        assert!(!stats_line("version: tuber 0.34.1\ncurrent-groups-stuck: 0\n").contains("Stuck"));
        assert!(!stats_line("version: tuber 0.34.0\n").contains("Stuck"));
    }

    /// A label as wide as its column runs into its value (`schedules9 entries`),
    /// so every label either pane can produce must leave at least one space.
    #[test]
    fn every_detail_label_leaves_a_gap() {
        let mut snap = busy_server_app().servers.remove(0).current.unwrap();
        snap.server.current_schedules = 9;
        snap.server.tcp_keepalive = 60;
        snap.server.puts_refused_memory = 1;
        snap.server.threads = 1;
        snap.cons = vec![con("api", 4, 1, 2)];
        snap.rates = vec![rate("api", 500, 0, 2)];
        snap.keys_omitted = 1;
        let mut tube = rich_tube();
        tube.total_deduped_buried = 1;
        tube.pause = 60;
        tube.pause_time_left = 30;
        let labels: Vec<&str> = server_detail_lines(
            &snap,
            ServerRates { puts: 1.0, reserves: 1.0, deletes: 1.0, timeouts: 1.0, disconnects: 1.0, ..Default::default() },
            80,
        )
            .into_iter()
            .chain(tube_detail_lines(&tube, false))
            .map(|l| l.label)
            .collect();
        for label in labels {
            assert!(label.chars().count() < DETAIL_LABEL, "{label:?} fills its column");
        }
    }

    /// A failed WAL zeroes every binlog-* figure, which is how a server without
    /// -b looks too, so the pane used to hide its wal line and say nothing while
    /// every put was refused. `binlog-failed` tells them apart.
    #[test]
    fn a_failed_wal_is_flagged_not_hidden() {
        let mut app = busy_server_app();
        app.server_mut().selected = Some(Selection::Server);
        let server = &mut app.server_mut().current.as_mut().unwrap().server;
        server.binlog_enabled = false;
        server.binlog_failed = true;
        server.binlog_total_bytes = 0;
        server.binlog_file_count = 0;
        server.binlog_current_index = 0;
        server.binlog_oldest_index = 0;
        let lines = draw_frame(&app, 80, 34);
        let frame = lines.join("\n");
        // First on the headroom line, so a full line can't clip it off the end.
        assert!(lines[2].starts_with(" WAL FAILED"), "headroom line reads {:?}", lines[2]);
        let wal = detail_line(&lines, "wal").unwrap_or_else(|| panic!("no wal line:\n{frame}"));
        assert!(wal.contains("puts refused"), "wal reads {wal:?}");

        // An in-memory server is not a failed one.
        let server = &mut app.server_mut().current.as_mut().unwrap().server;
        server.binlog_failed = false;
        let lines = draw_frame(&app, 80, 34);
        assert!(!lines.join("\n").contains("WAL FAILED"));
        assert!(detail_line(&lines, "wal").is_none());
    }

    /// Bodies of deleted jobs come back on every restart until compaction
    /// rewrites their segment, and startup drops them again: routine, so said
    /// plainly. Jobs dropped for a missing body, and corrupt bodies, are loss.
    #[test]
    fn reclaimed_bodies_are_routine_and_lost_jobs_are_red() {
        let alarming = |line: &DetailLine| {
            line.spans.iter().any(|s| matches!(s.style.fg, Some(Color::Red | Color::Yellow)))
        };
        let text = |line: &DetailLine| line.spans.iter().map(|s| s.content.as_ref()).collect::<String>();
        let mut snap = busy_server_app().servers.remove(0).current.unwrap();
        let server = &mut snap.server;
        server.toast_bodies_dropped_corrupted = 0;
        server.recovered_missing_bodies = 0;
        server.reclaimed_orphan_bodies = 25_296;
        server.reclaimed_stranded_bodies = 4;

        let lines = server_detail_lines(&snap, ServerRates::default(), 80);
        assert!(!lines.iter().any(|l| l.label == "repairs" || l.label == "lost"), "routine cleanup raised an alarm");
        let cleanup = lines.iter().find(|l| l.label == "cleanup").expect("no cleanup line");
        assert!(text(cleanup).contains("25.3K deleted bodies reclaimed"), "cleanup reads {:?}", text(cleanup));
        assert!(!alarming(cleanup), "cleanup is coloured as a warning");

        snap.server.recovered_missing_bodies = 3;
        snap.server.toast_bodies_dropped_corrupted = 2;
        let lines = server_detail_lines(&snap, ServerRates::default(), 80);
        let lost = lines.iter().find(|l| l.label == "lost").expect("no lost line");
        assert!(text(lost).contains("3 jobs, body missing"), "lost reads {:?}", text(lost));
        assert!(text(lost).contains("2 bodies corrupt"), "lost reads {:?}", text(lost));
        assert!(lost.spans.iter().any(|s| s.style.fg == Some(Color::Red)), "loss is not red");
    }

    /// Without schedules the server pane reads as it always has.
    #[test]
    fn a_server_without_schedules_has_no_schedules_line() {
        let mut app = busy_server_app();
        app.server_mut().selected = Some(Selection::Server);
        let lines = draw_frame(&app, 100, 34);
        assert!(detail_line(&lines, "schedule").is_none());
        assert!(detail_line(&lines, "memory").unwrap().contains("in jobs"));
    }

    /// A TTR timeout and a closed connection (tuber 0.17.0-dev.4) are the two
    /// ways a reserved job goes back to the queue without its worker saying
    /// so. They're read together, so they sit together, on a line of their
    /// own: at the end of `rates` and `commands` the pair ran past 80 columns.
    #[test]
    fn the_server_pane_puts_disconnects_beside_timeouts() {
        let server = |timeouts: u64, disconnects: u64| {
            ServerStats::from_yaml(&format!(
                "version: tuber 0.17.0-dev.4\ncmd-put: 9000\ncmd-reserve: 9000\n\
                 cmd-delete: 9000\njob-timeouts: {timeouts}\njob-disconnects: {disconnects}\n"
            ))
        };
        let t0 = Instant::now();
        let mut app = App::new(vec!["test:11300".to_string()]);
        app.update(0, Snapshot { fetched_at: t0, ..Snapshot::new(server(10, 0), sample_tubes()) });
        app.update(0, Snapshot {
            fetched_at: t0 + std::time::Duration::from_secs(2),
            ..Snapshot::new(server(14, 6), sample_tubes())
        });
        app.server_mut().selected = Some(Selection::Server);
        let lines = draw_frame(&app, 80, 34);
        let frame = lines.join("\n");

        assert!(frame.contains(" Timeouts: 2.0/s  Disconnects: 3.0/s"), "stats bar:\n{frame}");
        let requeued = detail_line(&lines, "requeued")
            .unwrap_or_else(|| panic!("no requeued line:\n{frame}"));
        assert_eq!(requeued, "14 timeouts (2.0/s) \u{00b7} 6 disconnects (3.0/s)");
        assert!(!detail_line(&lines, "rates").unwrap().contains("timeouts"), "said twice");
        assert!(!detail_line(&lines, "commands").unwrap().contains("timeouts"), "said twice");
    }

    /// tuber 0.18.0 counts its batch commands, 1 each however many jobs they
    /// carry. The server pane says how many there were, under the job counts
    /// they're already part of, and only once a client has batched.
    #[test]
    fn the_server_pane_counts_batch_commands_once_there_are_any() {
        let pane = |yaml: &str| {
            let mut app = App::new(vec!["test:11300".to_string()]);
            app.update(0, Snapshot::new(ServerStats::from_yaml(yaml), sample_tubes()));
            app.server_mut().selected = Some(Selection::Server);
            draw_frame(&app, 80, 34)
        };

        // beanstalkd, an older tuber, or a 0.18.0 nobody has batched against.
        let lines = pane("version: tuber 0.17.0\ncmd-put: 9000\ncmd-reserve: 9000\ncmd-delete: 9000\n");
        assert!(detail_line(&lines, "batches").is_none(), "{}", lines.join("\n"));

        // Producers batching, workers not: only the counter that moved.
        let lines = pane(
            "version: tuber 0.18.0\ncmd-put: 3000\ncmd-put-batch: 3\ncmd-reserve: 3000\n\
             cmd-reserve-batch: 0\ncmd-delete: 3000\ncmd-delete-batch: 0\n",
        );
        assert_eq!(detail_line(&lines, "batches").unwrap(), "3 put-batch");

        let lines = pane(
            "version: tuber 0.18.0\ncmd-put: 3000\ncmd-put-batch: 3\ncmd-reserve: 3000\n\
             cmd-reserve-batch: 1500\ncmd-delete: 3000\ncmd-delete-batch: 12\n",
        );
        let frame = lines.join("\n");
        assert_eq!(
            detail_line(&lines, "batches").unwrap_or_else(|| panic!("no batches line:\n{frame}")),
            "3 put-batch \u{00b7} 1.5K reserve-batch \u{00b7} 12 delete-batch"
        );
        // The jobs they carried are in commands, as they always were.
        assert_eq!(
            detail_line(&lines, "commands").unwrap(),
            "3.0K puts \u{00b7} 3.0K reserves \u{00b7} 3.0K deletes"
        );
    }

    #[test]
    fn the_tube_pane_puts_disconnects_beside_timeouts() {
        let tube = |extra: &str| {
            TubeStats::from_yaml(&format!(
                "name: covers\ncurrent-jobs-ready: 3\ncurrent-using: 3\ncurrent-watching: 5\n\
                 total-reserves: 1200000\n{extra}"
            ))
        };
        let pane = |t: TubeStats| draw_frame(&app_with_selection(vec![t], "covers"), 80, 24);

        let lines = pane(tube("total-timeouts: 4\ntotal-disconnects: 2\n"));
        let requeued = detail_line(&lines, "requeued")
            .unwrap_or_else(|| panic!("no requeued line:\n{}", lines.join("\n")));
        assert_eq!(requeued, "4 timeouts \u{00b7} 2 disconnects");
        assert!(!detail_line(&lines, "clients").unwrap().contains("timeouts"), "said twice");

        // Either alone still gets the line; neither, no line.
        let lines = pane(tube("total-disconnects: 2\n"));
        assert_eq!(detail_line(&lines, "requeued").as_deref(), Some("2 disconnects"));
        assert!(detail_line(&pane(tube("")), "requeued").is_none());
    }

    /// A put whose `idp:` key matches a buried job found work that failed, and
    /// on tuber up to 0.31.0 that stays undone: the count to notice, so it is
    /// red.
    #[test]
    fn the_pane_counts_idp_dedups_by_state() {
        let mut tube = rich_tube();
        tube.total_deduped_ready = 9;
        tube.total_deduped_buried = 70;
        let app = app_with_selection(vec![tube], "covers");
        let lines = draw_frame(&app, 130, 24);
        let dedups = detail_line(&lines, "dedups")
            .unwrap_or_else(|| panic!("no dedups line:\n{}", lines.join("\n")));
        assert_eq!(dedups, "9 ready \u{00b7} 70 buried");

        let red = tube_detail_lines(&app.selected_tube().unwrap().clone(), false)
            .into_iter()
            .find(|l| l.label == "dedups")
            .unwrap()
            .spans
            .iter()
            .any(|s| s.content.contains("70") && s.style.fg == Some(Color::Red));
        assert!(red, "buried dedups not in red");
    }

    /// Down past the last tube lands on the totals row, and the tube commands
    /// have nothing to act on there.
    #[test]
    fn the_cursor_reaches_the_server_row() {
        let mut app = busy_server_app();
        let tubes = app.visible_tubes().len();
        app.server_mut().selected = Some(Selection::Tube("book".to_string()));
        for _ in 0..tubes {
            app.move_selection(1);
        }
        assert!(app.server_selected(), "down past the last tube missed the server row");
        assert!(app.selected_tube().is_none(), "the server row is not a tube");
        // And back up again onto the last tube.
        app.move_selection(-1);
        assert!(!app.server_selected());
        assert!(app.selected_tube().is_some(), "up from the server row missed the tubes");
    }

    /// A squeezed pane keeps its first lines and says how many it dropped, in
    /// the heading rather than in a row of its own.
    #[test]
    fn a_squeezed_pane_reports_what_it_dropped() {
        let app = app_with_selection(vec![rich_tube()], "covers");
        let short_lines = draw_frame(&app, 80, 18);
        let short = short_lines.join("\n");
        assert!(short.contains("more (resize taller)"), "no note:\n{short}");
        assert!(detail_line(&short_lines, "jobs").is_some(), "dropped the first line");
        assert!(detail_line(&short_lines, "clients").is_none(), "kept the last line");

        // With room, no note and every line present.
        let tall_lines = draw_frame(&app, 80, 26);
        let tall = tall_lines.join("\n");
        assert!(!tall.contains("resize taller"), "note shown with room:\n{tall}");
        assert!(detail_line(&tall_lines, "clients").is_some(), "last line missing:\n{tall}");
    }

    #[test]
    fn ages_read_as_ages() {
        assert_eq!(format_age(0), "0s");
        assert_eq!(format_age(45), "45s");
        assert_eq!(format_age(60), "1m");
        assert_eq!(format_age(252), "4m12s");
        assert_eq!(format_age(3600), "1h");
        assert_eq!(format_age(7500), "2h5m");
        assert_eq!(format_age(183_600), "2d3h");
        assert_eq!(format_age(172_800), "2d");
        // Unlike format_secs, an age is not rounded up: 4m12s is not "5m".
        assert_eq!(format_secs(252), "5m");
    }

    /// The bar that started this: three lines, the widest 126 columns, clipping
    /// mid-number on a 94-column terminal.
    #[test]
    fn the_top_bar_fits_eighty_columns() {
        let app = busy_server_app();
        let lines = draw_frame(&app, 80, 30);
        // Title, then the bar's own lines, then the chart's bottom border.
        for (i, line) in lines.iter().take(3).enumerate() {
            assert!(
                line.chars().count() <= 80,
                "top bar line {i} needs {} columns: {line:?}",
                line.chars().count()
            );
        }
        let bar = lines[1..3].join("\n");
        // What it keeps: identity, and the headroom you want to be interrupted by.
        for kept in ["tuber 0.13.0", "up 41m", "workers:35", "Mem:", "TOAST:", "Disk:"] {
            assert!(bar.contains(kept), "top bar lost {kept}:\n{bar}");
        }
        // What moved to the server's detail row, where there is room for it.
        for moved in ["CPU", "RSS", "ready,", "files"] {
            assert!(!bar.contains(moved), "top bar still carries {moved}:\n{bar}");
        }
    }

    /// A named server is called by its name in the title, and the bar under it
    /// gives the address we dialled: the only place the client is certain of,
    /// since the reported hostname is, in a container, the container ID.
    #[test]
    fn the_title_names_the_server_and_the_bar_gives_the_address_we_dialled() {
        let app = busy_server_app();
        let frame = draw_frame(&app, 80, 30);
        assert!(frame[0].ends_with("\u{2014} gr"), "no name in the title: {:?}", frame[0]);
        assert!(frame[1].contains("\u{2014} test:11300 |"), "no address in the bar: {:?}", frame[1]);
    }

    /// An app watching `addrs`, each reporting the sample tubes, the first on
    /// screen.
    fn servers_app(addrs: &[&str]) -> App {
        let mut app = App::new(addrs.iter().map(|a| a.to_string()).collect());
        for server in 0..addrs.len() {
            app.update(
                server,
                Snapshot::new(ServerStats::from_yaml("version: tuber 0.18.0\n"), sample_tubes()),
            );
        }
        app
    }

    /// The span holding `text` in a line, which must have one.
    fn span_of<'a>(line: &'a Line, text: &str) -> &'a Span<'a> {
        line.spans
            .iter()
            .find(|s| s.content == text)
            .unwrap_or_else(|| panic!("no {text:?} in {:?}", line_text(line)))
    }

    /// Watching several, the title numbers them in the order given, which is
    /// what the number keys go by.
    #[test]
    fn the_title_numbers_every_server() {
        let app = servers_app(&["hetz01:11300", "hetz02:11300", "staging:11301"]);
        let title = line_text(&top_bar_title(&app, 120));
        assert!(
            title.contains("1 hetz01:11300 \u{2502} 2 hetz02:11300 \u{2502} 3 staging:11301"),
            "{title:?}"
        );
        assert!(title.starts_with(" tuber-tui v"), "{title:?}");
    }

    /// The second line says whether an error is being retried. A command's
    /// snapshot doesn't clear one that isn't: no poll will follow it.
    #[test]
    fn the_bar_says_whether_it_is_trying_again() {
        let mut app = servers_app(&["a:1"]);
        let second = |app: &App| line_text(&top_bar_lines(app)[1]);
        app.set_error(0, "Connect failed".to_string());
        assert_eq!(second(&app), " Reconnecting...");
        app.give_up(0, "401".to_string());
        assert!(second(&app).contains("Not trying again"), "{:?}", second(&app));
        app.update(0, Snapshot::new(ServerStats::from_yaml("version: tuber 0.18.0\n"), sample_tubes()));
        assert_eq!(app.server().error.as_deref(), Some("401"));
    }

    /// Bold is the one on screen; a healthy server off screen is dimmed, and
    /// one in trouble takes the colour the trouble has in its own top bar.
    #[test]
    fn the_server_list_marks_the_active_and_flags_the_rest() {
        let mut app = servers_app(&["a:1", "b:1", "c:1", "d:1", "e:1"]);
        app.switch_server(1);
        app.set_error(2, "Connect failed".to_string());
        app.servers[3].current.as_mut().unwrap().server.draining = true;
        let s = &mut app.servers[4].current.as_mut().unwrap().server;
        s.max_jobs_size = 100;
        s.current_jobs_size = 95;

        let title = top_bar_title(&app, 120);
        let quiet = span_of(&title, "a:1").style;
        assert_eq!(quiet.fg, Some(Color::DarkGray), "a healthy server off screen recedes");
        assert!(!quiet.add_modifier.contains(Modifier::BOLD));
        let active = span_of(&title, "b:1").style;
        assert!(active.add_modifier.contains(Modifier::BOLD), "the server on screen is bold");
        assert_eq!(active.fg, None, "a healthy server on screen keeps the theme's colour");
        assert_eq!(span_of(&title, "c:1").style.fg, Some(Color::Red), "disconnected");
        assert_eq!(span_of(&title, "d:1").style.fg, Some(Color::Yellow), "draining");
        assert_eq!(span_of(&title, "e:1").style.fg, Some(Color::Red), "memory at 95%");
    }

    #[test]
    fn a_failed_wal_or_a_full_disk_turns_a_server_red() {
        let mut app = servers_app(&["a:1", "b:1"]);
        let s = &mut app.servers[1].current.as_mut().unwrap().server;
        s.binlog_failed = true;
        assert_eq!(server_alert(&app.servers[1]), Some(Color::Red));
        let s = &mut app.servers[1].current.as_mut().unwrap().server;
        s.binlog_failed = false;
        s.max_storage_bytes = 100;
        s.binlog_total_bytes = 60;
        s.toast_total_bytes = 15;
        assert_eq!(server_alert(&app.servers[1]), Some(Color::Yellow), "disk at 75%");
        app.servers[1].current.as_mut().unwrap().server.binlog_total_bytes = 80;
        assert_eq!(server_alert(&app.servers[1]), Some(Color::Red), "disk at 95%");
        assert_eq!(server_alert(&app.servers[0]), None);
    }

    /// Tuber keeps a WAL segment back from `--max-storage-bytes`, so puts are
    /// refused before the WAL and bodies reach it. The disk figures are of
    /// what puts can use, as `/status`'s `storage_percent` is: 81 MB of the
    /// 90 MB left by a 100 MB limit is 90%, not 81%.
    #[test]
    fn disk_is_counted_as_status_counts_it() {
        let server = ServerStats::from_yaml(
            "version: tuber 0.28.0\nbinlog-enabled: true\nmax-storage-bytes: 104857600\n\
             binlog-max-size: 10485760\nbinlog-total-bytes: 41943040\ntoast-total-bytes: 42991616\n",
        );
        let mut app = App::new(vec!["test:11300".to_string()]);
        app.update(0, Snapshot::new(server, sample_tubes()));
        app.server_mut().selected = Some(Selection::Server);
        let lines = draw_frame(&app, 100, 34);
        let frame = lines.join("\n");

        assert!(frame.contains("Disk: 90.0% (81.0MB / 90.0MB)"), "top bar:\n{frame}");
        assert_eq!(
            detail_line(&lines, "disk").as_deref(),
            Some("81.0MB / 90.0MB (90.0%) \u{00b7} 10.0MB kept for deletes")
        );
        assert_eq!(server_alert(app.server()), Some(Color::Red), "90% is red");

        // A limit no bigger than a segment leaves puts nothing: full, not 0%.
        app.server_mut().current.as_mut().unwrap().server.max_storage_bytes = 10485760;
        let frame = draw_frame(&app, 100, 34).join("\n");
        assert!(frame.contains("Disk: 100.0% (81.0MB / 0B)"), "top bar:\n{frame}");
    }

    /// A put refused for want of room since the poll before turns the server
    /// red and says so in its bar. Once they stop, both go, and the pane keeps
    /// the counts.
    #[test]
    fn refused_puts_turn_a_server_red_while_they_go_on() {
        let stats = |memory: u64, storage: u64| {
            ServerStats::from_yaml(&format!(
                "version: tuber 0.28.0\nputs-refused-memory: {memory}\nputs-refused-storage: {storage}\n"
            ))
        };
        let mut app = App::new(vec!["test:11300".to_string()]);
        app.update(0, Snapshot::new(stats(0, 2), sample_tubes()));
        assert_eq!(server_alert(app.server()), None, "refused before the first poll");
        app.update(0, Snapshot::new(stats(5, 2), sample_tubes()));
        app.server_mut().selected = Some(Selection::Server);
        assert_eq!(server_alert(app.server()), Some(Color::Red));
        let lines = draw_frame(&app, 100, 34);
        assert!(lines.join("\n").contains("REFUSING PUTS"), "{lines:#?}");
        let refused = detail_line(&lines, "refused").unwrap();
        assert!(refused.starts_with("5 for memory (") && refused.ends_with("/s) \u{00b7} 2 for disk"), "{refused:?}");

        app.update(0, Snapshot::new(stats(5, 2), sample_tubes()));
        assert_eq!(server_alert(app.server()), None);
        let lines = draw_frame(&app, 100, 34);
        assert!(!lines.join("\n").contains("REFUSING PUTS"), "{lines:#?}");
        assert_eq!(detail_line(&lines, "refused").as_deref(), Some("5 for memory \u{00b7} 2 for disk"));
    }

    /// Short of room, the ports go when every server shares one — they tell
    /// nothing apart — and then the version. Differing ports are kept.
    #[test]
    fn a_narrow_title_drops_a_shared_port_then_the_version() {
        let app = servers_app(&["hetz01:11300", "hetz02:11300", "staging:11300"]);
        let wide = line_text(&top_bar_title(&app, 120));
        assert!(wide.contains("hetz01:11300"), "{wide:?}");
        let mid = line_text(&top_bar_title(&app, 55));
        assert!(mid.contains("tuber-tui") && mid.contains("1 hetz01 \u{2502}"), "{mid:?}");
        let narrow = line_text(&top_bar_title(&app, 35));
        assert!(!narrow.contains("tuber-tui") && narrow.contains("1 hetz01"), "{narrow:?}");
        for width in [120u16, 55, 35] {
            assert!(line_text(&top_bar_title(&app, width)).chars().count() <= width as usize);
        }

        let urls = servers_app(&["https://a.example.com:443", "https://b.example.com:443/client1/tuber"]);
        let mid = line_text(&top_bar_title(&urls, 90));
        assert!(
            mid.contains("1 https://a.example.com \u{2502} 2 https://b.example.com/client1/tuber"),
            "{mid:?}"
        );
        let sockets = servers_app(&["unix:/run/a.sock", "unix:/run/b.sock"]);
        let narrow = line_text(&top_bar_title(&sockets, 42));
        assert!(narrow.contains("1 unix:/run/a.sock \u{2502} 2 unix:/run/b.sock"), "{narrow:?}");

        let mixed = servers_app(&["hetz01:11300", "hetz01:11301"]);
        let narrow = line_text(&top_bar_title(&mixed, 40));
        assert!(narrow.contains("1 hetz01:11300 \u{2502} 2 hetz01:11301"), "{narrow:?}");
    }

    /// An app watching each `(addr, name)`, every one reporting `name`, the
    /// first on screen.
    fn named_app(servers: &[(&str, &str)]) -> App {
        let mut app = App::new(servers.iter().map(|(addr, _)| addr.to_string()).collect());
        for (i, (_, name)) in servers.iter().enumerate() {
            let yaml = format!("version: tuber 0.19.0\nname: \"{name}\"\n");
            app.update(
                i,
                Snapshot::new(ServerStats::from_yaml(&yaml), sample_tubes()),
            );
        }
        app
    }

    /// A server is called by its name, and without one by its address. The
    /// first line under the title gives whichever the title doesn't.
    #[test]
    fn the_title_calls_a_server_by_its_name_and_the_bar_gives_its_address() {
        let mut app =
            named_app(&[("misc01:11300", "booko"), ("hetz01:11300", "gr"), ("hetz01:11332", "")]);
        let title = line_text(&top_bar_title(&app, 120));
        assert!(title.contains("1 booko \u{2502} 2 gr \u{2502} 3 hetz01:11332"), "{title:?}");
        let bar = line_text(&top_bar_lines(&app)[0]);
        assert!(bar.starts_with(" tuber 0.19.0 \u{2014} misc01:11300 |"), "{bar:?}");

        app.switch_server(2);
        let bar = line_text(&top_bar_lines(&app)[0]);
        assert!(bar.starts_with(" tuber 0.19.0 |"), "the title has the address already: {bar:?}");

        // Disconnected, it keeps the name from its last stats.
        app.set_error(1, "Connect failed".to_string());
        assert!(line_text(&top_bar_title(&app, 120)).contains("2 gr \u{2502}"));

        let one = named_app(&[("misc01:11300", "booko")]);
        assert!(line_text(&top_bar_title(&one, 120)).ends_with("\u{2014} booko "));
    }

    /// Two servers with one name would be two tabs alike, so both are called
    /// by their address, and the bar gives the name.
    #[test]
    fn servers_sharing_a_name_are_called_by_their_address() {
        let app = named_app(&[("hetz01:11300", "covers"), ("hetz01:11303", "covers"), ("x:1", "x")]);
        let title = line_text(&top_bar_title(&app, 120));
        assert!(title.contains("1 hetz01:11300 \u{2502} 2 hetz01:11303 \u{2502} 3 x"), "{title:?}");
        let bar = line_text(&top_bar_lines(&app)[0]);
        assert!(bar.starts_with(" tuber 0.19.0 \u{2014} covers |"), "{bar:?}");
    }

    /// Before its first stats a server has no name to go by.
    #[test]
    fn a_server_not_yet_heard_from_is_called_by_its_address() {
        let app = App::new(vec!["misc01:11300".to_string(), "hetz01:11300".to_string()]);
        let title = line_text(&top_bar_title(&app, 120));
        assert!(title.contains("1 misc01:11300 \u{2502} 2 hetz01:11300"), "{title:?}");
    }

    /// A long name is cut, so several still fit on a line.
    #[test]
    fn a_long_server_name_is_cut_with_an_ellipsis() {
        let app = named_app(&[("a:1", "splat-booko-production-eu"), ("b:1", "exactly-sixteen!")]);
        let title = line_text(&top_bar_title(&app, 120));
        assert!(title.contains("1 splat-booko-pro\u{2026} \u{2502} 2 exactly-sixteen!"), "{title:?}");
    }

    /// `←→` is offered only with somewhere to go, and at 80 columns it costs
    /// `u`, not a key with no badge to stand in for it.
    #[test]
    fn the_key_row_offers_switching_only_with_servers_to_switch_to() {
        let one = line_text(&key_hints("name", 11, true, Some(false), false, 120));
        assert!(!one.contains("server"), "{one:?}");
        let several = line_text(&key_hints("name", 11, true, Some(false), true, 80));
        for hint in ["\u{2190}\u{2192} server", "K kick", "f flush", "e show 11 empty", "q quit"] {
            assert!(several.contains(hint), "{hint:?} missing from {several:?}");
        }
    }

    /// A result that lands after you have switched away says whose it is.
    #[test]
    fn a_result_from_a_server_off_screen_names_it() {
        let mut app = servers_app(&["hetz01:11300", "hetz02:11300"]);
        app.set_status_for(0, "covers: kicked 28 jobs".to_string(), false);
        assert_eq!(
            draw_frame(&app, 100, 30).last().unwrap().trim(),
            "covers: kicked 28 jobs",
            "on its own server the name goes without saying"
        );
        app.switch_server(1);
        assert_eq!(
            draw_frame(&app, 100, 30).last().unwrap().trim(),
            "hetz01:11300: covers: kicked 28 jobs"
        );
    }

    /// A server with no storage limits to report — beanstalkd — has nothing for
    /// the second line, and gets a shorter bar rather than a row of blanks.
    #[test]
    fn the_bar_shrinks_when_there_is_no_headroom_to_report() {
        let mut app = App::new(vec!["test:11300".to_string()]);
        app.update(0, Snapshot::new(
            ServerStats::from_yaml("version: 1.13\ncurrent-connections: 1\n"),
            vec![TubeStats::from_yaml("name: q\ncurrent-jobs-ready: 2\n")],
        ));
        assert_eq!(top_bar_lines(&app).len(), 1, "no storage means one line");
        assert_eq!(top_bar_lines(&busy_server_app()).len(), 2);
    }

    /// From a server before 0.25.0 the trailing duration is the tube's overall
    /// processing ewma, and it now says so. It was the one unlabelled number in the table — brackets were
    /// standing in for a column heading.
    #[test]
    fn the_ewma_column_is_labelled_and_aligned() {
        let mut tubes = sample_tubes();
        // A tube holding work but with no samples yet, so the column is empty.
        tubes.push(TubeStats::from_yaml("name: idle-tube\ncurrent-jobs-ready: 3\n"));
        let app = app_with_selection(tubes, "covers");
        let lines = draw_chart(&app, 100, 15);

        let header = &lines[HEADER_LINE];
        let end = header.find("ewma").expect("no ewma header") + "ewma".len();
        assert!(!header[..end].contains('('), "brackets left in the header");

        // Every tube row's value ends in the header's last column, whether it
        // has a figure or the placeholder.
        let rule = lines
            .iter()
            .position(|l| !l.trim().is_empty() && l.trim().chars().all(|c| c == '\u{2500}'))
            .expect("no totals rule");
        let mut seen_placeholder = false;
        for line in &lines[HEADER_LINE + 1..rule] {
            let row: Vec<char> = line.chars().collect();
            if row.is_empty() {
                continue;
            }
            assert_ne!(row[end - 1], ' ', "ewma not flush with its header: {line:?}");
            seen_placeholder |= row[end - 1] == '\u{00b7}';
            assert!(!line.contains('('), "brackets left in a row: {line:?}");
        }
        assert!(seen_placeholder, "a tube with no samples should show a placeholder");

        // The bar gives way before the ewma does, so at 77 the column is still
        // there with no bar beside it.
        let narrow = &draw_chart(&app, 77, 15)[HEADER_LINE];
        assert!(narrow.contains("ewma"), "ewma dropped before the bar: {narrow:?}");
        assert!(!narrow.contains("size"), "bar kept at 77 columns: {narrow:?}");
        // Narrower still and the column goes too, label and all.
        assert!(!draw_chart(&app, 72, 15)[HEADER_LINE].contains("ewma"));
    }

    /// Every state keeps its column whether anything is using it or not.
    ///
    /// The columns used to be chosen per frame from what had jobs in it, which
    /// held them still down the screen but moved them *between polls*: a tube's
    /// last delayed job finishing dropped the `delay` column and slid every
    /// number after it sideways, on a display that repaints every second and a
    /// half. Fixed columns that are sometimes empty beat columns that move.
    #[test]
    fn every_state_keeps_its_column() {
        let quiet: Vec<TubeStats> = sample_tubes()
            .into_iter()
            .filter(|t| t.name == "book" || t.name == "series")
            .collect();
        let mut app = App::new(vec!["test:11300".to_string()]);
        app.update(0, Snapshot::new(
            // Nothing anywhere — tube or server — is urgent or reserved.
            ServerStats::from_yaml(
                "version: tuber 0.13.0\ncurrent-jobs-ready: 10004\n\
                 current-jobs-delayed: 1\ncurrent-jobs-buried: 145\n",
            ),
            quiet,
        ));
        let header = &draw_chart(&app, 130, 13)[HEADER_LINE];
        for state in STATES.iter().map(|(header, _, _)| *header) {
            assert!(header.contains(state), "header dropped {state}: {header:?}");
        }
    }

    /// Held jobs (tuber 0.17.0's aft: jobs waiting on their group) get their
    /// own column beside delayed, in the rows and in the server's totals, and
    /// a line in the detail pane.
    #[test]
    fn held_jobs_have_a_column_beside_delayed() {
        let mut app = App::new(vec!["test:11300".to_string()]);
        app.update(0, Snapshot::new(
            ServerStats::from_yaml(
                "version: tuber 0.17.0\ncurrent-jobs-delayed: 3\ncurrent-jobs-held: 4321\n",
            ),
            vec![TubeStats::from_yaml(
                "name: q\ncurrent-jobs-delayed: 3\ncurrent-jobs-held: 17\n",
            )],
        ));
        let lines = draw_chart(&app, 130, 13);
        let header = &lines[HEADER_LINE];
        let (delay, held) = (header.find("delay").unwrap(), header.find("held"));
        assert!(held.is_some_and(|h| h > delay), "no held column after delay: {header:?}");

        let row = lines
            .iter()
            .find(|l| l.trim_start_matches([' ', '\u{258c}']).starts_with('q'))
            .expect("no tube row");
        assert!(row.contains("20"), "the total leaves out held: {row:?}");
        assert!(row.contains("17"), "the row lacks the held count: {row:?}");
        let footer = lines.iter().find(|l| l.contains("server")).expect("no totals row");
        assert!(footer.contains("4.3K"), "totals row lacks the held count: {footer:?}");

        let app = app_with_selection(
            vec![TubeStats::from_yaml("name: q\ncurrent-jobs-held: 17\n")],
            "q",
        );
        let jobs = detail_line(&draw_frame(&app, 130, 24), "jobs").unwrap();
        assert!(jobs.contains("17 held"), "jobs reads {jobs:?}");
    }

    /// The column set does not depend on the data, so it cannot shift as the
    /// data changes. This is the property the previous behaviour lacked.
    #[test]
    fn the_columns_do_not_move_between_polls() {
        let busy = TubeStats::from_yaml(
            "name: q\ncurrent-jobs-ready: 5\ncurrent-jobs-urgent: 2\n\
             current-jobs-reserved: 1\ncurrent-jobs-delayed: 3\ncurrent-jobs-buried: 4\n",
        );
        // The same tube one poll later, with only ready jobs left.
        let drained = TubeStats::from_yaml("name: q\ncurrent-jobs-ready: 5\n");

        let header_for = |tube: TubeStats| {
            let mut app = App::new(vec!["test:11300".to_string()]);
            app.update(0, Snapshot::new(
                ServerStats::from_yaml("version: tuber 0.13.0\ncurrent-jobs-ready: 5\n"),
                vec![tube],
            ));
            draw_chart(&app, 130, 13)[HEADER_LINE].clone()
        };

        assert_eq!(
            header_for(busy),
            header_for(drained),
            "the header moved when the tube's states emptied"
        );
    }

    /// The totals row carries the server's own figures, which can exceed
    /// anything on screen — 2196 buried jobs matter whether or not the tube
    /// holding them is visible.
    #[test]
    fn the_totals_row_reports_the_server_not_the_screen() {
        let mut app = App::new(vec!["test:11300".to_string()]);
        app.update(0, Snapshot::new(
            ServerStats::from_yaml(
                "version: tuber 0.13.0\ncurrent-jobs-ready: 5\ncurrent-jobs-buried: 2196\n",
            ),
            // One tube, holding nothing buried at all.
            vec![TubeStats::from_yaml("name: q\ncurrent-jobs-ready: 5\n")],
        ));
        let lines = draw_chart(&app, 130, 13);
        let footer = lines.iter().find(|l| l.contains("server")).expect("no totals row");
        assert!(footer.contains("2.2K"), "totals row lacks the buried count: {footer:?}");
        // And the tube itself shows the placeholder, not the server's number.
        let row = lines.iter().find(|l| l.contains("q ") || l.trim_start().starts_with('q'));
        assert!(row.is_some(), "no tube row:\n{}", lines.join("\n"));
    }

    /// On a narrow terminal the bar is what gives way — the counts are the part
    /// that cannot be inferred from anything else on the row.
    #[test]
    fn a_narrow_terminal_drops_the_bar_and_keeps_the_counts() {
        let app = sample_app(sample_tubes());

        // Nothing ever overflows, at any width — the row is built from fixed
        // fields plus whatever the bar can have, so this is the check that the
        // arithmetic adds up.
        for width in 20..=140u16 {
            for line in draw_chart(&app, width, 10) {
                assert!(
                    line.chars().count() <= width as usize,
                    "width {width} overflowed: {line:?}"
                );
            }
        }

        // With all six states and these names the counts need 70 columns and
        // the bar's floor 8 more, so an 80-column terminal keeps a six-cell bar
        // and anything narrower spends the width on the numbers instead.
        for width in [67u16, 77] {
            let header = &draw_chart(&app, width, 10)[HEADER_LINE];
            assert!(!header.contains("size"), "width {width} kept the bar: {header:?}");
            assert!(header.contains("total"), "width {width} lost the total");
            assert!(header.contains("buried"), "width {width} lost the counts");
        }
        for width in [80u16, 130] {
            let header = &draw_chart(&app, width, 10)[HEADER_LINE];
            assert!(header.contains("size"), "width {width} dropped the bar: {header:?}");
        }
    }

    /// Header and rows are laid out by the same width functions, so a drift
    /// between them would be a drift in these.
    #[test]
    fn count_block_width_matches_its_fields() {
        for len in 0..=STATES.len() {
            let columns: Vec<usize> = (0..len).collect();
            let summed: usize = (0..len).map(count_field_width).sum();
            assert_eq!(column_block_width(&columns), summed, "len={len}");
        }
        assert_eq!(count_field_width(0), COUNT_WIDTH + GAP, "first field owns the gap");
        assert_eq!(count_field_width(1), COUNT_WIDTH + 1);
    }

    #[test]
    fn bar_cells_always_add_up_to_the_fill() {
        // The fill is drawn as one span per state plus a track span sized
        // `width - filled`, so cells that do not sum to `filled` would render a
        // bar of the wrong length and misalign everything after it.
        for width in 1..=BAR_MAX {
            for &total in &[1u64, 5, 908, 10_145, 192_000, 1_900_000] {
                for &max_total in &[908u64, 10_145, 1_900_000] {
                    let counts = [total / 2, total / 8, total / 8, total / 8, total / 8, total / 8];
                    let sum: u64 = counts.iter().sum();
                    if sum == 0 {
                        continue;
                    }
                    let (cells, filled) = bar_cells(&counts, sum, max_total, width);
                    assert_eq!(
                        cells.iter().sum::<usize>(),
                        filled,
                        "width={width} total={sum} max={max_total} cells={cells:?}"
                    );
                    assert!(filled <= width, "filled {filled} exceeds width {width}");
                }
            }
        }
    }

    #[test]
    fn bar_length_tracks_total() {
        let max = 1_900_000;
        let len = |total: u64| {
            let counts = [total, 0, 0, 0, 0, 0];
            bar_cells(&counts, total, max, 12).1
        };
        // The busiest tube fills the bar; a quiet one gets a stub; nothing at
        // all gets nothing. This is the whole point of the rewrite — the bar it
        // replaced was full width on every row.
        assert_eq!(len(max), 12);
        assert_eq!(len(0), 0);
        assert!(len(1) >= 1, "one job must be visible, not rounded away");

        // Monotonic, so a longer bar always means a busier tube.
        let mut prev = 0;
        for total in [0u64, 1, 5, 100, 908, 10_145, 192_000, 1_000_000, max] {
            let n = len(total);
            assert!(n >= prev, "total={total} drew {n} after {prev}");
            prev = n;
        }

        // Strictly longer once the totals are a decade or more apart. Closer
        // than that they can share a cell — twelve cells over six decades is
        // half a decade each — which is why the count column carries the number.
        for (small, big) in [(1, 908), (908, 192_000), (192_000, max)] {
            assert!(
                len(small) < len(big),
                "{small} should draw shorter than {big}"
            );
        }
    }

    #[test]
    fn fill_does_not_promote_a_negligible_state() {
        // book from the screenshot: 10.0K ready, 145 buried. Buried is 1.4% of
        // the tube, so it must not claim a cell of a 12-wide bar — the red count
        // column is what makes it visible. Rounding it up to one cell would say
        // 8%, which is the distortion the old bar had.
        let counts = [10_000, 0, 0, 0, 0, 145];
        let (cells, filled) = bar_cells(&counts, 10_145, 10_145, 12);
        assert_eq!(filled, 12);
        assert_eq!(cells[5], 0, "1.4% must not round up to a cell");
        assert_eq!(cells[0], 12);

        // A state with a real share does get cells.
        let work = [5, 0, 0, 10, 0, 893];
        let (cells, _) = bar_cells(&work, 908, 1_900_000, 12);
        assert!(cells[5] > 0, "98% buried must dominate the fill: {cells:?}");
    }

    #[test]
    fn format_number_fits_a_count_column() {
        for n in [0u64, 1, 999, 1_000, 999_999, 1_000_000, 999_999_999, u64::MAX] {
            assert!(
                format_number(n).len() <= COUNT_WIDTH,
                "{n} formats to {:?}, wider than a column",
                format_number(n)
            );
        }
    }

    #[test]
    fn no_selected_tube_means_no_pane() {
        let (bottom, rows) = split_bottom(45, 8, 0);
        assert_eq!(rows, 0);
        assert_eq!(bottom, STATS_FIXED);
    }

    #[test]
    fn few_tubes_do_not_stretch_the_chart() {
        // 2 tubes should not reserve chart space it cannot use.
        let (_, rows) = split_bottom(45, 2, 6);
        assert_eq!(rows, 6);
    }
}
