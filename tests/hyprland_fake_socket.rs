//! The Hyprland backend against a fake Hyprland on Unix sockets.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use workspace_rs::events::{DaemonEvent, Shared};
use workspace_rs::plan::{RuleSpec, WsAction, WsState};
use workspace_rs::workspace::hyprland::{spawn_events, Hyprland};
use workspace_rs::workspace::lua::{disable_script, rules_script};
use workspace_rs::workspace::{IpcMonitor, WorkspaceBackend};

const DELL: &str = "Dell Inc. DELL S2722DC ABC1234";
const PANEL: &str = "Lenovo Group Limited 0x40A9";
const NO_ERRORS: &str = "[\n\t\"\"\n]\n";

/// Answers each request the way Hyprland does: takes what one read returns
/// as the whole request (it does not wait for the client to close its side),
/// writes the reply and closes.
struct Fake {
    dir: TempDir,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Fake {
    fn new(reply: impl FnMut(&str) -> String + Send + 'static) -> Self {
        let mut reply = reply;
        Self::raw(move |req, conn| {
            let _ = conn.write_all(reply(req).as_bytes());
        })
    }

    /// `answer` writes to the connection itself.
    fn raw(answer: impl FnMut(&str, &mut UnixStream) + Send + 'static) -> Self {
        let mut answer = answer;
        let dir = tempfile::tempdir().unwrap();
        let listener = UnixListener::bind(dir.path().join("sock")).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        thread::spawn(move || {
            for conn in listener.incoming() {
                let mut conn = conn.unwrap();
                let mut buf = vec![0; 1 << 20];
                let n = conn.read(&mut buf).unwrap();
                let req = String::from_utf8(buf[..n].to_vec()).unwrap();
                log.lock().unwrap().push(req.clone());
                answer(&req, &mut conn);
            }
        });
        Fake { dir, requests }
    }

    fn client(&self) -> Hyprland {
        Hyprland::with_socket(self.dir.path().join("sock"))
    }

    /// The requests since the last call.
    fn taken(&self) -> Vec<String> {
        std::mem::take(&mut self.requests.lock().unwrap())
    }
}

/// A Hyprland whose `j/workspacerules` is `rules` and whose replies to
/// `eval` come from `eval`.
fn hypr(rules: &'static str, eval: impl FnMut(&str) -> String + Send + 'static) -> Fake {
    let mut eval = eval;
    Fake::new(move |req| match req {
        "j/configerrors" => NO_ERRORS.into(),
        "j/workspacerules" => rules.into(),
        _ => match req.strip_prefix("eval ") {
            Some(code) => eval(code),
            None => "unknown request".into(),
        },
    })
}

fn spec(workspace: u32, key: &str) -> RuleSpec {
    RuleSpec {
        workspace,
        monitor_key: key.into(),
        default: true,
    }
}

fn disable() -> String {
    format!("eval {}", disable_script())
}

fn rules(specs: &[RuleSpec]) -> String {
    format!("eval {}", rules_script(specs))
}

fn reads_then(scripts: &[String]) -> Vec<String> {
    let mut v = vec!["j/configerrors".to_string()];
    let (last, first) = scripts.split_last().unwrap();
    v.extend_from_slice(first);
    v.push("j/workspacerules".into());
    v.push(last.clone());
    v
}

const MONITORS: &str = r#"[{
    "id": 0, "name": "eDP-1", "description": "Lenovo Group Limited 0x40A9",
    "make": "Lenovo Group Limited", "model": "0x40A9", "serial": "",
    "activeWorkspace": { "address": "10", "id": 10, "type": "normal", "name": "10" },
    "focused": false, "disabled": false
},{
    "id": 1, "name": "DP-2",
    "make": "Dell Inc.", "model": "DELL S2722DC", "serial": "ABC1234",
    "activeWorkspace": { "address": "special:magic", "type": "special", "name": "special:magic" },
    "focused": true, "disabled": true
}]"#;

#[test]
fn monitors_parses_keys() {
    let fake = Fake::new(|_| MONITORS.into());
    let mon = |connector: &str, key: &str, enabled| IpcMonitor {
        connector: connector.into(),
        key: key.into(),
        enabled,
    };
    assert_eq!(
        fake.client().monitors().unwrap(),
        vec![mon("eDP-1", PANEL, true), mon("DP-2", DELL, false)]
    );
    assert_eq!(fake.taken(), ["j/monitors"]);
}

