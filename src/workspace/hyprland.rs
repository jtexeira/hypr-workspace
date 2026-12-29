//! Hyprland over its Unix sockets: one connection per request on the command
//! socket, and a thread that reads the event socket (socket2).
//!
//! Hyprland frames neither side. It takes what is in the socket when it first
//! looks as the whole request, and it ends its reply by closing.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, ensure, Context, Result};
use serde::de::DeserializeOwned;
use serde::Deserialize;

use super::lua::{action_script, desc_value, disable_script, owned_rules_script, rules_script};
use super::{IpcMonitor, WorkspaceBackend};
use crate::events::{DaemonEvent, Shared};
use crate::model::head_key;
use crate::output::connect::by_deadline;
use crate::plan::{RuleSpec, WsAction, WsState};

/// For one whole request: connect, write and read. Hyprland answers from its
/// main loop, which a mode change can keep busy for a while.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// For [`Hyprland::redraw`], which the output thread waits for.
const REDRAW_TIMEOUT: Duration = Duration::from_secs(1);
/// How long one wait on the event socket lasts. Silence there is normal, so
/// the end of a wait only starts the next one.
const EVENT_WAIT: Duration = Duration::from_secs(30);
/// Hyprland takes the first piece of a request for all of it. Linux queues a
/// Unix stream write in pieces of a little over 32 KiB, so up to this size a
/// request arrives whole.
const MAX_REQUEST: usize = 32 * 1024;

const RELOADED: &[u8] = b"configreloaded>>";

/// The command socket, and the record of the rules this process enabled.
pub struct Hyprland {
    sock: PathBuf,
    timeout: Duration,
    /// The specs whose handles the last successful `set_rules` enabled.
    /// Empty when the handles in Hyprland may be in any state.
    record: Mutex<Vec<RuleSpec>>,
}

impl Hyprland {
    /// The instance this process runs in, from `XDG_RUNTIME_DIR` and
    /// `HYPRLAND_INSTANCE_SIGNATURE`.
    pub fn from_env() -> Result<Self> {
        let dir = socket_dir(
            std::env::var("XDG_RUNTIME_DIR").ok(),
            std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok(),
        )?;
        Ok(Self::with_socket(dir.join(".socket.sock")))
    }

    /// `path` is the command socket.
    pub fn with_socket(path: PathBuf) -> Self {
        Hyprland {
            sock: path,
            timeout: REQUEST_TIMEOUT,
            record: Mutex::default(),
        }
    }

    /// Replaces the time limit for one request.
    pub fn with_timeout(self, timeout: Duration) -> Self {
        Hyprland { timeout, ..self }
    }

    /// The event socket of the same instance, for [`spawn_events`].
    pub fn event_socket(&self) -> PathBuf {
        self.sock.with_file_name(".socket2.sock")
    }

