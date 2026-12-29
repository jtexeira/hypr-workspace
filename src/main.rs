//! The command line: reads the arguments, wires the threads up and prints.

use std::ffi::OsString;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use workspace_rs::config::{self, Config, Settings};
use workspace_rs::control::{self, InstanceLock, Turn};
use workspace_rs::daemon::{Daemon, Reason, RunResult};
use workspace_rs::events::{DaemonEvent, Shared};
use workspace_rs::model::Snapshot;
use workspace_rs::notify::DesktopNotifier;
use workspace_rs::output::OutputHandle;
use workspace_rs::workspace::hyprland::{spawn_events, Hyprland};
use workspace_rs::workspace::WorkspaceBackend;
use workspace_rs::{lid, output, save, status};

const USAGE: &str = "\
Usage: workspace-rs [-v] <command>

Commands:
  daemon        Run the daemon
  check [path]  Validate the configuration
  status        Show monitors, the matched group and placement
                (empties the list `hyprctl configerrors` reports)
  apply         Apply the matched group now
  save <name>   Print a group for the current monitors

Options:
  -v, --verbose  Log debug messages (RUST_LOG, if set, wins)
  -h, --help     Show this help
";

/// How long a standalone `apply` stays connected after its run. A rule change
/// makes Hyprland re-evaluate its monitor rules a little later, and that must
/// still find this client's layout (findings, spike 5).
const SETTLE: Duration = Duration::from_millis(500);
/// The shortest pause before a standalone `apply` tries again.
const MIN_PAUSE: Duration = Duration::from_millis(100);

#[derive(Debug, PartialEq)]
enum Command {
    Help,
    Daemon,
    Check(Option<PathBuf>),
    Status,
    Apply,
    Save(String),
}

fn main() -> ExitCode {
    let (command, verbose) = match parse_args(std::env::args_os().skip(1)) {
        Ok(parsed) => parsed,
        Err(problem) => {
            complain(&format!("{problem}\n{}", USAGE.trim_end()));
            return ExitCode::from(2);
        }
    };
    let level = if verbose { "debug" } else { "info" };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(level)).init();

    let done = match command {
        Command::Help => print(USAGE),
        Command::Daemon => daemon(),
        Command::Check(path) => check(&path.unwrap_or_else(config::default_path)),
        Command::Status => show_status(),
        Command::Apply => apply(),
        Command::Save(name) => print_group(&name),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            complain(&format!("{e:#}"));
            ExitCode::FAILURE
        }
    }
}

fn parse_args(args: impl Iterator<Item = OsString>) -> Result<(Command, bool), String> {
    let mut verbose = false;
    let mut words = Vec::new();
    for arg in args {
        match arg.to_str() {
            Some("-v" | "--verbose") => verbose = true,
            Some("-h" | "--help") => return Ok((Command::Help, verbose)),
            Some(option) if option.starts_with('-') => {
                return Err(format!("unknown option {option:?}"))
            }
            _ => words.push(arg),
        }
    }
    let mut words = words.into_iter();
    let name = words.next().ok_or("a command is needed")?;
    let command = match name.to_str() {
        Some("help") => Command::Help,
        Some("daemon") => Command::Daemon,
        Some("check") => Command::Check(words.next().map(PathBuf::from)),
        Some("status") => Command::Status,
        Some("apply") => Command::Apply,
        Some("save") => {
            let group = words.next().ok_or("save needs a name for the group")?;
            let group = group.into_string();
            Command::Save(group.map_err(|g| format!("the name {g:?} is not valid UTF-8"))?)
        }
        _ => return Err(format!("unknown command {name:?}")),
    };
    match words.next() {
        Some(extra) => Err(format!("unexpected argument {extra:?}")),
        None => Ok((command, verbose)),
    }
}

/// Writes to stdout. A reader that has seen enough (`| head`) is no error.
fn print(text: &str) -> Result<()> {
    let mut out = io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => Err(e).context("writing the output"),
        _ => Ok(()),
    }
}

/// Writes to stderr. Unlike `eprintln!`, does not panic when it is closed.
/// Monitor names can be in the text, and must not control the terminal.
fn complain(text: &str) {
    let lines: Vec<String> = text.split('\n').map(status::clean).collect();
    let text = lines.join("\n");
    let _ = writeln!(io::stderr(), "workspace-rs: {text}");
}