#[test]
fn workspace_state_leaves_out_workspaces_without_id() {
    let fake = Fake::raw(|req, conn| {
        let reply: &[u8] = match req {
            "j/monitors" => MONITORS.as_bytes(),
            // Hyprland copies window titles as they are, valid UTF-8 or not.
            "j/workspaces" => {
                b"[{ \"id\": 10, \"name\": \"10\", \"monitor\": \"eDP-1\", \"lastwindowtitle\": \"caf\xe9\" },
                   { \"name\": \"special:magic\", \"monitor\": \"DP-2\" },
                   { \"id\": 2, \"name\": \"2\", \"monitor\": \"DP-2\" }]"
            }
            _ => b"unknown request",
        };
        conn.write_all(reply).unwrap();
    });
    assert_eq!(
        fake.client().workspace_state().unwrap(),
        WsState {
            workspaces: vec![(10, "eDP-1".into()), (2, "DP-2".into())],
            visible: BTreeMap::from([("eDP-1".to_string(), 10)]),
            focused_monitor: Some("DP-2".into()),
        }
    );
}

#[test]
fn a_reply_that_is_not_the_expected_json_is_an_error() {
    let fake = Fake::new(|_| "unknown request".into());
    let e = format!("{:#}", fake.client().monitors().unwrap_err());
    assert!(e.contains("j/monitors"), "{e}");
    assert!(fake.client().workspace_state().is_err());
    assert!(fake.client().config_errors().is_err());
}

#[test]
fn run_move_sends_recorded_form_and_checks_reply() {
    let mut replies = vec!["", "ok\n", "warning: =[C]:-1: Monitor not found", "ok"];
    let fake = Fake::new(move |_| replies.pop().unwrap().into());
    let action = WsAction::Move {
        workspace: 99,
        connector: "eDP-1".into(),
    };
    let client = fake.client();
    client.run(&action).unwrap();
    let e = format!("{:#}", client.run(&action).unwrap_err());
    assert!(e.contains("Monitor not found"), "{e}");
    assert!(client.run(&action).is_err()); // "ok\n"
    assert!(client.run(&action).is_err()); // closed without a reply
    let sent =
        r#"eval hl.dispatch(hl.dsp.workspace.move({ workspace = "99", monitor = "eDP-1" }))"#;
    assert_eq!(fake.taken(), [sent; 4]);
}

#[test]
fn owned_rules_parses_repl_reply() {
    let mut replies = vec![
        "error: boom",
        "owned 2\n1|desc:A|true\ttrue",
        "owned 1\n1|desc:A|true\tmaybe",
        "owned 0",
        "owned 3\n1|desc:A|true\ttrue\n2|desc:B|false\tfalse\n3|desc:C|false\tnil",
    ];
    let fake = Fake::new(move |_| replies.pop().unwrap().into());
    let client = fake.client();
    assert_eq!(
        client.owned_rules().unwrap(),
        vec![
            ("1|desc:A|true".to_string(), true),
            ("2|desc:B|false".to_string(), false),
            ("3|desc:C|false".to_string(), false),
        ]
    );
    assert_eq!(client.owned_rules().unwrap(), vec![]);
    assert!(client.owned_rules().is_err()); // not a state
    assert!(client.owned_rules().is_err()); // a line is missing
    let e = format!("{:#}", client.owned_rules().unwrap_err());
    assert!(e.contains("boom"), "{e}");
    let sent = fake.taken();
    assert_eq!(
        sent[0],
        r#"repl local out = {} if type(__workspace_rs) == "table" and type(__workspace_rs.rules) == "table" then for k, h in pairs(__workspace_rs.rules) do out[#out + 1] = k .. "\t" .. tostring(h:is_enabled()) end end table.sort(out) return "owned " .. #out .. (#out > 0 and "\n" or "") .. table.concat(out, "\n")"#
    );
}

#[test]
fn set_rules_follows_apply_sequence() {
    let fake = hypr("[]\n", |_| "ok".into());
    let client = fake.client();
    let specs = [spec(1, DELL), spec(10, PANEL)];
    client.set_rules(&specs, false).unwrap();
    assert_eq!(fake.taken(), reads_then(&[disable(), rules(&specs)]));
    // The record is not empty any more.
    client.set_rules(&specs[..1], false).unwrap();
    assert_eq!(fake.taken(), reads_then(&[rules(&specs[..1])]));
    client.set_rules(&specs, true).unwrap();
    assert_eq!(fake.taken(), reads_then(&[disable(), rules(&specs)]));
    // Keeping no spec leaves the record empty.
    client.set_rules(&[], false).unwrap();
    assert_eq!(fake.taken(), reads_then(&[rules(&[])]));
    client.set_rules(&[], false).unwrap();
    assert_eq!(fake.taken(), reads_then(&[disable(), rules(&[])]));
}

#[test]
fn set_rules_stops_at_a_failed_disable() {
    let fake = hypr("[]\n", |_| "error: boom".into());
    let e = format!(
        "{:#}",
        fake.client()
            .set_rules(&[spec(1, DELL)], false)
            .unwrap_err()
    );
    assert!(e.contains("boom"), "{e}");
    assert_eq!(fake.taken(), ["j/configerrors".to_string(), disable()]);
}

const USER_RULE_FOR_3: &str = r#"[{ "workspaceString": "3", "enabled": true },
    { "workspaceString": "1", "enabled": false, "monitor": "DP-9", "default": true },
    { "workspaceString": "name:4", "enabled": true }]"#;

#[test]
fn set_rules_skips_user_owned_workspace() {
    let fake = hypr(USER_RULE_FOR_3, |_| "ok".into());
    let client = fake.client();
    let specs = [spec(1, DELL), spec(3, DELL), spec(4, DELL), spec(33, DELL)];
    let kept = [spec(1, DELL), spec(4, DELL), spec(33, DELL)];
    client.set_rules(&specs, false).unwrap();
    assert_eq!(fake.taken(), reads_then(&[disable(), rules(&kept)]));
    // The skipped spec did not enter the record: 3 is still the user's.
    client.set_rules(&specs, false).unwrap();
    assert_eq!(fake.taken(), reads_then(&[rules(&kept)]));
}

#[test]
fn set_rules_keeps_its_own_enabled_rules() {
    // Once the first rules script ran, Hyprland lists its rule as enabled.
    let enabled = Arc::new(Mutex::new("[]"));
    let list = enabled.clone();
    let fake = Fake::new(move |req| match req {
        "j/configerrors" => NO_ERRORS.into(),
        "j/workspacerules" => (*list.lock().unwrap()).into(),
        _ => "ok".into(),
    });
    let client = fake.client();
    client.set_rules(&[spec(3, DELL)], false).unwrap();
    *enabled.lock().unwrap() = r#"[{ "workspaceString": "3", "enabled": true }]"#;
    fake.taken();
    // The same workspace on another monitor: still ours.
    client.set_rules(&[spec(3, PANEL)], false).unwrap();
    assert_eq!(fake.taken(), reads_then(&[rules(&[spec(3, PANEL)])]));
    // After a reload the enabled rule can only be the user's.
    client.set_rules(&[spec(3, PANEL)], true).unwrap();
    assert_eq!(fake.taken(), reads_then(&[disable(), rules(&[])]));
}

#[test]
fn set_rules_error_empties_record() {
    // Each step of a call with a filled record, failing in turn.
    for failing in ["j/configerrors", "j/workspacerules", "eval __workspace_rs"] {
        let fail = Arc::new(Mutex::new(false));
        let failing_now = fail.clone();
        let fake = Fake::new(move |req| {
            if *failing_now.lock().unwrap() && req.starts_with(failing) {
                return "warning: no".into();
            }
            match req {
                "j/configerrors" => NO_ERRORS.into(),
                "j/workspacerules" => "[]".into(),
                _ => "ok".into(),
            }
        });
        let client = fake.client();
        let specs = [spec(1, DELL)];
        client.set_rules(&specs, false).unwrap();
        *fail.lock().unwrap() = true;
        assert!(client.set_rules(&specs, false).is_err(), "{failing}");
        *fail.lock().unwrap() = false;
        fake.taken();
        client.set_rules(&specs, false).unwrap();
        assert_eq!(
            fake.taken(),
            reads_then(&[disable(), rules(&specs)]),
            "{failing}"
        );
    }
}

#[test]
fn set_rules_skips_spec_with_empty_desc_value() {
    let fake = hypr("[]", |_| "ok".into());
    fake.client()
        .set_rules(&[spec(4, " "), spec(1, DELL)], false)
        .unwrap();
    let sent = fake.taken();
    let script = sent.last().unwrap();
    assert_eq!(script.matches("hl.workspace_rule(").count(), 1);
    assert!(script.contains("monitor = \"desc:Dell Inc. DELL S2722DC ABC1234\""));
    assert!(!script.contains("\"desc:\""));
}

#[test]
fn a_spec_with_empty_desc_value_does_not_enter_the_record() {
    let fake = hypr("[]", |_| "ok".into());
    let client = fake.client();
    for _ in 0..2 {
        client.set_rules(&[spec(4, " ")], false).unwrap();
        assert_eq!(fake.taken(), reads_then(&[disable(), rules(&[])]));
    }
}

#[test]
fn config_errors_drops_empty_entries() {
    let mut replies = vec!["[\n\t\"a\",\n\t\"\",\n\t\"b\"\n]\n", NO_ERRORS, "[]"];
    let fake = Fake::new(move |_| replies.pop().unwrap().into());
    let client = fake.client();
    assert_eq!(client.config_errors().unwrap(), Vec::<String>::new());
    assert_eq!(client.config_errors().unwrap(), Vec::<String>::new());
    assert_eq!(client.config_errors().unwrap(), ["a", "b"]);
    assert_eq!(fake.taken(), ["j/configerrors"; 3]);
}

/// The client gives up within its own timeout, far below this bound.
fn assert_gives_up(fake: &Fake) {
    let client = fake.client().with_timeout(Duration::from_millis(100));
    let start = Instant::now();
    assert!(client.monitors().is_err());
    assert!(client.set_rules(&[spec(1, DELL)], false).is_err());
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_hyprland_that_never_answers_gives_an_error() {
    let mut open = Vec::new();
    assert_gives_up(&Fake::raw(move |_, conn| {
        open.push(conn.try_clone().unwrap())
    }));
}

#[test]
fn a_reply_that_never_ends_gives_an_error() {
    // Each byte comes well within the timeout; the whole reply does not.
    assert_gives_up(&Fake::raw(|_, conn| {
        while conn.write_all(b" ").is_ok() {
            thread::sleep(Duration::from_millis(10));
        }
    }));
}

#[test]
fn a_missing_socket_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let client = Hyprland::with_socket(dir.path().join("none"));
    assert!(client.monitors().is_err());
    let (tx, _rx) = mpsc::channel();
    assert!(spawn_events(dir.path().join("none"), Shared::default(), tx).is_err());
}

#[test]
fn a_request_that_could_arrive_in_pieces_is_refused() {
    let fake = hypr("[]", |_| "ok".into());
    let long = "x".repeat(20_000);
    assert!(fake.client().set_rules(&[spec(1, &long)], false).is_err());
    assert!(fake.taken().iter().all(|r| r.len() < 1000));
}

#[test]
fn socket2_reload_event_is_forwarded() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sock2");
    let listener = UnixListener::bind(&path).unwrap();
    let (shared, (tx, rx)) = (Shared::default(), mpsc::channel());
    spawn_events(path, shared.clone(), tx).unwrap();
    let (mut conn, _) = listener.accept().unwrap();
    let wait = Duration::from_secs(10);

    conn.write_all(b"workspace>>1\nconfigreloaded>>\n").unwrap();
    assert!(matches!(
        rx.recv_timeout(wait),
        Ok(DaemonEvent::HyprReloaded)
    ));
    assert_eq!(shared.reloads(), 1);
    assert_eq!(shared.generation(), 0);
    drop(conn);
    assert!(matches!(rx.recv_timeout(wait), Ok(DaemonEvent::Fatal(_))));
}

#[test]
fn redraw_refreshes_the_state_and_nothing_else() {
    let fake = Fake::new(|_| "Hyprland 0.57.2".into());
    fake.client().redraw().unwrap();
    assert_eq!(fake.taken(), ["r/version"]);
}
