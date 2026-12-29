//! The binary against a fake compositor, a fake Hyprland and no message bus.
//!
//! Nothing here can reach the user's session: every process starts with an
//! empty environment, and each variable it is given points into a temporary
//! directory (see [`Session::command`]).

use std::fs;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, Once};
use std::thread;
use std::time::{Duration, Instant};

use signal_hook::{consts::SIGINT, flag::register_conditional_default};
use tempfile::TempDir;
use workspace_rs::control::InstanceLock;
use workspace_rs::workspace::lua::disable_script;

/// What `fake.rs` expects next to it.
mod client {
    pub type Connect =
        std::sync::Arc<dyn Fn() -> anyhow::Result<wayland_client::Connection> + Send + Sync>;
}
#[allow(dead_code)]
#[path = "../src/output/fake.rs"]
mod fake;

#[allow(dead_code)]
#[path = "../src/notify/test_bus.rs"]
mod test_bus;

use fake::{eventually, head, Asked, Fake, FakeHead, OnApply};
use test_bus::TestBus;

/// Leaves room for a starved machine.
const LONG: Duration = Duration::from_secs(60);

/// DP-2 belongs at 1920 and is at 100 when a session starts.
const CONFIG: &str = r#"[monitors]
left = "Make Model of DP-1"
right = { regex = 'Make Model of DP-.' }

[[group]]
name = "desk"
  [[group.output]]
  monitor = "left"
  position = [0, 0]
  workspaces = [1]
  [[group.output]]
  monitor = "right"
  position = [1920, 0]
  workspaces = [2]

[settings]
debounce_ms = 50
"#;

struct Session {
    dir: TempDir,
    wayland: Fake,
    /// Everything sent to Hyprland's command socket, and when.
    requests: Arc<Mutex<Vec<(Instant, String)>>>,
    /// `eval` requests that came while nobody had the instance lock.
    unlocked: Arc<AtomicUsize>,
    /// For `DBUS_SYSTEM_BUS_ADDRESS`. By default there is no such bus.
    system_bus: String,
    /// The open connections to Hyprland's event socket.
    events: Arc<Mutex<Vec<UnixStream>>>,
}

impl Session {
    fn new() -> Self {
        Session::with_heads(vec![head("DP-1", 0), head("DP-2", 100)])
    }

    fn with_heads(heads: Vec<FakeHead>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let hypr = dir.path().join("hypr/fake");
        fs::create_dir_all(&hypr).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let commands = UnixListener::bind(hypr.join(".socket.sock")).unwrap();
        let log = requests.clone();
        let wayland = Fake::start(heads);
        let screens = wayland.clone();
        let unlocked = Arc::new(AtomicUsize::new(0));
        let (count, runtime) = (unlocked.clone(), dir.path().to_path_buf());
        thread::spawn(move || {
            for conn in commands.incoming() {
                let mut conn = conn.unwrap();
                let mut buf = vec![0; 1 << 16];
                let n = conn.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8(buf[..n].to_vec()).unwrap();
                let at = Instant::now();
                // While the client waits for the answer. Only who has the lock
                // may send this, so taking it for a moment disturbs nobody.
                if request.starts_with("eval ")
                    && InstanceLock::try_acquire(&runtime).unwrap().is_some()
                {
                    count.fetch_add(1, Ordering::SeqCst);
                }
                log.lock().unwrap().push((at, request.clone()));
                if request.starts_with("r/") {
                    screens.redraw();
                }
                let _ = conn.write_all(hyprland_reply(&request).as_bytes());
            }
        });
        let events = Arc::new(Mutex::new(Vec::new()));
        let listener = UnixListener::bind(hypr.join(".socket2.sock")).unwrap();
        let open = events.clone();
        thread::spawn(move || {
            for conn in listener.incoming() {
                open.lock().unwrap().push(conn.unwrap());
            }
        });
        Session {
            system_bus: format!("unix:path={}/no-bus", dir.path().display()),
            dir,
            wayland,
            requests,
            unlocked,
            events,
        }
    }

    fn with_config(text: &str) -> Self {
        Session::new().config_text(text)
    }

    fn config_text(self, text: &str) -> Self {
        fs::create_dir_all(self.dir.path().join("workspace-rs")).unwrap();
        fs::write(self.config(), text).unwrap();
        self
    }

