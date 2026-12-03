//! What the desktop says about itself and does for the program: its theme,
//! the user's languages, opening links and folders, and the screensaver.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};

use sdl3_sys::locale::SDL_GetPreferredLocales;
use sdl3_sys::misc::SDL_OpenURL;
use sdl3_sys::stdinc::SDL_free;
use sdl3_sys::video::{
    SDL_DisableScreenSaver, SDL_EnableScreenSaver, SDL_GetSystemTheme, SDL_ScreenSaverEnabled,
};

use crate::{Result, support};

/// The desktop's light or dark appearance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Theme {
    Light,
    Dark,
    /// The platform does not say.
    Unknown,
}

/// The theme SDL's value `raw` names.
pub(crate) fn theme_from(raw: i32) -> Theme {
    match raw {
        1 => Theme::Light,
        2 => Theme::Dark,
        _ => Theme::Unknown,
    }
}

/// A language the user prefers: an ISO 639 code (`"en"`), and an ISO 3166
/// country code (`"GB"`) where one is set.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Locale {
    pub language: String,
    pub country: Option<String>,
}

/// The desktop's theme now; `Event::ThemeChanged` reports changes.
pub fn theme() -> Theme {
    support::require_main_thread("windowing::system::theme");
    // SAFETY: plain query.
    theme_from(unsafe { SDL_GetSystemTheme() }.0)
}

/// The user's languages, most preferred first.
pub fn locales() -> Result<Vec<Locale>> {
    let mut count = 0;
    // SAFETY: count receives the length; SDL answers a list to free, or null.
    let list = unsafe { SDL_GetPreferredLocales(&mut count) };
    // SDL answers null when the user names no locale (`LANG` unset, or the
    // `C` locale, which SDL skips), and otherwise only when out of memory.
    if list.is_null() {
        return Ok(Vec::new());
    }
    let mut out: Vec<Locale> = Vec::new();
    // SAFETY: SDL answered `count` locale pointers inside the list's allocation.
    for entry in unsafe { std::slice::from_raw_parts(list, count as usize) } {
        if entry.is_null() {
            continue;
        }
        // SAFETY: entry is a live locale.
        let locale = unsafe { &**entry };
        let country = support::read_text(locale.country);
        let next = Locale {
            language: support::read_text(locale.language),
            country: (!country.is_empty()).then_some(country),
        };
        // SDL joins LANG and LANGUAGE on Unix, which often name one locale twice.
        if !out.contains(&next) {
            out.push(next);
        }
    }
    // SAFETY: the list was allocated for the caller to free.
    unsafe { SDL_free(list.cast::<c_void>()) };
    Ok(out)
}

/// Opens `url` in the program the desktop associates with it.
pub fn open_url(url: &str) -> Result<()> {
    let text = support::c_text(url, "a URL")?;
    // SAFETY: text outlives the call.
    support::check(unsafe { SDL_OpenURL(text.as_ptr()) }, "opening a URL")
}

/// Shows the folder holding `file` in the desktop's file manager.
pub fn reveal(file: &str) -> Result<()> {
    let path = std::path::Path::new(file);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| crate::Error::new(e.to_string()))?
            .join(path)
    };
    match absolute.parent() {
        Some(folder) => open_url(&crate::instance::file_uri(&folder.to_string_lossy())),
        None => open_url(&crate::instance::file_uri(&absolute.to_string_lossy())),
    }
}

/// Keeps the screensaver and display sleep away while `inhibited`.
pub fn inhibit_screensaver(inhibited: bool) -> Result<()> {
    support::require_main_thread("windowing::system::inhibit_screensaver");
    if inhibited {
        // SAFETY: plain call.
        support::check(
            unsafe { SDL_DisableScreenSaver() },
            "inhibiting the screensaver",
        )
    } else {
        // SAFETY: plain call.
        support::check(
            unsafe { SDL_EnableScreenSaver() },
            "allowing the screensaver",
        )
    }
}

/// Whether the screensaver may run.
pub fn screensaver_enabled() -> bool {
    support::require_main_thread("windowing::system::screensaver_enabled");
    // SAFETY: plain query.
    unsafe { SDL_ScreenSaverEnabled() }
}

/// Moves this process into a systemd scope of its own when it runs in the
/// cgroup of a service other than `app_id`'s, such as the launcher or shortcut
/// daemon that started it, or in a scope that stops when the OOM killer ends
/// one of its processes, as a desktop's launcher makes. Stopping a unit ends
/// every process in its cgroup, programs this one starts later included.
/// Returns once the process has moved.
#[cfg(target_os = "linux")]
pub fn own_scope(app_id: &str) -> Result<()> {
    scope::own(app_id)
}

/// Other systems keep no service cgroups.
#[cfg(not(target_os = "linux"))]
pub fn own_scope(_app_id: &str) -> Result<()> {
    Ok(())
}

// A transient scope from the user's systemd instance, named as the systemd
// desktop integration guide names an application's: `app-<id>-<random>.scope`.
#[cfg(target_os = "linux")]
mod scope {
    use zbus::blocking::MessageIterator;
    use zbus::zvariant::{OwnedObjectPath, Value};

    use crate::{Error, Result};

    const SYSTEMD: &str = "org.freedesktop.systemd1";
    const PATH: &str = "/org/freedesktop/systemd1";
    const MANAGER: &str = "org.freedesktop.systemd1.Manager";

    fn bus_error(e: impl std::fmt::Display) -> Error {
        Error::new(format!("starting a scope: {e}"))
    }

    const OOM_POLICY_SINCE: u32 = 253;

    // The manager's version, read from its `Version` property.
    fn manager_version(connection: &zbus::blocking::Connection) -> Option<u32> {
        let reply = connection
            .call_method(
                Some(SYSTEMD),
                PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(MANAGER, "Version"),
            )
            .ok()?;
        let value: zbus::zvariant::OwnedValue = reply.body().deserialize().ok()?;
        major_version(&String::try_from(value).ok()?)
    }

    /// The release number a systemd version string starts with: 249 for
    /// "249.11-0ubuntu3.12".
    pub(super) fn major_version(text: &str) -> Option<u32> {
        let digits = text.split(|c: char| !c.is_ascii_digit()).next()?;
        digits.parse().ok()
    }

    // A word of the process's random hash keys: unique among the user's
    // scopes, where a PID repeats across PID namespaces.
    fn random_word() -> u64 {
        use std::hash::{BuildHasher, Hasher};
        std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
    }

