//! The icon by the clock: its picture, tooltip and menu come from the
//! snapshot; a left click opens or closes the panel, a right click opens
//! the menu.

use std::sync::mpsc::Sender;

use anyhow::{anyhow, Result};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use super::icons;
use crate::ui::theme::Mode;
use crate::model::text::Lang;

use super::placement::PxRect;
use crate::model::command::Command;
use crate::model::state::{Arcs, Badge};
use crate::model::by_clock::{MenuEntry, Tray as TrayWords};

/// Stable across menu refreshes while the native popup is open.
pub const RESTART_ITEM: &str = "restart-app";

/// What happened at the icon, for the shell.
#[derive(Clone, Debug)]
pub enum TrayEvent {
    /// The left button went down on the icon.
    Press,
    /// The left button went down on the icon a second time, quickly: the
    /// second press of a double click (instead of `Press`).
    DoublePress,
    /// The left button came up on the icon, at `rect`.
    Release(PxRect),
    /// An item of the menu was chosen.
    Menu(MenuId),
}

fn rect_of(r: &tray_icon::Rect) -> PxRect {
    let (x, y) = (r.position.x.round() as i32, r.position.y.round() as i32);
    PxRect::new(x, y, x + r.size.width as i32, y + r.size.height as i32)
}

/// The tray icon. Make it on the thread that runs the windows' messages.
pub struct Tray {
    icon: TrayIcon,
    look: (Arcs, Badge, Mode),
    tooltip: String,
    menu: Vec<MenuEntry>,
    stalled: Option<(Lang, bool)>,
    commands: Vec<(MenuId, Command)>,
    /// The ticked entries: the place.
    ticked: Vec<CheckMenuItem>,
}

/// A menu's text: Windows reads `&` as the start of a shortcut letter.
fn menu_text(s: &str) -> String {
    s.replace('&', "&&")
}

/// Windows tracks an open popup menu on the tray's UI thread. Keep its
/// items and command IDs until the person has chosen or left the menu.
fn tracking_menu() -> bool {
    use windows_sys::Win32::{System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::{GetGUIThreadInfo, GUITHREADINFO, GUI_INMENUMODE, GUI_POPUPMENUMODE}};
    // SAFETY: The size identifies GUITHREADINFO and Windows fills this stack value.
    unsafe {
        let mut info: GUITHREADINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
        GetGUIThreadInfo(GetCurrentThreadId(), &mut info) != 0 && info.flags & (GUI_INMENUMODE | GUI_POPUPMENUMODE) != 0
    }
}

/// The native menu, the command of each entry that has one, and the ticked
/// entries. The place's entry is ticked and drawn as the others are, not
/// greyed: a click on it changes nothing.
fn build_menu(entries: &[MenuEntry], stalled: Option<(Lang, bool)>) -> Result<(Menu, Vec<(MenuId, Command)>, Vec<CheckMenuItem>)> {
    let menu = Menu::new();
    let mut commands = Vec::new();
    let mut ticked = Vec::new();
    for e in entries {
        if e.group_start { menu.append(&tray_icon::menu::PredefinedMenuItem::separator())?; }
        if e.command == Some(Command::Quit) {
            if let Some((lang, can_restart)) = stalled {
                let (status, restart) = crate::model::view::window_cant_draw_lines(lang, can_restart);
                menu.append(&MenuItem::new(menu_text(&status), false, None))?;
                if let Some(restart) = restart {
                    menu.append(&MenuItem::with_id(RESTART_ITEM, menu_text(&restart), true, None))?;
                }
            }
        }
        let mut text = menu_text(&e.label);
        if let Some(status) = &e.status { text.push('\t'); text.push_str(&menu_text(status)); }
        let enabled = e.enabled;
        let id = if e.checked {
            let item = CheckMenuItem::new(text, enabled, true, None);
            menu.append(&item)?;
            let id = item.id().clone();
            ticked.push(item);
            id
        } else {
            let item = MenuItem::new(text, enabled, None);
            menu.append(&item)?;
            item.id().clone()
        };
        if let Some(c) = &e.command {
            commands.push((id, c.clone()));
        }
    }
    Ok((menu, commands, ticked))
}