fn check(path: &Path) -> Result<()> {
    load(path)?;
    print("ok\n")
}

/// The config, or an error with one line per problem.
fn load(path: &Path) -> Result<Config> {
    config::load(path).map_err(|errors| {
        let lines: Vec<String> = errors.iter().map(|e| e.to_string()).collect();
        anyhow::anyhow!("the config cannot be used\n{}", lines.join("\n"))
    })
}

/// `None` when there is no config file.
fn load_if_there(path: &Path) -> Result<Option<Config>> {
    match std::fs::metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        _ => load(path).map(Some),
    }
}

/// Where the lock and the control socket are.
fn runtime_dir() -> Result<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_default());
    ensure!(
        dir.is_absolute(),
        "XDG_RUNTIME_DIR is not set to an absolute path"
    );
    Ok(dir)
}

fn daemon() -> Result<()> {
    // First: until then a SIGHUP ends the process. A caught signal waits until
    // its thread runs, so the ones that stop the daemon are caught only after
    // the config is read: that can block, and there is nothing to clean up yet.
    let signals = Signals::new([SIGHUP]).context("catching signals")?;
    let path = config::default_path();
    let cfg = load(&path)?;
    for signal in [SIGINT, SIGTERM] {
        signals.add_signal(signal).context("catching signals")?;
    }
    let dir = runtime_dir()?;
    let Some(lock) = lock(&dir)? else {
        bail!("workspace-rs is already running (the daemon, or an `apply`)");
    };
    let lock = Arc::new(lock);
    let (tx, rx) = mpsc::channel();
    control::serve(&dir, &lock, tx.clone())?;
    let ended = handle_signals(signals, &dir, &lock, tx.clone())
        .and_then(|()| run_daemon(cfg, &path, tx, rx));
    if let Err(e) = control::remove_socket(&dir, &lock) {
        log::warn!("removing the control socket: {e}");
    }
    ended
}

fn lock(dir: &Path) -> Result<Option<InstanceLock>> {
    InstanceLock::try_acquire(dir).with_context(|| format!("locking in {}", dir.display()))
}

/// Starts every thread and runs the loop. Returns only with an error: the
/// daemon's clean end is a signal.
fn run_daemon(
    cfg: Config,
    path: &Path,
    tx: Sender<DaemonEvent>,
    rx: Receiver<DaemonEvent>,
) -> Result<()> {
    let shared = Shared::default();
    let hypr = Hyprland::from_env()?;
    // First, so that no reload is missed.
    spawn_events(hypr.event_socket(), shared.clone(), tx.clone())?;
    let mut daemon = connect(cfg, hypr, shared, tx)?;
    daemon.run_loop(rx, path)?;
    bail!("the daemon loop ended")
}

/// Connects to everything a run needs. The lid state is known afterwards.
fn connect(
    cfg: Config,
    hypr: Hyprland,
    shared: Shared,
    tx: Sender<DaemonEvent>,
) -> Result<Daemon<OutputHandle, Hyprland, DesktopNotifier>> {
    let screens = Hyprland::from_env()?;
    let redraw = Box::new(move || draw(&screens));
    let outputs = output::spawn(
        shared.clone(),
        tx.clone(),
        redraw,
        verify_timeout(&cfg.settings),
    )
    .context("connecting to the output manager")?;
    lid::spawn(shared.clone(), tx)?;
    Ok(Daemon::new(
        cfg,
        outputs,
        hypr,
        DesktopNotifier::default(),
        shared,
    ))
}

/// Has Hyprland draw a frame, because it takes over monitor changes only then.
/// It draws by itself too when something on the screens changes, so an error
/// here does not have to matter.
fn draw(hypr: &Hyprland) {
    if let Err(e) = hypr.redraw() {
        log::warn!("Hyprland was not asked to draw: {e:#}");
    }
}

/// SIGHUP reloads the config. SIGTERM and SIGINT end the process with 0 at
/// once, whatever the loop is doing.
fn handle_signals(
    mut signals: Signals,
    dir: &Path,
    lock: &Arc<InstanceLock>,
    tx: Sender<DaemonEvent>,
) -> Result<()> {
    let (dir, lock) = (dir.to_path_buf(), Arc::clone(lock));
    thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            for signal in signals.forever() {
                if signal == SIGHUP {
                    let _ = tx.send(DaemonEvent::Sighup);
                    continue;
                }
                // Nothing is logged here: whoever reads the log may be stuck,
                // and then another thread is stuck writing to it.
                let _ = control::remove_socket(&dir, &lock);
                std::process::exit(0);
            }
        })
        .context("starting the signal thread")?;
    Ok(())
}

