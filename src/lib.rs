#![forbid(unsafe_code)]
//! `anvilcolors` — Independent Rust/WASM anvil color formatting plugin for BeichenMC.
//!
//! Translates `&0..&f`, `&k..&r`, `&#RRGGBB`, `#RRGGBB`, and `&x&R&R&G&G&B&B` color/format codes
//! in `PrepareAnvilEvent` item renames with granular per-code permission gates and `italics` mode
//! (`force` | `remove` | `none`), configurable in `config.yml`.

use std::sync::LazyLock;

use beichen_plugin_bindings::Guest;
use beichen_plugin_bindings::bindings;
use beichen_plugin_bindings::bindings::beichenmc::plugin::commands::{CommandSender, SenderKind};
use beichen_plugin_bindings::bindings::beichenmc::plugin::events::{self, Event, EventKind};
use beichen_plugin_bindings::bindings::beichenmc::plugin::types::{ChatTarget, Priority};
use beichen_plugin_bindings::bindings::beichenmc::plugin::{log, player, server, storage};
use mc_protocol::item::{DataComponent, ItemStack, comp};
use mc_protocol::text::{LEGACY_COLORS, Style, Text, TextColor, TextContent};
use mc_protocol::{Decode, Encode};
use parking_lot::Mutex;
use serde::Deserialize;