    /// Sends one request and returns the reply. After a timeout the closed
    /// connection makes Hyprland drop a request it has not read yet.
    fn request(&self, cmd: &str, timeout: Duration) -> Result<String> {
        ensure!(
            cmd.len() <= MAX_REQUEST,
            "a request of {} bytes is too long for Hyprland",
            cmd.len()
        );
        // `{:?}` keeps each entry on one line.
        log::debug!("to Hyprland: {:?}", start_of(cmd, 200));
        let deadline = Instant::now() + timeout;
        let mut conn = connect(self.sock.clone(), deadline)?;
        conn.set_write_timeout(Some(time_left(deadline)?))?;
        conn.write_all(cmd.as_bytes())
            .context("sending a request to Hyprland")?;

        let mut reply = Vec::new();
        let mut buf = [0; 8192];
        loop {
            conn.set_read_timeout(Some(time_left(deadline)?))?;
            match conn.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => reply.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if is_timeout(&e) => return Err(too_late()),
                Err(e) => return Err(e).context("reading Hyprland's reply"),
            }
        }
        // Not strict: replies carry window titles, which can hold any bytes.
        let reply = String::from_utf8_lossy(&reply).into_owned();
        if reply != "ok" {
            log::debug!("Hyprland answered: {:?}", start_of(&reply, 200));
        }
        Ok(reply)
    }

    /// Makes Hyprland draw every monitor again, which also takes over output
    /// configurations that wait for a frame. `r/` refreshes its state after a
    /// command, here one that changes nothing.
    pub fn redraw(&self) -> Result<()> {
        self.request("r/version", REDRAW_TIMEOUT).map(drop)
    }

    fn query<T: DeserializeOwned>(&self, name: &str) -> Result<T> {
        let reply = self
            .request(name, self.timeout)
            .with_context(|| name.to_string())?;
        serde_json::from_str(&reply)
            .with_context(|| format!("{name}: unexpected reply {:?}", start_of(&reply, 300)))
    }

    /// Runs Lua code that changes something. Any reply but `ok` is an error
    /// or a warning.
    fn eval(&self, code: &str) -> Result<()> {
        let reply = self.request(&format!("eval {code}"), self.timeout)?;
        ensure!(
            reply == "ok",
            "Hyprland replied {:?} instead of \"ok\"",
            start_of(&reply, 300)
        );
        Ok(())
    }

    /// The non-empty lines of Hyprland's config-error list. Every `eval` and
    /// `repl` empties that list.
    pub fn config_errors(&self) -> Result<Vec<String>> {
        let mut lines: Vec<String> = self.query("j/configerrors")?;
        lines.retain(|l| !l.is_empty());
        Ok(lines)
    }

    /// The steps of `set_rules`, in the order the spike findings give.
    /// `owned` is the record. Returns the specs that are now enabled.
    fn apply_rules(&self, mut specs: Vec<RuleSpec>, owned: &[RuleSpec]) -> Result<Vec<RuleSpec>> {
        // Before the first `eval`, which empties the list.
        for line in self.config_errors()? {
            log::warn!("Hyprland reports a config error: {line}");
        }

        // Handles of an earlier process are enabled but not in the record.
        // The check below would take them for the user's rules.
        if owned.is_empty() {
            self.eval(&disable_script())
                .context("disabling the workspace rules of an earlier run")?;
        }

        let live: Vec<JsonRule> = self.query("j/workspacerules")?;
        specs.retain(|spec| {
            let id = spec.workspace.to_string();
            let users = !owned.iter().any(|o| o.workspace == spec.workspace)
                && live.iter().any(|r| r.enabled && r.workspace_string == id);
            if users {
                log::warn!(
                    "workspace {id} has a rule that is not ours; not binding it to {}",
                    spec.monitor_key
                );
            }
            !users
        });

        self.eval(&rules_script(&specs))
            .context("setting the workspace rules")?;
        Ok(specs)
    }
}

impl WorkspaceBackend for Hyprland {
    fn monitors(&self) -> Result<Vec<IpcMonitor>> {
        let monitors: Vec<JsonMonitor> = self.query("j/monitors")?;
        Ok(monitors
            .into_iter()
            .map(|m| IpcMonitor {
                key: head_key(&m.make, &m.model, Some(&m.serial)),
                connector: m.name,
                enabled: !m.disabled,
            })
            .collect())
    }

    fn workspace_state(&self) -> Result<WsState> {
        let workspaces: Vec<JsonWorkspace> = self.query("j/workspaces")?;
        let monitors: Vec<JsonMonitor> = self.query("j/monitors")?;
        let mut state = WsState {
            workspaces: workspaces
                .into_iter()
                .filter_map(|w| Some((w.id?, w.monitor)))
                .collect(),
            visible: BTreeMap::new(),
            focused_monitor: None,
        };
        for m in monitors {
            if m.focused {
                state.focused_monitor = Some(m.name.clone());
            }
            if let Some(id) = m.active_workspace.and_then(|w| w.id) {
                state.visible.insert(m.name, id);
            }
        }
        Ok(state)
    }

    fn set_rules(&self, rules: &[RuleSpec], after_reload: bool) -> Result<()> {
        let mut record = self.record.lock().unwrap_or_else(PoisonError::into_inner);
        // Taken out first: whatever fails below, the record stays empty and
        // the next call starts by disabling everything.
        let mut owned = std::mem::take(&mut *record);
        if after_reload {
            owned.clear();
        }
        let specs = rules
            .iter()
            .filter(|spec| {
                let usable = desc_value(&spec.monitor_key).is_some();
                if !usable {
                    log::warn!(
                        "workspace {}: its monitor has no make, model or serial to bind a rule to",
                        spec.workspace
                    );
                }
                usable
            })
            .cloned()
            .collect();
        *record = self.apply_rules(specs, &owned)?;
        Ok(())
    }

