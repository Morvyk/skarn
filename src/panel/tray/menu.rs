//! A tray item's D-Bus menu (03 §6.5, 01 §7.3.4, UX §5): the helper's [`MenuTree`] as the kit's
//! cascading [`MenuModel`], and the conversation that keeps it up to date.
//!
//! # The tree
//!
//! The helper sends a dbusmenu tree already cut to the bounds (depth 8, 1000 nodes), invisible
//! nodes left out, mnemonics resolved (`_File` → `File`, the letter kept in `access_key` in its
//! case) and shortcuts written out (`Ctrl+Q`). Each node becomes a kit row with the node's id:
//! separators, check boxes and radio items, 16 px icons (a theme name Skarn looks up, or a picture
//! the helper decoded), disabled rows, shortcut text. A submenu whose entries were not read yet is
//! the kit's pending "…"; one that was read and holds nothing says so.
//!
//! # The conversation
//!
//! 1. A click opens the menu at once with one pending row "…" above the item, and asks the helper
//!    for the tree (`MenuOpen`, which calls `AboutToShow(0)` and reads it).
//! 2. The answer replaces the pending row; "No response" when the program did not answer within
//!    the request's 2 s (or failed); the menu closes when the item or the helper went away
//!    (`Gone`, a `MenuGone`), and when the item registered again (its generation moved on).
//! 3. A submenu opening (after 200 ms of rest, a click, or →) is told to the program
//!    (`MenuEvent { Opened }` on its node); the helper reads its entries and sends the whole tree
//!    again (`MenuChanged`), as it does whenever the program changes the menu while it is open.
//!    Each new tree replaces the model with the submenus that are still in it kept open
//!    ([`MenuStack::replace_model`](crate::ui::kit::widgets::menu::MenuStack::replace_model)), so
//!    the keyboard's row stays where it was by its id.
//! 4. A chosen row is `MenuEvent { Clicked }` with a token minted for the click (ARC-9), then the
//!    menu closes; closing it without a choice, or after one, tells the helper (`MenuClosed`),
//!    which stops following the program's changes.
//!
//! Answers are matched to the opening they belong to by a serial, so the answer to a menu closed
//! meanwhile (the helper answers a superseded `MenuOpen` with `Gone`) never reaches a newer one.

use std::collections::BTreeSet;

use skarn_panel_proto::panel::{
    Answer, Failure, IconRef, ItemId, MenuEventKind, MenuKind as NodeKind, MenuNode, MenuTree, Req, Toggle,
};

use super::Cell;
use crate::{
    panel::{
        component::{Intent, PopupId},
        core::{images, PanelEvent, ReplyTarget},
        strings,
    },
    ui::kit::{
        widgets::menu::{MenuIcon, MenuItem, MenuKind, MenuModel, MenuOutcome, PENDING_LABEL},
        Rect,
    },
};

/// How narrow a tray menu's levels get (UX §5).
pub const MENU_WIDTH: i32 = 260;

/// The kit's row id of dbusmenu node `node` (ids are the nodes' own, bit for bit).
pub fn row(node: i32) -> u32 {
    node as u32
}

/// The dbusmenu node of the kit's row `id`.
pub fn node(id: u32) -> i32 {
    id as i32
}

/// `tree` as the kit's menu; `read` holds the submenus the helper was asked to read (an empty
/// one of those is read, not pending).
pub fn model(tree: &MenuTree, read: &BTreeSet<i32>) -> MenuModel {
    level(&tree.root.children, read)
}

fn level(nodes: &[MenuNode], read: &BTreeSet<i32>) -> MenuModel {
    MenuModel::new(nodes.iter().map(|node| item(node, read)).collect(), MENU_WIDTH)
}

