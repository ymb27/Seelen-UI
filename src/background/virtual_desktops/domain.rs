use std::collections::HashMap;

use seelen_core::{
    state::{VirtualDesktopMonitor, VirtualDesktops, WorkspaceId},
    system_state::{MonitorId, WindowHandle},
};

use crate::utils::lock_free::TracedMutex;

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum VirtualDesktopEvent {
    DesktopCreated(WorkspaceId),
    DesktopDestroyed {
        id: WorkspaceId,
        snapshot: VirtualDesktops,
        version: u64,
    },
    SwitchingDesktop {
        snapshot: VirtualDesktops,
        version: u64,
    },
    /// Emitted once the workspace switch (and its settle grace period) is fully done.
    SwitchingFinished {
        snapshot: VirtualDesktops,
        version: u64,
    },
    DesktopChanged {
        monitor: MonitorId,
        workspace: WorkspaceId,
        snapshot: VirtualDesktops,
        version: u64,
    },
    /// Emitted when the virtual desktops state changes (e.g., wallpapers updated)
    StateChanged,
    // DesktopNameChanged(WorkspaceId, String),
    /* DesktopMoved {
        desktop: WorkspaceId,
        old_index: usize,
        new_index: usize,
    }, */
    WindowAdded {
        window: WindowHandle,
        desktop: WorkspaceId,
    },
    /// Emitted when a window is or moved of virtual desktop.
    WindowMoved {
        window: WindowHandle,
        desktop: WorkspaceId,
        snapshot: VirtualDesktops,
        version: u64,
    },
    WindowRemoved {
        window: WindowHandle,
    },
    /// A window's `Unminimized` that was a genuine user action (e.g. clicking a taskbar
    /// thumbnail or alt-tabbing to it), as opposed to an echo of `restore()` unminimizing the
    /// rest of a workspace's windows. Consumers that react to "the user brought this window
    /// back" (e.g. the TWM reactivating a stack tab) should listen for this instead of the raw
    /// `Unminimized` hook event, which fires for both cases indiscriminately.
    WindowUnminimizedByUser {
        window: WindowHandle,
    },
}

impl VirtualDesktopEvent {
    /// Returns the commit-time `(version, snapshot)` carried by executor-ordered events so
    /// webviews receive monotonic updates and stale snapshots can be dropped cleanly.
    pub fn snapshot(&self) -> Option<(u64, VirtualDesktops)> {
        match self {
            Self::SwitchingDesktop { snapshot, version }
            | Self::SwitchingFinished { snapshot, version }
            | Self::DesktopChanged {
                snapshot, version, ..
            }
            | Self::WindowMoved {
                snapshot, version, ..
            }
            | Self::DesktopDestroyed {
                snapshot, version, ..
            } => Some((*version, snapshot.clone())),
            _ => None,
        }
    }
}

/// Serializes webview snapshot publishing and drops any stale snapshot whose state version is
/// older than a version already emitted (e.g. an in-flight `WindowMoved` finishing after a newer
/// `rename_desktop` already published its updated name).
pub struct SnapshotPublisher {
    last_version: TracedMutex<u64>,
}

impl SnapshotPublisher {
    pub fn new() -> Self {
        Self {
            last_version: TracedMutex::new(0),
        }
    }

    pub fn publish<F>(&self, version: u64, snapshot: VirtualDesktops, emit: F) -> bool
    where
        F: FnOnce(VirtualDesktops),
    {
        let mut last = self.last_version.lock();
        if version <= *last {
            return false;
        }
        *last = version;
        emit(snapshot);
        true
    }
}

/// Builds the lookup indexes (workspace -> monitor, window -> workspace) of the given monitors.
pub fn get_indexes(
    monitors: &HashMap<MonitorId, VirtualDesktopMonitor>,
) -> (
    HashMap<WorkspaceId, MonitorId>,
    HashMap<WindowHandle, WorkspaceId>,
) {
    let mut workspace_index = HashMap::new();
    let mut window_index = HashMap::new();

    for (mid, m) in monitors {
        for row in m.workspaces.rows() {
            for space in row {
                workspace_index.insert(space.id.clone(), mid.clone());

                for window in &space.windows {
                    window_index.insert(window.handle, space.id.clone());
                }
            }
        }
    }

    (workspace_index, window_index)
}
