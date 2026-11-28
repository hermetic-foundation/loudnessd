// SPDX-License-Identifier: AGPL-3.0-or-later

mod graph;
mod history;
mod poll;
mod ui;

#[cfg(test)]
mod tests;

use std::{
    io::{self, IsTerminal, Stdout},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crossterm::{
    cursor::Show,
    event::{self, Event, KeyEventKind},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{Terminal, backend::CrosstermBackend};
use signal_hook::{
    SigId,
    consts::{SIGHUP, SIGINT, SIGTERM},
    flag, low_level,
};

pub(super) fn run() -> io::Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other(
            "loudnessd inspect requires an interactive terminal",
        ));
    }
    let signals = Signals::register()?;
    let origin = Instant::now();
    let polls = poll::Polls::start(origin)?;
    let session = TerminalSession::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut ui = ui::Ui::default();
    while !signals.stop.load(Ordering::Relaxed) {
        ui.graph(polls.graph());
        for poll in polls.status.try_iter().take(16) {
            ui.status(poll);
        }
        terminal.draw(|frame| ui.draw(frame, origin.elapsed()))?;
        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
            && key.kind != KeyEventKind::Release
            && ui.key(key, origin.elapsed())
        {
            break;
        }
    }
    drop(terminal);
    drop(session);
    Ok(())
}

struct TerminalSession(Stdout);

impl TerminalSession {
    fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let mut session = Self(io::stdout());
        execute!(session.0, EnterAlternateScreen)?;
        Ok(session)
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = execute!(self.0, LeaveAlternateScreen, Show);
        let _ = terminal::disable_raw_mode();
    }
}

#[derive(Default)]
struct Signals {
    stop: Arc<AtomicBool>,
    registered: Vec<SigId>,
}

impl Signals {
    fn register() -> io::Result<Self> {
        let mut signals = Self::default();
        for signal in [SIGINT, SIGTERM, SIGHUP] {
            signals
                .registered
                .push(flag::register(signal, Arc::clone(&signals.stop))?);
        }
        Ok(signals)
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        for &signal in &self.registered {
            low_level::unregister(signal);
        }
    }
}