const CONFIG_FILE: &str = "config.yml";
const PREFIX: &str = "<gold>[Anvil]</gold> ";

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
        match self.italics.trim().to_ascii_lowercase().as_str() {
            "remove" => ItalicsMode::Remove,
            "none" => ItalicsMode::None,
            _ => ItalicsMode::Force,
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

fn plain_text(t: &Text, out: &mut String) {
    if let TextContent::Text(ref s) = t.content {
        out.push_str(s);
    }
    for child in &t.extra {
        plain_text(child, out);
    }
}

/// Remove a stray trailing `&` immediately before an `Rgb` run (left when the
/// host's built-in `#RRGGBB` matcher sees `&#RRGGBB`).
fn strip_amp_before_rgb(t: &mut Text) -> bool {
    let mut changed = false;
    if let TextContent::Text(ref mut s) = t.content
        && s.ends_with('&')
        && t.extra
            .first()
            .is_some_and(|c| matches!(c.style.color, Some(TextColor::Rgb(_))))
    {
        s.pop();
        changed = true;
    }
    for i in 0..t.extra.len() {
        if i + 1 < t.extra.len()
            && matches!(t.extra[i + 1].style.color, Some(TextColor::Rgb(_)))
            && let TextContent::Text(ref mut s) = t.extra[i].content
            && s.ends_with('&')
        {
            s.pop();
            changed = true;
        }
        if strip_amp_before_rgb(&mut t.extra[i]) {
            changed = true;
        }
    }
    changed
}

fn force_non_italic(t: &mut Text) {
    t.style.italic = Some(false);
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

    fn resolve(uid: &str, require_permissions: bool) -> Self {
        if !require_permissions || server::get_player_info(uid).is_some_and(|p| p.op) {
            return Self::allow_all();
        }
        let all_colors = player::has_permission(uid, "anvilcolors.color.*");
        let all_formats = player::has_permission(uid, "anvilcolors.format.*");
        const HEX_CHARS: [char; 16] = [
            '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
        ];
        let mut colors = [all_colors; 16];
        if !all_colors {
            for (i, ch) in HEX_CHARS.iter().enumerate() {
                colors[i] = player::has_permission(uid, &format!("anvilcolors.color.{ch}"));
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

fn default_style(mode: ItalicsMode) -> Style {
    match mode {
        ItalicsMode::Force => Style {
            italic: Some(true),
            ..Style::default()
        },
        ItalicsMode::Remove => Style {
            italic: Some(false),
            ..Style::default()
        },
        ItalicsMode::None => Style::default(),
    }
}

/// Translate `&` / hex color codes in an anvil rename string into a styled [`Text`].
/// Returns `(styled_text, changed)`.
fn format_anvil_name(input: &str, perms: &AnvilPerms, mode: ItalicsMode) -> (Text, bool) {
    let mut nodes: Vec<Text> = Vec::new();
    let mut style = default_style(mode);
    let mut run_start = 0usize;
    let mut i = 0usize;
    let mut changed = false;

    let flush = |nodes: &mut Vec<Text>, s: &str, st: &Style| {
        if !s.is_empty() {
            nodes.push(Text {
                content: TextContent::Text(s.to_string()),
                style: st.clone(),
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
                    && let Ok(rgb) = u32::from_str_radix(s, 16)
                {
                    flush(&mut nodes, &input[run_start..i], &style);
                    style = default_style(mode);
                    style.color = Some(TextColor::Rgb(rgb));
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
                Some((8, &rest[2..8]))
            } else if rest.starts_with('#') && rest.len() >= 7 {
                Some((7, &rest[1..7]))
            } else {
                None
            };
            if let Some((span, hex)) = hex_span
                && hex.bytes().all(|b| b.is_ascii_hexdigit())
                && let Ok(rgb) = u32::from_str_radix(hex, 16)
            {
                flush(&mut nodes, &input[run_start..i], &style);
                style = default_style(mode);
                style.color = Some(TextColor::Rgb(rgb));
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
                        let (name, val) = LEGACY_COLORS[idx];
                        style.color = Some(TextColor::Named(name, val));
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

    if mode == ItalicsMode::Remove {
        changed = true;
    }

    let text = if nodes.len() == 1 {
        nodes.pop().unwrap()
    } else {
        Text {
            content: TextContent::Text(String::new()),
            style: default_style(mode),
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
        let mut slice = raw_result.as_slice();
        let Ok(mut stack) = ItemStack::decode(&mut slice) else {
            return event;
        };
        let custom_name = stack.patch.added().iter().find_map(|(id, dc)| {
            if *id == comp::CUSTOM_NAME
                && let DataComponent::Component(t) = dc
            {
                Some(t.as_ref())
            } else {
                None
            }
        });
        let Some(name_text) = custom_name else {
            return event;
        };
        let (req_perms, mode) = {
            let cfg = CONFIG.lock();
            (cfg.require_permissions, cfg.italics_mode())
        };
        if !name_text.style.is_empty() || !name_text.extra.is_empty() {
            let mut patched = name_text.clone();
            let mut changed = strip_amp_before_rgb(&mut patched);
            if mode == ItalicsMode::Remove {
                force_non_italic(&mut patched);
                changed = true;
            }
            if changed {
                stack.patch.custom_name(patched);
                let mut out = Vec::with_capacity(raw_result.len() + 32);
                stack.encode(&mut out);
                ev.result = Some(out);
            }
            return event;
        }
        let mut raw_name = String::new();
        plain_text(name_text, &mut raw_name);

        if !raw_name.contains('&') && !raw_name.contains('#') && mode != ItalicsMode::Remove {
            return event;
        }
        let perms = AnvilPerms::resolve(&ev.player, req_perms);
        let (styled, changed) = format_anvil_name(&raw_name, &perms, mode);
        if changed {
            stack.patch.custom_name(styled);
            let mut out = Vec::with_capacity(raw_result.len() + 32);
            stack.encode(&mut out);
            ev.result = Some(out);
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
        assert_eq!(t.style.color, TextColor::named("red"));
        assert_eq!(t.style.bold, Some(true));
        assert_eq!(t.style.italic, Some(true));

        let (t2, changed2) = format_anvil_name("#FF8800Solar Blade", &perms, ItalicsMode::Remove);
        assert!(changed2);
        assert_eq!(t2.style.color, Some(TextColor::Rgb(0xFF8800)));
        assert_eq!(t2.style.italic, Some(false));

        // Denied hex stays literal text.
        let mut no_hex = AnvilPerms::allow_all();
        no_hex.hex = false;
        let (t3, changed3) = format_anvil_name("#FF8800Plain", &no_hex, ItalicsMode::Force);
        assert!(!changed3);
        let mut s = String::new();
        plain_text(&t3, &mut s);
        assert_eq!(s, "#FF8800Plain");
    }
}