    fn config(&self) -> PathBuf {
        self.dir.path().join("workspace-rs/config.toml")
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("workspace-rs.sock")
    }

    fn command(&self, args: &[&str]) -> Command {
        children_get_the_default_sigint();
        let dir = self.dir.path();
        let no_bus = format!("unix:path={}/no-bus", dir.display());
        let mut c = Command::new(env!("CARGO_BIN_EXE_workspace-rs"));
        c.args(args)
            .env_clear()
            .env("HOME", dir)
            .env("XDG_CONFIG_HOME", dir)
            .env("XDG_RUNTIME_DIR", dir)
            .env("HYPRLAND_INSTANCE_SIGNATURE", "fake")
            .env("WAYLAND_DISPLAY", self.wayland.path())
            .env("DBUS_SESSION_BUS_ADDRESS", &no_bus)
            .env("DBUS_SYSTEM_BUS_ADDRESS", &self.system_bus)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    }

    fn run(&self, args: &[&str]) -> Ended {
        finish(self.command(args).spawn().unwrap())
    }

    /// Starts the daemon and waits until it listens.
    fn start_daemon(&self) -> Child {
        self.start_daemon_as(self.command(&["daemon"]))
    }

    fn start_daemon_as(&self, mut command: Command) -> Child {
        let mut child = command.spawn().unwrap();
        // Before that, `apply` could take the lock itself.
        let deadline = Instant::now() + LONG;
        while !self.socket().exists() {
            if child.try_wait().unwrap().is_some() || Instant::now() > deadline {
                let _ = child.kill();
                panic!("no control socket: {:?}", finish(child));
            }
            thread::sleep(Duration::from_millis(5));
        }
        child
    }

    /// Starts the daemon and waits until its first run is over.
    fn daemon(&self) -> Child {
        let mut child = self.start_daemon();
        let asked = self.run(&["apply"]);
        if asked.code != Some(0) {
            let _ = child.kill();
            panic!("{asked:?}\n{:?}", finish(child));
        }
        assert_eq!(asked.stdout, "applied by the daemon\n");
        child
    }

    fn position(&self, name: &str) -> (i32, i32) {
        let heads = self.wayland.heads();
        heads.iter().find(|h| h.name == name).unwrap().position
    }

    fn sent(&self, prefix: &str) -> usize {
        let requests = self.requests.lock().unwrap();
        requests.iter().filter(|r| r.1.starts_with(prefix)).count()
    }
}

/// A background job of a script ignores SIGINT, and its children inherit that.
/// But exec resets a signal that is caught. So this catches it, and does here
/// what the default action does.
fn children_get_the_default_sigint() {
    static CAUGHT: Once = Once::new();
    CAUGHT.call_once(|| {
        register_conditional_default(SIGINT, Arc::new(AtomicBool::new(true))).unwrap();
    });
}

/// Both monitors, workspace 1 where it belongs and 2 on the wrong one.
fn hyprland_reply(request: &str) -> String {
    let monitor = |name: &str, workspace: i32| {
        format!(
            r#"{{"name":"{name}","make":"Make","model":"Model of {name}","serial":"","disabled":false,"focused":{},"activeWorkspace":{{"id":{workspace},"name":"{workspace}"}}}}"#,
            name == "DP-1"
        )
    };
    match request {
        "j/monitors" => format!("[{},{}]", monitor("DP-1", 1), monitor("DP-2", 7)),
        "j/workspaces" => r#"[{"id":1,"monitor":"DP-1"},{"id":2,"monitor":"DP-1"},{"id":7,"monitor":"DP-2"},{"monitor":"DP-2","name":"special"}]"#.into(),
        "j/configerrors" => "[\"bad line\"]".into(),
        "j/workspacerules" => "[]".into(),
        r if r.starts_with("eval ") => "ok".into(),
        r if r.starts_with("repl ") => "owned 1\n1|desc:Make Model of DP-1|true\ttrue".into(),
        _ => "unknown request".into(),
    }
}

#[derive(Debug)]
struct Ended {
    /// `None`: killed by a signal.
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Waits for the process, and kills it if it does not end by itself.
fn finish(mut child: Child) -> Ended {
    let deadline = Instant::now() + LONG;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("still running: {:?}", child.wait_with_output());
        }
        thread::sleep(Duration::from_millis(5));
    }
    let Output {
        status,
        stdout,
        stderr,
    } = child.wait_with_output().unwrap();
    let ended = Ended {
        code: status.code(),
        stdout: String::from_utf8(stdout).unwrap(),
        stderr: String::from_utf8(stderr).unwrap(),
    };
    assert!(!ended.stderr.contains("panicked"), "{ended:?}");
    ended
}