/// One node as a row (see the module documentation).
fn item(node: &MenuNode, read: &BTreeSet<i32>) -> MenuItem {
    let kind = match (node.kind, node.submenu, node.toggle) {
        (NodeKind::Separator, ..) => MenuKind::Separator,
        (NodeKind::Normal, true, _) if !node.children.is_empty() => {
            MenuKind::Submenu(Some(level(&node.children, read)))
        }
        (NodeKind::Normal, true, _) if read.contains(&node.id) => {
            MenuKind::Submenu(Some(single(strings::TRAY_MENU_EMPTY)))
        }
        (NodeKind::Normal, true, _) => MenuKind::Submenu(None),
        (NodeKind::Normal, false, Toggle::Check(on)) => MenuKind::Check(on),
        (NodeKind::Normal, false, Toggle::Radio(on)) => MenuKind::Radio(on),
        (NodeKind::Normal, false, Toggle::None) => MenuKind::Normal,
    };
    MenuItem {
        id: row(node.id),
        label: node.label.clone(),
        icon: icon(&node.icon),
        kind,
        enabled: node.enabled,
        danger: false,
        shortcut: node.shortcut.clone(),
    }
}

/// A row's icon: a theme name Skarn looks up, or the picture the helper decoded.
fn icon(icon: &IconRef) -> Option<MenuIcon> {
    match icon {
        IconRef::None => None,
        IconRef::Name(name) => Some(MenuIcon::Theme(name.clone())),
        IconRef::Image(id) => Some(MenuIcon::Image(images::key(*id))),
    }
}

/// A level of one disabled row `label`.
fn single(label: &str) -> MenuModel {
    MenuModel::new(
        vec![MenuItem {
            enabled: false,
            ..MenuItem::new(0, label)
        }],
        MENU_WIDTH,
    )
}

/// The menu while its tree is on its way: one disabled "…".
pub fn pending() -> MenuModel {
    single(PENDING_LABEL)
}

/// The menu of a program that did not answer.
pub fn no_response() -> MenuModel {
    single(strings::TRAY_NO_RESPONSE)
}

/// The menu popup of tray item `item` (its generation as of the opening).
pub fn owner(item: ItemId, generation: u32) -> PopupId {
    PopupId::TrayMenu { item, generation }
}

/// Where an open menu's conversation is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// The tree was asked for.
    Waiting,
    Shown,
    NoResponse,
}

/// The tray's open menu.
#[derive(Clone, Debug, PartialEq)]
struct OpenMenu {
    item: ItemId,
    generation: u32,
    /// The opening's serial: its answer's [`ReplyTarget::Menu`] `popup`.
    serial: u64,
    phase: Phase,
    /// The submenus the helper was asked to read.
    read: BTreeSet<i32>,
}

impl OpenMenu {
    fn owner(&self) -> PopupId {
        owner(self.item, self.generation)
    }
}

/// The tray's menu: at most one open (see the module documentation).
#[derive(Debug, Default)]
pub struct TrayMenus {
    open: Option<OpenMenu>,
    serial: u64,
    /// The open menu's item went away or registered again: it closes at the next turn.
    gone: bool,
}

impl TrayMenus {
    /// Whether `item`'s menu is open.
    pub fn is_open_for(&self, item: ItemId) -> bool {
        self.open.as_ref().is_some_and(|open| open.item == item)
    }

    /// Opens the menu of `item` (at `generation`) above its cell on `output`, or closes it when
    /// it is the open one (a second click on the item). Another open menu or popup closes first.
    pub fn toggle(&mut self, item: ItemId, generation: u32, output: &str) -> Vec<Intent> {
        if self.is_open_for(item) {
            return self.close();
        }
        let mut intents = self.close();
        self.serial += 1;
        self.gone = false;
        self.open = Some(OpenMenu {
            item,
            generation,
            serial: self.serial,
            phase: Phase::Waiting,
            read: BTreeSet::new(),
        });
        intents.extend([
            Intent::ClosePopup,
            Intent::Menu {
                owner: owner(item, generation),
                model: pending(),
                output: output.to_owned(),
                // Above the cell the click came from.
                anchor: Rect::default(),
            },
            Intent::Helper {
                body: Req::MenuOpen { item, generation },
                target: ReplyTarget::Menu {
                    item,
                    popup: self.serial,
                },
            },
        ]);
        intents
    }

