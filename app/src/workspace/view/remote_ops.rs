//! Fork (remote bridge): tab-group, tab-pin, tab-rename and tab-move operations that need no desktop UI.
//!
//! The stock tab-group methods are driven by menus and the inline rename
//! editor. The phone app needs the same operations as plain calls, so this
//! file wraps them. It lives below `workspace::view` to reach the private
//! helpers without changing their visibility.

use std::collections::HashMap;

use warp_features::FeatureFlag;
use warpui::elements::DraggableState;
use warpui::{EntityId, ViewContext};

use super::{TransferredTab, Workspace, group_member_index_range, group_member_indices};
use crate::launch_configs::launch_config::WindowTemplate;
use crate::tab::{SelectedTabColor, TabData};
use crate::workspace::tab_group::{TabGroup, TabGroupId};

/// A tab on its way from one window into another, what runs in it included.
pub(crate) struct TabOnTheWay {
    tab: TransferredTab,
    group: Option<TabGroup>,
    pinned: bool,
}

impl TabOnTheWay {
    pub(crate) fn view(&self) -> EntityId {
        self.tab.pane_group.id()
    }
}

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
}

impl Workspace {
    /// Opens the tabs of a layout in this window, beside the tabs it has, the way a launch
    /// configuration opens into the active window (`open_launch_config_window`): a group of
    /// the layout becomes a new group here. Gives the tabs it opened, in the order of the
    /// layout.
    pub(crate) fn remote_open_layout(
        &mut self,
        window: WindowTemplate,
        ctx: &mut ViewContext<Self>,
    ) -> Vec<EntityId> {
        let before: Vec<EntityId> = self.tabs.iter().map(|tab| tab.pane_group.id()).collect();
        self.open_launch_config_window(window, ctx);
        made_since(&before, self.tabs.iter().map(|tab| tab.pane_group.id()))
    }

    /// All tabs of this window, to be taken over by another one. The caller moves their views
    /// there and closes this window with `close_window_for_content_transfer`.
    pub(crate) fn remote_give_away_tabs(
        &mut self,
        ctx: &mut ViewContext<Self>,
    ) -> Vec<TabOnTheWay> {
        let tabs: Vec<TabOnTheWay> = (0..self.tabs.len())
            .filter_map(|index| {
                let mut tab = self.tab_transfer_info_at_index(index, ctx)?;
                tab.draggable_state = DraggableState::default();
                let data = &self.tabs[index];
                Some(TabOnTheWay {
                    tab,
                    group: data
                        .group_id
                        .and_then(|group| self.tab_groups.get(&group).cloned()),
                    pinned: data.pinned,
                })
            })
            .collect();
        for tab in &tabs {
            self.prepare_for_transferred_tab_attach(&tab.tab.pane_group, ctx);
        }
        tabs
    }

    /// Puts the tabs of another window behind this one's, in their order. A tab of a group joins
    /// the group of that name here, or brings its group along. The tab in front stays in front.
    pub(crate) fn remote_take_over_tabs(
        &mut self,
        tabs: Vec<TabOnTheWay>,
        ctx: &mut ViewContext<Self>,
    ) {
        let front = self
            .tabs
            .get(self.active_tab_index)
            .map(|tab| tab.pane_group.id());
        let mut groups: HashMap<TabGroupId, TabGroupId> = HashMap::new();
        for TabOnTheWay { tab, group, pinned } in tabs {
            let group_id = group.map(|group| {
                *groups.entry(group.id).or_insert_with(|| {
                    let same = self
                        .tab_groups
                        .values()
                        .find(|here| here.name.is_some() && here.name == group.name)
                        .map(|here| here.id);
                    same.unwrap_or_else(|| {
                        let mut new = TabGroup::new();
                        new.name = group.name.clone();
                        new.color = group.color;
                        new.collapsed = group.collapsed;
                        let id = new.id;
                        self.tab_groups.insert(id, new);
                        id
                    })
                })
            });
            // Behind the members of its group, which stand together; a pinned one behind the
            // pinned; any other at the end.
            let pinned = pinned && group_id.is_none();
            let index = group_id
                .and_then(|group| group_member_index_range(&self.tabs, group))
                .map(|(_, last)| last + 1)
                .or_else(|| {
                    pinned.then(|| {
                        self.tabs
                            .iter()
                            .rposition(|tab| tab.pinned)
                            .map_or(0, |last| last + 1)
                    })
                })
                .unwrap_or(self.tabs.len());
            let view = tab.pane_group;
            ctx.subscribe_to_view(&view, move |me, pane_group, event, ctx| {
                me.handle_file_tree_event(pane_group, event, ctx)
            });
            self.tab_mru_order.push(view.id());
            let mut data = TabData::new(view);
            data.selected_color = tab
                .color
                .map_or(SelectedTabColor::Unset, SelectedTabColor::Color);
            data.group_id = group_id;
            data.pinned = pinned;
            self.tabs.insert(index, data);
        }
        self.remote_bring_to_front(front, ctx);
    }

