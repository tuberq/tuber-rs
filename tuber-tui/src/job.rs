//! One buried job, opened from the list of them: when and why it was buried,
//! how often it has been tried, and its contents, laid out to be read. It can
//! be kicked or deleted from here, on its own.

use crate::app::{plural, App, JobAct, Mode};
use crate::buried::{ruled, time_of, View};
use crate::ui::{dim, fit_hints, format_bytes, hint, join_with, Hint};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use std::cell::Cell;
use tuber_lib::model::BuriedJob;

/// The most of a job's contents that's shown. Every line is wrapped again for
/// each frame, and nobody reads further than this in a terminal.
const MAX_SHOWN: usize = 256 * 1024;

/// The open job.
pub struct JobView {
    /// As the list had it when it was opened.
    pub job: BuriedJob,
    contents: Contents,
    /// The first row shown. A frame holds it to the last screenful, as only
    /// then is it known how many rows there are.
    scroll: Cell<usize>,
}

enum Contents {
    Loading,
    Failed(String),
    Loaded {
        /// How much there is, and what isn't as it was put.
        size: String,
        lines: Vec<Vec<Span<'static>>>,
    },
}

impl JobView {
    pub fn new(job: BuriedJob) -> Self {
        Self { job, contents: Contents::Loading, scroll: Cell::new(0) }
    }

    pub fn scroll(&self, delta: isize) {
        self.scroll.set(self.scroll.get().saturating_add_signed(delta));
    }

    fn set_contents(&mut self, contents: Result<Vec<u8>, String>) {
        self.contents = match contents {
            Ok(body) => load(&body),
            Err(why) => Contents::Failed(why),
        };
    }

    /// Everything there is to show, each line to be wrapped. `is_buried` is
    /// whether it still is.
    fn lines(&self, is_buried: bool) -> Vec<Vec<Span<'static>>> {
        let job = &self.job;
        let red = Style::default().fg(Color::Red).add_modifier(Modifier::BOLD);
        let field = |label: &str, value: Vec<Span<'static>>| {
            let mut line = vec![dim(&format!("{label:<10}"))];
            line.extend(value);
            line
        };
        let mut when = vec![Span::raw(format!("{} UTC", time_of(&job.buried_at)))];
        if !is_buried {
            when.push(Span::styled(" \u{00b7} no longer buried", Style::default().fg(Color::Yellow)));
        }
        let reason = match &job.bury_reason {
            Some(reason) => Span::raw(reason.clone()),
            None => dim("no reason"),
        };
        let counts = [
            (job.reserves, "reserve", "reserves"),
            (job.buries, "bury", "buries"),
            (job.timeouts, "timeout", "timeouts"),
            (job.disconnects, "disconnect", "disconnects"),
            (job.releases, "release", "releases"),
            (job.kicks, "kick", "kicks"),
        ];
        let tried = counts
            .into_iter()
            .filter(|(n, ..)| *n > 0)
            .map(|(n, one, many)| vec![Span::raw(n.to_string()), dim(&format!(" {}", if n == 1 { one } else { many }))])
            .collect();
        let mut lines =
            vec![field("buried", when), field("reason", vec![reason]), field("tried", join_with(" \u{00b7} ", tried))];
        match &self.contents {
            Contents::Loading => lines.push(field("contents", vec![dim("Loading\u{2026}")])),
            Contents::Failed(why) => lines.push(field("contents", vec![Span::styled(why.clone(), red)])),
            Contents::Loaded { size, lines: body } => {
                lines.push(field("contents", vec![Span::raw(size.clone())]));
                lines.push(Vec::new());
                lines.extend(body.iter().cloned());
            }
        }
        lines
    }
}

impl App {
    /// Show the job under the cursor in place of the list. Its id is what to
    /// fetch the contents of.
    pub fn open_job(&mut self) -> Option<u64> {
        let view = self.buried.as_mut()?;
        let job = view.selected_job()?.clone();
        let id = job.id;
        view.open = Some(JobView::new(job));
        Some(id)
    }