fn apply() -> Result<()> {
    let dir = runtime_dir()?;
    match control::take_turn(&dir).context("asking the daemon")? {
        Some(Turn::Daemon(result)) => {
            result.map_err(anyhow::Error::msg)?;
            print("applied by the daemon\n")
        }
        Some(Turn::Alone(_lock)) => apply_alone(),
        None => bail!("another workspace-rs instance holds the lock"),
    }
}

/// The caller holds the instance lock.
fn apply_alone() -> Result<()> {
    let cfg = load(&config::default_path())?;
    let pause = Duration::from_millis(cfg.settings.debounce_ms).max(MIN_PAUSE);
    let hypr = Hyprland::from_env()?;
    let (tx, rx) = mpsc::channel();
    let mut daemon = connect(cfg, hypr, Shared::default(), tx)?;
    daemon.stays = false;
    let done = run_until_done(|| daemon.run_once(Reason::Explicit), &rx, pause);
    draw(&Hyprland::from_env()?);
    thread::sleep(SETTLE);
    drop(daemon);
    done?;
    print(
        "applied, but no daemon is running: the layout lasts only until Hyprland next \
         evaluates its monitor rules, for example on a reload\n",
    )
}

/// Repeats a run that was abandoned because the monitors changed, once and
/// after a pause for them to settle. A run that is incomplete or matches no
/// group is an error.
fn run_until_done(
    mut run: impl FnMut() -> Result<RunResult>,
    events: &Receiver<DaemonEvent>,
    pause: Duration,
) -> Result<()> {
    for last in [false, true] {
        match run()? {
            RunResult::Done => return Ok(()),
            RunResult::Incomplete(why) | RunResult::NoGroup(why) => bail!(why),
            RunResult::Abandoned => {}
        }
        for event in events.try_iter() {
            if let DaemonEvent::Fatal(why) = event {
                bail!(why);
            }
        }
        if !last {
            thread::sleep(pause);
        }
    }
    bail!("the monitors keep changing or cannot be read; try again")
}

fn verify_timeout(settings: &Settings) -> Duration {
    Duration::from_millis(settings.verify_timeout_ms)
}

/// The monitors and whether the lid is closed. Changes nothing.
fn read_outputs(cfg: Option<&Config>) -> Result<(Snapshot, bool)> {
    let settings = cfg.map_or_else(Settings::default, |c| c.settings);
    let snap = output::read_heads(verify_timeout(&settings)).context("reading the monitors")?;
    let shared = Shared::default();
    // Its events have nobody to go to.
    lid::spawn(shared.clone(), mpsc::channel().0)?;
    Ok((snap, shared.lid_closed()))
}

fn print_group(name: &str) -> Result<()> {
    let path = config::default_path();
    let found = load_if_there(&path)?;
    // `save x > config.toml` finds the empty file the shell has just made.
    let empty = std::fs::read_to_string(&path).is_ok_and(|text| text.trim().is_empty());
    let (snap, lid_closed) = read_outputs(found.as_ref())?;
    let ws = Hyprland::from_env()?.workspace_state()?;
    let cfg = found.clone().unwrap_or_else(|| Config {
        monitors: Default::default(),
        groups: Vec::new(),
        settings: Settings::default(),
    });
    let group = save::capture(&cfg, &snap, lid_closed, &ws, name).map_err(anyhow::Error::msg)?;
    for warning in &group.warnings {
        complain(&format!("warning: {warning}"));
    }
    print(&match found {
        Some(_) if !empty => group.additions(),
        _ => group.new_file(),
    })
}

