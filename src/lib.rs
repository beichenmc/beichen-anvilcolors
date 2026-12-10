#![forbid(unsafe_code)]
//! `anvilcolors` — Independent Rust/WASM anvil color formatting plugin for BeichenMC.
//!
//! Translates `&0..&f`, `&k..&r`, `&#RRGGBB`, `#RRGGBB`, and `&x&R&R&G&G&B&B` color/format codes
//! in `PrepareAnvilEvent` item renames with granular per-code permission gates and `italics` mode
//! (`force` | `remove` | `none`), configurable in `config.yml`.
//!
//! Reads and writes item display names via host `item-meta::get-item-name` and
//! `inventory::set-item-name` so the guest never loads `mc-data` tables into WASM memory.

use std::sync::LazyLock;

use beichen_plugin_bindings::Guest;
use beichen_plugin_bindings::bindings;
use beichen_plugin_bindings::bindings::beichenmc::plugin::commands::{CommandSender, SenderKind};
use beichen_plugin_bindings::bindings::beichenmc::plugin::events::{self, Event, EventKind};
use beichen_plugin_bindings::bindings::beichenmc::plugin::types::{ChatTarget, Priority};
use beichen_plugin_bindings::bindings::beichenmc::plugin::{
    inventory, log, player, server, storage,
};
use beichen_plugin_bindings::bindings::item_meta;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

const CONFIG_FILE: &str = "config.yml";
const PREFIX: &str = "<gold>[Anvil]</gold> ";

const LEGACY_COLOR_NAMES: [&str; 16] = [
    "black",
    "dark_blue",
    "dark_green",
    "dark_aqua",
    "dark_red",
    "dark_purple",
    "gold",
    "gray",
    "dark_gray",
    "blue",
    "green",
    "aqua",
    "red",
    "light_purple",
    "yellow",
    "white",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItalicsMode {
    Force,
    Remove,
    None,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
struct Config {
    require_permissions: bool,
    italics: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            require_permissions: true,
            italics: "force".to_string(),
        }
    }
}

impl Config {
    fn italics_mode(&self) -> ItalicsMode {
        let trimmed = self.italics.trim();
        if trimmed.eq_ignore_ascii_case("remove") {
            ItalicsMode::Remove
        } else if trimmed.eq_ignore_ascii_case("none") {
            ItalicsMode::None
        } else {
            ItalicsMode::Force
        }
    }
}

const DEFAULT_CONFIG: &str = r#"# Anvil color formatting configuration
require-permissions: true

# Available options: force (default), remove, none
italics: force
"#;

static CONFIG: LazyLock<Mutex<Config>> = LazyLock::new(|| Mutex::new(Config::default()));

fn load_config() -> Config {
    let text = match storage::read_config(CONFIG_FILE) {
        Some(t) => t,
        None => {
            let _ = storage::write_file(CONFIG_FILE, DEFAULT_CONFIG.as_bytes());
            DEFAULT_CONFIG.to_string()
        }
    };
    serde_yaml::from_str(&text).unwrap_or_default()
}

/// Lightweight Minecraft JSON text component (no `mc-protocol` / `mc-data` dependency).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct JsonText {
    #[serde(default)]
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bold: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    italic: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    underlined: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    strikethrough: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    obfuscated: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    extra: Vec<JsonText>,
}

impl JsonText {
    fn has_style(&self) -> bool {
        self.color.is_some()
            || self.bold.is_some()
            || self.italic.is_some()
            || self.underlined.is_some()
            || self.strikethrough.is_some()
            || self.obfuscated.is_some()
    }