    // The OOMPolicy of the scope `unit`, where the manager has a scope by
    // that name and its release keeps a policy for scopes.
    fn scope_oom_policy(connection: &zbus::blocking::Connection, unit: &str) -> Option<String> {
        let reply = connection
            .call_method(Some(SYSTEMD), PATH, Some(MANAGER), "GetUnit", &(unit,))
            .ok()?;
        let path: OwnedObjectPath = reply.body().deserialize().ok()?;
        let reply = connection
            .call_method(
                Some(SYSTEMD),
                path.as_str(),
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.freedesktop.systemd1.Scope", "OOMPolicy"),
            )
            .ok()?;
        let value: zbus::zvariant::OwnedValue = reply.body().deserialize().ok()?;
        String::try_from(value).ok()
    }

    pub(super) fn own(app_id: &str) -> Result<()> {
        // Without the file there is no cgroup to leave.
        let Ok(groups) = std::fs::read_to_string("/proc/self/cgroup") else {
            return Ok(());
        };
        let Some(unit) = unit(&groups) else {
            return Ok(());
        };
        let connection = if foreign_service(unit, app_id) {
            crate::bus::session().ok_or_else(|| Error::new("the session bus is unavailable"))?
        } else if unit.ends_with(".scope") {
            // A scope the process cannot ask about is one it keeps.
            let Some(connection) = crate::bus::session() else {
                return Ok(());
            };
            if !stops_on_oom(scope_oom_policy(&connection, unit).as_deref()) {
                return Ok(());
            }
            connection
        } else {
            return Ok(());
        };
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .path(PATH)
            .and_then(|b| b.interface(MANAGER))
            .and_then(|b| b.member("JobRemoved"))
            .map(|b| b.build())
            .map_err(bus_error)?;
        // Subscribing before the call keeps a quick job's end from slipping past.
        let removed =
            MessageIterator::for_match_rule(rule, &connection, Some(16)).map_err(bus_error)?;
        let name = format!("app-{}-{:016x}.scope", escape(app_id), random_word());
        // PID 0 names the caller: systemd reads its PID from the bus, in its
        // own namespace, which a sandbox's PID namespace does not share.
        let mut properties: Vec<(&str, Value)> = vec![
            ("Description", Value::from(app_id)),
            ("PIDs", Value::from(vec![0u32])),
        ];
        // The scope also holds every process the application launches, so the
        // OOM killer ending one of them must leave the rest of the unit
        // running. Scopes take OOMPolicy from systemd 253 on; an older manager
        // refuses the whole unit when it is set, and keeps such a scope running.
        if manager_version(&connection).is_some_and(|v| v >= OOM_POLICY_SINCE) {
            properties.push(("OOMPolicy", Value::from("continue")));
        }
        let auxiliary: Vec<(&str, Vec<(&str, Value)>)> = Vec::new();
        let reply = connection
            .call_method(
                Some(SYSTEMD),
                PATH,
                Some(MANAGER),
                "StartTransientUnit",
                &(name.as_str(), "fail", properties, auxiliary),
            )
            .map_err(bus_error)?;
        let job: OwnedObjectPath = reply.body().deserialize().map_err(bus_error)?;
        // The process moves when the job runs, which the reply does not wait for.
        for message in removed {
            let message = message.map_err(bus_error)?;
            let (_, path, _, result): (u32, OwnedObjectPath, String, String) =
                message.body().deserialize().map_err(bus_error)?;
            if path == job {
                return match result.as_str() {
                    "done" => Ok(()),
                    _ => Err(Error::new(format!(
                        "systemd's job for {name} ended {result}"
                    ))),
                };
            }
        }
        Err(Error::new(
            "the session bus closed before systemd started the scope",
        ))
    }

    /// The unit whose cgroup `groups`, the text of `/proc/self/cgroup`,
    /// places the process in.
    pub(super) fn unit(groups: &str) -> Option<&str> {
        // A hybrid hierarchy names systemd's tree; a unified one has one line.
        let path = groups
            .lines()
            .find_map(|l| l.split_once(":name=systemd:").map(|(_, p)| p))
            .or_else(|| groups.lines().find_map(|l| l.strip_prefix("0::")))?;
        path.rsplit('/').next().filter(|u| !u.is_empty())
    }

    /// Whether `unit` is a service and not one of `app_id`'s own.
    pub(super) fn foreign_service(unit: &str, app_id: &str) -> bool {
        unit.ends_with(".service") && !unit.contains(&escape(app_id))
    }

    /// Whether a scope with OOM policy `policy` stops, ending every process in
    /// it, when the OOM killer ends one. Without a policy the manager predates
    /// systemd 253, which keeps such a scope running.
    pub(super) fn stops_on_oom(policy: Option<&str>) -> bool {
        policy.is_some_and(|p| p != "continue")
    }

    /// `text` as a unit name spells it: bytes other than ASCII letters,
    /// digits, `:`, `_` and `.` become `\xNN`.
    pub(super) fn escape(text: &str) -> String {
        text.bytes()
            .map(|b| match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b':' | b'_' | b'.' => {
                    char::from(b).to_string()
                }
                _ => format!("\\x{b:02x}"),
            })
            .collect()
    }
}

/// What the desktop says about the user's appearance and accessibility
/// preferences; each is `None` where the platform does not say.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Preferences {
    /// Higher contrast than the normal theme.
    pub high_contrast: Option<bool>,
    /// Few or no animations.
    pub reduced_motion: Option<bool>,
    /// The accent color, as sRGB red, green, and blue.
    pub accent: Option<(u8, u8, u8)>,
    /// The factor the desktop scales text by beyond the display's content
    /// scale, 1.0 at the normal size.
    pub text_scale: Option<f64>,
    /// The size in points of the font the desktop draws its menus in.
    pub menu_font_size: Option<f64>,
    /// The size in points of the font the desktop draws its interface text in.
    #[serde(default)]
    pub font_size: Option<f64>,
}

/// The fixed-width font the desktop names for terminals and code.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MonospaceFont {
    pub family: String,
    /// The size in points.
    pub size: f64,
    /// The weight on the CSS scale (400 regular, 700 bold).
    pub weight: i64,
}

/// The point size a Pango font description ends with (`Cantarell 11`,
/// `Noto Sans Bold 10.5`), as GNOME stores its interface font.
pub fn pango_font_points(description: &str) -> Option<f64> {
    let size: f64 = description.split_whitespace().last()?.parse().ok()?;
    (size > 0.0).then_some(size)
}

