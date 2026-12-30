use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};
use wireless_battery::util::{reg_delete_value, reg_get_string, reg_set_string};

const SETTINGS: &str = r"Software\WirelessBattery";
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const PRODUCT: &str = "Wireless Battery";
pub const LOW_BATTERY_CHOICES: [i32; 5] = [5, 10, 15, 20, 25];

/// Per-monitor strip placement on that display's taskbar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayPlacement {
    Left,
    Right,
    /// Do not show the widget on this monitor.
    Off,
}

impl DisplayPlacement {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Off => "off",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "left" => Self::Left,
            "off" | "none" | "hidden" => Self::Off,
            _ => Self::Right,
        }
    }

    pub fn shows(self) -> bool {
        !matches!(self, Self::Off)
    }

    pub fn is_left(self) -> bool {
        matches!(self, Self::Left)
    }
}

pub struct Preferences {
    pub widget: bool,
    /// Legacy selection kept only while migrating; new code uses `placements`.
    pub displays: Option<BTreeSet<String>>,
    pub hidden: BTreeSet<String>,
    pub order: Vec<String>,
    /// Per-device display-name overrides (key → custom label). Empty / cleared → hardware name.
    pub names: BTreeMap<String, String>,
    /// Warn once per discharge when percent is at or below this value (default 15).
    pub low_battery: i32,
    /// Start with Windows. Default on for new installs; persisted so Off stays Off.
    pub startup: bool,
    /// Light UI theme (flyout / chart / toasts). Default dark.
    pub light: bool,
    /// Keep asleep / disconnected (gray) devices on the taskbar strip. Default on (unchanged
    /// behaviour); turning it off leaves them in the flyout only (#37).
    pub show_offline: bool,
    /// `"auto"` follows Windows. Any other value is a language code (`en`, `pl`, …).
    pub language: String,
    /// When `placements` is `None`, every connected display uses this (legacy “all monitors”).
    /// Only Left or Right — never Off.
    pub default_placement: DisplayPlacement,
    /// Per-monitor placement. `None` = all displays use `default_placement`.
    /// `Some(map)`: missing key → Off (new monitors stay hidden until chosen), unless no connected
    /// monitor was chosen yet: then they use `default_placement`, so the strip is not lost.
    pub placements: Option<BTreeMap<String, DisplayPlacement>>,
    /// Number and model of the monitors by id, to name them while they are disconnected.
    pub monitors: BTreeMap<String, KnownMonitor>,
}

#[derive(Clone, Default, PartialEq)]
pub struct KnownMonitor {
    pub number: u32,
    /// Empty when Windows does not tell.
    pub model: String,
}

