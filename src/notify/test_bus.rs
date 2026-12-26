//! A message bus of the test's own, with no service files: nothing on it can
//! reach or start anything in the user's session. Also used by `tests/cli.rs`.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

use tempfile::TempDir;
use zbus::connection::Builder;

pub(crate) struct TestBus {
    daemon: Child,
    address: String,
    _dir: TempDir,
}

impl TestBus {
    /// `None`, with a message, when `dbus-daemon` cannot be run.
    pub(crate) fn start() -> Option<Self> {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("bus.conf");
        let text = format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <listen>unix:path={}/bus</listen>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>"#,
            dir.path().display()
        );
        std::fs::write(&config, text).unwrap();
        let spawned = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .spawn();
        let mut daemon = match spawned {
            Ok(daemon) => daemon,
            Err(e) => {
                eprintln!("skipped: cannot run dbus-daemon: {e}");
                return None;
            }
        };
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        assert!(!address.is_empty(), "dbus-daemon did not start");
        Some(Self {
            daemon,
            address: address.trim().to_owned(),
            _dir: dir,
        })
    }

    /// For `DBUS_SYSTEM_BUS_ADDRESS` and the like.
    #[allow(dead_code)]
    pub(crate) fn address(&self) -> &str {
        &self.address
    }

    pub(crate) fn builder(&self) -> impl Fn() -> Builder<'static> + Clone + Send + 'static {
        let address = self.address.clone();
        move || Builder::address(address.as_str())
    }

    pub(crate) fn stop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

impl Drop for TestBus {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A socket that accepts connections (the kernel does, up to the backlog)
/// and never answers.
pub(crate) struct SilentBus {
    _listener: std::os::unix::net::UnixListener,
    dir: TempDir,
}

impl SilentBus {
    pub(crate) fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self {
            _listener: std::os::unix::net::UnixListener::bind(dir.path().join("bus")).unwrap(),
            dir,
        }
    }

    pub(crate) fn builder(&self) -> impl Fn() -> Builder<'static> + Clone + Send + 'static {
        let address = format!("unix:path={}/bus", self.dir.path().display());
        move || Builder::address(address.as_str())
    }
}
