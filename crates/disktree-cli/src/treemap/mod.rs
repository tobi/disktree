//! A terminal view over the disktree core.

mod app;
mod render;
mod theme;
#[cfg(windows)]
mod windows_console;

use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, IsTerminal as _, Write as _};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use crossterm::event::{self, Event, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
    enable_raw_mode,
};
use disktree_core::scan::ScanOptions;
use disktree_core::space::volume_root_for;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use self::app::{App, canonicalize_path};
use self::theme::{ThemeChoice, ThemeState};

// Keep stdout free for the reviewed agent prompt, even when it is redirected.
#[cfg(windows)]
const TTY_OUTPUT: &str = "CONOUT$";
#[cfg(not(windows))]
const TTY_OUTPUT: &str = "/dev/tty";

struct TerminalSession {
    tty: File,
}

impl TerminalSession {
    fn enter() -> Result<Self> {
        let mut tty = OpenOptions::new()
            .write(true)
            .open(TTY_OUTPUT)
            .with_context(|| format!("open terminal output {TTY_OUTPUT}"))?;
        enable_raw_mode().context("enable terminal raw mode")?;
        if let Err(error) = execute!(tty, EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(error.into());
        }
        Ok(Self { tty })
    }

    fn writer(&self) -> io::Result<File> {
        self.tty.try_clone()
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = execute!(self.tty, LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}

pub fn run(args: &Args) -> Result<()> {
    let root = match &args.path {
        Some(path) => path.clone(),
        None => std::env::home_dir().context("cannot find home directory")?,
    };
    let root = canonicalize_path(&root)
        .with_context(|| format!("cannot access {}", root.display()))?;
    let root = if args.disk {
        volume_root_for(&root).context("cannot find volume root")?
    } else {
        root
    };
    if !root.is_dir() {
        bail!("{} is not a directory", root.display());
    }
    let options = ScanOptions {
        apparent_size: args.apparent_size,
        include_hidden: !args.no_hidden,
        follow_links: args.follow_links,
        ..ScanOptions::default()
    };
    if !io::stdin().is_terminal() {
        bail!("disktree-cli treemap needs an interactive terminal for input");
    }
    #[cfg(windows)]
    let _code_pages = windows_console::Utf8Console::enter()
        .context("enable UTF-8 in the Windows console")?;
    let mut app = App::new(root, options);
    let mut theme = ThemeState::new(args.theme);
    let stdout_prompt = {
        let session = TerminalSession::enter()?;
        // A full mosaic produces many small ANSI writes. Buffering them keeps
        // classic Windows consoles from visibly painting one row at a time.
        let output = BufWriter::with_capacity(256 * 1024, session.writer()?);
        let mut terminal = Terminal::new(CrosstermBackend::new(output))?;
        let size = terminal.size()?;
        app.set_viewport(size.width, size.height);
        // Compact maps begin with two levels; the depth keys can reveal more.
        if size.width < 120 {
            app.view_depth = 2;
        }
        let mut dirty = true;
        let mut drew_first_frame = false;
        // Fast scans can finish before the first frame. Give them a short
        // window so the console paints the mosaic only once at startup.
        let first_frame_by = Instant::now() + Duration::from_millis(180);
        while !app.quit {
            dirty |= app.tick();
            dirty |= theme.tick();
            if dirty
                && (drew_first_frame
                    || app.scan.is_none()
                    || Instant::now() >= first_frame_by)
            {
                terminal
                    .draw(|frame| render::draw(frame, &app, theme.palette()))?;
                dirty = false;
                drew_first_frame = true;
            }
            if event::poll(Duration::from_millis(100))? {
                match event::read()? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        app.handle_key(key);
                        dirty = true;
                    }
                    Event::Resize(width, height) => {
                        terminal.clear()?;
                        app.set_viewport(width, height);
                        dirty = true;
                    }
                    _ => {}
                }
            }
        }
        app.stdout_prompt.take()
    };
    if let Some(prompt) = stdout_prompt {
        print!("{prompt}");
        io::stdout().flush()?;
    }
    Ok(())
}

#[derive(Clone, Debug, clap::Args)]
pub struct Args {
    /// Directory to inspect (defaults to the home directory).
    path: Option<PathBuf>,
    /// Scan the volume containing the selected directory.
    #[arg(long)]
    disk: bool,
    /// Show apparent file length instead of allocated blocks.
    #[arg(short = 'a', long)]
    apparent_size: bool,
    /// Start with hidden entries excluded from the view.
    #[arg(short = 'H', long)]
    no_hidden: bool,
    /// Follow symbolic links while walking.
    #[arg(short = 'l', long)]
    follow_links: bool,
    /// Override automatic Omarchy or system colors.
    #[arg(long, value_enum, default_value = "auto")]
    theme: ThemeChoice,
}
