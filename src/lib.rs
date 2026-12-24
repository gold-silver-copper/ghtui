//! `ghtui`: a keyboard-driven terminal client for GitHub. The binary runs
//! [`main`]; the library is there so fuzz targets can reach its parts.

#[macro_use]
mod words;

/// A result's value, or a return from the function with its error (or
/// with what `answer` makes of it): `?` for a function that returns
/// what it says when something's missing.
macro_rules! or_return {
    ($result:expr) => {
        match $result {
            Ok(value) => value,
            Err(answer) => return answer,
        }
    };
    ($result:expr, $answer:expr) => {
        match $result {
            Ok(value) => value,
            // Through a function, so `answer`'s argument is typed as the error.
            Err(why) => {
                return {
                    fn answer<E, R>(why: E, f: impl FnOnce(E) -> R) -> R {
                        f(why)
                    }
                    answer(why, $answer)
                }
            }
        }
    };
}

// The parts that know nothing of the app: GitHub, diffs, git, storage,
// the theme and drawing.
pub mod api;
pub mod diff;
pub mod git;
pub mod host;
pub mod store;
pub mod theme;
pub mod ui;

mod act;
mod browse;
mod chrome;
mod clone;
mod codeowners;
mod compose;
mod config;
mod create;
mod data;
mod diff_job;
mod diff_screen;
mod discuss;
mod edit;
mod features;
#[cfg(test)]
extern crate self as ghtui;
#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod common;
#[cfg(test)]
mod fixtures;
mod forms;
mod gist;
mod home;
mod join;
mod keymap;
mod manage;
mod nav;
mod notice;
mod peek;
mod picker;
mod release;
mod review;
pub mod route;
mod runtime;
mod security;
#[cfg(test)]
mod sequence_tests;
mod social;
mod state;
mod suggest;
mod tabs;
mod talk;
mod typing;
mod view;
mod watch;
mod work;
mod workflows;
mod yaml;

use crate::route::{Dest, Route, Target, pulls};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::api::GitHub;
use crate::api::model::{PrRef, RepoId};
use crate::store::Store;
use crate::theme::{ColorDepth, Mode, Theme};
use crate::ui::Icons;
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use crate::config::{Config, DepthSetting, ModeSetting};
use crate::data::DataKey;
use crate::diff_job::GitContext;
use crate::diff_screen::DiffOf;
use crate::keymap::Keymap;
use crate::state::{Api, Remote, State};

/// What `mutex` holds, though a panic poisoned it: what the crate keeps
/// behind one is changed by calls that can't leave it half done.
pub(crate) fn lock<T: ?Sized>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Each of `items` once, where it first comes.
pub(crate) fn unique<T: PartialEq>(items: impl IntoIterator<Item = T>) -> Vec<T> {
    items.into_iter().fold(Vec::new(), |mut seen, item| {
        if !seen.contains(&item) {
            seen.push(item);
        }
        seen
    })
}

/// A number this run hasn't given out before, never 0: for IDs and
/// versions that mustn't repeat.
pub(crate) fn fresh() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// How long to wait for the terminal to report its background color.
const BACKGROUND_QUERY_TIMEOUT: Duration = Duration::from_millis(100);

#[derive(Parser)]
#[command(
    version,
    about = "A keyboard-driven terminal client for GitHub",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// What to open: owner/repo, owner/repo#123, @user, a GitHub URL, or
    /// #123 inside a clone. Without it, ghtui opens your home page.
    target: Option<String>,
    /// Config file (default: ~/.config/ghtui/config.toml).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Color scheme; overrides the config file.
    #[arg(long, global = true, value_enum)]
    theme: Option<ModeSetting>,
}

#[derive(Subcommand)]
enum Command {
    /// Open a pull request.
    Pr {
        /// `owner/repo#123`, a pull request URL, or `123` inside a clone.
        target: String,
    },
}