/// The point size of a Qt font string (`Noto Sans,10,-1,5,50,0,0,0,0,0`),
/// its second field, as KDE stores its menu font.
pub fn qt_font_points(description: &str) -> Option<f64> {
    let size: f64 = description.split(',').nth(1)?.trim().parse().ok()?;
    (size > 0.0).then_some(size)
}

/// The family, size and weight a Pango font description names (`Source
/// Code Pro Medium 10` is Source Code Pro at 10 points, weight 500); the
/// style words before the size are not part of the family.
pub fn pango_font(description: &str) -> Option<MonospaceFont> {
    // Pango's style words, with the weight each names; 0 for a slant.
    const STYLES: [(&str, i64); 18] = [
        ("thin", 100),
        ("ultra-light", 200),
        ("extra-light", 200),
        ("light", 300),
        ("semi-light", 350),
        ("book", 380),
        ("regular", 400),
        ("normal", 400),
        ("medium", 500),
        ("semi-bold", 600),
        ("demi-bold", 600),
        ("bold", 700),
        ("ultra-bold", 800),
        ("extra-bold", 800),
        ("heavy", 900),
        ("black", 900),
        ("italic", 0),
        ("oblique", 0),
    ];
    let size = pango_font_points(description)?;
    let mut words: Vec<&str> = description.split_whitespace().collect();
    words.pop();
    let mut weight = 400;
    while words.len() > 1 {
        let Some(&(_, w)) = words.last().and_then(|word| {
            let word = word.to_lowercase();
            STYLES.iter().find(|(name, _)| *name == word)
        }) else {
            break;
        };
        if w > 0 {
            weight = w;
        }
        words.pop();
    }
    let family = words.join(" ").trim_end_matches(',').trim().to_string();
    (!family.is_empty()).then_some(MonospaceFont {
        family,
        size,
        weight,
    })
}

/// The family, size and weight a Qt font string names: its first, second
/// and fifth fields. Qt 6 writes the weight on the CSS scale and more than
/// ten fields; Qt 5 on its own scale of 0 to 99, where 50 is regular.
pub fn qt_font(description: &str) -> Option<MonospaceFont> {
    let fields: Vec<&str> = description.split(',').map(str::trim).collect();
    let family = fields.first()?.to_string();
    let size = qt_font_points(description)?;
    let weight = match fields.get(4).and_then(|w| w.parse::<i64>().ok()) {
        Some(w) if fields.len() > 10 && (1..=1000).contains(&w) => w,
        Some(w) if (0..=99).contains(&w) => qt5_weight(w),
        _ => 400,
    };
    (!family.is_empty()).then_some(MonospaceFont {
        family,
        size,
        weight,
    })
}

// A Qt 5 weight on the CSS scale, by the nearest of Qt's named weights.
fn qt5_weight(w: i64) -> i64 {
    const NAMED: [(i64, i64); 9] = [
        (0, 100),
        (12, 200),
        (25, 300),
        (50, 400),
        (57, 500),
        (63, 600),
        (75, 700),
        (81, 800),
        (87, 900),
    ];
    NAMED
        .iter()
        .min_by_key(|(qt, _)| (qt - w).abs())
        .map_or(400, |&(_, css)| css)
}

/// The fixed-width font the desktop names, where it names one: GNOME's and
/// KDE's settings on Linux and FreeBSD. Other platforms leave the choice to the
/// application.
pub fn monospace_font() -> Option<MonospaceFont> {
    prefs::monospace_font()
}

/// Plays the desktop's alert sound, as a terminal bell does; answers whether
/// a sound was started.
pub fn beep() -> bool {
    alert_sound()
}

#[cfg(target_os = "macos")]
fn alert_sound() -> bool {
    objc2_app_kit::NSBeep();
    true
}

#[cfg(target_os = "windows")]
fn alert_sound() -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::MessageBeep;
    use windows_sys::Win32::UI::WindowsAndMessaging::MB_OK;
    // SAFETY: MessageBeep takes a style value and has no other preconditions.
    unsafe { MessageBeep(MB_OK) != 0 }
}

// The freedesktop sound theme's bell, through libcanberra's player or
// PulseAudio's, whichever the desktop has; the player runs on its own.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn alert_sound() -> bool {
    use std::process::{Command, Stdio};
    let players: [(&str, &[&str]); 2] = [
        ("canberra-gtk-play", &["--id=bell"]),
        ("paplay", &["/usr/share/sounds/freedesktop/stereo/bell.oga"]),
    ];
    players.iter().any(|(program, args)| {
        Command::new(program)
            .args(*args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    })
}

// The event type `Event::PreferencesChanged` arrives as, set by `init`; 0 before.
pub(crate) static PREFERENCES_EVENT_TYPE: AtomicU32 = AtomicU32::new(0);

/// The desktop's preferences now. From the first call on, the session
/// watches them, and `Event::PreferencesChanged` says to read them again.
pub fn preferences() -> Preferences {
    support::require_main_thread("windowing::system::preferences");
    prefs::watch();
    prefs::read()
}

/// Ends the preference watch when the session ends.
pub(crate) fn shutdown() {
    prefs::stop();
}

/// Whether the desktop says assistive technology, such as a screen reader,
/// is on. From the first call on, the session watches the switch, and
/// `Event::PreferencesChanged` says to ask again. Only Linux and FreeBSD desktops have
/// such a switch; elsewhere a reader announces itself to the window.
pub fn assistive_technology() -> bool {
    #[cfg(free_unix)]
    {
        prefs::watch();
        prefs::assistive_technology()
    }
    #[cfg(not(free_unix))]
    {
        false
    }
}

// An sRGB channel from a component in 0..1; `None` outside it, which the
// desktop portal uses for no accent.
#[cfg(any(free_unix, target_os = "macos"))]
pub(crate) fn channel(component: f64) -> Option<u8> {
    if !(0.0..=1.0).contains(&component) {
        return None;
    }
    Some((component * 255.0).round() as u8)
}

pub(crate) fn changed() {
    let kind = PREFERENCES_EVENT_TYPE.load(Ordering::Acquire);
    if kind != 0 {
        let _ = crate::waker::push_user_event(kind, 0, 0, 0, 0);
    }
}