    /// Closes the open menu and tells the helper.
    pub fn close(&mut self) -> Vec<Intent> {
        let Some(open) = self.open.take() else {
            return Vec::new();
        };
        vec![
            Intent::CloseMenu { owner: open.owner() },
            Intent::Helper {
                body: Req::MenuClosed { item: open.item },
                target: ReplyTarget::None,
            },
        ]
    }

    /// Closes the open menu without telling the helper (it or the item is gone already).
    fn drop_open(&mut self) -> Vec<Intent> {
        match self.open.take() {
            Some(open) => vec![Intent::CloseMenu { owner: open.owner() }],
            None => Vec::new(),
        }
    }

    /// The tray's items as the helper's `Done` left them: the open menu goes when its item did,
    /// or when it registered again (a new generation: another menu, perhaps another program).
    pub fn items_changed(&mut self, cells: &[Cell]) {
        if let Some(open) = &self.open {
            let there = cells
                .iter()
                .any(|cell| cell.id == open.item && cell.generation == open.generation);
            self.gone |= !there;
        }
    }

    /// The turn's events the tray takes ([`super::takes`]), after [`TrayMenus::items_changed`].
    pub fn events(&mut self, events: &[PanelEvent]) -> Vec<Intent> {
        let mut intents = Vec::new();
        if std::mem::take(&mut self.gone) {
            intents.extend(self.close());
        }
        for event in events.iter().filter(|event| super::takes(event)) {
            intents.extend(self.event(event));
        }
        intents
    }

    fn event(&mut self, event: &PanelEvent) -> Vec<Intent> {
        let Some(open) = self.open.as_mut() else {
            return Vec::new();
        };
        match event {
            PanelEvent::Reply {
                target: ReplyTarget::Menu { item, popup },
                result,
            } if *item == open.item && *popup == open.serial => match result {
                Ok(Answer::Menu(tree)) => {
                    open.phase = Phase::Shown;
                    vec![Intent::MenuModel {
                        owner: open.owner(),
                        model: model(tree, &open.read),
                    }]
                }
                Ok(_) => Vec::new(),
                Err(Failure::Gone | Failure::HelperGone) => self.drop_open(),
                Err(_) => {
                    open.phase = Phase::NoResponse;
                    vec![Intent::MenuModel {
                        owner: open.owner(),
                        model: no_response(),
                    }]
                }
            },
            PanelEvent::MenuChanged { item, generation, tree }
                if *item == open.item && *generation == open.generation =>
            {
                open.phase = Phase::Shown;
                vec![Intent::MenuModel {
                    owner: open.owner(),
                    model: model(tree, &open.read),
                }]
            }
            PanelEvent::MenuGone { item } if *item == open.item => self.drop_open(),
            _ => Vec::new(),
        }
    }