#[expect(
    clippy::print_stderr,
    reason = "errors that end ghtui, before or after the terminal is taken over"
)]
/// Runs ghtui (or, when git asks, its credential helper).
pub fn main() -> std::process::ExitCode {
    // git runs this binary as its GIT_ASKPASS helper for the cache clone.
    if std::env::var_os(crate::git::credentials::ASKPASS_FLAG).is_some() {
        return askpass();
    }
    let started = Instant::now();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("ghtui: cannot start the async runtime: {err}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(run(started));
    // Don't wait on background work (a big diff, a stalled fetch) to exit.
    runtime.shutdown_timeout(Duration::from_millis(100));
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("ghtui: {err:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run(started: Instant) -> Result<()> {
    let cli = Cli::parse();

    let config_path = cli.config.clone().or_else(config::default_config_path);
    let config = match &config_path {
        Some(path) => Config::load(path)?,
        None => Config::default(),
    };
    let host = host::Host::resolve(|k| std::env::var(k).ok(), config.github.host.as_deref())
        .map_err(anyhow::Error::msg)?;
    host::set(host);
    // Token resolution may run `gh` (~40ms); overlap it with the rest of
    // startup.
    let token = std::thread::spawn(move || crate::api::auth::resolve_token(host));

    let keymap = Keymap::with_overrides(&config.keys).map_err(anyhow::Error::msg)?;
    let cache_dir = config::cache_dir().context("cannot determine a cache directory")?;
    let _log_guard = init_logging(&cache_dir);
    tracing::info!(version = env!("CARGO_PKG_VERSION"), %host, "starting");

    let target = match (&cli.command, &cli.target) {
        (Some(Command::Pr { target }), _) => Some(resolve_pr(target).await?),
        (None, Some(target)) => Some(resolve_open(target).await?),
        (None, None) => None,
    };

    let theme = build_theme(&config, cli.theme)?;
    let icons = Icons {
        nerd_font: config.ui.nerd_font,
    };
    let store = Store::open(&cache_dir.join("cache.redb"));

    let (token, source) = token
        .join()
        .map_err(|_| anyhow::anyhow!("token resolution panicked"))??;
    tracing::info!(%source, "authenticated");
    let store = store.for_account(host.name(), &token.fingerprint());
    let reviews = open_reviews().map(|r| r.for_account(store.account().clone()));
    let git = GitContext {
        // Clones are per host: `o/r` here isn't `o/r` on another GitHub.
        cache_root: cache_dir.join(host.name()),
        credentials: git_credentials(&token, source),
        cwd: std::env::current_dir()?,
    };
    let gh = GitHub::new(token, store, host);

    let size = crossterm::terminal::size().unwrap_or((80, 24));
    let mut state = State::new(theme, icons, keymap, size);
    state.density = config.ui.density;
    // Whose pages these are is known before GitHub answers (if it can).
    state.viewer = gh.store().account().login();
    if let Err(err) = &reviews {
        state.problems.insert(
            state::Problem::Drafts,
            format!("Drafts are not being saved: {err}"),
        );
    }
    // Home's sections, shown from the cache at once.
    state.home = home::sections(config.home.as_deref());
    state.config_path = config_path.clone();
    for key in state.home_needs().into_iter().filter(DataKey::cache_first) {
        let cached = data::load::cached(&gh, &key);
        state.data.insert(key, Remote::cached(cached));
    }
    let tabs = gh
        .cached::<Vec<String>>(crate::store::TABS)
        .map(|c| c.value)
        .unwrap_or_default();
    state.restore_tabs(&tabs);
    let mut cmds = match target {
        Some(at) => {
            if let Target::Page(Route::Pulls(pulls::Pr { pr, .. }))
            | Target::Files(DiffOf::Pr(pr)) = &at.target
            {
                let key = DataKey::Pr(pr.clone());
                let cached = data::load::cached(&gh, &key);
                state.data.insert(key, Remote::cached(cached));
            }
            // The home page stays underneath (Esc goes there) and loads
            // when you get there. With tabs reopened, it's a new tab after
            // them.
            state::Cmds::from(state::Cmd::Api(Api::FetchViewer)).and(state.start_at(at))
        }
        None => state.load_visible(true),
    };
    state.visits = gh
        .cached::<Vec<nav::Visit>>(crate::store::VISITS)
        .map(|c| c.value)
        .unwrap_or_default();
    cmds.push(state::Cmd::Timer(state::Timer::Minute, 60_000));
    cmds.extend(state.ensure(crate::data::DataKey::Unread, true));
    state.sync_page();

    install_panic_hook();
    // Never dropped: `Terminal`'s drop prints to stderr when it can't show
    // the cursor, which panics when the terminal is gone.
    // `restore_terminal` shows it instead.
    let mut terminal =
        std::mem::ManuallyDrop::new(init_terminal().context("needs an interactive terminal")?);
    capture_input(true);
    let result = runtime::run(&mut terminal, state, gh, git, reviews, cmds, started).await;
    restore_terminal();
    if let Err(err) = &result {
        tracing::error!("{err:#}");
    }
    result
}

/// Review drafts' home.
fn open_reviews() -> Result<crate::store::Reviews, String> {
    let dir = config::data_dir().ok_or("cannot determine a data directory")?;
    crate::store::Reviews::open(&dir.join("reviews")).map_err(|e| e.to_string())
}

/// How git authenticates for the cache clone: through `gh` when that's
/// where the token came from, otherwise through this binary as askpass.
fn git_credentials(
    token: &crate::api::auth::Token,
    source: crate::api::auth::TokenSource,
) -> crate::git::credentials::Credentials {
    use crate::git::credentials::Credentials;
    match (source, std::env::current_exe()) {
        (crate::api::auth::TokenSource::GhCli, _) => Credentials::GhHelper,
        (_, Ok(program)) => Credentials::AskPass {
            program,
            token: token.expose().to_owned(),
        },
        (_, Err(err)) => {
            tracing::warn!(%err, "cannot locate ghtui for GIT_ASKPASS; using git's own credentials");
            Credentials::Ambient
        }
    }
}

/// `GIT_ASKPASS` mode: answer git's prompt from the environment ghtui set
/// on the git process, then exit.
#[expect(clippy::print_stdout, reason = "git reads the answer from stdout")]
fn askpass() -> std::process::ExitCode {
    use crate::git::credentials::{ASKPASS_TOKEN, askpass_answer};
    let prompt = std::env::args().nth(1).unwrap_or_default();
    match std::env::var(ASKPASS_TOKEN) {
        Ok(token) if !token.is_empty() => {
            println!("{}", askpass_answer(&prompt, &token));
            std::process::ExitCode::SUCCESS
        }
        _ => std::process::ExitCode::FAILURE,
    }
}

/// `owner/repo#N`, a URL, or a bare number resolved against this clone's
/// GitHub remote (`upstream` first, for forks).
async fn resolve_target(target: &str) -> Result<PrRef> {
    if let Some(pr) = PrRef::parse(target) {
        return Ok(pr);
    }
    let Ok(number) = target.trim_start_matches('#').parse::<u64>() else {
        bail!(
            "`{target}` is not a pull request; use owner/repo#123, a PR URL, or a number inside a clone"
        );
    };
    let cwd = std::env::current_dir()?;
    let remotes = crate::git::remotes(&cwd).await?;
    let repo = crate::git::infer_github_repo(&remotes).with_context(|| {
        format!(
            "not inside a clone with a {} remote; use owner/repo#123",
            host::current()
        )
    })?;
    Ok(PrRef {
        repo: RepoId::new(repo.owner, repo.name),
        number,
    })
}

/// The pull request `ghtui pr` opens: at the tab and spot its URL names
/// (Files changed for `/files`), else its conversation.
async fn resolve_pr(target: &str) -> Result<Dest> {
    let dest = Dest::from_url(target);
    match dest.target {
        Target::Page(Route::Pulls(pulls::Pr { .. })) | Target::Files(DiffOf::Pr(_)) => Ok(dest),
        _ => Ok(Target::Page(Route::pr(resolve_target(target).await?)).into()),
    }
}

/// The page to open from the command line.
async fn resolve_open(target: &str) -> Result<Dest> {
    let number = target.trim_start_matches('#');
    if !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()) {
        let pr = resolve_target(number).await?;
        return Ok(Target::Page(Route::issue(pr.repo, pr.number)).into());
    }
    let shown = route::parse_input(target, None)
        .filter(|dest| !matches!(dest.target, route::Target::External(_)));
    shown.with_context(|| {
        format!(
            "can't open `{target}`; use owner/repo, owner/repo#123, @user, or a {} URL",
            host::current()
        )
    })
}

fn build_theme(config: &Config, cli_mode: Option<ModeSetting>) -> Result<Theme> {
    let seed = config.seed()?;
    let depth = match config.theme.color_depth {
        DepthSetting::Auto => crate::theme::detect_color_depth(|k| std::env::var(k).ok()),
        DepthSetting::TrueColor => ColorDepth::TrueColor,
        DepthSetting::Ansi256 => ColorDepth::Ansi256,
    };
    let mode = match cli_mode.unwrap_or(config.theme.mode) {
        ModeSetting::Light => Mode::Light,
        ModeSetting::Dark => Mode::Dark,
        // Must happen before the alternate screen and raw mode.
        ModeSetting::Auto => crate::theme::detect_background(BACKGROUND_QUERY_TIMEOUT)
            .map_or(Mode::Dark, crate::theme::mode_for_background),
    };
    tracing::info!(?mode, ?depth, %seed, "theme");
    Ok(Theme::new(seed, mode, depth))
}

/// Logs to `<cache>/ghtui.log`, never to the terminal. Level from
/// `GHTUI_LOG` (default `info`).
fn init_logging(
    cache_dir: &std::path::Path,
) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::EnvFilter;
    std::fs::create_dir_all(cache_dir).ok()?;
    let appender = tracing_appender::rolling::never(cache_dir, "ghtui.log");
    let (writer, guard) = tracing_appender::non_blocking(appender);
    let filter = EnvFilter::try_from_env("GHTUI_LOG")
        .unwrap_or_else(|_| EnvFilter::new("info,hyper=warn,hyper_util=warn,reqwest=warn"));
    tracing_subscriber::fmt()
        .with_writer(writer)
        .with_ansi(false)
        .with_env_filter(filter)
        .try_init()
        .ok()?;
    Some(guard)
}

