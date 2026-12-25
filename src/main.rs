use std::io::stdout;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyEventKind,
};
use ratatui::crossterm::execute;

use csview::app::App;
use csview::keys;
use csview::source::Source;
use csview::table::Table;
use csview::ui::View;

const BACKGROUND_REFRESH: Duration = Duration::from_millis(30);
const BACKGROUND_POLL: Duration = Duration::from_millis(5);

#[derive(Clone, Copy, PartialEq, Eq)]
struct BgState {
    rows: usize,
    percent: usize,
    indexed: bool,
    searching: bool,
    querying: bool,
}

impl BgState {
    fn capture(app: &App) -> Self {
        let source = app.table.source();
        Self {
            rows: app.table.rows(),
            percent: source.percent_indexed(),
            indexed: source.is_indexed(),
            searching: app.is_searching(),
            querying: app.is_querying(),
        }
    }

    fn needs_redraw(prev: Option<Self>, cur: Self, since_draw: Duration) -> bool {
        let Some(prev) = prev else {
            return true;
        };
        if prev == cur {
            return false;
        }
        // Completion transitions (indexing/search/query) redraw on the 5 ms poll immediately;
        // in-progress indexing counter updates stay throttled to `BACKGROUND_REFRESH`.
        prev.indexed != cur.indexed
            || prev.searching != cur.searching
            || prev.querying != cur.querying
            || since_draw >= BACKGROUND_REFRESH
    }
}

/// Fast modal CSV viewer and editor
#[derive(Parser)]
#[command(version, after_help = keys::help_text())]
struct Args {
    file: PathBuf,

    /// Field separator, or "tab" [default: detected]
    #[arg(short, long, value_parser = parse_delimiter)]
    delimiter: Option<u8>,

    /// Quote character
    #[arg(short, long, default_value = "\"", value_parser = parse_ascii)]
    quote: u8,

    /// Treat quote characters as ordinary text
    #[arg(long, conflicts_with = "quote")]
    no_quote: bool,

    /// The first row is data, not a header
    #[arg(short = 'H', long)]
    no_header: bool,
}

fn parse_delimiter(value: &str) -> Result<u8, String> {
    match value {
        "tab" | "\\t" => Ok(b'\t'),
        _ => parse_ascii(value),
    }
}

