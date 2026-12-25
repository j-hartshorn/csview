use std::io::stdout;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use arboard::Clipboard;
use clap::Parser;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste};
use ratatui::crossterm::execute;

use csview::app::App;
use csview::keys;
use csview::source::Source;
use csview::table::Table;
use csview::ui::View;

const BACKGROUND_REFRESH: Duration = Duration::from_millis(30);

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
    let mut app = App::new(
        Table::new(source),
        Some(path),
        !args.no_header,
        Clipboard::new().ok(),
    );

    app.message = Some("Press ? for keys".into());

    ratatui::run(|terminal| {
        execute!(stdout(), EnableBracketedPaste)?;
        let result = event_loop(terminal, app);
        execute!(stdout(), DisableBracketedPaste)?;
        result
    })
}

fn event_loop(terminal: &mut DefaultTerminal, app: App) -> Result<()> {
    let mut open = vec![(app, View::default())];
    while let Some((app, view)) = open.last_mut() {
        let busy = app.is_searching() || app.is_querying() || !app.table.source().is_indexed();
        let wait = if app.is_searching() {
            Duration::ZERO
        } else {
            BACKGROUND_REFRESH
        };
        terminal.draw(|frame| view.draw(frame, app))?;
        if !busy || event::poll(wait)? {
            app.handle(&event::read()?);
        }
        app.continue_search();
        if app.should_quit {
            let closed = open.pop();
            if let (Some((mut closed, _)), Some((parent, _))) = (closed, open.last_mut()) {
                parent.take_clipboard(&mut closed);
            }
        } else if let Some(result) = app.take_query_result() {
            open.push((result, View::default()));
        }
    }
    Ok(())
}