    /// What became of the menu `owner` (see the module documentation).
    pub fn outcome(&mut self, owner: &PopupId, outcome: MenuOutcome) -> Vec<Intent> {
        let Some(open) = self.open.as_mut().filter(|open| open.owner() == *owner) else {
            return Vec::new();
        };
        let (item, generation) = (open.item, open.generation);
        match outcome {
            MenuOutcome::Opened(path) => {
                let Some(&last) = path.last() else {
                    return Vec::new();
                };
                open.read.insert(node(last));
                vec![Intent::TrayMenuEvent {
                    item,
                    generation,
                    node: node(last),
                    event: MenuEventKind::Opened,
                }]
            }
            MenuOutcome::Activated(path) => {
                // The stack closed itself.
                self.open = None;
                let closed = Intent::Helper {
                    body: Req::MenuClosed { item },
                    target: ReplyTarget::None,
                };
                match path.last() {
                    Some(&last) => vec![
                        Intent::TrayMenuEvent {
                            item,
                            generation,
                            node: node(last),
                            event: MenuEventKind::Clicked,
                        },
                        closed,
                    ],
                    None => vec![closed],
                }
            }
            MenuOutcome::Closed => {
                self.open = None;
                vec![Intent::Helper {
                    body: Req::MenuClosed { item },
                    target: ReplyTarget::None,
                }]
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::ImageId;

    use super::*;
    use crate::panel::fixtures;

    fn opened() -> (TrayMenus, PopupId) {
        let mut menus = TrayMenus::default();
        let intents = menus.toggle(fixtures::TRAY_NETWORK, 1, "OUT");
        let owner = owner(fixtures::TRAY_NETWORK, 1);
        assert_eq!(
            intents,
            [
                Intent::ClosePopup,
                Intent::Menu {
                    owner: owner.clone(),
                    model: pending(),
                    output: "OUT".into(),
                    anchor: Rect::default(),
                },
                Intent::Helper {
                    body: Req::MenuOpen {
                        item: fixtures::TRAY_NETWORK,
                        generation: 1
                    },
                    target: ReplyTarget::Menu {
                        item: fixtures::TRAY_NETWORK,
                        popup: 1
                    },
                },
            ]
        );
        (menus, owner)
    }

    fn answer(serial: u64, result: Result<Answer, Failure>) -> PanelEvent {
        PanelEvent::Reply {
            target: ReplyTarget::Menu {
                item: fixtures::TRAY_NETWORK,
                popup: serial,
            },
            result,
        }
    }

    #[test]
    fn menu_mnemonics_and_toggles_render_model() {
        let model = model(&fixtures::tray_menu(), &BTreeSet::new());
        assert_eq!(model.min_width, MENU_WIDTH);
        let ids: Vec<u32> = model.items.iter().map(|item| item.id).collect();
        assert_eq!(ids, [1, 2, 3, 4, 5, 6]);
        // The label as the helper resolved it, its case kept; the check mark.
        let enable = &model.items[0];
        assert_eq!(
            (enable.label.as_str(), &enable.kind),
            ("Enable Networking", &MenuKind::Check(true))
        );
        assert_eq!(model.items[2].kind, MenuKind::Separator);
        let info = &model.items[3];
        assert_eq!(info.shortcut.as_deref(), Some("Ctrl+I"));
        assert_eq!(info.icon, Some(MenuIcon::Theme("dialog-information".into())));
        // Three levels: Wi-Fi's radio items and separator, then its own submenu, one row disabled.
        let wifi = model.at(&[2]).expect("Wi-Fi was read");
        assert_eq!(wifi.items[0].kind, MenuKind::Radio(true));
        assert_eq!(wifi.items[1].kind, MenuKind::Radio(false));
        assert_eq!(wifi.items[2].kind, MenuKind::Separator);
        let more = model.at(&[2, 24]).expect("More Networks was read");
        assert_eq!(more.items[1].label, "Café");
        assert!(!more.items[1].enabled);
        // VPN was not read: pending; once asked for, read and empty.
        assert_eq!(model.items[4].kind, MenuKind::Submenu(None));
        let read = BTreeSet::from([5]);
        let vpn = self::model(&fixtures::tray_menu(), &read);
        let empty = vpn.at(&[5]).expect("read");
        assert_eq!(empty.items[0].label, strings::TRAY_MENU_EMPTY);
        assert!(!empty.items[0].enabled);
        // A picture the helper decoded is drawn from the image store.
        let image = ImageId([7; 16]);
        assert_eq!(icon(&IconRef::Image(image)), Some(MenuIcon::Image(images::key(image))));
        // Node ids go to rows and back unchanged, negative ones too.
        assert_eq!(node(row(-3)), -3);
    }

    #[test]
    fn the_answer_fills_the_menu_and_a_late_one_is_ignored() {
        let (mut menus, owner) = opened();
        let tree = fixtures::tray_menu();
        // An answer to an older opening does nothing.
        assert!(menus.events(&[answer(0, Ok(Answer::Menu(tree.clone())))]).is_empty());
        assert_eq!(
            menus.events(&[answer(1, Ok(Answer::Menu(tree.clone())))]),
            [Intent::MenuModel {
                owner: owner.clone(),
                model: model(&tree, &BTreeSet::new()),
            }]
        );
        // A submenu opens: the program hears of it, and its read tree keeps it.
        assert_eq!(
            menus.outcome(&owner, MenuOutcome::Opened(vec![5])),
            [Intent::TrayMenuEvent {
                item: fixtures::TRAY_NETWORK,
                generation: 1,
                node: 5,
                event: MenuEventKind::Opened,
            }]
        );
        let changed = PanelEvent::MenuChanged {
            item: fixtures::TRAY_NETWORK,
            generation: 1,
            tree: tree.clone(),
        };
        let intents = menus.events(&[changed]);
        let [Intent::MenuModel { model: changed, .. }] = &intents[..] else {
            panic!("{intents:?}");
        };
        assert!(changed.at(&[5]).is_some(), "VPN is read and empty, not pending");
        // A change of another generation is another menu's.
        let other = PanelEvent::MenuChanged {
            item: fixtures::TRAY_NETWORK,
            generation: 2,
            tree,
        };
        assert!(menus.events(&[other]).is_empty());
        // A row chosen: clicked, then closed.
        assert_eq!(
            menus.outcome(&owner, MenuOutcome::Activated(vec![2, 21])),
            [
                Intent::TrayMenuEvent {
                    item: fixtures::TRAY_NETWORK,
                    generation: 1,
                    node: 21,
                    event: MenuEventKind::Clicked,
                },
                Intent::Helper {
                    body: Req::MenuClosed {
                        item: fixtures::TRAY_NETWORK
                    },
                    target: ReplyTarget::None,
                },
            ]
        );
        assert!(!menus.is_open_for(fixtures::TRAY_NETWORK));
    }

    #[test]
    fn a_silent_program_says_no_response_and_a_gone_item_closes_its_menu() {
        let (mut menus, owner) = opened();
        assert_eq!(
            menus.events(&[answer(1, Err(Failure::Timeout))]),
            [Intent::MenuModel {
                owner: owner.clone(),
                model: no_response(),
            }]
        );
        // Closed without a choice: the helper hears it.
        assert_eq!(
            menus.outcome(&owner, MenuOutcome::Closed),
            [Intent::Helper {
                body: Req::MenuClosed {
                    item: fixtures::TRAY_NETWORK
                },
                target: ReplyTarget::None,
            }]
        );

        let (mut menus, owner) = opened();
        assert_eq!(
            menus.events(&[answer(1, Err(Failure::Gone))]),
            [Intent::CloseMenu { owner: owner.clone() }]
        );
        let (mut menus, owner) = opened();
        let gone = PanelEvent::MenuGone {
            item: fixtures::TRAY_NETWORK,
        };
        assert_eq!(menus.events(&[gone]), [Intent::CloseMenu { owner }]);
    }

    #[test]
    fn a_second_click_closes_and_a_new_generation_closes_the_menu() {
        let (mut menus, owner) = opened();
        assert_eq!(
            menus.toggle(fixtures::TRAY_NETWORK, 1, "OUT"),
            [
                Intent::CloseMenu { owner: owner.clone() },
                Intent::Helper {
                    body: Req::MenuClosed {
                        item: fixtures::TRAY_NETWORK
                    },
                    target: ReplyTarget::None,
                },
            ]
        );
        assert!(!menus.is_open_for(fixtures::TRAY_NETWORK));

        // The item registered again: its menu closes at the next turn, with no events.
        let (mut menus, owner) = opened();
        let mut cells: Vec<Cell> = fixtures::tray_items().iter().map(Cell::from).collect();
        menus.items_changed(&cells);
        assert!(menus.events(&[]).is_empty(), "the same generation stays");
        cells[0].generation = 2;
        menus.items_changed(&cells);
        assert_eq!(menus.events(&[])[0], Intent::CloseMenu { owner });
        assert!(!menus.is_open_for(fixtures::TRAY_NETWORK));
    }
}
