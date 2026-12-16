//! A tube's buried jobs, listed in place of the tubes: when each was buried,
//! why, and how often it has been tried (tuber 0.31.0). The list can be
//! narrowed to the jobs buried for one reason. One job can be kicked, or all of
//! those listed, oldest first, and one can be opened, to see its contents.

use crate::app::App;
use crate::job::JobView;
use crate::ui::{band, elided, fit_hints, format_number, hint, join_with, row_line, Hint};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use std::collections::HashMap;
use tuber_lib::client::MAX_LIST_JOBS;
use tuber_lib::model::BuriedJob;

/// Which list the view wants from which server. An answer carries it, so that
/// one to a question since dropped is too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// An index into [`App::servers`].
    pub server: usize,
    pub tube: String,
    pub reason: Option<String>,
}

/// The open view.
pub struct View {
    pub tube: String,
    /// Only the jobs buried for this reason, if it's set.
    pub reason: Option<String>,
    /// As the server lists them, oldest bury first. `None` until it answers.
    pub jobs: Option<Vec<BuriedJob>>,
    /// Why there is no newer list, when there isn't.
    pub error: Option<String>,
    /// The cursor, as an index into `jobs`.
    cursor: usize,
    /// The job the cursor is on. It's followed by id, as the rows move up
    /// when jobs above it are kicked.
    selected: Option<u64>,
    /// The job on screen in place of the list, which is kept up to date
    /// behind it.
    pub open: Option<JobView>,
}

impl View {
    pub fn new(tube: String) -> Self {
        Self { tube, reason: None, jobs: None, error: None, cursor: 0, selected: None, open: None }
    }

    fn listed(&self) -> &[BuriedJob] {
        self.jobs.as_deref().unwrap_or_default()
    }

    pub fn selected_job(&self) -> Option<&BuriedJob> {
        self.listed().get(self.cursor)
    }

    /// Show `jobs`, with the cursor on the job it was on. If that has gone,
    /// the cursor stays where it is, on what took its place.
    pub fn set_jobs(&mut self, jobs: Vec<BuriedJob>) {
        self.cursor = match jobs.iter().position(|job| Some(job.id) == self.selected) {
            Some(at) => at,
            None => self.cursor.min(jobs.len().saturating_sub(1)),
        };
        self.selected = jobs.get(self.cursor).map(|job| job.id);
        self.jobs = Some(jobs);
        self.error = None;
    }

    pub fn move_cursor(&mut self, delta: isize) {
        let last = self.listed().len().saturating_sub(1);
        self.cursor = self.cursor.saturating_add_signed(delta).min(last);
        self.selected = self.selected_job().map(|job| job.id);
    }

    /// Narrow the list to the reason of the job under the cursor, or widen it
    /// again. The error is why it can't.
    pub fn toggle_reason(&mut self) -> Result<(), String> {
        if self.reason.take().is_some() {
            // What's listed isn't all of them, so don't show it as if it were.
            self.jobs = None;
            return Ok(());
        }
        let Some(job) = self.selected_job() else {
            return Err("No job selected".to_string());
        };
        let Some(reason) = job.bury_reason.clone() else {
            return Err(format!("Job {} was buried without a reason", job.id));
        };
        // Those already listed show at once. The server may have more.
        let same = self.listed().iter().filter(|job| job.bury_reason.as_ref() == Some(&reason)).cloned().collect();
        self.reason = Some(reason);
        self.set_jobs(same);
        Ok(())
    }

    /// Whether job `id` is still buried, as far as is known. It was listed, and
    /// the jobs above it can only go, so it can't have been pushed off the end.
    pub fn lists(&self, id: u64) -> bool {
        self.jobs.as_ref().is_none_or(|jobs| jobs.iter().any(|job| job.id == id))
    }

    /// Whether the server may have more to list than it did.
    fn is_cut_short(&self) -> bool {
        self.listed().len() >= MAX_LIST_JOBS as usize
    }
}

