use accesskit::{Node, NodeId, Role, TreeId, TreeInfo, TreeUpdate};
use pelhaim_board::a11y::{CONSOLE_ID, WINDOW_ID};
use pelhaim_board::{A11yNode, A11yRole, ViewState};

/// A stable AccessKit id for a board node id, so a node keeps its identity across updates.
pub fn node_id(id: &str) -> NodeId {
    // FNV-1a: deterministic across runs, unlike std's randomly seeded hasher.
    let h = id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    NodeId(h)
}

/// The node keyboard input goes to. The console keeps focus while a popup is open
/// (Review Focus 5), matching `on_input`, which routes keys to a focused console first.
pub fn focus_id(view: &ViewState, nodes: &[A11yNode]) -> String {
    let present = |id: &str| nodes.iter().any(|n| n.id == id);
    let dialog = view.popup.as_ref().map(|p| format!("dialog:{}", p.alert.0));
    let train = view.selected.map(|t| format!("train:{}", t.0));
    if let Some(st) = &view.cmd_palette {
        let row = format!("palette:{}", st.highlighted);
        return if present(&row) { row } else { "palette".into() };
    }
    if let Some(tv) = &view.train_view {
        if view.console_focused && present("train-view:talk") {
            return "train-view:talk".into();
        }
        if view.console_focused {
            return CONSOLE_ID.into();
        }
        let review = view
            .review
            .as_ref()
            .map(|r| format!("review:{}", r.station.0));
        let panel = match tv.focus {
            pelhaim_board::Panel::Progress => {
                format!("train-view:progress:{}", tv.progress_sel)
            }
            pelhaim_board::Panel::Conversation => tv
                .row
                .map(pelhaim_board::a11y::train_view_row_id)
                .unwrap_or_else(|| "train-view:conversation".into()),
            pelhaim_board::Panel::Decisions => {
                format!("train-view:decision:{}", tv.decisions_sel)
            }
        };
        let group = match tv.focus {
            pelhaim_board::Panel::Progress => "train-view:progress",
            pelhaim_board::Panel::Conversation => "train-view:conversation",
            pelhaim_board::Panel::Decisions => "train-view:decisions",
        };
        return [dialog, review, Some(panel), Some(group.into())]
            .into_iter()
            .flatten()
            .find(|id| present(id))
            .unwrap_or_else(|| "train-view".into());
    }
    if view.console_focused {
        return CONSOLE_ID.into();
    }
    [dialog, train]
        .into_iter()
        .flatten()
        .find(|id| present(id))
        .unwrap_or_else(|| WINDOW_ID.into())
}

pub fn tree_update(nodes: &[A11yNode], focus: &str) -> TreeUpdate {
    let nodes = nodes
        .iter()
        .map(|n| {
            let mut node = Node::new(role(n.role));
            node.set_label(n.name.as_str());
            node.set_children(n.children.iter().map(|c| node_id(c)).collect::<Vec<_>>());
            (node_id(&n.id), node)
        })
        .collect();
    TreeUpdate {
        nodes,
        tree: Some(TreeInfo::new(node_id(WINDOW_ID))),
        tree_id: TreeId::ROOT,
        focus: node_id(focus),
    }
}

fn role(r: A11yRole) -> Role {
    match r {
        A11yRole::Window => Role::Window,
        A11yRole::Group => Role::List,
        A11yRole::Train | A11yRole::Station => Role::ListItem,
        A11yRole::Dialog => Role::Dialog,
        A11yRole::Checkbox => Role::CheckBox,
        A11yRole::Button => Role::Button,
        A11yRole::TextInput => Role::TextInput,
        A11yRole::Text => Role::Label,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pelhaim_board::{PopupState, a11y_tree, sync};
    use pelhaim_core::testkit::sample_board;

    /// M3c: focus follows the train view's panel, its selected row and its talk field.
    #[test]
    fn focus_follows_the_train_view() {
        let snap = sample_board();
        let mut view = ViewState::default();
        let t = pelhaim_core::TrainId(2);
        pelhaim_board::open_train_view(
            &mut view,
            &snap,
            pelhaim_core::conversation::ConvTarget::Train(t),
        );
        let focus = |view: &ViewState| {
            let nodes = a11y_tree(&snap, view);
            focus_id(view, &nodes)
        };
        assert_eq!(focus(&view), "train-view:conversation");
        view.train_view.as_mut().unwrap().focus = pelhaim_board::Panel::Progress;
        assert_eq!(focus(&view), "train-view:progress:0");
        view.console_focused = true;
        assert_eq!(focus(&view), "train-view:talk");
    }

    #[test]
    fn tree_update_names_match_board() {
        let snap = sample_board();
        let view = ViewState::default();
        let nodes = a11y_tree(&snap, &view);
        let up = tree_update(&nodes, &focus_id(&view, &nodes));
        assert_eq!(up.nodes.len(), nodes.len());
        assert_eq!(up.tree.as_ref().map(|t| t.root), Some(node_id(WINDOW_ID)));
        assert_eq!(up.focus, node_id(WINDOW_ID));
        let named = |want: &str| {
            up.nodes
                .iter()
                .find(|(_, n)| n.label() == Some(want))
                .map(|(id, n)| (*id, n.role()))
        };
        let (train, role) = named(
            "Train 1423, SAFEASCENT, waiting on you: Proceed to C1?, 2 agents: \
             1423 Claude session (waiting on you: Proceed to C1?); \
             1424 Risk model check (working)",
        )
        .expect("train node");
        assert_eq!(role, Role::ListItem);
        let line = up
            .nodes
            .iter()
            .find(|(_, n)| n.children().contains(&train))
            .expect("the train hangs off its line");
        assert_eq!(line.1.role(), Role::List);
        assert_eq!(
            named("DISPATCH console").map(|n| n.1),
            Some(Role::TextInput)
        );
    }

    #[test]
    fn node_ids_are_stable_and_distinct() {
        assert_eq!(node_id("train:3"), node_id("train:3"));
        assert_ne!(node_id("train:3"), node_id("train:4"));
        assert_ne!(node_id(WINDOW_ID), node_id(CONSOLE_ID));
    }

    #[test]
    fn popup_never_takes_focus_from_the_console() {
        let snap = sample_board();
        let mut view = ViewState {
            console_focused: true,
            ..ViewState::default()
        };
        sync(&mut view, &snap);
        assert!(view.popup.is_some(), "sample_board auto-opens an alert");
        assert!(view.console_focused);
        let nodes = a11y_tree(&snap, &view);
        assert_eq!(focus_id(&view, &nodes), CONSOLE_ID);

        view.console_focused = false;
        let nodes = a11y_tree(&snap, &view);
        let ps: &PopupState = view.popup.as_ref().unwrap();
        assert_eq!(focus_id(&view, &nodes), format!("dialog:{}", ps.alert.0));
    }
}