fn parse_ascii(value: &str) -> Result<u8, String> {
    match value.as_bytes() {
        [b] if b.is_ascii() && !matches!(b, b'\n' | b'\r') => Ok(*b),
        _ => Err("must be a single ASCII character".into()),
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let path = args
        .file
        .canonicalize()
        .with_context(|| format!("cannot open {}", args.file.display()))?;
    let quote = (!args.no_quote).then_some(args.quote);
    let source = Source::open(&path, args.delimiter, quote)?;
    let mut app = App::new(Table::new(source), Some(path), !args.no_header, None)
        .with_lazy_clipboard();

    app.message = Some("Press ? for keys".into());

    ratatui::run(|terminal| {
        execute!(stdout(), EnableBracketedPaste)?;
        let result = event_loop(terminal, app);
        execute!(stdout(), DisableBracketedPaste)?;
        result
    })
}

fn apply_event(app: &mut App, ev: &Event) -> (bool, bool) {
    match ev {
        Event::Resize(_, _) => (true, true),
        Event::Key(key) if key.kind == KeyEventKind::Release => (false, false),
        Event::Key(_) | Event::Paste(_) => {
            app.handle(ev);
            let stop_drain = app.should_quit || app.is_searching();
            (true, stop_drain)
        }
        _ => (false, false),
    }
}

fn event_loop(terminal: &mut DefaultTerminal, app: App) -> Result<()> {
    let mut open = vec![(app, View::default())];
    let mut dirty = true;
    let mut last_bg: Option<BgState> = None;
    let mut last_draw = Instant::now();

    while let Some((app, view)) = open.last_mut() {
        if dirty {
            // Capture background state BEFORE `view.draw` so if background indexing finishes
            // mid-draw, we notice immediately instead of blocking with a stale screen.
            // While still indexing (`!after.indexed`), fall through to `event::poll` so input
            // stays responsive and progress redraws stay throttled at `BACKGROUND_REFRESH`.
            let before = BgState::capture(app);
            terminal.draw(|frame| view.draw(frame, app))?;
            last_draw = Instant::now();
            let after = BgState::capture(app);
            last_bg = Some(before);
            if !before.indexed && after.indexed {
                dirty = true;
                continue;
            }
            dirty = false;
        }

        let busy = app.is_searching() || app.is_querying() || !app.table.source().is_indexed();
        let wait = if app.is_searching() {
            Duration::ZERO
        } else {
            BACKGROUND_POLL
        };

        if !busy || event::poll(wait)? {
            let mut ev = event::read()?;
            loop {
                let (changed, stop_drain) = apply_event(app, &ev);
                dirty |= changed;
                if stop_drain || !event::poll(Duration::ZERO)? {
                    break;
                }
                ev = event::read()?;
            }
        }

        let was_searching = app.is_searching();
        app.continue_search();
        if was_searching && !app.is_searching() {
            dirty = true;
        }

        if app.should_quit {
            let closed = open.pop();
            if let (Some((mut closed, _)), Some((parent, _))) = (closed, open.last_mut()) {
                parent.take_clipboard(&mut closed);
            }
            dirty = true;
            last_bg = None;
        } else if let Some(result) = app.take_query_result() {
            open.push((result, View::default()));
            dirty = true;
            last_bg = None;
        } else if BgState::needs_redraw(last_bg, BgState::capture(app), last_draw.elapsed()) {
            dirty = true;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use csview::source::Source;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::fs;

    fn test_app(content: &str) -> App {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), content).unwrap();
        let source = Source::open(file.path(), None, Some(b'"')).unwrap();
        source.wait_until_indexed();
        App::new(Table::new(source), None, true, None)
    }

    #[test]
    fn coalesces_burst_events_across_mode_switches_and_ignores_releases() {
        let mut app = test_app("a,b\n1,2\n3,4\n");
        let events = [
            Event::Key(KeyEvent::from(KeyCode::Char('c'))),
            Event::Key(KeyEvent::from(KeyCode::Char('a'))),
            Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char('a'),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            )),
            Event::Key(KeyEvent::from(KeyCode::Char('b'))),
            Event::Key(KeyEvent::from(KeyCode::Char('c'))),
            Event::Key(KeyEvent::from(KeyCode::Esc)),
            Event::Key(KeyEvent::from(KeyCode::Char('j'))),
        ];
        for ev in &events {
            let (changed, stop) = apply_event(&mut app, ev);
            assert!(!stop);
            let is_release = matches!(ev, Event::Key(k) if k.kind == KeyEventKind::Release);
            assert_eq!(changed, !is_release);
        }
        assert_eq!(app.table.text(1, 0), "abc");
        assert_eq!(app.cursor.row, 2);

        // Resize stops draining so `app.page` updates before subsequent motions.
        assert_eq!(apply_event(&mut app, &Event::Resize(100, 40)), (true, true));
        // Focus events do not mark dirty.
        assert_eq!(apply_event(&mut app, &Event::FocusGained), (false, false));
    }

    #[test]
    fn throttles_in_progress_indexing_but_flushes_completion_immediately() {
        let base = BgState {
            rows: 64,
            percent: 0,
            indexed: false,
            searching: false,
            querying: false,
        };
        let progress = BgState {
            rows: 50_000,
            percent: 5,
            ..base
        };
        let done = BgState {
            rows: 1_100_000,
            percent: 100,
            indexed: true,
            ..base
        };
        // Unchanged state never redraws.
        assert!(!BgState::needs_redraw(Some(base), base, BACKGROUND_REFRESH));
        // In-progress indexing redraws are throttled below `BACKGROUND_REFRESH`.
        assert!(!BgState::needs_redraw(Some(base), progress, BACKGROUND_POLL));
        assert!(BgState::needs_redraw(Some(base), progress, BACKGROUND_REFRESH));
        // Indexing completion flushes immediately even after 5 ms.
        assert!(BgState::needs_redraw(Some(base), done, BACKGROUND_POLL));
    }
}