    /// Tabs that only wait for a session that is open in another tab of this window: that one
    /// takes the place, the group, the color and the name of the one that waits, which is
    /// closed. `pairs`: the tab that waits and the one with the session. When several wait for
    /// one session, the first has the place.
    pub(crate) fn remote_replace_waiting_tabs(
        &mut self,
        pairs: &[(String, String)],
        ctx: &mut ViewContext<Self>,
    ) -> usize {
        let mut front = self
            .tabs
            .get(self.active_tab_index)
            .map(|tab| tab.pane_group.id());
        let mut placed: Vec<&str> = Vec::new();
        let mut closed = 0;
        for (waiting, live) in pairs {
            let place = |tabs: &[TabData], id: &str| {
                tabs.iter()
                    .position(|tab| tab.pane_group.id().to_string() == id)
            };
            let (Some(at), Some(from)) = (place(&self.tabs, waiting), place(&self.tabs, live))
            else {
                continue;
            };
            if at == from {
                continue;
            }
            let (waits, runs) = (
                self.tabs[at].pane_group.clone(),
                self.tabs[from].pane_group.clone(),
            );
            if front == Some(waits.id()) {
                front = Some(runs.id());
            }
            if !placed.contains(&live.as_str()) {
                placed.push(live);
                let name = waits.as_ref(ctx).given_name(ctx);
                if name.is_some() && runs.as_ref(ctx).given_name(ctx).is_none() {
                    runs.update(ctx, |tab, ctx| tab.set_custom_title_only(name, ctx));
                }
                // The two change places; group, pin and color stay with the place.
                self.tabs.swap(at, from);
                let (low, high) = (at.min(from), at.max(from));
                let (left, right) = self.tabs.split_at_mut(high);
                let (one, other) = (&mut left[low], &mut right[0]);
                std::mem::swap(&mut one.group_id, &mut other.group_id);
                std::mem::swap(&mut one.pinned, &mut other.pinned);
                std::mem::swap(&mut one.selected_color, &mut other.selected_color);
            }
            if let Some(index) = place(&self.tabs, waiting) {
                self.remove_tab(index, false, true, ctx);
                closed += 1;
            }
        }
        self.remote_bring_to_front(front, ctx);
        closed
    }

    fn remote_bring_to_front(&mut self, tab: Option<EntityId>, ctx: &mut ViewContext<Self>) {
        if let Some(index) = self
            .tabs
            .iter()
            .position(|known| Some(known.pane_group.id()) == tab)
        {
            self.activate_tab_internal(index, ctx);
        }
        ctx.dispatch_global_action("workspace:save_app", ());
        ctx.notify();
    }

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

