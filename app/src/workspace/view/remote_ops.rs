//! Fork (remote bridge): tab-group and tab-pin operations that need no desktop UI.
//!
//! The stock tab-group methods are driven by menus and the inline rename
//! editor. The phone app needs the same operations as plain calls, so this
//! file wraps them. It lives below `workspace::view` to reach the private
//! helpers without changing their visibility.

use warp_features::FeatureFlag;
use warpui::ViewContext;

use super::{Workspace, group_member_indices};
use crate::workspace::tab_group::{TabGroup, TabGroupId};

/// One tab-group change requested through the remote bridge.
#[derive(Debug, Clone)]
pub(crate) enum RemoteGroupOp {
    SetCollapsed {
        group_id: TabGroupId,
        collapsed: bool,
    },
    Rename {
        group_id: TabGroupId,
        name: Option<String>,
    },
    NewFromTab {
        tab_index: usize,
        name: Option<String>,
    },
    MoveTab {
        tab_index: usize,
        group_id: TabGroupId,
    },
    RemoveTab {
        tab_index: usize,
    },
    Ungroup {
        group_id: TabGroupId,
    },
    Close {
        group_id: TabGroupId,
    },
}

impl Workspace {
    /// Applies one tab-group change. Returns the id of the group it created, if any.
    pub(crate) fn apply_remote_group_op(
        &mut self,
        op: RemoteGroupOp,
        ctx: &mut ViewContext<Self>,
    ) -> Result<Option<TabGroupId>, String> {
        if !FeatureFlag::GroupedTabs.is_enabled() {
            return Err("tab groups are not enabled in this build".to_owned());
        }
        match op {
            RemoteGroupOp::SetCollapsed {
                group_id,
                collapsed,
            } => {
                let group = self.remote_group_mut(group_id)?;
                if group.collapsed != collapsed {
                    self.toggle_tab_group_collapsed(group_id, ctx);
                }
                Ok(None)
            }
            RemoteGroupOp::Rename { group_id, name } => {
                let group = self.remote_group_mut(group_id)?;
                group.name = name
                    .map(|name| name.trim().to_owned())
                    .filter(|n| !n.is_empty());
                ctx.dispatch_global_action("workspace:save_app", ());
                ctx.notify();
                Ok(None)
            }
            RemoteGroupOp::NewFromTab { tab_index, name } => self
                .remote_new_group_from_tab(tab_index, name, ctx)
                .map(Some),
            RemoteGroupOp::MoveTab {
                tab_index,
                group_id,
            } => {
                self.remote_group_mut(group_id)?;
                self.remote_check_tab_index(tab_index)?;
                self.move_tab_to_group(tab_index, group_id, ctx);
                Ok(None)
            }
            RemoteGroupOp::RemoveTab { tab_index } => {
                self.remote_check_tab_index(tab_index)?;
                self.remove_tab_from_group(tab_index, ctx);
                Ok(None)
            }
            RemoteGroupOp::Ungroup { group_id } => {
                self.remote_group_mut(group_id)?;
                self.ungroup_tabs(group_id, ctx);
                Ok(None)
            }
            RemoteGroupOp::Close { group_id } => {
                self.remote_group_mut(group_id)?;
                self.close_tab_group(group_id, ctx);
                Ok(None)
            }
        }
    }

    /// Pins a tab or takes its pin away, as the tab's own menu does: a tab
    /// that is pinned leaves its group and moves to the front, after the
    /// tabs that are pinned already.
    pub(crate) fn apply_remote_tab_pin(
        &mut self,
        tab_index: usize,
        pinned: bool,
        ctx: &mut ViewContext<Self>,
    ) -> Result<(), String> {
        if !FeatureFlag::PinnedTabs.is_enabled() {
            return Err("pinned tabs are not enabled in this build".to_owned());
        }
        self.remote_check_tab_index(tab_index)?;
        if pinned {
            self.pin_tab(tab_index, ctx);
        } else {
            self.unpin_tab(tab_index, ctx);
        }
        Ok(())
    }

    fn remote_group_mut(&mut self, group_id: TabGroupId) -> Result<&mut TabGroup, String> {
        self.tab_groups
            .get_mut(&group_id)
            .ok_or_else(|| "no such tab group".to_owned())
    }

    fn remote_check_tab_index(&self, tab_index: usize) -> Result<(), String> {
        if tab_index < self.tabs.len() {
            Ok(())
        } else {
            Err(format!("tab index {tab_index} is out of range"))
        }
    }

    /// Same steps as `new_tab_group_from_tab`, minus the inline rename editor
    /// that the desktop flow opens afterwards, and without activating the tab.
    fn remote_new_group_from_tab(
        &mut self,
        tab_index: usize,
        name: Option<String>,
        ctx: &mut ViewContext<Self>,
    ) -> Result<TabGroupId, String> {
        self.remote_check_tab_index(tab_index)?;
        let previous_group_id = self.tabs[tab_index].group_id;

        let mut group = TabGroup::new();
        group.name = name
            .map(|name| name.trim().to_owned())
            .filter(|n| !n.is_empty());
        let group_id = group.id;
        self.tab_groups.insert(group_id, group);

        let natural_target = previous_group_id
            .and_then(|gid| self.index_after_group(gid))
            .unwrap_or(tab_index);
        let target = self.clamp_to_unpinned_region(&self.tabs, natural_target);

        self.tabs[tab_index].group_id = Some(group_id);
        self.tabs[tab_index].pinned = false;
        self.move_tab_to_index(tab_index, target, ctx);
        debug_assert!(group_member_indices(&self.tabs, group_id).next().is_some());

        if let Some(previous_group_id) = previous_group_id {
            self.prune_empty_tab_group(previous_group_id, ctx);
        }
        ctx.dispatch_global_action("workspace:save_app", ());
        ctx.notify();
        Ok(group_id)
    }
}