    /// Ask whether to do `act` to the job that's open, or with none open the
    /// one under the cursor, if it's still buried.
    pub fn ask_about_job(&mut self, act: JobAct) {
        let Some(view) = &self.buried else { return };
        let job = view.open.as_ref().map(|open| &open.job).or(view.selected_job());
        let Some(id) = job.map(|job| job.id) else {
            return self.set_status("No job selected".to_string(), false);
        };
        match view.lists(id) {
            true => self.mode = Mode::Confirm { act, tube: view.tube.clone(), id },
            false => self.set_status(no_longer_buried(id), false),
        }
    }

    /// What job `id` of server `server` holds, or why that isn't known. It's
    /// dropped if another job is open by now, or none is.
    pub fn set_contents(&mut self, server: usize, id: u64, contents: Result<Vec<u8>, String>) {
        if server != self.active {
            return;
        }
        let open = self.buried.as_mut().and_then(|view| view.open.as_mut());
        if let Some(open) = open.filter(|open| open.job.id == id) {
            open.set_contents(contents);
        }
    }
}

/// Why nothing is done to job `id`. It's some worker's by now, or will be.
pub fn no_longer_buried(id: u64) -> String {
    format!("Job {id} is no longer buried")
}

/// `body` as lines to read: indented if it's JSON, and as it is otherwise.
fn load(body: &[u8]) -> Contents {
    let mut size = match body.len() {
        n if n < 1024 => format!("{n} byte{}", plural(n)),
        n => format_bytes(n as u64),
    };
    let mut shown = &body[..body.len().min(MAX_SHOWN)];
    if shown.len() < body.len() {
        size.push_str(&format!(" \u{00b7} only the first {} shown", format_bytes(MAX_SHOWN as u64)));
        // The cut can land inside a character, which isn't a fault in the job.
        if let Err(e) = std::str::from_utf8(shown) {
            if e.error_len().is_none() {
                shown = &shown[..e.valid_up_to()];
            }
        }
    }
    let text = String::from_utf8_lossy(shown);
    if std::str::from_utf8(shown).is_err() {
        size.push_str(" \u{00b7} not all of it is text");
    }
    let lines = json_lines(&text)
        .unwrap_or_else(|| text.lines().map(|line| vec![Span::raw(visible(line))]).collect());
    Contents::Loaded { size, lines }
}

/// `text` with nothing in it that a terminal would act on. Whoever can put a
/// job could otherwise move the cursor, or worse, on the screen of whoever
/// looks at it.
fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\t' => out.push_str("    "),
            c if c.is_control() => out.extend(c.escape_default()),
            c => out.push(c),
        }
    }
    out
}