/// How many jobs a kick from the view can take: those listed. Past a full
/// list, it's the tube's count of buried jobs, and with a reason that's only
/// the most it could be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kickable {
    Exactly(u64),
    Between(u64, u64),
}

impl Kickable {
    /// The count that kicks them all.
    pub fn all(self) -> u64 {
        match self {
            Self::Exactly(n) | Self::Between(_, n) => n,
        }
    }
}

impl App {
    /// What a kick from the open view can take. `None` with no list yet.
    pub fn kickable(&self) -> Option<Kickable> {
        let view = self.buried.as_ref()?;
        let listed = view.jobs.as_ref()?.len() as u64;
        if !view.is_cut_short() {
            return Some(Kickable::Exactly(listed));
        }
        let buried = self.tube_by_name(&view.tube).map_or(0, |tube| tube.current_jobs_buried).max(listed);
        Some(match view.reason {
            None => Kickable::Exactly(buried),
            Some(_) => Kickable::Between(listed, buried),
        })
    }

    /// The list the open view needs kept up to date.
    pub fn buried_request(&self) -> Option<Request> {
        let view = self.buried.as_ref()?;
        Some(Request { server: self.active, tube: view.tube.clone(), reason: view.reason.clone() })
    }

    /// The open view, if it's `request` that it's showing the answer to.
    fn view_for(&mut self, request: &Request) -> Option<&mut View> {
        match self.buried_request().as_ref() == Some(request) {
            true => self.buried.as_mut(),
            false => None,
        }
    }

    pub fn set_buried(&mut self, request: &Request, jobs: Vec<BuriedJob>) {
        if let Some(view) = self.view_for(request) {
            view.set_jobs(jobs);
        }
    }

    pub fn set_buried_error(&mut self, request: &Request, msg: String) {
        if let Some(view) = self.view_for(request) {
            view.error = Some(msg);
        }
    }

    /// The server can't list jobs, so there's no view to show.
    pub fn refuse_buried(&mut self, request: &Request) {
        if self.view_for(request).is_some() {
            self.buried = None;
            self.set_status("This server can't list jobs: that needs tuber 0.31.0".to_string(), true);
        }
    }
}

/// What a kick of `count` will take: `12 buried`, or `12 KeyError` when the
/// list is narrowed to that. The heading has the reason whole, and here it has
/// to leave room for the keys on an 80-column line.
pub fn kick_plan(count: u32, kickable: Kickable, reason: Option<&str>) -> String {
    let count = u64::from(count);
    let jobs = match kickable {
        Kickable::Exactly(0) => return "nothing to kick".to_string(),
        Kickable::Exactly(n) => n.min(count).to_string(),
        Kickable::Between(least, _) if count <= least => count.to_string(),
        Kickable::Between(least, _) => format!("{least} or more"),
    };
    format!("{jobs} {}", elided(reason.unwrap_or("buried"), 20))
}

/// Seconds' worth of `buried-at`, as a person reads a time: the server sends
/// `2026-12-15T14:03:11.482019553Z`, always in UTC.
pub fn time_of(buried_at: &str) -> String {
    match buried_at.get(..19) {
        Some(time) => time.replacen('T', " ", 1),
        None => buried_at.to_string(),
    }
}

/// How many of `jobs` were buried for each reason, the most common first.
fn tally(jobs: &[BuriedJob]) -> Vec<(Option<&str>, usize)> {
    let mut counts: HashMap<Option<&str>, usize> = HashMap::new();
    for job in jobs {
        *counts.entry(job.bury_reason.as_deref()).or_default() += 1;
    }
    let mut counts: Vec<_> = counts.into_iter().collect();
    // By name too, so that two with one count don't swap places between polls.
    counts.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    counts
}