impl Preferences {
    pub fn load(demo: bool) -> Self {
        let stored = if demo { None } else { reg_get_string(SETTINGS, "Preferences") };
        let json: Value = stored.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or(Value::Null);
        let low = json["low_battery"].as_i64().unwrap_or(15) as i32;
        let hidden: BTreeSet<String> = json["hidden"].as_array().map(|items| strings(items)).unwrap_or_default();
        let order: Vec<String> = json["order"].as_array()
            .map(|items| items.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        let names: BTreeMap<String, String> = json["names"].as_object().map(|obj| {
            obj.iter()
                .filter_map(|(key, value)| value.as_str().map(|name| (key.clone(), name.to_owned())))
                .collect()
        }).unwrap_or_default();
        // Collapse dual-path preference keys (e.g. Nova 4 cable PID → receiver identity).
        let hidden = hidden.into_iter().map(|key| crate::compatible::canonical_pref_key(&key)).collect();
        let names: BTreeMap<String, String> = names.into_iter()
            .map(|(key, name)| (crate::compatible::canonical_pref_key(&key), name))
            .filter(|(_, name)| !name.trim().is_empty())
            .collect();
        let mut seen = BTreeSet::new();
        let order: Vec<String> = order.into_iter().map(|key| crate::compatible::canonical_pref_key(&key))
            .filter(|key| seen.insert(key.clone())).collect();
        // Missing key → default On (and migrate older prefs that never stored this field).
        let startup = json["startup"].as_bool().unwrap_or(true);
        let light = json["light"].as_bool().unwrap_or(false);
        let language = json["language"].as_str().map(str::trim).filter(|code| !code.is_empty()).unwrap_or("auto").to_string();
        let (default_placement, placements) = migrate_placements(&json);
        let preferences = Self {
            widget: json["widget"].as_bool().unwrap_or(true),
            displays: json["displays"].as_array().map(|items| strings(items)),
            hidden,
            order,
            names,
            low_battery: if LOW_BATTERY_CHOICES.contains(&low) { low } else { 15 },
            startup,
            light,
            show_offline: json["show_offline"].as_bool().unwrap_or(true),
            language,
            default_placement,
            placements,
            monitors: json["monitors"].as_object().map(|obj| {
                obj.iter().filter_map(|(id, value)| Some((id.clone(), KnownMonitor {
                    number: value["number"].as_u64()? as u32,
                    model: value["model"].as_str().unwrap_or_default().to_owned(),
                }))).collect()
            }).unwrap_or_default(),
        };
        if !demo {
            crate::theme::set_light(preferences.light);
            let _ = apply_startup(preferences.startup);
            // Persist the default so later loads keep a stable On/Off choice.
            // Also rewrite when migrating off legacy displays/widget_side-only shapes.
            let needs_migration_save = json.get("startup").is_none()
                || (json.get("placements").is_none()
                    && (json.get("displays").is_some() || json.get("widget_side").is_some()));
            if needs_migration_save {
                preferences.save();
            }
        }
        preferences
    }

    pub fn save(&self) {
        let placements_json = self.placements.as_ref().map(|map| {
            let mut obj = Map::new();
            for (id, place) in map {
                obj.insert(id.clone(), Value::String(place.as_str().to_owned()));
            }
            Value::Object(obj)
        });
        let _ = reg_set_string(SETTINGS, "Preferences", &json!({
            "widget": self.widget,
            "hidden": self.hidden,
            "order": self.order,
            "names": self.names,
            "low_battery": self.low_battery,
            "startup": self.startup,
            "light": self.light,
            "show_offline": self.show_offline,
            "language": self.language,
            "default_side": self.default_placement.as_str(),
            "placements": placements_json,
            "monitors": self.monitors.iter()
                .map(|(id, m)| (id.clone(), json!({ "number": m.number, "model": m.model })))
                .collect::<Map<_, _>>(),
        }).to_string());
    }

    pub fn toggle_startup(&mut self) -> bool {
        self.startup = !self.startup;
        apply_startup(self.startup)
    }

    /// Flip light/dark UI theme and apply it immediately. Caller persists with `save()`.
    pub fn toggle_light(&mut self) {
        self.light = !self.light;
        crate::theme::set_light(self.light);
    }

    /// Effective placement for a monitor device id (`\\.\DISPLAYn`).
    /// `connected`: the ids of all monitors that have a taskbar now.
    pub fn placement_for(&self, display: &str, connected: &BTreeSet<String>) -> DisplayPlacement {
        match &self.placements {
            Some(map) => map.get(display).copied().unwrap_or_else(|| {
                if connected.iter().any(|id| map.contains_key(id)) { DisplayPlacement::Off } else { self.default_placement }
            }),
            None => self.default_placement,
        }
    }

    /// Set one monitor's Left / Right / Off. Materializes the per-display map from
    /// “all monitors” mode using the `connected` display ids.
    pub fn set_placement(&mut self, display: &str, place: DisplayPlacement, connected: &BTreeSet<String>) {
        // What the others show now stays, also when it was only the default.
        let current: Vec<_> = connected.iter().map(|id| (id.clone(), self.placement_for(id, connected))).collect();
        let mut map = self.placements.take().unwrap_or_default();
        for (id, placement) in current {
            map.entry(id).or_insert(placement);
        }
        map.insert(display.to_owned(), place);
        self.placements = Some(map);
        // Drop legacy field so saves stay on the new model.
        self.displays = None;
    }

    /// Takes over the connected monitors (id, model), in the order Windows numbers them. While a
    /// chosen monitor is disconnected everyone keeps their number. True when something changed.
    pub fn remember_monitors(&mut self, connected: &[(String, String)]) -> bool {
        let before = self.monitors.clone();
        let chosen: Vec<&String> = self.placements.iter().flat_map(|map| map.keys()).collect();
        let is_connected = |id: &String| connected.iter().any(|(other, _)| other == id);
        self.monitors.retain(|id, _| is_connected(id) || chosen.contains(&id));
        if chosen.iter().all(|id| is_connected(id)) {
            for monitor in self.monitors.values_mut() { monitor.number = 0; }
        }
        for id in connected.iter().map(|(id, _)| id).chain(chosen) {
            if self.monitors.get(id).is_some_and(|monitor| monitor.number > 0) { continue }
            let free = (1..).find(|n| self.monitors.values().all(|monitor| monitor.number != *n)).unwrap_or(1);
            self.monitors.entry(id.clone()).or_default().number = free;
        }
        for (id, model) in connected.iter().filter(|(_, model)| !model.is_empty()) {
            if let Some(monitor) = self.monitors.get_mut(id) { monitor.model.clone_from(model); }
        }
        self.monitors != before
    }

    pub fn cycle_low_battery(&mut self) {
        let index = LOW_BATTERY_CHOICES.iter().position(|v| *v == self.low_battery).unwrap_or(2);
        self.low_battery = LOW_BATTERY_CHOICES[(index + 1) % LOW_BATTERY_CHOICES.len()];
    }

    /// Whether this device is drawn on the taskbar strip (Photoshop-style layer eye).
    /// PC battery uses an opt-in key so it stays hidden until the user shows it.
    pub fn strip_visible(&self, key: &str) -> bool {
        if key == "system:battery" {
            self.hidden.contains("system:battery-opt-in")
        } else {
            !self.hidden.contains(key)
        }
    }

    pub fn toggle_strip_visible(&mut self, key: &str) {
        let flag = if key == "system:battery" { "system:battery-opt-in" } else { key };
        if !self.hidden.remove(flag) {
            self.hidden.insert(flag.to_owned());
        }
    }

    /// Custom display name when set; otherwise `hardware` unchanged.
    pub fn display_name(&self, key: &str, hardware: &str) -> String {
        self.names.get(key).cloned().unwrap_or_else(|| hardware.to_owned())
    }

    /// Save a trimmed non-empty override; empty/whitespace clears back to the hardware name.
    pub fn set_custom_name(&mut self, key: &str, name: &str) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            self.names.remove(key);
        } else {
            self.names.insert(key.to_owned(), trimmed.to_owned());
        }
    }

    /// Apply stored overrides onto device list names (strip / flyout / chart).
    pub fn apply_display_names(&self, devices: &mut [wireless_battery::device::DeviceStatus]) {
        for device in devices {
            if let Some(name) = self.names.get(&device.key) {
                device.name = name.clone();
            }
        }
    }
}