/// Clicks, the wheel, pastes (as one piece of text, not keys) and focus
/// go to ghtui while it runs.
pub fn capture_input(on: bool) {
    use crossterm::event::{
        DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableFocusChange, EnableMouseCapture,
    };
    let mut out = std::io::stdout();
    let result = if on {
        crossterm::execute!(
            out,
            EnableMouseCapture,
            EnableBracketedPaste,
            EnableFocusChange
        )
    } else {
        crossterm::execute!(
            out,
            DisableMouseCapture,
            DisableBracketedPaste,
            DisableFocusChange
        )
    };
    if let Err(err) = result {
        tracing::warn!(%err, "capturing input");
    }
}

/// Leaves raw mode, the alternate screen and input capture, and shows
/// the cursor. Failures are logged, never printed: when the terminal is gone
/// (a closed pane sends SIGHUP), printing to it panics.
pub fn restore_terminal() {
    use crossterm::ExecutableCommand;
    capture_input(false);
    let result = std::io::stdout()
        .execute(crossterm::cursor::Show)
        .map(drop)
        .and_then(|()| ratatui::try_restore());
    if let Err(err) = result {
        tracing::warn!(%err, "restoring the terminal");
    }
}

/// Raw mode and the alternate screen, like `ratatui::init` but without its
/// panic hook (see [`install_panic_hook`]).
fn init_terminal() -> std::io::Result<ratatui::DefaultTerminal> {
    use crossterm::ExecutableCommand;
    crossterm::terminal::enable_raw_mode()?;
    let result = std::io::stdout()
        .execute(crossterm::terminal::EnterAlternateScreen)
        .and_then(|_| {
            ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(std::io::stdout()))
        });
    if result.is_err() {
        restore_terminal();
    }
    result
}

/// Logs every panic. Only a panic on the main thread (the UI loop) ends
/// ghtui, so only that one restores the terminal and prints. Background
/// tasks catch their own panics (`runtime::spawn_guarded`) and keep the
/// session running; printing those would scribble over the screen.
fn install_panic_hook() {
    let main = std::thread::current().id();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        if std::thread::current().id() == main {
            restore_terminal();
            previous(info);
        }
    }));
}