    fn is_rgb_color(&self) -> bool {
        self.color.as_deref().is_some_and(|c| c.starts_with('#'))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RunStyle {
    color: Option<String>,
    bold: Option<bool>,
    italic: Option<bool>,
    underlined: Option<bool>,
    strikethrough: Option<bool>,
    obfuscated: Option<bool>,
}

fn plain_text(t: &JsonText, out: &mut String) {
    out.push_str(&t.text);
    for child in &t.extra {
        plain_text(child, out);
    }
}

/// Remove a stray trailing `&` immediately before an `#RRGGBB` run (left when the
/// host's built-in `#RRGGBB` matcher sees `&#RRGGBB`).
fn strip_amp_before_rgb(t: &mut JsonText) -> bool {
    let mut changed = false;
    if t.text.ends_with('&') && t.extra.first().is_some_and(JsonText::is_rgb_color) {
        t.text.pop();
        changed = true;
    }
    for i in 0..t.extra.len() {
        if i + 1 < t.extra.len() && t.extra[i + 1].is_rgb_color() && t.extra[i].text.ends_with('&')
        {
            t.extra[i].text.pop();
            changed = true;
        }
        if strip_amp_before_rgb(&mut t.extra[i]) {
            changed = true;
        }
    }
    changed
}

fn force_non_italic(t: &mut JsonText) {
    t.italic = Some(false);
    for child in &mut t.extra {
        force_non_italic(child);
    }
}

/// Permissions snapshot for one player's anvil rename.
#[derive(Debug, Clone)]
struct AnvilPerms {
    colors: [bool; 16],
    hex: bool,
    bold: bool,
    italic: bool,
    underlined: bool,
    strikethrough: bool,
    obfuscated: bool,
    reset: bool,
}

const COLOR_PERM_NODES: [&str; 16] = [
    "anvilcolors.color.0",
    "anvilcolors.color.1",
    "anvilcolors.color.2",
    "anvilcolors.color.3",
    "anvilcolors.color.4",
    "anvilcolors.color.5",
    "anvilcolors.color.6",
    "anvilcolors.color.7",
    "anvilcolors.color.8",
    "anvilcolors.color.9",
    "anvilcolors.color.a",
    "anvilcolors.color.b",
    "anvilcolors.color.c",
    "anvilcolors.color.d",
    "anvilcolors.color.e",
    "anvilcolors.color.f",
];

impl AnvilPerms {
    fn allow_all() -> Self {
        Self {
            colors: [true; 16],
            hex: true,
            bold: true,
            italic: true,
            underlined: true,
            strikethrough: true,
            obfuscated: true,
            reset: true,
        }
    }

    fn deny_all() -> Self {
        Self {
            colors: [false; 16],
            hex: false,
            bold: false,
            italic: false,
            underlined: false,
            strikethrough: false,
            obfuscated: false,
            reset: false,
        }
    }

    fn resolve(uid: &str, require_permissions: bool) -> Self {
        if !require_permissions || player::has_permission(uid, "anvilcolors.*") {
            return Self::allow_all();
        }
        let all_colors = player::has_permission(uid, "anvilcolors.color.*");
        let all_formats = player::has_permission(uid, "anvilcolors.format.*");
        let mut colors = [all_colors; 16];
        if !all_colors {
            for (i, node) in COLOR_PERM_NODES.iter().enumerate() {
                colors[i] = player::has_permission(uid, node);
            }
        }
        Self {
            colors,
            hex: all_colors || player::has_permission(uid, "anvilcolors.color.hex"),
            obfuscated: all_formats || player::has_permission(uid, "anvilcolors.format.k"),
            bold: all_formats || player::has_permission(uid, "anvilcolors.format.l"),
            strikethrough: all_formats || player::has_permission(uid, "anvilcolors.format.m"),
            underlined: all_formats || player::has_permission(uid, "anvilcolors.format.n"),
            italic: all_formats || player::has_permission(uid, "anvilcolors.format.o"),
            reset: all_formats || player::has_permission(uid, "anvilcolors.format.r"),
        }
    }
}

fn default_style(mode: ItalicsMode) -> RunStyle {
    match mode {
        ItalicsMode::Force => RunStyle {
            italic: Some(true),
            ..RunStyle::default()
        },
        ItalicsMode::Remove => RunStyle {
            italic: Some(false),
            ..RunStyle::default()
        },
        ItalicsMode::None => RunStyle::default(),
    }
}

/// Translate `&` / hex color codes in an anvil rename string into a styled [`JsonText`].
/// Returns `(styled_text, changed)`.
fn format_anvil_name(input: &str, perms: &AnvilPerms, mode: ItalicsMode) -> (JsonText, bool) {
    let mut nodes: Vec<JsonText> = Vec::new();
    let mut style = default_style(mode);
    let mut run_start = 0usize;
    let mut i = 0usize;
    let mut changed = false;

    let flush = |nodes: &mut Vec<JsonText>, s: &str, st: &RunStyle| {
        if !s.is_empty() {
            nodes.push(JsonText {
                text: s.to_string(),
                color: st.color.clone(),
                bold: st.bold,
                italic: st.italic,
                underlined: st.underlined,
                strikethrough: st.strikethrough,
                obfuscated: st.obfuscated,
                extra: Vec::new(),
            });
        }
    };

    while i < input.len() {
        let rest = &input[i..];
        // 1. Spigot `&x&R&R&G&G&B&B` (14 bytes)
        if perms.hex && rest.len() >= 14 {
            let b = rest.as_bytes();
            if b[0] == b'&'
                && (b[1] == b'x' || b[1] == b'X')
                && b[2] == b'&'
                && b[4] == b'&'
                && b[6] == b'&'
                && b[8] == b'&'
                && b[10] == b'&'
                && b[12] == b'&'
            {
                let hex_bytes = [b[3], b[5], b[7], b[9], b[11], b[13]];
                if hex_bytes.iter().all(u8::is_ascii_hexdigit)
                    && let Ok(s) = std::str::from_utf8(&hex_bytes)
                {
                    flush(&mut nodes, &input[run_start..i], &style);
                    style = default_style(mode);
                    style.color = Some(format!("#{}", s.to_ascii_lowercase()));
                    i += 14;
                    run_start = i;
                    changed = true;
                    continue;
                }
            }
        }

        // 2. `&#RRGGBB` (8 bytes) or bare `#RRGGBB` (7 bytes)
        if perms.hex {
            let hex_span = if rest.starts_with("&#") && rest.len() >= 8 {
                Some((8, &rest.as_bytes()[2..8]))
            } else if rest.starts_with('#') && rest.len() >= 7 {
                Some((7, &rest.as_bytes()[1..7]))
            } else {
                None
            };
            if let Some((span, hex_bytes)) = hex_span
                && hex_bytes.iter().all(u8::is_ascii_hexdigit)
                && let Ok(hex) = std::str::from_utf8(hex_bytes)
            {
                flush(&mut nodes, &input[run_start..i], &style);
                style = default_style(mode);
                style.color = Some(format!("#{}", hex.to_ascii_lowercase()));
                i += span;
                run_start = i;
                changed = true;
                continue;
            }
        }

        // 3. Legacy `&0..&f`, `&k..&r` (2 bytes)
        if rest.starts_with('&') && rest.len() >= 2 {
            let code = rest.as_bytes()[1].to_ascii_lowercase() as char;
            let applied = match code {
                '0'..='9' | 'a'..='f' => {
                    let idx = code.to_digit(16).unwrap() as usize;
                    if perms.colors[idx] {
                        flush(&mut nodes, &input[run_start..i], &style);
                        style = default_style(mode);
                        style.color = Some(LEGACY_COLOR_NAMES[idx].to_string());
                        true
                    } else {
                        false
                    }
                }
                'k' if perms.obfuscated => {
                    flush(&mut nodes, &input[run_start..i], &style);
                    style.obfuscated = Some(true);
                    true
                }
                'l' if perms.bold => {
                    flush(&mut nodes, &input[run_start..i], &style);
                    style.bold = Some(true);
                    true
                }
                'm' if perms.strikethrough => {
                    flush(&mut nodes, &input[run_start..i], &style);
                    style.strikethrough = Some(true);
                    true
                }
                'n' if perms.underlined => {
                    flush(&mut nodes, &input[run_start..i], &style);
                    style.underlined = Some(true);
                    true
                }
                'o' if perms.italic => {
                    flush(&mut nodes, &input[run_start..i], &style);
                    style.italic = Some(true);
                    true
                }
                'r' if perms.reset => {
                    flush(&mut nodes, &input[run_start..i], &style);
                    style = default_style(mode);
                    true
                }
                _ => false,
            };
            if applied {
                i += 2;
                run_start = i;
                changed = true;
                continue;
            }
        }

        i += rest.chars().next().map_or(1, char::len_utf8);
    }

    flush(&mut nodes, &input[run_start..], &style);

    if mode == ItalicsMode::Remove && !input.is_empty() {
        changed = true;
    }

    let text = if nodes.len() == 1 {
        nodes.pop().unwrap()
    } else {
        let base = default_style(mode);
        JsonText {
            text: String::new(),
            color: base.color,
            bold: base.bold,
            italic: base.italic,
            underlined: base.underlined,
            strikethrough: base.strikethrough,
            obfuscated: base.obfuscated,
            extra: nodes,
        }
    };
    (text, changed)
}

fn send_mm(target: &ChatTarget, mm: &str) {
    let json = beichen_plugin_fmt::minimessage_to_json(mm);
    server::send_chat(target, &json);
}

struct AnvilColorsPlugin;

impl Guest for AnvilColorsPlugin {
    fn on_enable() {
        let cfg = load_config();
        let req = cfg.require_permissions;
        let italics = cfg.italics.clone();
        *CONFIG.lock() = cfg;
        events::register(EventKind::PrepareAnvil, Priority::Normal, false);
        log::log(
            log::Level::Info,
            &format!("[anvilcolors] enabled (require-permissions={req}, italics={italics})"),
        );
    }

    fn on_disable() {}

    fn on_event(_handler: u32, mut event: Event) -> Event {
        let Event::PrepareAnvil(ref mut ev) = event else {
            return event;
        };
        let Some(ref raw_result) = ev.result else {
            return event;
        };
        if raw_result.is_empty() {
            return event;
        }
        let Some(name_json) = item_meta::get_item_name(raw_result) else {
            return event;
        };
        let Ok(name_text) = serde_json::from_str::<JsonText>(&name_json) else {
            return event;
        };
        let (req_perms, mode) = {
            let cfg = CONFIG.lock();
            (cfg.require_permissions, cfg.italics_mode())
        };
        if name_text.has_style() || !name_text.extra.is_empty() {
            let mut patched = name_text;
            let mut changed = strip_amp_before_rgb(&mut patched);
            if mode == ItalicsMode::Remove {
                force_non_italic(&mut patched);
                changed = true;
            }
            if changed && let Ok(out_json) = serde_json::to_string(&patched) {
                ev.result = Some(inventory::set_item_name(raw_result, &out_json));
            }
            return event;
        }
        let mut raw_name = String::new();
        plain_text(&name_text, &mut raw_name);

        if raw_name.is_empty() {
            return event;
        }
        let has_codes = raw_name.contains('&') || raw_name.contains('#');
        if !has_codes && mode != ItalicsMode::Remove {
            return event;
        }
        let perms = if has_codes {
            AnvilPerms::resolve(&ev.player, req_perms)
        } else {
            AnvilPerms::deny_all()
        };
        let (styled, changed) = format_anvil_name(&raw_name, &perms, mode);
        if changed && let Ok(out_json) = serde_json::to_string(&styled) {
            ev.result = Some(inventory::set_item_name(raw_result, &out_json));
        }
        event
    }

    fn on_command(sender: CommandSender, label: String, args: Vec<String>) -> bool {
        if !label.eq_ignore_ascii_case("anvilcolors") {
            return false;
        }
        let target = match sender.kind {
            SenderKind::Console => ChatTarget::Console,
            SenderKind::Player => ChatTarget::Player(
                sender
                    .player
                    .clone()
                    .unwrap_or_else(|| sender.name.clone()),
            ),
        };
        if sender.kind == SenderKind::Player {
            let uid = sender.player.as_deref().unwrap_or("");
            if !player::has_permission(uid, "anvilcolors.admin")
                && !server::get_player_info(uid).is_some_and(|p| p.op)
            {
                send_mm(&target, &format!("{PREFIX}<red>No permission.</red>"));
                return true;
            }
        }
        if args
            .first()
            .is_some_and(|s| s.eq_ignore_ascii_case("reload"))
        {
            *CONFIG.lock() = load_config();
            send_mm(&target, &format!("{PREFIX}<green>Config reloaded.</green>"));
        } else {
            send_mm(
                &target,
                &format!("{PREFIX}<gray>Usage: /anvilcolors reload</gray>"),
            );
        }
        true
    }

    fn on_tab_complete(_sender: CommandSender, label: String, args: Vec<String>) -> Vec<String> {
        if label.eq_ignore_ascii_case("anvilcolors") && args.len() <= 1 {
            vec!["reload".to_string()]
        } else {
            Vec::new()
        }
    }

    fn on_task(_task_id: u32) {}
}

bindings::export!(AnvilColorsPlugin with_types_in bindings);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_legacy_and_hex_with_italics_modes() {
        let perms = AnvilPerms::allow_all();
        let (t, changed) = format_anvil_name("&c&lExcalibur", &perms, ItalicsMode::Force);
        assert!(changed);
        assert_eq!(t.color.as_deref(), Some("red"));
        assert_eq!(t.bold, Some(true));
        assert_eq!(t.italic, Some(true));

        let (t2, changed2) = format_anvil_name("#FF8800Solar Blade", &perms, ItalicsMode::Remove);
        assert!(changed2);
        assert_eq!(t2.color.as_deref(), Some("#ff8800"));
        assert_eq!(t2.italic, Some(false));

        // Denied hex stays literal text.
        let mut no_hex = AnvilPerms::allow_all();
        no_hex.hex = false;
        let (t3, changed3) = format_anvil_name("#FF8800Plain", &no_hex, ItalicsMode::Force);
        assert!(!changed3);
        let mut s = String::new();
        plain_text(&t3, &mut s);
        assert_eq!(s, "#FF8800Plain");
    }

    #[test]
    fn strips_amp_before_host_rgb_run() {
        let mut t = JsonText {
            text: "Hello &".into(),
            extra: vec![JsonText {
                text: "World".into(),
                color: Some("#ff00aa".into()),
                ..JsonText::default()
            }],
            ..JsonText::default()
        };
        assert!(strip_amp_before_rgb(&mut t));
        assert_eq!(t.text, "Hello ");
    }

    #[test]
    fn multibyte_utf8_after_hash_does_not_panic() {
        let perms = AnvilPerms::allow_all();
        for input in ["#日本語テスト", "&#日本語テスト", "#🎉🎉🎉", "&#ééééé"] {
            let (t, changed) = format_anvil_name(input, &perms, ItalicsMode::Force);
            assert!(!changed, "input={input}");
            let mut out = String::new();
            plain_text(&t, &mut out);
            assert_eq!(out, input);
        }
    }

    #[test]
    fn spigot_hex_and_reset_and_empty_remove_mode() {
        let perms = AnvilPerms::allow_all();
        let (t, changed) = format_anvil_name("&x&F&F&0&0&A&A&lBlade&r Plain", &perms, ItalicsMode::None);
        assert!(changed);
        assert_eq!(t.extra.len(), 2);
        assert_eq!(t.extra[0].text, "Blade");
        assert_eq!(t.extra[0].color.as_deref(), Some("#ff00aa"));
        assert_eq!(t.extra[0].bold, Some(true));
        assert_eq!(t.extra[0].italic, None);
        assert_eq!(t.extra[1].text, " Plain");
        assert_eq!(t.extra[1].color, None);
        assert_eq!(t.extra[1].bold, None);

        let (_empty, changed_empty) = format_anvil_name("", &perms, ItalicsMode::Remove);
        assert!(!changed_empty);
    }
}