/// Load new `placements` / `default_side`, or migrate legacy `displays` + `widget_side`.
fn migrate_placements(json: &Value) -> (DisplayPlacement, Option<BTreeMap<String, DisplayPlacement>>) {
    let legacy_side = match json["widget_side"].as_str().or_else(|| json["default_side"].as_str()) {
        Some("left") => DisplayPlacement::Left,
        _ => DisplayPlacement::Right,
    };
    if let Some(obj) = json["placements"].as_object() {
        let mut map = BTreeMap::new();
        for (id, value) in obj {
            if let Some(text) = value.as_str() {
                map.insert(id.clone(), DisplayPlacement::parse(text));
            }
        }
        // Explicit empty object still means “customized, everything Off until set”.
        return (legacy_side.max_side(), Some(map));
    }
    // Legacy: displays null → all monitors at widget_side / Right.
    match &json["displays"] {
        Value::Null => (legacy_side.max_side(), None),
        Value::Array(items) => {
            let selected = strings(items);
            let mut map = BTreeMap::new();
            for id in selected {
                map.insert(id, legacy_side.max_side());
            }
            // Empty selection → all Off (materialized empty map).
            (legacy_side.max_side(), Some(map))
        }
        _ => (DisplayPlacement::Right, None),
    }
}

impl DisplayPlacement {
    /// Default / all-monitors side is never Off.
    fn max_side(self) -> Self {
        match self {
            Self::Left => Self::Left,
            Self::Right | Self::Off => Self::Right,
        }
    }
}