fn signal(child: &Child, name: &str) {
    let kill = format!("kill -{name} {}", child.id());
    assert!(Command::new("sh")
        .args(["-c", &kill])
        .status()
        .unwrap()
        .success());
}

#[test]
fn usage_errors_exit_with_2() {
    let s = Session::new();
    for args in [&[][..], &["frob"], &["save"], &["apply", "now"]] {
        let e = s.run(args);
        assert_eq!(e.code, Some(2), "{e:?}");
        assert!(e.stderr.contains("Usage: "), "{e:?}");
        assert_eq!(e.stdout, "");
    }
    let help = s.run(&["--help"]);
    assert_eq!((help.code, help.stderr.as_str()), (Some(0), ""));
}

#[test]
fn check_reports_every_error_with_its_line() {
    let s = Session::with_config(CONFIG);
    let e = s.run(&["check"]);
    assert_eq!((e.code, e.stdout.as_str()), (Some(0), "ok\n"));

    let broken = s.dir.path().join("broken.toml");
    let text = CONFIG
        .replace("monitor = \"left\"", "monitor = \"lef\"")
        .replace("[2]", "[1]");
    fs::write(&broken, text).unwrap();
    let e = s.run(&["check", broken.to_str().unwrap()]);
    assert_eq!((e.code, e.stdout.as_str()), (Some(1), ""));
    for line in [8, 14] {
        let place = format!("{}:{line}: ", broken.display());
        assert!(e.stderr.contains(&place), "{place} in {e:?}");
    }
}

#[test]
fn daemon_names_the_file_and_line_of_a_bad_config() {
    for (text, place) in [("[monitors]\nx = 3\n", "config.toml:2: "), ("[", ":1: ")] {
        let s = Session::with_config(text);
        let e = s.run(&["daemon"]);
        assert_eq!(e.code, Some(1), "{e:?}");
        assert!(e.stderr.contains(place), "{e:?}");
        assert!(!s.socket().exists());
    }
    let s = Session::new();
    let e = s.run(&["daemon"]);
    assert_eq!(e.code, Some(1), "{e:?}");
    assert!(e.stderr.contains(s.config().to_str().unwrap()), "{e:?}");
    assert!(s.requests.lock().unwrap().is_empty());
}

#[test]
fn daemon_applies_answers_and_stops_cleanly() {
    for name in ["TERM", "INT"] {
        let s = Session::with_config(CONFIG);
        let child = s.daemon();
        assert_eq!(s.position("DP-2"), (1920, 0));
        assert!(s.sent("eval hl.dispatch(") > 0);
        assert_eq!(s.unlocked.load(Ordering::SeqCst), 0);

        let second = s.run(&["daemon"]);
        assert_eq!(second.code, Some(1), "{second:?}");
        assert!(second.stderr.contains("already running"), "{second:?}");
        assert!(s.socket().exists());

        signal(&child, name);
        let e = finish(child);
        assert_eq!(e.code, Some(0), "{e:?}");
        assert!(!s.socket().exists());
        // Only `status` may send it.
        assert_eq!(s.sent("repl"), 0);
    }
}

#[test]
fn daemon_reads_the_config_again_on_sighup() {
    let s = Session::with_config(CONFIG);
    let child = s.daemon();
    // A broken file changes nothing and does not end the daemon.
    fs::write(s.config(), "[").unwrap();
    signal(&child, "HUP");
    assert_eq!(s.run(&["apply"]).code, Some(0));
    assert_eq!(s.position("DP-2"), (1920, 0));
    fs::write(s.config(), CONFIG.replace("[1920, 0]", "[2000, 0]")).unwrap();
    signal(&child, "HUP");
    eventually("the new position", || s.position("DP-2") == (2000, 0));
    signal(&child, "TERM");
    assert_eq!(finish(child).code, Some(0));
}