// The XDG desktop portal's Settings interface, with the GNOME keys portal
// backends also carry where the portal's own appearance keys are unset.
// A thread of its own reads the `SettingChanged` signals, so a change wakes
// `App::wait` without the program running anything for it.
#[cfg(free_unix)]
mod prefs {
    use std::thread::JoinHandle;

    use parking_lot::Mutex;
    use zbus::blocking::{Connection, MessageIterator};
    use zbus::zvariant::{OwnedValue, Structure, Value};

    use super::{Preferences, changed, channel};

    const DESTINATION: &str = "org.freedesktop.portal.Desktop";
    const PATH: &str = "/org/freedesktop/portal/desktop";
    const INTERFACE: &str = "org.freedesktop.portal.Settings";
    const WATCHED: [&str; 4] = [
        "org.freedesktop.appearance",
        "org.gnome.desktop.interface",
        "org.gnome.desktop.a11y.interface",
        "org.kde.kdeglobals.General",
    ];

    struct Watch {
        thread: JoinHandle<()>,
    }

    const A11Y_SERVICE: &str = "org.a11y.Bus";
    const A11Y_PATH: &str = "/org/a11y/bus";
    const A11Y_STATUS: &str = "org.a11y.Status";
    const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
    // The switches screen readers and other assistive technology turn on.
    const A11Y_SWITCHES: [&str; 2] = ["IsEnabled", "ScreenReaderEnabled"];

    static ASSISTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// Whether the desktop's accessibility service says assistive technology
    /// is on; a desktop without the service answers no.
    pub(super) fn assistive_technology() -> bool {
        ASSISTIVE.load(std::sync::atomic::Ordering::Acquire)
    }

    fn read_assistive(connection: &Connection) -> bool {
        A11Y_SWITCHES.iter().any(|switch| {
            connection
                .call_method(
                    Some(A11Y_SERVICE),
                    A11Y_PATH,
                    Some(PROPERTIES),
                    "Get",
                    &(A11Y_STATUS, *switch),
                )
                .ok()
                .and_then(|reply| reply.body().deserialize::<OwnedValue>().ok())
                .and_then(|value| bool::try_from(value).ok())
                .unwrap_or(false)
        })
    }

    static WATCH: Mutex<Option<Watch>> = Mutex::new(None);

    // The value the portal holds for `namespace`/`key`, `None` when it holds
    // none or no portal answers.
    fn read_one(
        connection: &Connection,
        method: &str,
        namespace: &str,
        key: &str,
    ) -> Option<OwnedValue> {
        let reply = connection
            .call_method(
                Some(DESTINATION),
                PATH,
                Some(INTERFACE),
                method,
                &(namespace, key),
            )
            .ok()?;
        let mut value: OwnedValue = reply.body().deserialize().ok()?;
        // `Read`, the version 1 method, wraps the value in one more variant.
        loop {
            let inner = match &*value {
                Value::Value(inner) => {
                    OwnedValue::try_from(inner.as_ref().try_clone().ok()?).ok()?
                }
                _ => return Some(value),
            };
            value = inner;
        }
    }

    fn setting(connection: &Connection, namespace: &str, key: &str) -> Option<OwnedValue> {
        read_one(connection, "ReadOne", namespace, key)
            .or_else(|| read_one(connection, "Read", namespace, key))
    }

    fn flag(value: Option<OwnedValue>) -> Option<bool> {
        bool::try_from(value?).ok()
    }

    // The portal's enumerations answer 1 for the preference and 0 for none.
    fn choice(value: Option<OwnedValue>) -> Option<bool> {
        match u32::try_from(value?).ok()? {
            1 => Some(true),
            0 => Some(false),
            _ => None,
        }
    }

    fn accent(value: Option<OwnedValue>) -> Option<(u8, u8, u8)> {
        let value = value?;
        let Value::Structure(parts) = &*value else {
            return None;
        };
        let fields: Vec<f64> = Structure::fields(parts)
            .iter()
            .map(|f| f64::try_from(f.try_clone().ok()?).ok())
            .collect::<Option<Vec<f64>>>()?;
        if fields.len() != 3 {
            return None;
        }
        Some((
            channel(fields[0])?,
            channel(fields[1])?,
            channel(fields[2])?,
        ))
    }

    pub(super) fn read() -> Preferences {
        let mut read = crate::bus::session()
            .map(|connection| from_portal(&connection))
            .unwrap_or_default();
        // The X display publishes the desktop's interface font itself, so a
        // program on a session bus without the desktop's portal still draws
        // its menus and text at the desktop's size.
        if read.font_size.is_none() || read.menu_font_size.is_none() {
            let display_font =
                super::x11_settings::font_name().and_then(|name| super::pango_font_points(&name));
            read.font_size = read.font_size.or(display_font);
            read.menu_font_size = read.menu_font_size.or(display_font);
        }
        read
    }

    fn from_portal(connection: &Connection) -> Preferences {
        let high_contrast = choice(setting(
            connection,
            "org.freedesktop.appearance",
            "contrast",
        ))
        .or_else(|| {
            flag(setting(
                connection,
                "org.gnome.desktop.a11y.interface",
                "high-contrast",
            ))
        });
        let reduced_motion = choice(setting(
            connection,
            "org.freedesktop.appearance",
            "reduced-motion",
        ))
        .or_else(|| {
            flag(setting(
                connection,
                "org.gnome.desktop.interface",
                "enable-animations",
            ))
            .map(|on| !on)
        });
        let accent = accent(setting(
            connection,
            "org.freedesktop.appearance",
            "accent-color",
        ));
        let text_scale = setting(
            connection,
            "org.gnome.desktop.interface",
            "text-scaling-factor",
        )
        .and_then(|v| f64::try_from(v).ok())
        .filter(|f| *f > 0.0 && !super::x11_settings::holds_text_scale());
        let text = |namespace: &str, key: &str| {
            setting(connection, namespace, key).and_then(|v| String::try_from(v).ok())
        };
        let menu_font_size = text("org.gnome.desktop.interface", "font-name")
            .and_then(|name| super::pango_font_points(&name))
            .or_else(|| {
                text("org.kde.kdeglobals.General", "menuFont")
                    .and_then(|font| super::qt_font_points(&font))
            });
        let font_size = text("org.gnome.desktop.interface", "font-name")
            .and_then(|name| super::pango_font_points(&name))
            .or_else(|| {
                text("org.kde.kdeglobals.General", "font")
                    .and_then(|font| super::qt_font_points(&font))
            });
        Preferences {
            high_contrast,
            reduced_motion,
            accent,
            text_scale,
            menu_font_size,
            font_size,
        }
    }