/// The view's keys.
pub fn key_hints(view: &View, width: u16) -> Line<'static> {
    let mut hints = vec![Hint::key("\u{2191}\u{2193}")];
    if !view.listed().is_empty() {
        hints.push(hint("Enter", " contents", false));
    }
    if view.reason.is_some() {
        hints.push(hint("r", " all reasons", false));
    } else if view.selected_job().is_some_and(|job| job.bury_reason.is_some()) {
        hints.push(hint("r", " only this reason", false));
    }
    if !view.listed().is_empty() {
        hints.push(hint("K", " kick", false));
        hints.push(hint("A", " kick all", false));
    }
    hints.push(hint("Esc", " back", false));
    hints.push(hint("q", " quit", false));
    fit_hints(&hints, width)
}

/// Rows above the jobs: the heading, the reasons, and the column labels.
const CHROME: usize = 3;

pub fn render(frame: &mut Frame, app: &App, view: &View, area: Rect) {
    if let Some(open) = &view.open {
        return crate::job::render(frame, view, open, area);
    }
    let width = area.width as usize;
    let dim = Style::default().fg(Color::DarkGray);
    let jobs = view.listed();

    // The window follows the cursor, as the tube list's does.
    let rows = (area.height as usize).saturating_sub(CHROME);
    let offset = (view.cursor + 1).saturating_sub(rows.max(1));

    let mut lines = vec![heading(app, view, width, rows, offset), summary(view, width)];

    if view.jobs.is_none() {
        // The summary has the error, if that's why.
        if view.error.is_none() {
            lines.push(Line::from(Span::styled(" Loading\u{2026}", dim)));
        }
    } else if jobs.is_empty() {
        lines.push(Line::from(Span::styled(" None left", dim)));
    } else {
        let digits = |n: u64| n.to_string().len();
        let id_width = jobs.iter().map(|job| digits(job.id)).max().unwrap_or(0).max(2);
        let columns = |id: &str, at: &str, reserves: &str, buries: &str| {
            format!("{id:>id_width$}  {at:<19}  {reserves:>8}  {buries:>6}  ")
        };
        let labels = columns("id", "buried at (UTC)", "reserves", "buries");
        // What's left for the reason, which is last so that it can be long.
        let reason_width = width.saturating_sub(1 + labels.chars().count());
        lines.push(Line::from(Span::styled(format!(" {labels}reason"), dim)));
        for (row, job) in jobs.iter().enumerate().skip(offset).take(rows) {
            let is_selected = row == view.cursor;
            let counts = columns(
                &job.id.to_string(),
                &time_of(&job.buried_at),
                &format_number(job.reserves),
                &format_number(job.buries),
            );
            let reason = match &job.bury_reason {
                Some(reason) => Span::raw(elided(reason, reason_width)),
                None => Span::styled(elided("no reason", reason_width), dim),
            };
            let cursor = match is_selected {
                true => Span::styled("\u{258c}", Style::default().fg(Color::Cyan)),
                false => Span::raw(" "),
            };
            lines.push(row_line(
                vec![cursor, Span::raw(counts), reason],
                is_selected.then(|| band(app.background)),
                width,
            ));
        }
    }
    frame.render_widget(Paragraph::new(lines), area);
}

/// ` emails · 41 buried for Net::ReadTimeout ───── [1-20 of 41] `
fn heading(app: &App, view: &View, width: usize, rows: usize, offset: usize) -> Line<'static> {
    let listed = view.listed().len();
    let count = match (app.kickable(), view.is_cut_short()) {
        (None, _) => "buried".to_string(),
        (Some(Kickable::Exactly(all)), true) => format!("the first {listed} of {} buried", format_number(all)),
        (Some(Kickable::Between(..)), _) => format!("the first {listed} buried"),
        (Some(_), false) => format!("{listed} buried"),
    };
    let mut title = format!(" {} \u{00b7} {count}", view.tube);
    if let Some(reason) = &view.reason {
        title.push_str(&format!(" for {reason}"));
    }
    ruled(&title, offset, rows, listed, width)
}