#[test]
fn daemon_fails_when_hyprland_or_the_compositor_goes_away() {
    let s = Session::with_config(CONFIG);
    let child = s.daemon();
    s.events.lock().unwrap().clear();
    let e = finish(child);
    assert_eq!(e.code, Some(1), "{e:?}");
    assert!(!s.socket().exists());

    let s = Session::with_config(CONFIG);
    let child = s.daemon();
    // Its long-lived connection is the first one the fake got.
    s.wayland.hang_up();
    let e = finish(child);
    assert_eq!(e.code, Some(1), "{e:?}");
    assert!(!s.socket().exists());
}

#[test]
fn daemon_fails_without_hyprland() {
    let s = Session::with_config(CONFIG);
    fs::remove_file(s.dir.path().join("hypr/fake/.socket2.sock")).unwrap();
    let e = s.run(&["daemon"]);
    assert_eq!(e.code, Some(1), "{e:?}");
    assert!(!s.socket().exists());
}

#[test]
fn apply_without_a_daemon_does_the_work_itself() {
    let s = Session::with_config(CONFIG);
    let start = Instant::now();
    let e = s.run(&["apply"]);
    assert_eq!(e.code, Some(0), "{e:?}");
    assert!(e.stdout.contains("no daemon is running"), "{e:?}");
    assert!(e.stderr.contains("applying: Explicit"), "{e:?}");
    assert!(start.elapsed() >= Duration::from_millis(500));
    assert_eq!(s.position("DP-2"), (1920, 0));
    assert!(s.sent("eval hl.dispatch(") > 0);
    assert_eq!(s.sent("repl"), 0);
    assert_eq!(s.unlocked.load(Ordering::SeqCst), 0);
    // The lock is free again.
    assert_eq!(s.run(&["apply"]).code, Some(0));
}

#[test]
fn apply_gets_through_on_a_still_screen() {
    let s = Session::with_config(CONFIG);
    s.wayland.set_on_apply(OnApply::Still);
    let e = s.run(&["apply"]);
    assert_eq!(e.code, Some(0), "{e:?}");
    assert_eq!(s.position("DP-2"), (1920, 0));
    assert_eq!(s.sent("r/version"), 1);
}

#[test]
fn apply_reports_failure() {
    // No config.
    let s = Session::new();
    let e = s.run(&["apply"]);
    assert_eq!(e.code, Some(1), "{e:?}");
    // No Hyprland.
    let s = Session::with_config(CONFIG);
    fs::remove_file(s.dir.path().join("hypr/fake/.socket.sock")).unwrap();
    let e = s.run(&["apply"]);
    assert_eq!(e.code, Some(1), "{e:?}");
    // No directory for the lock.
    let mut c = s.command(&["apply"]);
    let e = finish(c.env_remove("XDG_RUNTIME_DIR").spawn().unwrap());
    assert_eq!(e.code, Some(1), "{e:?}");
    assert!(e.stderr.contains("XDG_RUNTIME_DIR"), "{e:?}");
}

#[test]
fn apply_does_nothing_while_another_instance_has_the_lock() {
    let s = Session::with_config(CONFIG);
    let _held = InstanceLock::try_acquire(s.dir.path()).unwrap().unwrap();
    let e = s.run(&["apply"]);
    assert_eq!(e.code, Some(1), "{e:?}");
    assert!(e.stderr.contains("holds the lock"), "{e:?}");
    assert_eq!(s.position("DP-2"), (100, 0));
    assert!(s.requests.lock().unwrap().is_empty());
}

#[test]
fn save_prints_a_file_that_check_accepts() {
    let s = Session::new();
    let e = s.run(&["save", "first \"desk\""]);
    assert_eq!(e.code, Some(0), "{e:?}");
    assert!(e.stdout.starts_with("[monitors]\nmonitor-1 = "), "{e:?}");
    let file = s.dir.path().join("saved.toml");
    fs::write(&file, &e.stdout).unwrap();
    let checked = s.run(&["check", file.to_str().unwrap()]);
    assert_eq!(checked.code, Some(0), "{checked:?}\n{}", e.stdout);
    // The visible workspace of DP-1 comes first, and 7 is DP-2's.
    assert!(e.stdout.contains("workspaces = [1, 2]\n"), "{e:?}");
    assert!(e.stdout.contains("position = [100, 0]\n"), "{e:?}");
    assert!(e.stdout.contains("workspaces = [7]\n"), "{e:?}");
    // It only read.
    assert_eq!(s.sent("eval") + s.sent("repl"), 0);
    assert_eq!(s.wayland.log(), Vec::<&str>::new());
}