    pub(super) fn monospace_font() -> Option<super::MonospaceFont> {
        let connection = crate::bus::session()?;
        let text = |namespace: &str, key: &str| {
            setting(&connection, namespace, key).and_then(|v| String::try_from(v).ok())
        };
        text("org.gnome.desktop.interface", "monospace-font-name")
            .and_then(|name| super::pango_font(&name))
            .or_else(|| {
                text("org.kde.kdeglobals.General", "fixed").and_then(|font| super::qt_font(&font))
            })
    }

    // Subscribes before the first read, on the calling thread, so no change
    // falls between the two; the thread then reads the signals: the portal's
    // settings and the desktop's accessibility switch, on the shared bus.
    pub(super) fn watch() {
        let mut watch = WATCH.lock();
        if watch.is_some() {
            return;
        }
        let Some(connection) = crate::bus::session() else {
            return;
        };
        let signals = MessageIterator::from(&connection);
        let rules = [
            zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .interface(INTERFACE)
                .and_then(|b| b.member("SettingChanged"))
                .map(|b| b.build()),
            zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .path(A11Y_PATH)
                .and_then(|b| b.interface(PROPERTIES))
                .and_then(|b| b.member("PropertiesChanged"))
                .and_then(|b| b.add_arg(A11Y_STATUS))
                .map(|b| b.build()),
        ];
        let Ok(bus) = zbus::blocking::fdo::DBusProxy::new(&connection) else {
            return;
        };
        for rule in rules.into_iter().flatten() {
            let _ = bus.add_match_rule(rule);
        }
        ASSISTIVE.store(
            read_assistive(&connection),
            std::sync::atomic::Ordering::Release,
        );
        let reader = connection.clone();
        let thread = std::thread::Builder::new()
            .name("windowing-preferences".into())
            .spawn(move || {
                for message in signals {
                    let Ok(message) = message else { break };
                    let header = message.header();
                    let member = header.member().map(|m| m.as_str().to_string());
                    match member.as_deref() {
                        Some("SettingChanged") => {
                            let namespace: Option<String> = message
                                .body()
                                .deserialize::<(String, String, OwnedValue)>()
                                .ok()
                                .map(|b| b.0);
                            if namespace.is_some_and(|n| WATCHED.contains(&n.as_str())) {
                                changed();
                            }
                        }
                        Some("PropertiesChanged")
                            if header.path().is_some_and(|p| p.as_str() == A11Y_PATH) =>
                        {
                            let on = read_assistive(&reader);
                            let was = ASSISTIVE.swap(on, std::sync::atomic::Ordering::AcqRel);
                            if on != was {
                                changed();
                            }
                        }
                        _ => {}
                    }
                }
            });
        if let Ok(thread) = thread {
            *watch = Some(Watch { thread });
        }
    }

    pub(super) fn stop() {
        let Some(w) = WATCH.lock().take() else { return };
        // Closing the shared connection ends the signal stream, which ends
        // the thread.
        crate::bus::close();
        let _ = w.thread.join();
    }

    #[cfg(test)]
    mod tests {
        use std::io::{BufRead, BufReader};
        use std::process::{Child, Command, Stdio};

        use super::*;

        // A message bus of the test's own, killed when it is dropped.
        struct Bus(Child, String);

        impl Bus {
            fn start() -> Bus {
                let mut daemon = Command::new("dbus-daemon")
                    .args(["--session", "--nofork", "--print-address=1"])
                    .stdout(Stdio::piped())
                    .spawn()
                    .expect("dbus-daemon runs");
                let mut address = String::new();
                BufReader::new(daemon.stdout.take().expect("piped stdout"))
                    .read_line(&mut address)
                    .expect("the daemon prints its address");
                Bus(daemon, address.trim().to_string())
            }

            fn connect(&self) -> Connection {
                zbus::blocking::connection::Builder::address(self.1.as_str())
                    .and_then(|b| b.build())
                    .expect("a connection to the test bus")
            }
        }

        impl Drop for Bus {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        #[test]
        fn the_accessibility_switch_reads_as_the_desktop_service_reports_it() {
            let bus = Bus::start();
            let client = bus.connect();
            // No service on the bus: no assistive technology.
            assert!(!read_assistive(&client));
            let service = bus.connect();
            service
                .request_name(A11Y_SERVICE)
                .expect("the service name");
            let calls = MessageIterator::from(&service);
            let replies = service.clone();
            let server = std::thread::spawn(move || {
                for call in calls.flatten() {
                    let header = call.header();
                    if header.member().is_some_and(|m| m == "Get") {
                        let switch: (String, String) =
                            call.body().deserialize().expect("a property");
                        let on = Value::from(switch.1 == "ScreenReaderEnabled");
                        let _ = replies.reply(&header, &on);
                    }
                }
            });
            assert!(read_assistive(&client));
            let _ = service.close();
            server.join().expect("the service ends");
        }
    }
}

// What the X display says about the desktop's scale and interface font.
// SDL takes the content scale from, in order, its scaling hint, the
// `Xft.dpi` resource, the XSETTINGS window scale or `Xft/DPI`, and
// `GDK_SCALE`; desktops fold their text factor into the two DPI values only.
#[cfg(free_unix)]
mod x11_settings {
    use std::collections::HashMap;
    use std::ffi::{CStr, c_char};

    use sdl3_sys::hints::SDL_GetHint;
    use x11_dl::xlib::{self, Display, XrmValue};

    use crate::xlib::{atom, xlib};

    const SETTING_INTEGER: i64 = 0;
    const SETTING_STRING: i64 = 1;
    const SETTING_COLOR: i64 = 2;

    pub(crate) fn holds_text_scale() -> bool {
        if crate::video_driver() != "x11" || forced_scale() {
            return false;
        }
        let Some(x) = xlib() else { return false };
        // SAFETY: a null name opens the default display; it is closed below.
        let display = unsafe { (x.XOpenDisplay)(std::ptr::null()) };
        if display.is_null() {
            return false;
        }
        let holds = resource_dpi(display) > 0 || {
            let ints = xsettings(display).ints;
            ints.get("Gdk/WindowScalingFactor").copied().unwrap_or(-1) <= 0
                && ints.get("Xft/DPI").copied().unwrap_or(-1) > 0
        };
        // SAFETY: display was opened above.
        unsafe { (x.XCloseDisplay)(display) };
        holds
    }