/// `title` and a rule across the rest of `width`, with the place in it of the
/// `rows` rows from `offset`, when they aren't all `total` of them.
pub fn ruled(title: &str, offset: usize, rows: usize, total: usize, width: usize) -> Line<'static> {
    let dim = Style::default().fg(Color::DarkGray);
    let title = format!("{} ", elided(title, width.saturating_sub(1)));
    let place = match total > rows {
        true => format!(" [{}-{} of {total}] ", offset + 1, (offset + rows).min(total)),
        false => String::new(),
    };
    let rule = width.saturating_sub(title.chars().count());
    let place = if place.chars().count() <= rule { place } else { String::new() };
    Line::from(vec![
        Span::styled(title, Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
        Span::styled("\u{2500}".repeat(rule - place.chars().count()), dim),
        Span::styled(place, dim),
    ])
}

/// The line under the heading: what's wrong, or the reasons listed and how
/// many jobs have each, as many as fit.
fn summary(view: &View, width: usize) -> Line<'static> {
    let dim = Style::default().fg(Color::DarkGray);
    if let Some(error) = &view.error {
        let red = Style::default().fg(Color::Red).add_modifier(Modifier::BOLD);
        let what = match view.jobs.is_some() {
            true => "Not up to date",
            false => "Can't list them",
        };
        return Line::from(Span::styled(format!(" {what}: {error}"), red));
    }
    // Narrowed to one reason, the heading has said it.
    if view.reason.is_some() {
        return Line::default();
    }
    let reasons: Vec<Vec<Span>> = tally(view.listed())
        .into_iter()
        .map(|(reason, n)| {
            vec![
                Span::styled(n.to_string(), Style::default().fg(Color::Red)),
                Span::styled(format!(" {}", reason.unwrap_or("no reason")), dim),
            ]
        })
        .collect();
    // A reason cut off mid-word names nothing, so drop whole ones instead,
    // the rarest first, and say how many.
    for shown in (0..=reasons.len()).rev() {
        let mut parts = reasons[..shown].to_vec();
        if shown < reasons.len() {
            parts.push(vec![Span::styled(format!("{} more reasons", reasons.len() - shown), dim)]);
        }
        let mut spans = vec![Span::raw(" ")];
        spans.extend(join_with(" \u{00b7} ", parts));
        if spans.iter().map(|s| s.content.chars().count()).sum::<usize>() <= width {
            return Line::from(spans);
        }
    }
    Line::default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_support::{app_with, tube};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn job(id: u64, reason: Option<&str>) -> BuriedJob {
        let reason = reason.map(|r| format!(" bury-reason={r}")).unwrap_or_default();
        BuriedJob::from_line(&format!(
            "{id} tube=q reserves=3 buries=2 buried-at=2026-12-15T14:03:11.482019553Z{reason}"
        ))
        .unwrap()
    }

    /// `n` jobs buried for `reason`, with ids from 1.
    fn jobs(n: u64, reason: &str) -> Vec<BuriedJob> {
        (1..=n).map(|id| job(id, Some(reason))).collect()
    }

    /// The view open on tube `q`, which has `buried` jobs, listing `jobs`.
    fn app_listing(buried: u64, jobs: Vec<BuriedJob>) -> App {
        let mut app = app_with(vec![tube("q", 0, 0, 0, buried)]);
        app.buried = Some(View::new("q".to_string()));
        let request = app.buried_request().unwrap();
        app.set_buried(&request, jobs);
        app
    }

    fn view(app: &mut App) -> &mut View {
        app.buried.as_mut().unwrap()
    }

    fn selected(app: &App) -> Option<u64> {
        app.buried.as_ref().unwrap().selected_job().map(|job| job.id)
    }

    fn draw(app: &App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| crate::ui::render(frame, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..height)
            .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect::<String>().trim_end().to_string())
            .collect()
    }

    /// Kicking jobs moves the rest up. The cursor goes with its job, so the
    /// next key acts on the one it was put on.
    #[test]
    fn the_cursor_follows_its_job() {
        let mut app = app_listing(4, vec![job(1, None), job(2, None), job(3, None), job(4, None)]);
        let request = app.buried_request().unwrap();
        view(&mut app).move_cursor(2);
        assert_eq!(selected(&app), Some(3));
        app.set_buried(&request, vec![job(2, None), job(3, None), job(4, None)]);
        assert_eq!(selected(&app), Some(3));
        app.set_buried(&request, vec![job(2, None), job(4, None)]);
        assert_eq!(selected(&app), Some(4), "its job has gone, so what took its place");
        app.set_buried(&request, Vec::new());
        assert_eq!(selected(&app), None);
        view(&mut app).move_cursor(1);
        app.set_buried(&request, vec![job(9, None)]);
        assert_eq!(selected(&app), Some(9));
    }

    #[test]
    fn the_cursor_stops_at_either_end() {
        let mut app = app_listing(3, jobs(3, "KeyError"));
        for (delta, expected) in [(isize::MAX, 3), (1, 3), (-10, 1), (10, 3), (isize::MIN, 1)] {
            view(&mut app).move_cursor(delta);
            assert_eq!(selected(&app), Some(expected), "after {delta}");
        }
    }

    #[test]
    fn a_reason_narrows_the_list_at_once_and_widens_it_when_the_server_answers() {
        let mut app = app_listing(3, vec![job(1, Some("KeyError")), job(2, None), job(3, Some("KeyError"))]);
        view(&mut app).move_cursor(2);
        view(&mut app).toggle_reason().unwrap();
        assert_eq!(app.buried_request().unwrap().reason.as_deref(), Some("KeyError"));
        assert_eq!(view(&mut app).listed().iter().map(|job| job.id).collect::<Vec<_>>(), [1, 3]);
        assert_eq!(selected(&app), Some(3), "the cursor left its job");

        // The others aren't known any more, and these aren't all of them.
        view(&mut app).toggle_reason().unwrap();
        assert!(view(&mut app).jobs.is_none() && app.kickable().is_none());
        let request = app.buried_request().unwrap();
        assert_eq!(request.reason, None);
        app.set_buried(&request, vec![job(1, Some("KeyError")), job(2, None), job(3, Some("KeyError"))]);
        assert_eq!(selected(&app), Some(3), "the cursor lost its job over the round trip");
    }

    /// `list-jobs` can't ask for the jobs that have no reason.
    #[test]
    fn a_job_without_a_reason_has_none_to_narrow_to() {
        let mut app = app_listing(1, vec![job(57, None)]);
        assert_eq!(view(&mut app).toggle_reason().unwrap_err(), "Job 57 was buried without a reason");
        assert_eq!(app.buried_request().unwrap().reason, None);
        let keys: String = key_hints(view(&mut app), 80).spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(!keys.contains("reason") && keys.contains("K kick"), "{keys:?}");
    }

    /// An answer can land after the view has moved on to another question, and
    /// a kick would then take jobs other than those shown.
    #[test]
    fn an_answer_to_another_question_is_dropped() {
        let mut app = app_listing(2, jobs(2, "KeyError"));
        let all = app.buried_request().unwrap();
        view(&mut app).toggle_reason().unwrap();
        app.set_buried(&all, jobs(7, "Net::ReadTimeout"));
        app.set_buried_error(&all, "gone".to_string());
        app.refuse_buried(&all);
        assert_eq!(view(&mut app).listed().len(), 2);
        assert!(view(&mut app).error.is_none());

        let now = app.buried_request().unwrap();
        for other in [Request { server: 1, ..now.clone() }, Request { tube: "r".to_string(), ..now.clone() }] {
            app.set_buried(&other, Vec::new());
            assert_eq!(view(&mut app).listed().len(), 2, "{other:?}");
        }
        app.refuse_buried(&now);
        assert!(app.buried.is_none());
        assert!(app.status.as_ref().unwrap().msg.contains("tuber 0.31.0"));
    }

    /// The count a kick is offered is the list's, up to where the server cuts
    /// the list short.
    #[test]
    fn a_kick_can_take_what_is_listed_and_what_was_cut_short() {
        // The tube's count is another poll's, so the list is what's right.
        assert_eq!(app_listing(40, jobs(41, "KeyError")).kickable(), Some(Kickable::Exactly(41)));

        let mut app = app_listing(4321, jobs(1000, "KeyError"));
        assert_eq!(app.kickable(), Some(Kickable::Exactly(4321)));
        view(&mut app).toggle_reason().unwrap();
        // How many of the other 3321 have the reason isn't known.
        assert_eq!(app.kickable(), Some(Kickable::Between(1000, 4321)));
        assert_eq!(app.kickable().unwrap().all(), 4321);
    }

    #[test]
    fn the_kick_plan_says_what_enter_takes() {
        let some = Kickable::Exactly(12);
        assert_eq!(kick_plan(5, some, None), "5 buried");
        assert_eq!(kick_plan(100, some, None), "12 buried");
        assert_eq!(kick_plan(100, some, Some("KeyError")), "12 KeyError");
        assert_eq!(kick_plan(100, some, Some("ActiveRecord::ConnectionTimeoutError")), "12 ActiveRecord::Conne\u{2026}");
        let many = Kickable::Between(1000, 4321);
        assert_eq!(kick_plan(1000, many, Some("KeyError")), "1000 KeyError");
        assert_eq!(kick_plan(4321, many, Some("KeyError")), "1000 or more KeyError");
        assert_eq!(kick_plan(5, Kickable::Exactly(0), None), "nothing to kick");
    }

    /// Nothing is filled in, so the line has to say how many there are to type.
    #[test]
    fn the_kick_all_prompt_says_how_many_there_are() {
        let mut app = app_listing(3, jobs(3, "KeyError"));
        let line = |app: &mut App, buf: &str| {
            let (kind, tube) = (crate::app::PromptKind::KickBuried, "q".to_string());
            app.mode = crate::app::Mode::Prompt { kind, tube, buf: buf.to_string() };
            draw(app, 80, 20).pop().unwrap()
        };
        assert!(line(&mut app, "").contains("how many, of 3 buried   Enter"), "{:?}", line(&mut app, ""));
        assert!(line(&mut app, "2").contains("= 2 buried"));
        assert!(line(&mut app, "x").contains("not a job count"));
        view(&mut app).toggle_reason().unwrap();
        assert!(line(&mut app, "").contains("how many, of 3 KeyError"));
        view(&mut app).jobs = None;
        assert!(line(&mut app, "").contains("how many   Enter"));
    }

    #[test]
    fn the_view_shows_when_why_and_how_often() {
        let mut list = jobs(3, "Net::ReadTimeout");
        list.push(job(42, None));
        let app = app_listing(4, list);
        let lines = draw(&app, 80, 20);
        let screen = lines.join("\n");
        for expected in [
            " q \u{00b7} 4 buried \u{2500}",
            " 3 Net::ReadTimeout \u{00b7} 1 no reason",
            "\u{258c} 1  2026-12-15 14:03:11         3       2  Net::ReadTimeout",
            " 42  2026-12-15 14:03:11         3       2  no reason",
        ] {
            assert!(screen.contains(expected), "no {expected:?} in\n{screen}");
        }
        let keys = "Enter contents  r only this reason  K kick  A kick all  Esc back  q quit";
        assert!(lines.last().unwrap().contains(keys), "{:?}", lines.last());
        assert!(!screen.contains("Throughput"), "the pane is of the list of tubes:\n{screen}");
    }

    /// The heading says what the list is of, and whether it's all of it.
    #[test]
    fn the_heading_counts_what_is_listed() {
        let heading = |app: &App| draw(app, 100, 20).into_iter().find(|l| l.starts_with(" q ")).unwrap();
        let mut app = app_listing(4321, jobs(1000, "KeyError"));
        let all = heading(&app);
        let drawn = draw(&app, 100, 20).iter().filter(|l| l.ends_with("KeyError") && l.contains("14:03:11")).count();
        assert!(all.contains("the first 1000 of 4.3K buried"), "{all:?}");
        assert!(drawn > 5 && all.ends_with(&format!("[1-{drawn} of 1000]")), "{drawn} rows: {all:?}");
        view(&mut app).toggle_reason().unwrap();
        let one = heading(&app);
        assert!(one.contains("the first 1000 buried for KeyError"), "{one:?}");
    }

    /// The cursor is kept on screen however far down the list it goes.
    #[test]
    fn a_long_list_scrolls_with_the_cursor() {
        let mut app = app_listing(500, jobs(500, "KeyError"));
        view(&mut app).move_cursor(isize::MAX);
        let screen = draw(&app, 80, 20).join("\n");
        assert!(screen.contains("\u{258c}500"), "{screen}");
        assert!(screen.contains("of 500]"), "{screen}");
    }

    /// A failure is shown, and a list that can't be refreshed is kept and said
    /// to be old.
    #[test]
    fn a_failure_is_shown_over_the_last_list() {
        let mut app = app_with(vec![tube("q", 0, 0, 0, 1)]);
        app.buried = Some(View::new("q".to_string()));
        assert!(draw(&app, 80, 20).join("\n").contains("Loading"));
        let request = app.buried_request().unwrap();
        app.set_buried_error(&request, "refused".to_string());
        assert!(draw(&app, 80, 20).join("\n").contains("Can't list them: refused"));
        app.set_buried(&request, jobs(1, "KeyError"));
        app.set_buried_error(&request, "refused".to_string());
        let screen = draw(&app, 80, 20).join("\n");
        assert!(screen.contains("Not up to date: refused") && screen.contains("KeyError"), "{screen}");
        app.set_buried(&request, jobs(1, "KeyError"));
        assert!(!draw(&app, 80, 20).join("\n").contains("refused"), "the error outlived its cause");
    }

    /// Reasons that don't fit are dropped whole, and counted.
    #[test]
    fn the_reasons_fit_the_width() {
        let mut list = jobs(5, "ActiveRecord::ConnectionTimeoutError");
        list.extend([job(6, Some("KeyError")), job(7, Some("Net::ReadTimeout")), job(8, None)]);
        let mut view = View::new("q".to_string());
        view.set_jobs(list);
        for width in 0..120 {
            let line = summary(&view, width);
            let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(text.chars().count() <= width, "{width}: {text:?}");
        }
        let text: String = summary(&view, 60).spans.iter().map(|s| s.content.to_string()).collect();
        assert_eq!(text, " 5 ActiveRecord::ConnectionTimeoutError \u{00b7} 3 more reasons");
    }

    /// No size of terminal panics: names are cut, and rows run out.
    #[test]
    fn it_draws_at_any_size() {
        let mut list = jobs(30, &"x".repeat(200));
        list.push(job(u64::MAX, None));
        let mut app = app_listing(31, list);
        for cursor in [isize::MIN, isize::MAX] {
            view(&mut app).move_cursor(cursor);
            for (width, height) in [(1, 1), (7, 3), (20, 8), (40, 9), (80, 10), (300, 50)] {
                draw(&app, width, height);
            }
        }
    }

    /// A time that isn't in the form tuber sends is shown as it came.
    #[test]
    fn times_lose_their_fraction() {
        assert_eq!(time_of("2026-12-15T14:03:11.482019553Z"), "2026-12-15 14:03:11");
        assert_eq!(time_of("2026-12-15T14:03:11Z"), "2026-12-15 14:03:11");
        assert_eq!(time_of(""), "");
        assert_eq!(time_of("soon"), "soon");
    }
}