    fn run(&self, action: &WsAction) -> Result<()> {
        self.eval(&action_script(action))
            .with_context(|| match action {
                WsAction::Move {
                    workspace,
                    connector,
                } => format!("moving workspace {workspace} to {connector}"),
                WsAction::Show {
                    workspace,
                    connector,
                } => format!("showing workspace {workspace} on {connector}"),
                WsAction::FocusMonitor { connector } => format!("focusing {connector}"),
            })
    }

    fn owned_rules(&self) -> Result<Vec<(String, bool)>> {
        // `eval` drops the values the code returns.
        let reply = self.request(&format!("repl {}", owned_rules_script()), self.timeout)?;
        parse_owned_rules(&reply)
            .with_context(|| format!("owned rules: unexpected reply {:?}", start_of(&reply, 300)))
    }
}

/// The reply to [`owned_rules_script`]. `nil` is a handle whose rule is gone.
fn parse_owned_rules(reply: &str) -> Option<Vec<(String, bool)>> {
    let mut lines = reply.split('\n');
    let count: usize = lines.next()?.strip_prefix("owned ")?.parse().ok()?;
    let rules = lines
        .map(|line| {
            let (key, state) = line.rsplit_once('\t')?;
            let enabled = match state {
                "true" => true,
                "false" | "nil" => false,
                _ => return None,
            };
            Some((key.to_string(), enabled))
        })
        .collect::<Option<Vec<_>>>()?;
    (rules.len() == count).then_some(rules)
}

#[derive(Deserialize)]
struct JsonMonitor {
    name: String,
    #[serde(default)]
    make: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    serial: String,
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    focused: bool,
    #[serde(rename = "activeWorkspace")]
    active_workspace: Option<JsonActiveWorkspace>,
}

#[derive(Deserialize)]
struct JsonActiveWorkspace {
    /// Missing for a workspace without a number (special, named).
    id: Option<i64>,
}

#[derive(Deserialize)]
struct JsonWorkspace {
    /// Missing for a workspace without a number (special, named).
    id: Option<i64>,
    monitor: String,
}

#[derive(Deserialize)]
struct JsonRule {
    #[serde(rename = "workspaceString")]
    workspace_string: String,
    enabled: bool,
}

/// Reads Hyprland's events on a thread of its own until the socket closes.
/// A reload is counted in `shared` before its event is sent, so that it is
/// known even while the loop is busy. Ends with [`DaemonEvent::Fatal`].
pub fn spawn_events(sock2: PathBuf, shared: Shared, tx: Sender<DaemonEvent>) -> Result<()> {
    let conn = connect(sock2, Instant::now() + REQUEST_TIMEOUT)?;
    conn.set_read_timeout(Some(EVENT_WAIT))?;
    thread::Builder::new()
        .name("hyprland-events".into())
        .spawn(move || {
            if let Some(reason) = pump_events(&conn, &shared, &tx) {
                let _ = tx.send(DaemonEvent::Fatal(reason));
            }
        })
        .context("starting the Hyprland event thread")?;
    Ok(())
}

/// Forwards events until the socket ends, and returns why it did; `None`
/// when nobody listens any more. Events are lines, `NAME>>DATA`.
fn pump_events(mut stream: impl Read, shared: &Shared, tx: &Sender<DaemonEvent>) -> Option<String> {
    // The start of the current line, as much as it takes to know the event.
    let mut line = Vec::with_capacity(RELOADED.len());
    let mut buf = [0; 4096];
    loop {
        let n = match stream.read(&mut buf) {
            Ok(0) => return Some("Hyprland closed its event socket".to_string()),
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted || is_timeout(&e) => continue,
            Err(e) => return Some(format!("reading Hyprland's event socket: {e}")),
        };
        for &byte in &buf[..n] {
            if byte != b'\n' {
                if line.len() < RELOADED.len() {
                    line.push(byte);
                }
                continue;
            }
            if line == RELOADED {
                shared.note_reload();
                if tx.send(DaemonEvent::HyprReloaded).is_err() {
                    return None;
                }
            }
            line.clear();
        }
    }
}