/// `text` indented by two spaces a level, with the keys dimmed, or `None` if it
/// isn't JSON.
///
/// Only the space between things is changed. Printing a parsed value would
/// round big numbers and drop repeated keys, and what's wrong with a job may be
/// just that. The parse is to check that it is JSON, and not nested so deep
/// that the indents alone would fill the memory: serde_json stops at 128.
fn json_lines(text: &str) -> Option<Vec<Vec<Span<'static>>>> {
    serde_json::from_str::<serde_json::Value>(text).ok()?;

    let bytes = text.as_bytes();
    // Where the next thing starts, at or after `from`.
    let next = |from: usize| (from..bytes.len()).find(|&at| !bytes[at].is_ascii_whitespace());
    let new_line = |depth: usize| vec![Span::raw("  ".repeat(depth))];
    let mut lines = vec![new_line(0)];
    let mut line = Vec::new();
    let mut depth = 0;
    let mut at = 0;
    while let Some(start) = next(at) {
        at = start + 1;
        match bytes[start] {
            b'"' => {
                while bytes[at] != b'"' {
                    at += if bytes[at] == b'\\' { 2 } else { 1 };
                }
                at += 1;
                let string = visible(&text[start..at]);
                let is_key = next(at).is_some_and(|after| bytes[after] == b':');
                line.push(if is_key { dim(&string) } else { Span::raw(string) });
            }
            b'{' | b'[' => {
                line.push(dim(&text[start..at]));
                // An empty one stays on its line.
                match next(at).filter(|&after| matches!(bytes[after], b'}' | b']')) {
                    Some(close) => {
                        at = close + 1;
                        line.push(dim(&text[close..at]));
                    }
                    None => {
                        depth += 1;
                        lines.last_mut()?.append(&mut line);
                        lines.push(new_line(depth));
                    }
                }
            }
            b'}' | b']' => {
                depth -= 1;
                lines.last_mut()?.append(&mut line);
                lines.push(new_line(depth));
                line.push(dim(&text[start..at]));
            }
            b',' => {
                line.push(dim(","));
                lines.last_mut()?.append(&mut line);
                lines.push(new_line(depth));
            }
            b':' => line.push(dim(": ")),
            // A number, `true`, `false` or `null`.
            _ => {
                while bytes.get(at).is_some_and(|b| b.is_ascii_alphanumeric() || b"+-.".contains(b)) {
                    at += 1;
                }
                line.push(Span::raw(text[start..at].to_string()));
            }
        }
    }
    lines.last_mut()?.append(&mut line);
    Some(lines)
}