fn strings(items: &[Value]) -> BTreeSet<String> {
    items.iter().filter_map(Value::as_str).map(str::to_owned).collect()
}

pub fn startup_enabled() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    reg_get_string(RUN, PRODUCT).is_some_and(|command| {
        command.eq_ignore_ascii_case(&format!("\"{}\"", exe.display()))
    })
}

fn apply_startup(want: bool) -> bool {
    if want == startup_enabled() { return true }
    if !want { return reg_delete_value(RUN, PRODUCT) }
    let Ok(exe) = std::env::current_exe() else { return false };
    reg_set_string(RUN, PRODUCT, &format!("\"{}\"", exe.display()))
}

pub fn toggle_startup() -> bool {
    // Legacy helper for call sites that only flip the Run key; prefer Preferences::toggle_startup.
    if startup_enabled() { return reg_delete_value(RUN, PRODUCT); }
    apply_startup(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_monitors_default_right() {
        let preferences = Preferences::load(true);
        assert_eq!(preferences.placement_for("1", &ids(&["1", "2"])), DisplayPlacement::Right);
        assert_eq!(preferences.placement_for("2", &ids(&["1", "2"])), DisplayPlacement::Right);
        assert!(preferences.placements.is_none());
    }

    #[test]
    fn set_placement_materializes_all_known() {
        let mut preferences = Preferences::load(true);
        preferences.default_placement = DisplayPlacement::Right;
        let connected = ids(&["1", "2"]);
        preferences.set_placement("1", DisplayPlacement::Left, &connected);
        assert_eq!(preferences.placement_for("1", &connected), DisplayPlacement::Left);
        assert_eq!(preferences.placement_for("2", &connected), DisplayPlacement::Right);
        assert_eq!(preferences.placement_for("3", &ids(&["1", "2", "3"])), DisplayPlacement::Off);
        preferences.set_placement("2", DisplayPlacement::Off, &connected);
        assert_eq!(preferences.placement_for("2", &connected), DisplayPlacement::Off);
        assert_eq!(preferences.placement_for("1", &connected), DisplayPlacement::Left);
    }

    #[test]
    fn strip_moves_to_a_monitor_without_a_choice_when_the_chosen_ones_are_gone() {
        let mut preferences = Preferences::load(true);
        preferences.default_placement = DisplayPlacement::Right;
        preferences.placements = Some(BTreeMap::from([("1".to_owned(), DisplayPlacement::Left)]));
        // Next to the chosen monitor a new one stays off; alone it takes the default.
        assert_eq!(preferences.placement_for("2", &ids(&["1", "2"])), DisplayPlacement::Off);
        assert_eq!(preferences.placement_for("2", &ids(&["2"])), DisplayPlacement::Right);
        // Choosing for one of two such monitors leaves the other where it is.
        let both = ids(&["2", "3"]);
        preferences.set_placement("2", DisplayPlacement::Left, &both);
        assert_eq!(preferences.placement_for("3", &both), DisplayPlacement::Right);
        assert_eq!(preferences.placement_for("1", &ids(&["1"])), DisplayPlacement::Left);
        // Off stays off, also when it is the only monitor.
        preferences.set_placement("2", DisplayPlacement::Off, &both);
        assert_eq!(preferences.placement_for("2", &ids(&["2"])), DisplayPlacement::Off);
    }

    #[test]
    fn monitors_keep_number_and_model_while_disconnected() {
        let seen = |list: &[(&str, &str)]| -> Vec<(String, String)> {
            list.iter().map(|(id, model)| ((*id).to_owned(), (*model).to_owned())).collect()
        };
        let shown = |p: &Preferences, id: &str| p.monitors.get(id).map(|m| (m.number, m.model.clone())).unwrap();
        let mut preferences = Preferences::load(true);
        preferences.placements = Some(["1", "2"].map(|id| (id.to_owned(), DisplayPlacement::Right)).into());
        // Listed as Windows numbers them: the primary monitor first.
        assert!(preferences.remember_monitors(&seen(&[("1", "Main"), ("2", "Portrait")])));
        assert!(!preferences.remember_monitors(&seen(&[("1", "Main"), ("2", "Portrait")])));
        // Alone, the second one becomes primary but stays number 2.
        assert!(!preferences.remember_monitors(&seen(&[("2", "Portrait")])));
        assert_eq!(shown(&preferences, "1"), (1, "Main".into()));
        assert_eq!(shown(&preferences, "2"), (2, "Portrait".into()));
        // A new one meanwhile gets a free number; an unknown model does not erase a known one.
        assert!(preferences.remember_monitors(&seen(&[("2", ""), ("3", "TV")])));
        assert_eq!(shown(&preferences, "2"), (2, "Portrait".into()));
        assert_eq!(shown(&preferences, "3"), (3, "TV".into()));
        // With all chosen ones back, the numbers follow Windows again.
        assert!(preferences.remember_monitors(&seen(&[("2", "Portrait"), ("1", "Main")])));
        assert_eq!((shown(&preferences, "2").0, shown(&preferences, "1").0), (1, 2));
        assert!(!preferences.monitors.contains_key("3"));
    }

    #[test]
    fn never_seen_monitors_get_the_numbers_left_over() {
        let mut preferences = Preferences::load(true);
        preferences.placements = Some(["1", "2"].map(|id| (id.to_owned(), DisplayPlacement::Right)).into());
        preferences.remember_monitors(&[("2".into(), "Portrait".into())]);
        assert_eq!((preferences.monitors["2"].number, preferences.monitors["1"].number), (1, 2));
    }

    fn ids(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn migrate_legacy_display_selection() {
        let json = json!({
            "widget": true,
            "displays": ["\\\\.\\DISPLAY2"],
            "widget_side": "left"
        });
        let (default, placements) = migrate_placements(&json);
        assert_eq!(default, DisplayPlacement::Left);
        let map = placements.expect("materialized");
        assert_eq!(map.get(r"\\.\DISPLAY2"), Some(&DisplayPlacement::Left));
        assert!(map.get(r"\\.\DISPLAY1").is_none());
    }

    #[test]
    fn language_defaults_to_auto() {
        let preferences = Preferences::load(true);
        assert_eq!(preferences.language, "auto");
    }

    #[test]
    fn cycles_low_battery_thresholds() {
        let mut preferences = Preferences::load(true);
        assert_eq!(preferences.low_battery, 15);
        preferences.cycle_low_battery();
        assert_eq!(preferences.low_battery, 20);
    }

    #[test]
    fn strip_visibility_eye_toggles() {
        let mut preferences = Preferences::load(true);
        assert!(preferences.strip_visible("mouse:1"));
        preferences.toggle_strip_visible("mouse:1");
        assert!(!preferences.strip_visible("mouse:1"));
        preferences.toggle_strip_visible("mouse:1");
        assert!(preferences.strip_visible("mouse:1"));

        assert!(!preferences.strip_visible("system:battery"));
        preferences.toggle_strip_visible("system:battery");
        assert!(preferences.strip_visible("system:battery"));
        preferences.toggle_strip_visible("system:battery");
        assert!(!preferences.strip_visible("system:battery"));
    }

    #[test]
    fn custom_names_set_and_clear() {
        let mut preferences = Preferences::load(true);
        assert_eq!(preferences.display_name("mouse:1", "Hardware"), "Hardware");
        preferences.set_custom_name("mouse:1", "  Desk mouse  ");
        assert_eq!(preferences.display_name("mouse:1", "Hardware"), "Desk mouse");
        preferences.set_custom_name("mouse:1", "   ");
        assert_eq!(preferences.display_name("mouse:1", "Hardware"), "Hardware");
        assert!(!preferences.names.contains_key("mouse:1"));
    }
}