#[test]
fn save_can_be_redirected_into_a_new_config() {
    // The shell makes the empty file before the command starts.
    let s = Session::with_config("");
    let e = s.run(&["save", "first"]);
    assert_eq!(e.code, Some(0), "{e:?}");
    fs::write(s.config(), &e.stdout).unwrap();
    let checked = s.run(&["check"]);
    assert_eq!(checked.code, Some(0), "{checked:?}\n{}", e.stdout);
}

#[test]
fn save_adds_to_a_config() {
    let s = Session::with_config(CONFIG);
    let e = s.run(&["save", "exact"]);
    assert_eq!(e.code, Some(0), "{e:?}");
    let added = "# Add these lines inside [monitors] (add that section if it is missing):\nmonitor-1 = \"Make Model of DP-2\"\n\n\
                 # Append this group:\n[[group]]\nname = \"exact\"\n";
    assert!(e.stdout.starts_with(added), "{e:?}");

    let e = s.run(&["save", "desk"]);
    assert_eq!((e.code, e.stdout.as_str()), (Some(1), ""), "{e:?}");
    fs::write(s.config(), "[monitors]\nx = 3\n").unwrap();
    let e = s.run(&["save", "exact"]);
    assert_eq!((e.code, e.stdout.as_str()), (Some(1), ""), "{e:?}");
    assert!(e.stderr.contains("config.toml:2: "), "{e:?}");
}

#[test]
fn status_shows_plan_and_live_state() {
    let s = Session::with_config(CONFIG);
    let e = s.run(&["status"]);
    assert_eq!(e.code, Some(0), "{e:?}");
    for part in [
        "Lid: open\n",
        "  DP-2: Make Model of DP-2\n    1920x1080@60.00 at [100, 0], ",
        "Group: desk (specificity: 1 exact, 18 regex)\n",
        "  DP-2 is right, by regex Make Model of DP-.\n",
        "  2 on DP-2: differs, is on DP-1\n",
        "  bad line\n",
        "  enabled  1|desc:Make Model of DP-1|true\n",
        "`hyprctl configerrors`",
    ] {
        assert!(e.stdout.contains(part), "{part:?} in\n{}", e.stdout);
    }
    assert_eq!(s.sent("eval"), 0);
    assert_eq!(s.wayland.log(), Vec::<&str>::new());
    // `repl` empties the list that `j/configerrors` gives.
    let requests = s.requests.lock().unwrap().clone();
    let at = |prefix: &str| requests.iter().position(|r| r.1.starts_with(prefix));
    assert!(at("j/configerrors").unwrap() < at("repl ").unwrap());

    let child = s.daemon();
    let e = s.run(&["status"]);
    assert_eq!(e.code, Some(0), "{e:?}");
    assert!(e.stdout.contains("  DP-2: as planned\n"), "{e:?}");
    signal(&child, "TERM");
    assert_eq!(finish(child).code, Some(0));
}

#[test]
fn status_shows_what_it_can() {
    let s = Session::new();
    let e = s.run(&["status"]);
    assert_eq!(e.code, Some(0), "{e:?}");
    assert!(e.stdout.contains("there is no such file"), "{e:?}");
    assert!(e.stdout.contains("DP-1: "), "{e:?}");

    let s = Session::with_config("[");
    fs::remove_file(s.dir.path().join("hypr/fake/.socket.sock")).unwrap();
    let e = s.run(&["status"]);
    assert_eq!(e.code, Some(1), "{e:?}");
    assert!(e.stdout.contains("DP-1: "), "{e:?}");
    assert!(e.stderr.contains("config.toml:1: "), "{e:?}");
}

#[test]
fn an_apply_that_is_refused_fails() {
    let s = Session::with_config(CONFIG);
    s.wayland.set_on_apply(OnApply::Fail);
    let e = s.run(&["apply"]);
    assert_eq!((e.code, e.stdout.as_str()), (Some(1), ""), "{e:?}");
    // The rules are set all the same.
    assert!(s.sent("eval ") > 0, "{e:?}");
    assert_eq!(s.position("DP-2"), (100, 0));

    s.wayland.set_on_apply(OnApply::Succeed);
    let child = s.daemon();
    // Now the layout is not the live one any more, and cannot be restored.
    s.wayland.move_silently("DP-2", 100);
    s.wayland.set_on_apply(OnApply::Fail);
    let e = s.run(&["apply"]);
    assert_eq!((e.code, e.stdout.as_str()), (Some(1), ""), "{e:?}");
    signal(&child, "TERM");
    assert_eq!(finish(child).code, Some(0));
}