    /// The desktop's interface font as Pango names it ("Noto Sans, 10"), from
    /// the XSETTINGS manager of the default screen, as GTK reads it on X11.
    pub(crate) fn font_name() -> Option<String> {
        if crate::video_driver() != "x11" {
            return None;
        }
        let x = xlib()?;
        // SAFETY: a null name opens the default display; it is closed below.
        let display = unsafe { (x.XOpenDisplay)(std::ptr::null()) };
        if display.is_null() {
            return None;
        }
        let name = xsettings(display).texts.remove("Gtk/FontName");
        // SAFETY: display was opened above.
        unsafe { (x.XCloseDisplay)(display) };
        name.filter(|n| !n.is_empty())
    }

    fn forced_scale() -> bool {
        // SAFETY: SDL answers a string it owns, or null.
        let text = unsafe { SDL_GetHint(c"SDL_VIDEO_X11_SCALING_FACTOR".as_ptr()) };
        if text.is_null() {
            return false;
        }
        // SAFETY: a non-null hint is NUL-terminated.
        let scale = leading(&unsafe { CStr::from_ptr(text) }.to_string_lossy(), true);
        (1.0..=10.0).contains(&scale)
    }

    fn resource_dpi(display: *mut Display) -> i64 {
        let Some(x) = xlib() else { return 0 };
        // SAFETY: display is live; Xlib answers a string it owns, or null.
        let resources = unsafe { (x.XResourceManagerString)(display) };
        if resources.is_null() {
            return 0;
        }
        // SAFETY: the Xrm calls take the live resource string and free the
        // database they create before returning.
        unsafe {
            (x.XrmInitialize)();
            let database = (x.XrmGetStringDatabase)(resources);
            if database.is_null() {
                return 0;
            }
            let mut kind: *mut c_char = std::ptr::null_mut();
            let mut value = XrmValue {
                size: 0,
                addr: std::ptr::null_mut(),
            };
            let found = (x.XrmGetResource)(
                database,
                c"Xft.dpi".as_ptr(),
                c"String".as_ptr(),
                &mut kind,
                &mut value,
            ) != 0;
            let dpi = if found
                && !kind.is_null()
                && !value.addr.is_null()
                && CStr::from_ptr(kind).to_bytes() == b"String"
            {
                leading(&CStr::from_ptr(value.addr).to_string_lossy(), false) as i64
            } else {
                0
            };
            (x.XrmDestroyDatabase)(database);
            dpi
        }
    }

    unsafe extern "C" fn ignore_error(
        _display: *mut Display,
        _event: *mut xlib::XErrorEvent,
    ) -> i32 {
        0
    }

    // The integer and text settings an XSETTINGS manager publishes.
    #[derive(Debug, Default)]
    struct XSettings {
        ints: HashMap<String, i64>,
        texts: HashMap<String, String>,
    }

    // The settings the XSETTINGS manager of the default screen publishes;
    // empty when none runs.
    fn xsettings(display: *mut Display) -> XSettings {
        let Some(x) = xlib() else {
            return XSettings::default();
        };
        // SAFETY: display is live.
        let screen = unsafe { (x.XDefaultScreen)(display) };
        // SAFETY: display is live.
        let owner = unsafe {
            (x.XGetSelectionOwner)(display, atom(x, display, &format!("_XSETTINGS_S{screen}")))
        };
        if owner == 0 {
            return XSettings::default();
        }
        let property = atom(x, display, "_XSETTINGS_SETTINGS");
        let (mut kind, mut bits, mut count, mut after) = (0, 0, 0, 0);
        let mut data: *mut u8 = std::ptr::null_mut();
        // The manager may exit between the two requests; its window is then
        // gone, which Xlib's default handler would treat as fatal.
        // SAFETY: display is live; the outputs are valid storage; the previous
        // handler is restored before returning.
        let status = unsafe {
            let previous = (x.XSetErrorHandler)(Some(ignore_error));
            let status = (x.XGetWindowProperty)(
                display,
                owner,
                property,
                0,
                1 << 24,
                0,
                0,
                &mut kind,
                &mut bits,
                &mut count,
                &mut after,
                &mut data,
            );
            (x.XSync)(display, 0);
            (x.XSetErrorHandler)(previous);
            status
        };
        if data.is_null() {
            return XSettings::default();
        }
        // SAFETY: Xlib answered `count` bytes of a format-8 property.
        let bytes = unsafe { std::slice::from_raw_parts(data, count as usize) }.to_vec();
        // SAFETY: Xlib allocated data for the caller to free.
        unsafe { (x.XFree)(data.cast()) };
        if status != 0 || bits != 8 {
            return XSettings::default();
        }
        parsed(&bytes)
    }

    // The XSETTINGS layout: a byte-order byte, three pad bytes, a serial and
    // a count, then per setting its type, a pad byte, the name's length and
    // name, a serial, and the value, each part padded to four bytes.
    fn parsed(bytes: &[u8]) -> XSettings {
        let mut out = XSettings::default();
        if bytes.len() < 12 {
            return out;
        }
        let big = bytes[0] == 1;
        let Some(settings) = number(bytes, 8, 4, big) else {
            return out;
        };
        let mut at = 12;
        for _ in 0..settings {
            let (Some(kind), Some(length)) =
                (number(bytes, at, 1, big), number(bytes, at + 2, 2, big))
            else {
                break;
            };
            let name_end = at + 4 + length;
            if name_end > bytes.len() as i64 {
                break;
            }
            let name = String::from_utf8(bytes[(at + 4) as usize..name_end as usize].to_vec())
                .unwrap_or_default();
            at += 4 + padded(length) + 4;
            match kind {
                SETTING_INTEGER => {
                    let Some(value) = number(bytes, at, 4, big) else {
                        break;
                    };
                    out.ints.insert(
                        name,
                        if value >= 1 << 31 {
                            value - (1 << 32)
                        } else {
                            value
                        },
                    );
                    at += 4;
                }
                SETTING_STRING => {
                    let Some(length) = number(bytes, at, 4, big) else {
                        break;
                    };
                    let start = at + 4;
                    if start + length > bytes.len() as i64 {
                        break;
                    }
                    let text = &bytes[start as usize..(start + length) as usize];
                    out.texts
                        .insert(name, String::from_utf8_lossy(text).into_owned());
                    at = start + padded(length);
                }
                SETTING_COLOR => at += 8,
                _ => break,
            }
        }
        out
    }

