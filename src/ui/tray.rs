//! Tray icon + context menu (spec "Tray-icoon" / "Tray-menu").
//!
//! Icons are generated in code ([`crate::ui_model::circle_rgba`]); no image
//! files. The menu is rebuilt only when its *shape* changes (an optional
//! warning line appears/disappears); text and check marks are updated in
//! place, and nothing is touched when nothing changed.

use crate::ui_model::{circle_rgba, TrayColour};
use std::collections::HashMap;
use tray_icon::menu::{CheckMenuItem, IsMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

pub(crate) const ID_STATUS: &str = "status";
pub(crate) const ID_PAIRING: &str = "pairing";
pub(crate) const ID_WARNING: &str = "warning";
pub(crate) const ID_HOTKEY_ERROR: &str = "hotkey-error";
pub(crate) const ID_FIREWALL: &str = "firewall";
pub(crate) const ID_MUTE: &str = "mute";
pub(crate) const ID_SETTINGS: &str = "settings";
pub(crate) const ID_PAIR: &str = "pair";
pub(crate) const ID_AUTOSTART: &str = "autostart";
pub(crate) const ID_QUIT: &str = "quit";

/// Everything the tray shows; computed by `Shell::tray_view`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TrayView {
    pub colour: TrayColour,
    pub tooltip: String,
    /// "● Verbonden met PC-NAAM (24 ms + headsets)"
    pub status: String,
    /// "Dempen\tCtrl+Alt+M"
    pub mute_text: String,
    pub muted: bool,
    pub autostart: bool,
    pub hotkey_error: Option<String>,
    pub firewall: bool,
    /// Engine notices / window errors, one menu line each.
    pub warnings: Vec<String>,
    /// "Koppelen… nog 42 s" while pairing.
    pub pairing: Option<String>,
}

impl TrayView {
    /// The optional lines that decide the menu's shape.
    fn shape(&self) -> (usize, bool, bool, bool) {
        (
            self.warnings.len(),
            self.hotkey_error.is_some(),
            self.firewall,
            self.pairing.is_some(),
        )
    }
}

struct Items {
    status: MenuItem,
    pairing: MenuItem,
    warnings: Vec<MenuItem>,
    hotkey_error: MenuItem,
    mute: CheckMenuItem,
    autostart: CheckMenuItem,
}

pub(crate) struct Tray {
    icon: TrayIcon,
    icons: HashMap<TrayColour, Icon>,
    items: Option<Items>,
    shown: Option<TrayView>,
}

impl Tray {
    pub(crate) fn new() -> Result<Self, String> {
        let size = icon_size();
        let mut icons = HashMap::new();
        for c in TrayColour::ALL {
            let icon = Icon::from_rgba(circle_rgba(size, c.rgb()), size, size)
                .map_err(|e| e.to_string())?;
            icons.insert(c, icon);
        }
        let icon = TrayIconBuilder::new()
            .with_id("localvoice")
            .with_tooltip("LocalVoice")
            .with_icon(icons[&TrayColour::Grey].clone())
            // Left click opens the settings window; right click the menu.
            .with_menu_on_left_click(false)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Tray {
            icon,
            icons,
            items: None,
            shown: None,
        })
    }

    pub(crate) fn update(&mut self, view: &TrayView) {
        let prev = self.shown.take();
        if prev.as_ref() == Some(view) {
            self.shown = prev;
            return;
        }
        if prev.as_ref().map(|p| p.colour) != Some(view.colour) {
            let _ = self.icon.set_icon(Some(self.icons[&view.colour].clone()));
        }
        if prev.as_ref().map(|p| &p.tooltip) != Some(&view.tooltip) {
            let _ = self.icon.set_tooltip(Some(&view.tooltip));
        }
        let same_shape = prev.as_ref().map(TrayView::shape) == Some(view.shape());
        match (&self.items, same_shape) {
            (Some(items), true) => {
                items.status.set_text(escape(&view.status));
                if let Some(p) = &view.pairing {
                    items.pairing.set_text(escape(p));
                }
                for (item, text) in items.warnings.iter().zip(&view.warnings) {
                    item.set_text(escape(&format!("⚠ {text}")));
                }
                if let Some(e) = &view.hotkey_error {
                    items.hotkey_error.set_text(escape(e));
                }
                items.mute.set_text(&view.mute_text);
                items.mute.set_checked(view.muted);
                items.autostart.set_checked(view.autostart);
            }
            _ => self.rebuild(view),
        }
        self.shown = Some(view.clone());
    }

    fn rebuild(&mut self, view: &TrayView) {
        let info = |id: &str, text: &str| MenuItem::with_id(id, escape(text), false, None);
        let items = Items {
            status: info(ID_STATUS, &view.status),
            pairing: info(ID_PAIRING, view.pairing.as_deref().unwrap_or_default()),
            warnings: view
                .warnings
                .iter()
                .enumerate()
                .map(|(i, w)| info(&format!("{ID_WARNING}-{i}"), &format!("⚠ {w}")))
                .collect(),
            // Enabled so clicking it opens the settings at the hotkey field.
            hotkey_error: MenuItem::with_id(
                ID_HOTKEY_ERROR,
                escape(view.hotkey_error.as_deref().unwrap_or_default()),
                true,
                None,
            ),
            mute: CheckMenuItem::with_id(ID_MUTE, &view.mute_text, true, view.muted, None),
            autostart: CheckMenuItem::with_id(
                ID_AUTOSTART,
                "Starten met Windows",
                true,
                view.autostart,
                None,
            ),
        };
        let firewall = MenuItem::with_id(ID_FIREWALL, "Firewall-regel toevoegen…", true, None);
        let settings = MenuItem::with_id(ID_SETTINGS, "Instellingen…", true, None);
        let pair = MenuItem::with_id(ID_PAIR, "Koppelen…", true, None);
        let quit = MenuItem::with_id(ID_QUIT, "Afsluiten", true, None);
        let sep1 = PredefinedMenuItem::separator();
        let sep2 = PredefinedMenuItem::separator();

        let mut list: Vec<&dyn IsMenuItem> = vec![&items.status];
        if view.pairing.is_some() {
            list.push(&items.pairing);
        }
        for w in &items.warnings {
            list.push(w);
        }
        if view.hotkey_error.is_some() {
            list.push(&items.hotkey_error);
        }
        if view.firewall {
            list.push(&firewall);
        }
        list.extend([
            &sep1 as &dyn IsMenuItem,
            &items.mute,
            &settings,
            &pair,
            &sep2,
            &items.autostart,
            &quit,
        ]);
        match Menu::with_items(&list) {
            Ok(menu) => {
                self.icon.set_menu(Some(Box::new(menu)));
                self.items = Some(items);
            }
            Err(_) => {
                // Keep the old menu; try again next update.
                self.items = None;
            }
        }
    }
}

/// Win32 menus treat `&` as a mnemonic marker; show it literally.
fn escape(text: &str) -> String {
    text.replace('&', "&&")
}

/// Small-icon size for the current DPI (16 at 100 %, 24 at 150 %, 32 at
/// 200 %); only DPI-aware processes see the scaled value, otherwise 16.
fn icon_size() -> u32 {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON};
    // SAFETY: GetSystemMetrics has no preconditions.
    let n = unsafe { GetSystemMetrics(SM_CXSMICON) };
    if n <= 0 {
        32
    } else {
        (n as u32).clamp(16, 64)
    }
}