#[test]
fn apply_fails_when_no_group_matches() {
    let s = Session::with_config("");
    let says_so = |e: &Ended| {
        assert_eq!((e.code, e.stdout.as_str()), (Some(1), ""), "{e:?}");
        let set = "no group for: Make Model of DP-1 + Make Model of DP-2. ";
        assert!(e.stderr.contains(set), "{e:?}");
        assert!(e.stderr.contains("workspace-rs save"), "{e:?}");
    };
    says_so(&s.run(&["apply"]));
    let child = s.start_daemon();
    // What the daemon did counts, and it has not read this.
    fs::write(s.config(), CONFIG).unwrap();
    says_so(&s.run(&["apply"]));
    assert_eq!(s.wayland.log(), Vec::<&str>::new());
    // It makes Hyprland work its monitor rules out again, and that would undo
    // a layout made by hand.
    assert_eq!(s.sent("r/"), 0);
    signal(&child, "TERM");
    assert_eq!(finish(child).code, Some(0));
}

#[test]
fn a_closed_stdout_is_no_panic() {
    let s = Session::new();
    let mut child = s.command(&["save", "x"]).spawn().unwrap();
    drop(child.stdout.take());
    assert_eq!(finish(child).code, Some(0));
}

#[test]
fn a_standalone_apply_stays_connected_for_a_while() {
    let s = Session::with_config(CONFIG);
    let child = s.command(&["apply"]).spawn().unwrap();
    eventually("the end of the connections", || {
        s.sent("eval hl.dispatch(") > 0 && s.wayland.open_connections() == 0
    });
    // Taken late if the machine is slow, never early.
    let closed = Instant::now();
    let last = s.requests.lock().unwrap().last().unwrap().0;
    assert!(closed - last >= Duration::from_millis(500));
    assert_eq!(finish(child).code, Some(0));
}

#[test]
fn daemon_makes_the_rules_again_after_a_hyprland_reload() {
    let s = Session::with_config(CONFIG);
    let child = s.daemon();
    // Sent when the daemon does not know which rules are on.
    let disable = format!("eval {}", disable_script());
    assert_eq!(s.sent(&disable), 1);
    for conn in s.events.lock().unwrap().iter_mut() {
        conn.write_all(b"configreloaded>>\n").unwrap();
    }
    eventually("the rules from scratch", || s.sent(&disable) == 2);
    signal(&child, "TERM");
    assert_eq!(finish(child).code, Some(0));
}

#[test]
fn a_signal_ends_the_daemon_while_its_log_is_stuck() {
    for (name, stuck_socket) in [("TERM", false), ("INT", false), ("TERM", true)] {
        let s = Session::with_config(CONFIG);
        let (mut log, _reader) = UnixStream::pair().unwrap();
        log.set_nonblocking(true).unwrap();
        while log.write(&[b'x'; 4096]).is_ok() {}
        while log.write(b"x").is_ok() {}
        log.set_nonblocking(false).unwrap();
        let mut command = s.command(&["daemon"]);
        command.stderr(OwnedFd::from(log));
        let child = s.start_daemon_as(command);
        if stuck_socket {
            fs::remove_file(s.socket()).unwrap();
            fs::create_dir(s.socket()).unwrap();
        }
        signal(&child, name);
        assert_eq!(finish(child).code, Some(0));
        assert_eq!(s.socket().exists(), stuck_socket);
    }
}

/// Starts the daemon and holds it in the config read until the returned file
/// is written and closed.
fn daemon_reading_its_config(s: &Session) -> (Child, fs::File) {
    fs::remove_file(s.config()).unwrap();
    let made = Command::new("mkfifo").arg(s.config()).status().unwrap();
    assert!(made.success());
    let child = s.command(&["daemon"]).spawn().unwrap();
    // Opening succeeds once the daemon has opened it too.
    let (tx, rx) = mpsc::channel();
    let fifo = s.config();
    thread::spawn(move || tx.send(fs::OpenOptions::new().write(true).open(fifo)));
    let fifo = rx.recv_timeout(LONG).unwrap().unwrap();
    (child, fifo)
}