fn socket_dir(runtime: Option<String>, instance: Option<String>) -> Result<PathBuf> {
    let set = |value: Option<String>, name: &str| {
        value
            .filter(|v| !v.is_empty())
            .with_context(|| format!("{name} is not set; is Hyprland running?"))
    };
    let runtime = set(runtime, "XDG_RUNTIME_DIR")?;
    let instance = set(instance, "HYPRLAND_INSTANCE_SIGNATURE")?;
    Ok(PathBuf::from(runtime).join("hypr").join(instance))
}

fn connect(path: PathBuf, deadline: Instant) -> Result<UnixStream> {
    let name = path.display().to_string();
    by_deadline(deadline, move || Ok(UnixStream::connect(path)?))
        .with_context(|| format!("connecting to Hyprland at {name}"))
}

/// Never zero, which the socket timeouts do not accept.
fn time_left(deadline: Instant) -> Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(too_late());
    }
    Ok(left)
}

fn too_late() -> anyhow::Error {
    anyhow!("Hyprland did not answer in time")
}

fn is_timeout(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

/// Enough of a text for an error message or a log entry.
fn start_of(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;
    use std::thread;

    #[test]
    fn socket_dir_needs_both_variables() {
        let s = |v: &str| Some(v.to_string());
        assert_eq!(
            socket_dir(s("/run/user/1"), s("abc_1")).unwrap(),
            PathBuf::from("/run/user/1/hypr/abc_1")
        );
        for (runtime, instance, named) in [
            (None, s("abc"), "XDG_RUNTIME_DIR"),
            (s(""), s("abc"), "XDG_RUNTIME_DIR"),
            (s("/run/user/1"), None, "HYPRLAND_INSTANCE_SIGNATURE"),
            (s("/run/user/1"), s(""), "HYPRLAND_INSTANCE_SIGNATURE"),
        ] {
            let e = socket_dir(runtime, instance).unwrap_err().to_string();
            assert!(e.contains(named), "{e}");
        }
    }

    #[test]
    fn event_socket_is_next_to_the_command_socket() {
        assert_eq!(
            Hyprland::with_socket("/run/hypr/x/.socket.sock".into()).event_socket(),
            PathBuf::from("/run/hypr/x/.socket2.sock")
        );
    }

    /// Runs `pump_events` over what `write` sends, with a short read timeout.
    fn pump(write: impl FnOnce(&mut UnixStream) + Send + 'static) -> (u64, usize, Option<String>) {
        let (theirs, ours) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_millis(5)))
            .unwrap();
        let writer = thread::spawn(move || {
            let mut theirs = theirs;
            write(&mut theirs);
        });
        let (shared, (tx, rx)) = (Shared::default(), mpsc::channel());
        let end = pump_events(&ours, &shared, &tx);
        writer.join().unwrap();
        let events = rx
            .try_iter()
            .map(|e| assert!(matches!(e, DaemonEvent::HyprReloaded)))
            .count();
        (shared.reloads(), events, end)
    }

    #[test]
    fn events_survive_split_lines_and_idle_waits() {
        let (reloads, events, end) = pump(|s| {
            for part in [
                "configrel",
                "oaded>",
                ">\nworkspace>>2\nconfigreloaded>>\nconf",
            ] {
                s.write_all(part.as_bytes()).unwrap();
                thread::sleep(Duration::from_millis(30));
            }
        });
        assert_eq!((reloads, events), (2, 2));
        assert!(end.is_some());
    }

    #[test]
    fn only_a_whole_configreloaded_line_counts() {
        let (reloads, events, _) = pump(|s| {
            s.write_all(b"windowtitle>>configreloaded>>\nconfigreloadedv2>>\nconfigreloaded\n\n")
                .unwrap();
            s.write_all(&[0xff; 100_000]).unwrap();
            // The peer closes inside this line.
            s.write_all(b"\nconfigreloaded>>").unwrap();
        });
        assert_eq!((reloads, events), (0, 0));
    }

    #[test]
    fn events_end_quietly_when_nobody_listens() {
        let (mut theirs, ours) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();
        drop(rx);
        theirs.write_all(b"configreloaded>>\n").unwrap();
        let shared = Shared::default();
        assert_eq!(pump_events(&ours, &shared, &tx), None);
        // Counted before the event is sent.
        assert_eq!(shared.reloads(), 1);
    }
}
