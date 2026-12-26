//! Workspace rules, moves and focus. [`WorkspaceBackend`] is what the daemon
//! uses; [`hyprland`] is its only implementation.

pub mod hyprland;
pub mod lua;

use crate::plan::{RuleSpec, WsAction, WsState};

/// A monitor as the compositor lists it over its own IPC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcMonitor {
    pub connector: String,
    /// Identity key, see [`crate::model::head_key`].
    pub key: String,
    pub enabled: bool,
}

/// The compositor's workspace side. Every call blocks for a bounded time.
pub trait WorkspaceBackend {
    /// The monitors the compositor uses. One that is missing is not enabled.
    fn monitors(&self) -> anyhow::Result<Vec<IpcMonitor>>;
    /// Every numbered workspace, what each monitor shows, and the focus.
    fn workspace_state(&self) -> anyhow::Result<WsState>;
    /// Makes `rules` the only enabled rules this tool owns. Rules the user
    /// made are never touched: a workspace with one is skipped with a
    /// warning. `after_reload` says that the compositor reloaded its
    /// configuration since the last call that returned `Ok`.
    ///
    /// Side effect on Hyprland: every rule that is created, enabled or
    /// disabled makes it re-evaluate its monitor rules. That undoes an output
    /// layout whose client has exited, and puts back the configured one. A
    /// call that changes no rule has no such effect. The first call of a
    /// process, and the first after a reload or an error, first disables the
    /// rules it finds, so it has the effect whenever it finds any enabled.
    fn set_rules(&self, rules: &[RuleSpec], after_reload: bool) -> anyhow::Result<()>;
    fn run(&self, action: &WsAction) -> anyhow::Result<()>;
    /// `(RuleSpec::lua_key, enabled)` of every rule this tool owns.
    ///
    /// Only for the `status` command: on Hyprland this empties the list
    /// that `hyprctl configerrors` reports.
    fn owned_rules(&self) -> anyhow::Result<Vec<(String, bool)>>;
}