fn picture(arcs: Arcs, badge: Badge, mode: Mode) -> Result<Icon> {
    Icon::from_rgba(icons::themed_tray_icon(arcs, badge, mode), icons::SIDE, icons::SIDE).map_err(|e| anyhow!("tray icon: {e}"))
}

impl Tray {
    /// Put the icon by the clock. Its events go to `events`, and `wake` is
    /// called after each so the shell looks at them.
    pub fn new(words: &TrayWords, stalled: Option<(Lang, bool)>, mode: Mode, events: Sender<TrayEvent>, wake: impl Fn() + Send + Sync + Clone + 'static) -> Result<Tray> {
        let (arcs, badge) = icons::appearance(words);
        let (menu, commands, ticked) = build_menu(&words.menu, stalled)?;
        let tooltip = icons::tooltip(&words.tooltip);
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip(&tooltip)
            .with_icon(picture(arcs, badge, mode)?)
            .build()
            .map_err(|e| anyhow!("tray icon: {e}"))?;
        {
            let (events, wake) = (events.clone(), wake.clone());
            TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
                let ev = match e {
                    TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Down, .. } => TrayEvent::Press,
                    TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, rect, .. } => TrayEvent::Release(rect_of(&rect)),
                    TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => TrayEvent::DoublePress,
                    // The left ones are logged with what they did; these do
                    // nothing in the shell (the right button opens the menu).
                    TrayIconEvent::Click { button, button_state, .. } => {
                        log::info!("tray: {button:?} button {button_state:?} on the icon");
                        return;
                    }
                    TrayIconEvent::DoubleClick { button, .. } => {
                        log::info!("tray: {button:?} double click on the icon");
                        return;
                    }
                    _ => return,
                };
                let _ = events.send(ev);
                wake();
            }));
        }
        MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
            let _ = events.send(TrayEvent::Menu(e.id));
            wake();
        }));
        Ok(Tray { icon, look: (arcs, badge, mode), tooltip, menu: words.menu.clone(), stalled, commands, ticked })
    }

    /// Show what `words` says, changing only what changed.
    pub fn sync(&mut self, words: &TrayWords, stalled: Option<(Lang, bool)>, mode: Mode) {
        let (arcs, badge) = icons::appearance(words);
        let look = (arcs, badge, mode);
        if look != self.look {
            match picture(arcs, badge, mode) {
                Ok(p) => {
                    if self.icon.set_icon(Some(p)).is_ok() {
                        self.look = look;
                    }
                }
                Err(e) => log::warn!("{e:#}"),
            }
        }
        let tooltip = icons::tooltip(&words.tooltip);
        if tooltip != self.tooltip && self.icon.set_tooltip(Some(&tooltip)).is_ok() {
            self.tooltip = tooltip;
        }
        if (words.menu != self.menu || self.stalled != stalled) && !tracking_menu() {
            match build_menu(&words.menu, stalled) {
                Ok((menu, commands, ticked)) => {
                    self.icon.set_menu(Some(Box::new(menu)));
                    self.commands = commands;
                    self.ticked = ticked;
                    self.menu = words.menu.clone();
                    self.stalled = stalled;
                }
                Err(e) => log::warn!("tray menu: {e:#}"),
            }
        }
    }

    /// The command of the menu item `id`. Windows unticks a ticked entry
    /// when it is clicked; the place's entry is ticked again.
    pub fn command(&self, id: &MenuId) -> Option<Command> {
        if let Some(item) = self.ticked.iter().find(|i| i.id() == id) {
            item.set_checked(true);
        }
        self.commands.iter().find(|(i, _)| i == id).map(|(_, c)| c.clone())
    }

    pub fn location(&self, monitors: &[super::placement::Monitor]) -> super::tray_guide::Location {
        use super::tray_guide::Location;
        use windows_sys::Win32::UI::WindowsAndMessaging::FindWindowExW;
        let Some(icon) = self.rect() else { return Location::Both };
        let Some(m) = monitors.iter().find(|m| m.bounds.contains(icon.left, icon.top)) else { return Location::Both };
        for class in ["Shell_TrayWnd", "Shell_SecondaryTrayWnd"] {
            let class: Vec<u16> = class.encode_utf16().chain(Some(0)).collect();
            let mut after = std::ptr::null_mut();
            loop {
                // SAFETY: a terminated class name and the preceding top-level window, or null.
                after = unsafe { FindWindowExW(std::ptr::null_mut(), after, class.as_ptr(), std::ptr::null()) };
                if after.is_null() { break; }
                if let Some(bar) = super::win::window_rect(after) {
                    let place = Location::from_rects(icon, bar, m.bounds);
                    if place != Location::Both { return place; }
                }
            }
        }
        Location::Both
    }

    /// Where the icon is now.
    pub fn rect(&self) -> Option<PxRect> {
        self.icon.rect().map(|r| rect_of(&r))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::text::t;
    use crate::model::{fake::ScriptedEngine, Port};
    use tray_icon::menu::MenuItemKind;
    #[test]
    fn a_stall_adds_a_status_and_restart_beside_quit_while_the_watcher_runs() {
        let view = ScriptedEngine::new("kitchen-playing").snapshot();
        for can_restart in [true, false] {
            let (menu, _, _) = build_menu(&view.tray.menu, Some((view.lang, can_restart))).unwrap();
            let items = menu.items();
            assert_eq!(items.len(), view.tray.menu.len() + 3 + usize::from(can_restart));
            let MenuItemKind::MenuItem(status) = &items[items.len() - 2 - usize::from(can_restart)] else { panic!() };
            assert_eq!(status.text(), t!(view.lang, WindowCantDraw));
            assert!(!status.is_enabled());
            assert_eq!(items.iter().any(|i| i.id().0 == RESTART_ITEM), can_restart);
        }
    }

    #[test]
    fn native_menu_has_the_views_labels_checks_and_commands() {
        let view = ScriptedEngine::new("kitchen-playing").snapshot();
        let (menu, commands, ticked) = build_menu(&view.tray.menu, None).unwrap();
        assert_eq!(ticked.len(), view.tray.menu.iter().filter(|e| e.checked).count());
        assert_eq!(menu.items().len(), view.tray.menu.len() + 2);
        use tray_icon::menu::ContextMenu;
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetMenuStringW, MF_BYPOSITION};
        let items = menu.items();
        let mut items = items.iter().enumerate();
        for entry in &view.tray.menu {
            if entry.group_start { assert!(matches!(items.next().unwrap().1, MenuItemKind::Predefined(_))); }
            let (position, item) = items.next().unwrap();
            let (checked, enabled) = match item {
                MenuItemKind::MenuItem(i) => (false, i.is_enabled()),
                MenuItemKind::Check(i) => (i.is_checked(), i.is_enabled()),
                _ => panic!("unexpected native menu item"),
            };
            let expected = entry.status.as_ref().map_or_else(|| menu_text(&entry.label),
                |s| format!("{}\t{}", menu_text(&entry.label), menu_text(s)));
            let mut buffer = vec![0u16; expected.encode_utf16().count() + 1];
            // Read the whole Win32 label, including its status column.
            let len = unsafe { GetMenuStringW(menu.hpopupmenu() as _, position as u32,
                buffer.as_mut_ptr(), buffer.len() as i32, MF_BYPOSITION) };
            assert_eq!(String::from_utf16_lossy(&buffer[..len as usize]), expected);
            assert_eq!((checked, enabled), (entry.checked, entry.enabled));
            assert_eq!(commands.iter().find(|(id, _)| id == item.id()).map(|(_, c)| c), entry.command.as_ref());
        }
    }
}