#[test]
fn an_early_sighup_does_not_end_the_daemon() {
    let s = Session::with_config(CONFIG);
    let (child, mut fifo) = daemon_reading_its_config(&s);
    signal(&child, "HUP");
    // For the second read, which the signal asks for.
    let file = s.dir.path().join("file.toml");
    fs::write(&file, CONFIG).unwrap();
    fs::rename(&file, s.config()).unwrap();
    // The daemon may be gone already.
    let _ = fifo.write_all(CONFIG.as_bytes());
    drop(fifo);
    eventually("the layout", || s.position("DP-2") == (1920, 0));
    signal(&child, "TERM");
    assert_eq!(finish(child).code, Some(0));
}

#[test]
fn a_daemon_that_is_still_reading_its_config_can_be_stopped() {
    for name in ["TERM", "INT"] {
        let s = Session::with_config(CONFIG);
        let (child, _held) = daemon_reading_its_config(&s);
        signal(&child, name);
        // Ended by the signal itself, which systemd also takes for a clean stop.
        assert_eq!(finish(child).code, None);
    }
}

#[test]
fn verbose_logs_more_and_keeps_every_entry_on_one_line() {
    let s = Session::with_config(CONFIG);
    s.wayland.set_on_apply(OnApply::Lie);
    let quiet = s.run(&["apply"]);
    assert!(!quiet.stderr.contains(" DEBUG "), "{quiet:?}");

    let e = s.run(&["-v", "apply"]);
    assert_eq!(e.code, Some(1), "{e:?}");
    let (log, error) = e.stderr.split_once("\nworkspace-rs: ").unwrap();
    assert!(log.lines().all(|l| l.starts_with('[')), "{log}");
    assert_eq!(error.lines().count(), 1, "{error}");
    let debug = |parts: &[&str]| {
        let found = (log.lines().filter(|l| l.contains(" DEBUG ")))
            .any(|l| parts.iter().all(|p| l.contains(p)));
        assert!(found, "{parts:?} in\n{log}");
    };
    // Requests, an answer that is not `ok`, and what the check found.
    debug(&["to Hyprland: ", "eval "]);
    debug(&["to Hyprland: ", "j/workspaces"]);
    debug(&["Hyprland answered", "\\\"monitor\\\""]);
    debug(&["DP-2", "at [1920, 0]", "at [100, 0]"]);
    // The target, the stage and its outcome.
    debug(&["target", "DP-1: 1920x1080@60.00 at [0, 0]", "DP-2: "]);
    debug(&["stage 1 of 1", "DP-2: "]);
    debug(&["Mismatch", " ms"]);
    for line in log.lines().filter(|l| l.contains(" DEBUG ")) {
        assert!(line.len() < 700, "{line}");
    }
}