    /// Gives a tab a name of its own, or (`None`) takes it away so that the tab
    /// shows what runs in it again. In whichever window the tab is, in front or
    /// not, and without moving the keyboard there. The tab list is drawn again:
    /// the pane group that holds the name does not see to that.
    pub(crate) fn apply_remote_tab_rename(
        &mut self,
        tab_index: usize,
        title: Option<&str>,
        ctx: &mut ViewContext<Self>,
    ) -> Result<(), String> {
        self.remote_check_tab_index(tab_index)?;
        let title = title
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned);
        let pane_group = self.tabs[tab_index].pane_group.clone();
        // Its star goes along, whoever renames the tab.
        let favorite = self.favorite_of_tab(&pane_group, ctx);
        pane_group.update(ctx, |pane_group, ctx| {
            pane_group.set_custom_title_only(title, ctx);
            ctx.notify();
        });
        self.favorite_goes_by_new_name(favorite, &pane_group, ctx);
        ctx.dispatch_global_action("workspace:save_app", ());
        ctx.notify();
        Ok(())
    }

    /// Puts a tab right before or right after another tab of the same window.
    /// `group` says which group it belongs to there (`Some(None)`: none); left
    /// out, it is the other tab's group. Refused when the place would cut a
    /// group in two, and between the pinned tabs and the rest.
    pub(crate) fn apply_remote_tab_move(
        &mut self,
        tab_index: usize,
        anchor_index: usize,
        after: bool,
        group: Option<Option<TabGroupId>>,
        ctx: &mut ViewContext<Self>,
    ) -> Result<(), String> {
        self.remote_check_tab_index(tab_index)?;
        self.remote_check_tab_index(anchor_index)?;
        if tab_index == anchor_index {
            return Err("a tab cannot be put next to itself".to_owned());
        }
        let group = group.unwrap_or(self.tabs[anchor_index].group_id);
        if let Some(group_id) = group {
            if !FeatureFlag::GroupedTabs.is_enabled() {
                return Err("tab groups are not enabled in this build".to_owned());
            }
            self.remote_group_mut(group_id)?;
        }
        if self.tabs[tab_index].pinned != self.tabs[anchor_index].pinned {
            return Err(
                "a pinned tab stays with the pinned tabs: pin or unpin it first".to_owned(),
            );
        }
        // The row as it would be.
        let mut row = self.tabs.iter().map(|tab| tab.group_id).collect::<Vec<_>>();
        row.remove(tab_index);
        row.insert(remote_slot(tab_index, anchor_index, after), group);
        if !groups_are_runs(&row) {
            return Err(
                "a tab of another group, or of none, cannot stand inside a group".to_owned(),
            );
        }

        let tab = self.tabs[tab_index].pane_group.id();
        let anchor = self.tabs[anchor_index].pane_group.id();
        if self.tabs[tab_index].group_id != group {
            // These see to the pin, to a group that is left empty, and to a folded group.
            match group {
                Some(group_id) => self.move_tab_to_group(tab_index, group_id, ctx),
                None => self.remove_tab_from_group(tab_index, ctx),
            }
        }
        let place = |id| self.tabs.iter().position(|tab| tab.pane_group.id() == id);
        let (Some(from), Some(anchor)) = (place(tab), place(anchor)) else {
            return Err("the tab is gone".to_owned());
        };
        // Counted as `Vec::insert` counts, before the tab is taken out.
        self.move_tab_to_index(from, if after { anchor + 1 } else { anchor }, ctx);
        ctx.dispatch_global_action("workspace:save_app", ());
        ctx.notify();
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

/// Where the tab at `from` stands once it is taken out and put right before
/// (or `after`) the tab that stood at `anchor`.
fn remote_slot(from: usize, anchor: usize, after: bool) -> usize {
    let before_taking_out = if after { anchor + 1 } else { anchor };
    if before_taking_out > from {
        before_taking_out - 1
    } else {
        before_taking_out
    }
}

/// Every group is one run of tabs: none comes up again after another tab.
fn groups_are_runs<T: PartialEq>(row: &[Option<T>]) -> bool {
    let mut closed: Vec<&T> = Vec::new();
    let mut open: Option<&T> = None;
    for group in row {
        let group = group.as_ref();
        if group == open {
            continue;
        }
        if let Some(left) = open {
            closed.push(left);
        }
        if group.is_some_and(|group| closed.contains(&group)) {
            return false;
        }
        open = group;
    }
    true
}

/// What is there `now` and was not there `before`, in the order it was made. A view gets the
/// next number when it is made, and the tabs of a layout are made in its order: so this is the
/// order of the layout, also when a pinned group has moved some of them to the front of the
/// window since.
pub(crate) fn made_since<T: Copy + Ord>(before: &[T], now: impl Iterator<Item = T>) -> Vec<T> {
    let mut made: Vec<T> = now.filter(|id| !before.contains(id)).collect();
    made.sort();
    made
}

#[cfg(test)]
mod tests {
    use super::{groups_are_runs, made_since, remote_slot};

    /// The tabs a layout opened are told in the order of the layout, wherever in the window
    /// they stand now.
    #[test]
    fn the_tabs_a_layout_opened_in_its_order() {
        // The window had 3 and 5. The layout made 11, 12 and 13, and its pinned group moved
        // 12 and 13 to the front.
        let now = [12, 13, 3, 5, 11];
        assert_eq!(made_since(&[3, 5], now.into_iter()), vec![11, 12, 13]);
        // A new window: all of its tabs.
        assert_eq!(made_since(&[], [8, 7].into_iter()), vec![7, 8]);
        // Nothing was opened.
        assert_eq!(made_since(&[3, 5], [5, 3].into_iter()), Vec::<u32>::new());
    }

    /// The row after the move, as `apply_remote_tab_move` works it out.
    fn moved(
        row: &[Option<u8>],
        from: usize,
        anchor: usize,
        after: bool,
        group: Option<u8>,
    ) -> Vec<Option<u8>> {
        let mut row = row.to_vec();
        row.remove(from);
        row.insert(remote_slot(from, anchor, after), group);
        row
    }

    #[test]
    fn a_tab_lands_next_to_the_other() {
        // Tabs a b c d e, by place.
        let order = |from, anchor, after| {
            let mut tabs = vec!['a', 'b', 'c', 'd', 'e'];
            let tab = tabs.remove(from);
            tabs.insert(remote_slot(from, anchor, after), tab);
            tabs.into_iter().collect::<String>()
        };
        assert_eq!(order(0, 3, false), "bcade");
        assert_eq!(order(0, 3, true), "bcdae");
        assert_eq!(order(4, 1, false), "aebcd");
        assert_eq!(order(4, 1, true), "abecd");
        assert_eq!(order(2, 1, true), "abcde");
        assert_eq!(order(2, 3, false), "abcde");
        assert_eq!(order(0, 4, true), "bcdea");
        assert_eq!(order(4, 0, false), "eabcd");
    }

    #[test]
    fn a_group_stays_one_run() {
        let row = [None, Some(1), Some(1), None, Some(2), Some(2), None];
        assert!(groups_are_runs(&row));
        assert!(groups_are_runs::<u8>(&[]));
        assert!(!groups_are_runs(&[Some(1), None, Some(1)]));
        assert!(!groups_are_runs(&[Some(1), Some(2), Some(1)]));
        // Within its group, and to either end of it.
        assert!(groups_are_runs(&moved(&row, 2, 1, false, Some(1))));
        assert!(groups_are_runs(&moved(&row, 0, 2, true, Some(1))));
        assert!(groups_are_runs(&moved(&row, 0, 1, false, Some(1))));
        // Out of it, to right behind it; and between two groups that touch.
        assert!(groups_are_runs(&moved(&row, 1, 2, true, None)));
        let touching = [Some(1), Some(1), Some(2), Some(2), None];
        assert!(groups_are_runs(&moved(&touching, 4, 1, true, None)));
        assert!(groups_are_runs(&moved(&touching, 4, 1, true, Some(1))));
        assert!(groups_are_runs(&moved(&touching, 4, 2, false, Some(2))));
        // Not into the middle of a group it does not belong to.
        assert!(!groups_are_runs(&moved(&row, 0, 1, true, None)));
        assert!(!groups_are_runs(&moved(&row, 4, 1, true, Some(2))));
        assert!(!groups_are_runs(&moved(&row, 0, 4, true, Some(1))));
    }
}