/// Prints whatever can be read, and fails if something could not be.
fn show_status() -> Result<()> {
    let mut problems = Vec::new();
    let path = config::default_path();
    let (cfg, note) = match load_if_there(&path) {
        Ok(Some(cfg)) => (Some(cfg), ""),
        Ok(None) => (None, " (there is no such file)"),
        Err(e) => {
            problems.push(e);
            (None, " (cannot be used)")
        }
    };
    print(&format!("Config: {}{note}\n", path.display()))?;

    let outputs = keep(read_outputs(cfg.as_ref()), &mut problems);
    let hypr = keep(Hyprland::from_env(), &mut problems);
    let ws = hypr.as_ref().map(|h| h.workspace_state());
    let ws = ws.and_then(|ws| keep(ws, &mut problems));
    if let Some((snap, lid_closed)) = outputs {
        print(&status::heads(&snap, lid_closed))?;
        if let Some(cfg) = &cfg {
            print(&status::plan(cfg, &snap, lid_closed, ws.as_ref()))?;
        }
    }
    if let Some(hypr) = hypr {
        // In this order: the second read empties the list the first one gives.
        let errors = keep(hypr.config_errors(), &mut problems);
        let rules = keep(hypr.owned_rules(), &mut problems);
        print(&rules.map_or(String::new(), |r| status::rules(&r)))?;
        print(&errors.map_or(String::new(), |e| status::config_errors(&e)))?;
    }

    let problems: Vec<String> = problems.iter().map(|e| format!("{e:#}")).collect();
    ensure!(problems.is_empty(), problems.join("\n"));
    Ok(())
}

/// The value, or `None` with the error added to `problems`.
fn keep<T>(result: Result<T>, problems: &mut Vec<anyhow::Error>) -> Option<T> {
    result.map_err(|e| problems.push(e)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    fn parse(args: &[&str]) -> Result<(Command, bool), String> {
        parse_args(args.iter().map(OsString::from))
    }

    #[test]
    fn commands_parse() {
        for (args, command) in [
            (&["daemon"][..], Command::Daemon),
            (&["check"], Command::Check(None)),
            (&["check", "a b"], Command::Check(Some("a b".into()))),
            (&["status"], Command::Status),
            (&["apply"], Command::Apply),
            (&["save", "desk 4"], Command::Save("desk 4".into())),
            (&["help"], Command::Help),
            (&["save", "--help"], Command::Help),
        ] {
            assert_eq!(parse(args), Ok((command, false)), "{args:?}");
        }
        assert_eq!(parse(&["-v", "status"]), Ok((Command::Status, true)));
        assert_eq!(parse(&["status", "--verbose"]), Ok((Command::Status, true)));
    }

    #[test]
    fn usage_errors() {
        for args in [
            &[][..],
            &["-v"],
            &["frob"],
            &["save"],
            &["save", "a", "b"],
            &["apply", "now"],
            &["check", "a", "b"],
            &["daemon", "--fork"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn arguments_need_not_be_utf8() {
        let odd = || OsString::from_vec(vec![0xff]);
        let parse = |args: Vec<OsString>| parse_args(args.into_iter());
        assert!(parse(vec![odd()]).is_err());
        assert!(parse(vec!["save".into(), odd()]).is_err());
        let check = parse(vec!["check".into(), odd()]).unwrap().0;
        assert_eq!(check, Command::Check(Some(odd().into())));
    }

    #[test]
    fn only_an_abandoned_run_is_repeated() {
        let (tx, rx) = mpsc::channel();
        let run = |results: Vec<RunResult>| {
            let mut results = results.into_iter();
            let done = run_until_done(|| results.next().context("ran"), &rx, Duration::ZERO);
            (done.map_err(|e| e.to_string()), results.count())
        };
        use RunResult::{Abandoned, Done, Incomplete, NoGroup};
        assert_eq!(run(vec![Done, Done]), (Ok(()), 1));
        assert_eq!(run(vec![]).0, Err("ran".to_string()));
        let unknown = run(vec![NoGroup("no group".into()), Done]);
        assert_eq!(unknown, (Err("no group".to_string()), 1));
        let refused = run(vec![Incomplete("refused".into()), Done]);
        assert_eq!(refused, (Err("refused".to_string()), 1));
        tx.send(DaemonEvent::Topology).unwrap();
        assert_eq!(run(vec![Abandoned, Done]), (Ok(()), 0));
        let (gave_up, left) = run(vec![Abandoned, Abandoned, Done]);
        assert!(gave_up.is_err());
        assert_eq!(left, 1);
        // A lost connection does not come back.
        tx.send(DaemonEvent::Fatal("lost".into())).unwrap();
        assert_eq!(run(vec![Abandoned, Done]), (Err("lost".to_string()), 1));
    }
}