    fn padded(length: i64) -> i64 {
        (length + 3) / 4 * 4
    }

    // The unsigned `width`-byte number at `at`, `None` past the end.
    fn number(bytes: &[u8], at: i64, width: i64, big: bool) -> Option<i64> {
        if at + width > bytes.len() as i64 {
            return None;
        }
        let mut value = 0i64;
        for i in 0..width {
            let b = i64::from(bytes[(if big { at + i } else { at + width - 1 - i }) as usize]);
            value = (value << 8) | b;
        }
        Some(value)
    }

    // The number C's `atof` (or `atoi`, without `fraction`) reads at the
    // start of `text`; 0 when there is none.
    fn leading(text: &str, fraction: bool) -> f64 {
        let body = text.trim_start();
        let end = body
            .char_indices()
            .take_while(|(i, c)| {
                c.is_ascii_digit()
                    || (*i == 0 && (*c == '-' || *c == '+'))
                    || (fraction && *c == '.')
            })
            .count();
        body[..end].parse().unwrap_or(0.0)
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn xsettings_text_settings_parse_beside_integers() {
            // "Gtk/FontName" = "Noto Sans,  10", then "Xft/DPI" = 147456,
            // big-endian, each part padded to four bytes.
            let mut bytes = vec![1u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];
            bytes.extend_from_slice(&[1, 0, 0, 12]);
            bytes.extend_from_slice(b"Gtk/FontName");
            bytes.extend_from_slice(&[0, 0, 0, 0]);
            bytes.extend_from_slice(&14u32.to_be_bytes());
            bytes.extend_from_slice(b"Noto Sans,  10\0\0");
            bytes.extend_from_slice(&[0, 0, 0, 7]);
            bytes.extend_from_slice(b"Xft/DPI\0");
            bytes.extend_from_slice(&[0, 0, 0, 0]);
            bytes.extend_from_slice(&147456u32.to_be_bytes());
            let settings = super::parsed(&bytes);
            assert_eq!(
                settings.texts.get("Gtk/FontName").map(String::as_str),
                Some("Noto Sans,  10")
            );
            assert_eq!(settings.ints.get("Xft/DPI"), Some(&147456));
        }

        #[test]
        fn xsettings_integers_parse_in_either_byte_order() {
            // One integer setting "Xft/DPI" = 98304 (96 * 1024), little-endian.
            let mut bytes = vec![0u8, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0];
            bytes.extend_from_slice(&[0, 0, 7, 0]);
            bytes.extend_from_slice(b"Xft/DPI\0");
            bytes.extend_from_slice(&[0, 0, 0, 0]);
            bytes.extend_from_slice(&98304u32.to_le_bytes());
            assert_eq!(super::parsed(&bytes).ints.get("Xft/DPI"), Some(&98304));
            assert_eq!(super::leading("  96.5dpi", true), 96.5);
            assert_eq!(super::leading("96.5", false), 96.0);
        }
    }
}

// SystemParametersInfo for contrast and animations, the DWM colorization
// color for the accent, and the Accessibility text scale. Changes arrive as
// window messages, which SDL's message hook passes on.
#[cfg(target_os = "windows")]
pub(crate) mod prefs {
    use windows_sys::Win32::Graphics::Dwm::DwmGetColorizationColor;
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
    use windows_sys::Win32::UI::HiDpi::SystemParametersInfoForDpi;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        NONCLIENTMETRICSW, SPI_GETCLIENTAREAANIMATION, SPI_GETHIGHCONTRAST,
        SPI_GETNONCLIENTMETRICS, SystemParametersInfoW, WM_DWMCOLORIZATIONCOLORCHANGED,
        WM_SETTINGCHANGE, WM_SYSCOLORCHANGE, WM_THEMECHANGED,
    };

    use super::{Preferences, changed};

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(super) fn read() -> Preferences {
        let mut contrast = HIGHCONTRASTW {
            cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32,
            dwFlags: 0,
            lpszDefaultScheme: std::ptr::null_mut(),
        };
        // SAFETY: contrast is valid storage of the size given.
        let high_contrast = (unsafe {
            SystemParametersInfoW(
                SPI_GETHIGHCONTRAST,
                contrast.cbSize,
                (&mut contrast as *mut HIGHCONTRASTW).cast(),
                0,
            )
        } != 0)
            .then_some(contrast.dwFlags & HCF_HIGHCONTRASTON != 0);
        let mut animate: i32 = 1;
        // SAFETY: animate is valid storage for a BOOL.
        let reduced_motion = (unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                (&mut animate as *mut i32).cast(),
                0,
            )
        } != 0)
            .then_some(animate == 0);
        let (mut color, mut opaque) = (0u32, 0i32);
        // SAFETY: both outputs are valid storage.
        let accent =
            (unsafe { DwmGetColorizationColor(&mut color, &mut opaque) } >= 0).then_some((
                ((color >> 16) & 0xFF) as u8,
                ((color >> 8) & 0xFF) as u8,
                (color & 0xFF) as u8,
            ));
        let (mut percent, mut size) = (0u32, 4u32);
        let key = wide("Software\\Microsoft\\Accessibility");
        let value = wide("TextScaleFactor");
        // An unset scale is the normal size.
        // SAFETY: the strings are NUL-terminated; percent holds a DWORD.
        let text_scale = if unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&mut percent as *mut u32).cast(),
                &mut size,
            )
        } == 0
        {
            Some(f64::from(percent) / 100.0)
        } else {
            Some(1.0)
        };
        Preferences {
            high_contrast,
            reduced_motion,
            accent,
            text_scale,
            menu_font_size: menu_font_size(),
            font_size: message_font_size(),
        }
    }

    pub(super) fn monospace_font() -> Option<super::MonospaceFont> {
        None
    }

    // The menu font's size, from its height at 96 DPI, where a point is 96/72
    // pixels.
    fn menu_font_size() -> Option<f64> {
        let (read, metrics) = nonclient_metrics();
        let height = metrics.lfMenuFont.lfHeight.unsigned_abs();
        (read && height > 0).then(|| f64::from(height) * 72.0 / 96.0)
    }

    // The message font's size, which dialogs and controls use.
    fn message_font_size() -> Option<f64> {
        let (read, metrics) = nonclient_metrics();
        let height = metrics.lfMessageFont.lfHeight.unsigned_abs();
        (read && height > 0).then(|| f64::from(height) * 72.0 / 96.0)
    }

    // The window metrics at 96 DPI, and whether the system answered.
    fn nonclient_metrics() -> (bool, NONCLIENTMETRICSW) {
        // SAFETY: NONCLIENTMETRICSW is plain data; all zeroes is a valid value.
        let mut metrics: NONCLIENTMETRICSW = unsafe { std::mem::zeroed() };
        metrics.cbSize = std::mem::size_of::<NONCLIENTMETRICSW>() as u32;
        // SAFETY: metrics is valid storage of the size given.
        let read = unsafe {
            SystemParametersInfoForDpi(
                SPI_GETNONCLIENTMETRICS,
                metrics.cbSize,
                (&mut metrics as *mut NONCLIENTMETRICSW).cast(),
                0,
                96,
            )
        };
        (read != 0, metrics)
    }

    pub(crate) fn on_message(m: &windows_sys::Win32::UI::WindowsAndMessaging::MSG) {
        if matches!(
            m.message,
            WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_THEMECHANGED | WM_DWMCOLORIZATIONCOLORCHANGED
        ) {
            changed();
        }
    }

    pub(super) fn watch() {
        crate::hooks::windows_messages::subscribe(crate::hooks::windows_messages::PREFERENCES);
    }

    pub(super) fn stop() {
        crate::hooks::windows_messages::unsubscribe(crate::hooks::windows_messages::PREFERENCES);
    }
}