struct FakeLogind {
    closed: Arc<AtomicBool>,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl FakeLogind {
    #[zbus(property)]
    fn lid_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

/// A laptop with one monitor, whose lid is closed.
struct Laptop {
    session: Session,
    closed: Arc<AtomicBool>,
    logind: zbus::object_server::InterfaceRef<FakeLogind>,
    _server: zbus::Connection,
    _bus: TestBus,
}

impl Laptop {
    /// `None`, with a message, when there is no `dbus-daemon`.
    fn new() -> Option<Self> {
        const PATH: &str = "/org/freedesktop/login1";
        let bus = TestBus::start()?;
        let closed = Arc::new(AtomicBool::new(true));
        let logind = FakeLogind {
            closed: closed.clone(),
        };
        let (server, logind) = zbus::block_on(async {
            let server = (bus.builder())()
                .serve_at(PATH, logind)
                .name("org.freedesktop.login1")
                .build()
                .await
                .unwrap();
            let logind = server.object_server().interface(PATH).await.unwrap();
            (server, logind)
        });
        let mut session = Session::with_heads(vec![head("DP-1", 0), head("eDP-1", 1920)]);
        session.system_bus = bus.address().to_string();
        Some(Laptop {
            session: session.config_text(LAPTOP_CONFIG),
            closed,
            logind,
            _server: server,
            _bus: bus,
        })
    }

    fn open_lid(&self) {
        self.closed.store(false, Ordering::SeqCst);
        zbus::block_on(async {
            let emitter = self.logind.signal_emitter();
            let logind = self.logind.get().await;
            logind.lid_closed_changed(emitter).await.unwrap();
        });
    }

    fn panel_is_on(&self) -> bool {
        let heads = self.session.wayland.heads();
        let panel = heads.iter().find(|h| h.name == "eDP-1").unwrap();
        panel.current.is_some()
    }
}

const LAPTOP_CONFIG: &str = r#"[monitors]
panel = "Make Model of eDP-1"
left = "Make Model of DP-1"

[[group]]
name = "open"
  [[group.output]]
  monitor = "left"
  position = [0, 0]
  [[group.output]]
  monitor = "panel"
  position = [1920, 0]

[[group]]
name = "shut"
  [[group.output]]
  monitor = "left"
  position = [0, 0]

[settings]
debounce_ms = 50
"#;

#[test]
fn daemon_follows_the_lid() {
    let Some(laptop) = Laptop::new() else { return };
    let s = &laptop.session;
    let child = s.start_daemon_as(s.command(&["daemon", "-v"]));
    eventually("the first run", || !laptop.panel_is_on());
    laptop.open_lid();
    // `hyprland_reply` never lists the panel, so the run ends incomplete; the
    // layout is what counts here.
    eventually("the panel", || laptop.panel_is_on());
    signal(&child, "TERM");
    let e = finish(child);
    assert_eq!(e.code, Some(0));
    for part in ["logind: Lid(", "the lid is open", "event: Lid(false)"] {
        assert!(e.stderr.contains(part), "{part} in {}", e.stderr);
    }
}

#[test]
fn a_standalone_apply_without_a_group_releases_nothing() {
    let Some(laptop) = Laptop::new() else { return };
    let s = &laptop.session;
    fs::write(s.config(), "").unwrap();
    let e = s.run(&["-v", "apply"]);
    assert_eq!(e.code, Some(1), "{e:?}");
    assert!(
        e.stderr.contains("no group for: Make Model of DP-1."),
        "{e:?}"
    );
    assert!(!laptop.panel_is_on());
    // Its settings are gone when it ends, so all of them can be sent.
    let layout = [("DP-1", Asked::Settings), ("eDP-1", Asked::Off)];
    let layout = layout.map(|(c, a)| (c.to_owned(), a)).into();
    assert_eq!(s.wayland.take_configurations(), [layout]);
}

#[test]
fn a_signal_ends_the_daemon_during_a_release() {
    let s = Session::with_config(CONFIG);
    let child = s.start_daemon_as(s.command(&["-v", "daemon"]));
    assert_eq!(s.run(&["apply"]).code, Some(0));
    // The run's own read and the connection that watches the monitors get an
    // answer, the next persistent connection does not.
    s.wayland.answer_next(2);
    let connections = s.wayland.connections();
    s.wayland.unplug("DP-2", true);
    s.wayland.done();
    eventually("the next connection", || {
        s.wayland.connections() == connections + 3
    });
    signal(&child, "TERM");
    let e = finish(child);
    assert_eq!(e.code, Some(0), "{e:?}");
    let mut lines = e.stderr.lines();
    let says_why =
        |l: &str| l.contains("DEBUG") && l.contains("releas") && l.contains("DP-2 is gone");
    assert!(lines.any(says_why), "{e:?}");
}

#[test]
fn status_and_save_see_the_lid() {
    let Some(laptop) = Laptop::new() else { return };
    let s = &laptop.session;
    let e = s.run(&["status"]);
    assert_eq!(e.code, Some(0), "{e:?}");
    assert!(e.stdout.contains("Lid: closed\n"), "{e:?}");
    assert!(e.stdout.contains("Group: shut "), "{e:?}");

    fs::remove_file(s.config()).unwrap();
    let e = s.run(&["save", "x"]);
    assert_eq!(e.code, Some(0), "{e:?}");
    assert_eq!(e.stdout.matches("[[group.output]]").count(), 1, "{e:?}");
    assert!(!e.stdout.contains("eDP-1"), "{e:?}");
}

#[test]
fn save_warns_about_a_mode_it_cannot_name() {
    let mut custom = head("DP-1", 0);
    custom.current = Some((1234, 777, 12345));
    let s = Session::with_heads(vec![custom, head("DP-2", 1234)]);
    let e = s.run(&["save", "x"]);
    assert_eq!(e.code, Some(0), "{e:?}");
    assert!(
        e.stderr.contains("DP-1") && e.stderr.contains("positions"),
        "{e:?}"
    );
}