/// `line` as rows of at most `width` columns. What carries over is set in from
/// where the line starts, so that the next line's start stands out.
fn wrap(line: &[Span<'static>], width: usize) -> Vec<Line<'static>> {
    let text = line.iter().flat_map(|span| span.content.chars());
    let indent = text.take_while(|c| *c == ' ').count();
    let hang = (indent + 2).min(width / 2);

    let mut rows = Vec::new();
    let mut row: Vec<Span> = Vec::new();
    let mut used = 0;
    for span in line {
        let mut run = String::new();
        for (at, c) in span.content.char_indices() {
            // Anything else may take two columns, or none.
            let columns = match c.is_ascii() {
                true => 1,
                false => Span::raw(&span.content[at..at + c.len_utf8()]).width(),
            };
            let start = if rows.is_empty() { 0 } else { hang };
            if used + columns > width && used > start {
                row.push(Span::styled(std::mem::take(&mut run), span.style));
                rows.push(Line::from(std::mem::take(&mut row)));
                row.push(Span::raw(" ".repeat(hang)));
                used = hang;
            }
            run.push(c);
            used += columns;
        }
        row.push(Span::styled(run, span.style));
    }
    rows.push(Line::from(row));
    rows
}

/// The keys of `open`, the job that `view` has open.
pub fn key_hints(view: &View, open: &JobView, width: u16) -> Line<'static> {
    let mut hints = vec![Hint::key("\u{2191}\u{2193}"), hint("PgUp PgDn", " scroll", true)];
    if view.lists(open.job.id) {
        hints.push(hint("K", " kick", false));
        hints.push(hint("d", " delete", false));
    }
    hints.push(hint("Esc", " back to the list", false));
    hints.push(hint("q", " quit", false));
    fit_hints(&hints, width)
}

/// Draw `open` in place of the list that `view` has.
pub fn render(frame: &mut Frame, view: &View, open: &JobView, area: Rect) {
    let width = area.width as usize;
    let height = (area.height as usize).saturating_sub(1);
    let rows: Vec<Line> = open
        .lines(view.lists(open.job.id))
        .iter()
        // A column at the left is blank, where the list has its cursor.
        .flat_map(|line| wrap(line, width.saturating_sub(1).max(1)))
        .map(|mut row| {
            row.spans.insert(0, Span::raw(" "));
            row
        })
        .collect();

    let offset = open.scroll.get().min(rows.len().saturating_sub(height));
    open.scroll.set(offset);
    let title = format!(" {} \u{00b7} job {}", view.tube, open.job.id);
    let mut lines = vec![ruled(&title, offset, height, rows.len(), width)];
    lines.extend(rows.into_iter().skip(offset).take(height));
    frame.render_widget(Paragraph::new(lines), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_support::{app_with, tube};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn job(id: u64, fields: &str) -> BuriedJob {
        BuriedJob::from_line(&format!("{id} tube=q buried-at=2026-12-15T14:03:11.482019553Z {fields}")).unwrap()
    }

    /// Jobs 1 to 3 buried in tube `q`, and the first of them open.
    fn app_on_job() -> App {
        let mut app = app_with(vec![tube("q", 0, 0, 0, 3)]);
        app.buried = Some(View::new("q".to_string()));
        list(&mut app, &[1, 2, 3]);
        assert_eq!(app.open_job(), Some(1));
        app
    }

    fn list(app: &mut App, ids: &[u64]) {
        let request = app.buried_request().unwrap();
        let jobs = ids.iter().map(|id| job(*id, "reserves=3 buries=1 kicks=2 bury-reason=KeyError")).collect();
        app.set_buried(&request, jobs);
    }

    fn draw(app: &App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| crate::ui::render(frame, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..height)
            .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect::<String>().trim_end().to_string())
            .collect()
    }

    fn text_of(lines: &[Vec<Span>]) -> Vec<String> {
        lines.iter().map(|line| line.iter().map(|span| span.content.as_ref()).collect()).collect()
    }

    /// `body` as it's laid out, under its size.
    fn loaded(body: &[u8]) -> (String, Vec<String>) {
        match load(body) {
            Contents::Loaded { size, lines } => (size, text_of(&lines)),
            _ => panic!("not loaded"),
        }
    }

    #[test]
    fn json_is_indented_with_its_keys_dimmed() {
        let lines = json_lines(r#" {"a":[1,{"b" : null}],"c":{},"d":[ ],"e":"x: {y}, \"z\""}"#).unwrap();
        let expected = [
            "{", "  \"a\": [", "    1,", "    {", "      \"b\": null", "    }", "  ],", "  \"c\": {},", "  \"d\": [],",
            "  \"e\": \"x: {y}, \\\"z\\\"\"", "}",
        ];
        assert_eq!(text_of(&lines), expected);
        let dimmed = |text: &str| {
            let span = lines.iter().flatten().find(|span| span.content == text).unwrap();
            span.style.fg == Some(Color::DarkGray)
        };
        assert!(dimmed("\"a\"") && dimmed("\"b\"") && !dimmed("null") && !dimmed("1"));
    }

    /// What's odd about a job may be why it failed, so it isn't tidied away.
    #[test]
    fn json_keeps_its_numbers_escapes_and_repeated_keys() {
        let body = r#"{"z":12345678901234567890123,"a":1.10,"a":-1E+5,"s":"é\\","t":true}"#;
        let (_, lines) = loaded(body.as_bytes());
        assert_eq!(lines.iter().map(|line| line.trim()).collect::<String>().replace(": ", ":"), body);
    }

    /// Nothing but whitespace is added or taken away, whatever the shape.
    #[test]
    fn json_is_all_there() {
        for body in ["1", "\"x\"", "[]", "[[],[[]],{\"a\":{}}]", "[\"\\\\\",\"\\\"\",\"caf\u{e9}\"]", "null"] {
            let (_, lines) = loaded(body.as_bytes());
            let squeezed = |s: &str| s.split_whitespace().collect::<String>();
            assert_eq!(squeezed(&lines.concat()), squeezed(body));
        }
    }

    /// Indenting each level further than the last takes memory by the square
    /// of the depth.
    #[test]
    fn json_nested_absurdly_deep_is_left_as_it_is() {
        let body = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
        assert_eq!(loaded(body.as_bytes()).1, [body]);
    }

    #[test]
    fn what_is_not_json_is_shown_as_it_is() {
        let (size, lines) = loaded("{\"a\":1\n\tb\r\n\ncaf\u{e9}".as_bytes());
        assert_eq!(lines, ["{\"a\":1", "    b", "", "caf\u{e9}"]);
        assert_eq!(size, "17 bytes");
        assert_eq!(loaded(b""), ("0 bytes".to_string(), vec![]));
        assert_eq!(loaded(b"x").0, "1 byte");
        let (size, lines) = loaded(b"\x04\x08ok\xff");
        assert_eq!(lines, ["\\u{4}\\u{8}ok\u{fffd}"]);
        assert!(size.ends_with("not all of it is text"), "{size:?}");
    }

    /// A job's contents are whatever anyone put. None of it may reach the
    /// terminal as a command.
    #[test]
    fn control_characters_never_reach_the_terminal() {
        let mut app = app_on_job();
        for body in ["\u{1b}[2J\u{1b}]0;x\u{7}\u{9b}31m\r\u{7f}", "[\"\u{9b}31m\u{7f}\"]", "{\"\u{9b}\":1}"] {
            app.set_contents(0, 1, Ok(body.as_bytes().to_vec()));
            let screen = draw(&app, 80, 24).concat();
            assert!(!screen.chars().any(char::is_control), "{screen:?}");
            assert!(screen.contains("\\u{9b}"), "{screen:?}");
        }
    }

    #[test]
    fn only_the_start_of_a_big_job_is_shown() {
        // A two-byte character lies across the cut.
        let body = format!("x{}", "\u{e9}".repeat(MAX_SHOWN));
        let (size, lines) = loaded(body.as_bytes());
        assert_eq!(size, "512.0KB \u{00b7} only the first 256.0KB shown");
        assert_eq!(lines[0].len(), MAX_SHOWN - 1);
        assert!(!lines[0].contains('\u{fffd}'));
    }

    /// Every character comes through, in rows no wider than there's room for.
    #[test]
    fn long_lines_wrap_with_what_carries_over_set_in() {
        let line = vec![Span::raw("  "), dim("\"key\""), dim(": "), Span::raw("\"one two \u{65e5}\u{672c}\u{8a9e} three\"")];
        let whole: String = line.iter().map(|span| span.content.as_ref()).collect();
        // In 2 columns, a character that takes both has no room to be set in.
        for width in 3..60 {
            let rows = wrap(&line, width);
            assert!(rows.iter().all(|row| row.width() <= width), "{width}: {rows:?}");
            let hang = 4.min(width / 2);
            let text = |row: &Line| row.spans.iter().map(|s| s.content.as_ref()).collect::<String>();
            let joined: String = rows
                .iter()
                .enumerate()
                .map(|(n, row)| if n == 0 { text(row) } else { text(row)[hang..].to_string() })
                .collect();
            assert_eq!(joined, whole, "{width}");
        }
        assert_eq!(wrap(&[], 10).len(), 1, "a blank line is still a line");
    }

    #[test]
    fn an_open_job_says_when_why_and_what() {
        let mut app = app_on_job();
        assert!(draw(&app, 80, 24).concat().contains("contents  Loading"));
        app.set_contents(0, 1, Ok(br#"{"job_class":"CoverPushJob"}"#.to_vec()));
        let lines = draw(&app, 80, 24);
        let screen = lines.join("\n");
        for expected in [
            " q \u{00b7} job 1 \u{2500}",
            " buried    2026-12-15 14:03:11 UTC\n",
            " reason    KeyError\n",
            " tried     3 reserves \u{00b7} 1 bury \u{00b7} 2 kicks\n",
            " contents  28 bytes\n\n {\n   \"job_class\": \"CoverPushJob\"\n }",
        ] {
            assert!(screen.contains(expected), "no {expected:?} in\n{screen}");
        }
        assert!(lines.last().unwrap().contains("Esc back to the list"), "{:?}", lines.last());

        app.set_contents(0, 1, Err("This job has been deleted".to_string()));
        assert!(draw(&app, 80, 24).concat().contains("contents  This job has been deleted"));
    }

    /// An answer can come after the job it's about was closed.
    #[test]
    fn the_contents_of_another_job_are_dropped() {
        let mut app = app_on_job();
        app.set_contents(0, 2, Ok(b"not mine".to_vec()));
        app.set_contents(1, 1, Ok(b"not mine".to_vec()));
        assert!(draw(&app, 80, 24).concat().contains("Loading"));
        app.buried.as_mut().unwrap().open = None;
        app.set_contents(0, 1, Ok(b"not mine".to_vec()));
        app.buried = None;
        app.set_contents(0, 1, Ok(b"not mine".to_vec()));
        assert!(!draw(&app, 80, 24).concat().contains("not mine"));
    }

    /// The list goes on being refreshed behind the job, so it's known when
    /// someone kicks or deletes it.
    #[test]
    fn a_job_that_is_kicked_while_open_says_so() {
        let mut app = app_on_job();
        list(&mut app, &[1, 3]);
        assert!(!draw(&app, 80, 24).concat().contains("no longer buried"));
        list(&mut app, &[2, 3]);
        let screen = draw(&app, 80, 24).concat();
        assert!(screen.contains("job 1") && screen.contains("no longer buried"), "{screen}");
    }

    /// What's asked names the job, as it may be one of many alike, and the keys
    /// are offered only while they'd do something.
    #[test]
    fn kick_and_delete_are_offered_while_it_is_buried() {
        let mut app = app_on_job();
        let last = |app: &App| draw(app, 80, 24).pop().unwrap();
        assert!(last(&app).contains("K kick  d delete  Esc back to the list  q quit"), "{:?}", last(&app));
        app.ask_about_job(JobAct::Kick);
        assert_eq!(last(&app), " Kick  job 1?   Enter confirm  Esc cancel");
        app.ask_about_job(JobAct::Delete);
        assert_eq!(last(&app), " Delete  job 1? There's no undo.   y confirm  Esc cancel");
        app.mode = Mode::Normal;
        list(&mut app, &[2]);
        assert!(!last(&app).contains("kick") && !last(&app).contains("delete"), "{:?}", last(&app));
    }

    /// Scrolling past the end leaves nothing to scroll back through.
    #[test]
    fn scrolling_stops_at_either_end() {
        let mut app = app_on_job();
        let body: Vec<String> = (1..=100).map(|n| format!("line {n}")).collect();
        app.set_contents(0, 1, Ok(body.join("\n").into_bytes()));
        let scroll = |app: &App, delta| {
            app.buried.as_ref().unwrap().open.as_ref().unwrap().scroll(delta);
            draw(app, 80, 24)
        };
        assert!(!scroll(&app, 0).concat().contains("line 100"));
        let end = scroll(&app, isize::MAX);
        assert!(end.concat().contains("line 100") && end.concat().contains("of 105]"), "{end:?}");
        assert_eq!(scroll(&app, 10), end);
        assert_ne!(scroll(&app, -1), end, "the first key back did nothing");
        assert!(scroll(&app, isize::MIN).concat().contains("buried    2026"));
    }

    #[test]
    fn it_draws_at_any_size() {
        let mut app = app_on_job();
        app.set_contents(0, 1, Ok("{\"a\":[\"\u{65e5}\u{672c}\u{8a9e} long enough to wrap\",{\"b\":{}}]}".as_bytes().to_vec()));
        for (width, height) in [(1, 1), (2, 5), (7, 3), (20, 8), (40, 9), (80, 10), (300, 50)] {
            draw(&app, width, height);
        }
    }
}