// NSWorkspace's accessibility display options and NSColor's accent color.
#[cfg(target_os = "macos")]
mod prefs {
    use super::Preferences;

    pub(super) fn read() -> Preferences {
        crate::macos::preferences()
    }

    pub(super) fn monospace_font() -> Option<super::MonospaceFont> {
        None
    }

    pub(super) fn watch() {
        crate::macos::watch_preferences();
    }

    pub(super) fn stop() {}
}

#[cfg(not(any(free_unix, target_os = "windows", target_os = "macos")))]
mod prefs {
    use super::Preferences;

    pub(super) fn read() -> Preferences {
        Preferences::default()
    }

    pub(super) fn monospace_font() -> Option<super::MonospaceFont> {
        None
    }

    pub(super) fn watch() {}

    pub(super) fn stop() {}
}

#[cfg(test)]
mod tests {
    use super::{MonospaceFont, pango_font, pango_font_points, qt_font, qt_font_points};

    #[test]
    fn desktop_font_descriptions_give_their_point_size() {
        assert_eq!(pango_font_points("Cantarell 11"), Some(11.0));
        assert_eq!(pango_font_points("Noto Sans Bold 10.5"), Some(10.5));
        assert_eq!(pango_font_points("Cantarell"), None);
        assert_eq!(qt_font_points("Noto Sans,10,-1,5,50,0,0,0,0,0"), Some(10.0));
        assert_eq!(qt_font_points("Noto Sans"), None);
        assert_eq!(qt_font_points("Noto Sans,-1,12,5,50"), None);
    }

    #[test]
    fn desktop_font_descriptions_give_their_family_without_its_style() {
        let font = |family: &str, size: f64, weight: i64| {
            Some(MonospaceFont {
                family: family.to_string(),
                size,
                weight,
            })
        };
        assert_eq!(pango_font("Monospace 11"), font("Monospace", 11.0, 400));
        assert_eq!(
            pango_font("Source Code Pro Medium 10"),
            font("Source Code Pro", 10.0, 500)
        );
        assert_eq!(
            pango_font("Ubuntu Mono Bold Italic 13"),
            font("Ubuntu Mono", 13.0, 700)
        );
        assert_eq!(pango_font("Lilex Light 10"), font("Lilex", 10.0, 300));
        assert_eq!(pango_font("Bold 10"), font("Bold", 10.0, 400));
        assert_eq!(pango_font("Noto Sans,  10"), font("Noto Sans", 10.0, 400));
        assert_eq!(pango_font("11"), None);
        assert_eq!(
            qt_font("Hack,10,-1,5,50,0,0,0,0,0"),
            font("Hack", 10.0, 400)
        );
        assert_eq!(
            qt_font("Hack,10,-1,5,25,0,0,0,0,0"),
            font("Hack", 10.0, 300)
        );
        assert_eq!(
            qt_font("Hack,10,-1,5,500,0,0,0,0,0,0,0,0,0,0,1"),
            font("Hack", 10.0, 500)
        );
        assert_eq!(qt_font(",10,-1"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn another_services_cgroup_is_left_and_own_service_kept() {
        use super::scope::{foreign_service, unit};
        let app = "dev.gossamer.waftty";
        let tree = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/";
        let launcher = format!("{tree}plasma-kglobalaccel.service\n");
        assert_eq!(unit(&launcher), Some("plasma-kglobalaccel.service"));
        assert!(foreign_service("plasma-kglobalaccel.service", app));
        assert!(foreign_service(
            "app-feather\\x2dlauncher@autostart.service",
            app
        ));
        assert!(!foreign_service(
            "app-dev.gossamer.waftty-60c6c0c2.scope",
            app
        ));
        assert!(!foreign_service(
            "app-dev.gossamer.waftty@autostart.service",
            app
        ));
        let hybrid =
            "12:pids:/user.slice\n1:name=systemd:/user.slice/x/app.slice/launcher.service\n0::/\n";
        assert_eq!(unit(hybrid), Some("launcher.service"));
        assert_eq!(unit("0::/\n"), None);
        assert_eq!(unit(""), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_scope_is_left_only_when_it_stops_on_oom() {
        use super::scope::stops_on_oom;
        assert!(stops_on_oom(Some("stop")));
        assert!(stops_on_oom(Some("kill")));
        assert!(!stops_on_oom(Some("continue")));
        assert!(!stops_on_oom(None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_unit_name_escapes_dashes_and_keeps_dots() {
        assert_eq!(
            super::scope::escape("dev.gossamer.waftty"),
            "dev.gossamer.waftty"
        );
        assert_eq!(super::scope::escape("org.my-app"), "org.my\\x2dapp");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn systemd_versions_give_their_release_number() {
        use super::scope::major_version;
        assert_eq!(major_version("249.11-0ubuntu3.12"), Some(249));
        assert_eq!(major_version("256"), Some(256));
        assert_eq!(major_version("253~rc1"), Some(253));
        assert_eq!(major_version(""), None);
        assert_eq!(major_version("v250"), None);
    }
}
