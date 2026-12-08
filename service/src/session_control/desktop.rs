//! XDG Desktop Entry parsing, desktop-overrides TOML handling, launch planning, and GIO dispatch.

use super::{
    identity, is_valid_action_id, is_valid_env_name, owned_log, runtime_dir, secure_read,
    string_array, text_value, which_in_path, CATALOG_ENTRY_BYTES, DESKTOP_FILE_BYTES,
};
use anyhow::{anyhow, bail, Context, Result};
use ring::digest;
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            fs::{MetadataExt, PermissionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// Ordered INI representation matching Python's `ConfigParser(interpolation=None, strict=False)`.
#[derive(Clone, Debug, Default)]
pub struct DesktopConfig {
    pub sections: Vec<(String, Vec<(String, String)>)>,
}

impl DesktopConfig {
    pub fn parse_str(text: &str) -> Result<Self> {
        let mut sections: Vec<(String, Vec<(String, String)>)> = Vec::new();
        let mut current: Option<usize> = None;
        for raw_line in text.lines() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }
            if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2 {
                let sec = trimmed[1..trimmed.len() - 1].to_owned();
                if let Some(idx) = sections.iter().position(|(name, _)| name == &sec) {
                    current = Some(idx);
                } else {
                    sections.push((sec, Vec::new()));
                    current = Some(sections.len() - 1);
                }
                continue;
            }
            let Some(idx) = current else {
                bail!("Desktop Entry contains key outside section");
            };
            if let Some((k, v)) = raw_line.split_once('=') {
                let key = k.trim().to_owned();
                let val = v.trim().to_owned();
                if key.is_empty() {
                    continue;
                }
                let entries = &mut sections[idx].1;
                if let Some(existing) = entries.iter_mut().find(|(ek, _)| ek == &key) {
                    existing.1 = val;
                } else {
                    entries.push((key, val));
                }
            }
        }
        Ok(Self { sections })
    }

    pub fn from_file(path: &Path) -> Result<Self> {
        let data = read_regular_bounded(path, DESKTOP_FILE_BYTES)?;
        let text = String::from_utf8(data).context("Desktop Entry must be valid UTF-8")?;
        Self::parse_str(&text)
    }

    pub fn has_section(&self, name: &str) -> bool {
        self.sections.iter().any(|(s, _)| s == name)
    }

    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.sections
            .iter()
            .find(|(s, _)| s == section)
            .and_then(|(_, kv)| kv.iter().find(|(k, _)| k == key))
            .map(|(_, v)| v.as_str())
    }

    pub fn get_bool(&self, section: &str, key: &str, fallback: bool) -> bool {
        match self.get(section, key).map(|s| s.to_ascii_lowercase()) {
            Some(ref s) if matches!(s.as_str(), "1" | "yes" | "true" | "on") => true,
            Some(ref s) if matches!(s.as_str(), "0" | "no" | "false" | "off") => false,
            _ => fallback,
        }
    }

    pub fn set(&mut self, section: &str, key: &str, value: String) {
        if let Some((_, kv)) = self.sections.iter_mut().find(|(s, _)| s == section) {
            if let Some(existing) = kv.iter_mut().find(|(k, _)| k == key) {
                existing.1 = value;
            } else {
                kv.push((key.to_owned(), value));
            }
        } else {
            self.sections
                .push((section.to_owned(), vec![(key.to_owned(), value)]));
        }
    }

    pub fn remove(&mut self, section: &str, key: &str) {
        if let Some((_, kv)) = self.sections.iter_mut().find(|(s, _)| s == section) {
            kv.retain(|(k, _)| k != key);
        }
    }

    pub fn remove_localized(&mut self, section: &str, key_prefix: &str) {
        let prefix = format!("{key_prefix}[");
        if let Some((_, kv)) = self.sections.iter_mut().find(|(s, _)| s == section) {
            kv.retain(|(k, _)| !k.starts_with(&prefix));
        }
    }

    pub fn serialize(&self) -> String {
        let mut out = String::new();
        for (i, (sec, kv)) in self.sections.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            out.push('[');
            out.push_str(sec);
            out.push_str("]\n");
            for (k, v) in kv {
                out.push_str(k);
                out.push('=');
                out.push_str(v);
                out.push('\n');
            }
        }
        out
    }
}

pub fn read_regular_bounded(path: &Path, limit: usize) -> Result<Vec<u8>> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let cpath = CString::new(path.as_os_str().as_bytes()).context("invalid path")?;
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let file = unsafe { fs::File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        bail!("Desktop Entry must be a regular file");
    }
    let mut buf = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut buf)?;
    if buf.len() > limit {
        bail!("Desktop Entry exceeds size limit");
    }
    Ok(buf)
}

pub fn xdg_directory(key: &str, fallback: PathBuf, env: &HashMap<String, String>) -> PathBuf {
    env.get(key)
        .filter(|v| !v.is_empty() && Path::new(v).is_absolute())
        .map(PathBuf::from)
        .unwrap_or(fallback)
}

pub fn session_environment(saved: &Value) -> HashMap<String, String> {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    if let Some(obj) = saved.get("environment").and_then(Value::as_object) {
        for (k, v) in obj {
            match v {
                Value::Null => {
                    env.remove(k);
                }
                Value::String(s) => {
                    env.insert(k.clone(), s.clone());
                }
                _ => {}
            }
        }
    }
    env
}

pub fn desktop_locale_keys(env: &HashMap<String, String>) -> Vec<String> {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|k| env.get(*k).filter(|v| !v.is_empty()))
        .cloned()
        .unwrap_or_default();
    let (base, modifier) = match locale.split_once('@') {
        Some((b, m)) => (b, m),
        None => (locale.as_str(), ""),
    };
    let base = base.split('.').next().unwrap_or("");
    let language = base.split('_').next().unwrap_or("");
    if language.is_empty() || matches!(language, "C" | "POSIX") {
        return Vec::new();
    }
    let raw = if !modifier.is_empty() {
        vec![
            format!("{base}@{modifier}"),
            base.to_owned(),
            format!("{language}@{modifier}"),
            language.to_owned(),
        ]
    } else {
        vec![base.to_owned(), language.to_owned()]
    };
    let mut seen = HashSet::new();
    raw.into_iter().filter(|s| seen.insert(s.clone())).collect()
}

pub fn localized_desktop_value<'a>(
    config: &'a DesktopConfig,
    section: &str,
    key: &str,
    locales: &[String],
) -> &'a str {
    for locale in locales {
        let k = format!("{key}[{locale}]");
        if let Some(val) = config.get(section, &k).filter(|v| !v.is_empty()) {
            return val;
        }
    }
    config.get(section, key).unwrap_or("")
}

pub fn desktop_unescape(value: &str, list_value: bool) -> Result<String> {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('s') => out.push(' '),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(';') if list_value => out.push(';'),
                _ => bail!("Invalid Desktop Entry string escape"),
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

pub fn desktop_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out
}

pub fn is_printable_unicode(ch: char) -> bool {
    !ch.is_control()
}

fn truncate_utf8(s: &str, byte_limit: usize) -> String {
    if s.len() <= byte_limit {
        return s.to_owned();
    }
    let mut end = byte_limit;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

pub fn desktop_display_text(value: &str, byte_limit: usize, list_value: bool) -> String {
    let Ok(unescaped) = desktop_unescape(value, list_value) else {
        return String::new();
    };
    let clean: String = unescaped
        .chars()
        .map(|c| if is_printable_unicode(c) { c } else { ' ' })
        .collect();
    truncate_utf8(clean.trim(), byte_limit)
}

pub fn desktop_list(value: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            current.push(ch);
            if let Some(next) = chars.next() {
                current.push(next);
            }
        } else if ch == ';' {
            if !current.is_empty() {
                items.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        items.push(current);
    }
    items
}

pub fn display_list(value: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for part in desktop_list(value).into_iter().take(32) {
        let item = desktop_display_text(&part, 96, true);
        if !item.is_empty() && seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

pub fn exec_literal(value: &str, wrap: bool) -> String {
    let doubled = value.replace('%', "%%");
    let mut escaped = String::with_capacity(doubled.len() + 2);
    if wrap {
        escaped.push('"');
    }
    for ch in doubled.chars() {
        if matches!(ch, '\\' | '"' | '`' | '$') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    if wrap {
        escaped.push('"');
    }
    escaped
}

fn is_ascii_exec_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

pub fn effective_exec(value: &str, additions: &[String], source: &str) -> Result<String> {
    let mut command = desktop_unescape(value, false)?;
    if command.trim().is_empty() {
        bail!("Exec cannot be empty");
    }
    // Find executable token boundary using ASCII separators only (NBSP stays part of filename).
    let chars: Vec<(usize, char)> = command.char_indices().collect();
    let mut idx = 0usize;
    let mut quoted = false;
    while idx < chars.len() && is_ascii_exec_space(chars[idx].1) {
        idx += 1;
    }
    while idx < chars.len() {
        let ch = chars[idx].1;
        if ch == '\\' {
            idx = (idx + 2).min(chars.len());
            continue;
        }
        if ch == '"' {
            quoted = !quoted;
        }
        if is_ascii_exec_space(ch) && !quoted {
            break;
        }
        idx += 1;
    }
    if quoted {
        bail!("Unterminated executable quote in Desktop Entry");
    }
    let split_byte = if idx < chars.len() {
        chars[idx].0
    } else {
        command.len()
    };
    if !additions.is_empty() {
        let inserted: Vec<String> = additions.iter().map(|v| exec_literal(v, true)).collect();
        command = format!(
            "{} {}{}",
            &command[..split_byte],
            inserted.join(" "),
            &command[split_byte..]
        );
    }

    // Expand %k to original installed filename, preserving %% and %%k.
    let chars: Vec<char> = command.chars().collect();
    let mut result = String::with_capacity(command.len());
    let mut i = 0usize;
    let mut in_quotes = false;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && i + 1 < chars.len() {
            result.push(ch);
            result.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
        }
        if ch == '%' && i + 1 < chars.len() {
            let field = chars[i + 1];
            if field == '%' {
                result.push_str("%%");
                i += 2;
                continue;
            }
            if field == 'k' {
                result.push_str(&exec_literal(source, !in_quotes));
                i += 2;
                continue;
            }
        }
        result.push(ch);
        i += 1;
    }
    Ok(desktop_escape(&result))
}

#[derive(Clone, Debug)]
pub struct CatalogEntry {
    pub id: String,
    pub path: String,
    pub icon: String,
    pub name: String,
    pub generic_name: String,
    pub comment: String,
    pub categories: Vec<String>,
    pub keywords: Vec<String>,
    pub startup_wm_class: String,
    pub actions: Vec<Value>,
}

fn collect_desktop_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    children.sort();
    for path in children {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_dir() {
            collect_desktop_files(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("desktop") {
            out.push(path);
        }
    }
}

pub fn application_actions(config: &DesktopConfig, locales: &[String]) -> Vec<Value> {
    let mut actions = Vec::new();
    let mut seen = HashSet::new();
    let dbus = config.get_bool("Desktop Entry", "DBusActivatable", false);
    let raw = config.get("Desktop Entry", "Actions").unwrap_or("");
    for action in raw.split(';').take(32) {
        if action.is_empty() || !seen.insert(action) {
            continue;
        }
        let section = format!("Desktop Action {action}");
        if !is_valid_action_id(action) || !config.has_section(&section) {
            continue;
        }
        let label = desktop_display_text(
            localized_desktop_value(config, &section, "Name", locales),
            160,
            false,
        );
        let has_exec = config
            .get(&section, "Exec")
            .is_some_and(|s| !s.is_empty());
        if label.is_empty() || (!has_exec && !dbus) {
            continue;
        }
        let comment = desktop_display_text(
            localized_desktop_value(config, &section, "Comment", locales),
            192,
            false,
        );
        actions.push(json!({"id": action, "name": label, "comment": comment}));
    }
    actions
}

pub fn app_catalog(env: &HashMap<String, String>) -> Vec<CatalogEntry> {
    let home = env
        .get("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let mut directories = vec![xdg_directory(
        "XDG_DATA_HOME",
        home.join(".local/share"),
        env,
    )];
    let data_dirs = env
        .get("XDG_DATA_DIRS")
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .unwrap_or("/usr/local/share:/usr/share");
    for part in data_dirs.split(':') {
        let p = PathBuf::from(part);
        if p.is_absolute() {
            directories.push(p);
        }
    }
    let locales = desktop_locale_keys(env);
    let path_env = env
        .get("PATH")
        .map(String::as_str)
        .unwrap_or("/usr/local/bin:/usr/bin:/bin");

    let mut apps = Vec::new();
    let mut seen = HashSet::new();
    for dir in directories {
        if apps.len() >= 1024 {
            break;
        }
        let apps_dir = dir.join("applications");
        if !apps_dir.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        collect_desktop_files(&apps_dir, &mut files);
        files.sort();
        for path in files {
            let Ok(rel) = path.strip_prefix(&apps_dir) else {
                continue;
            };
            let Some(rel_str) = rel.to_str() else {
                continue;
            };
            let app_id = rel_str.replace('/', "-");
            if seen.contains(&app_id)
                || app_id.chars().any(|c| !is_printable_unicode(c))
                || app_id.len() > 1024
            {
                continue;
            }
            seen.insert(app_id.clone());

            let Ok(config) = DesktopConfig::from_file(&path) else {
                continue;
            };
            if !config.has_section("Desktop Entry") {
                continue;
            }
            if config.get("Desktop Entry", "Type") != Some("Application")
                || config.get_bool("Desktop Entry", "Hidden", false)
                || config.get_bool("Desktop Entry", "NoDisplay", false)
            {
                continue;
            }
            if let Some(try_exec) = config.get("Desktop Entry", "TryExec").filter(|s| !s.is_empty())
            {
                let Ok(unescaped) = desktop_unescape(try_exec, false) else {
                    continue;
                };
                if which_in_path(&unescaped, Some(path_env)).is_none() {
                    continue;
                }
            }
            let has_exec = config
                .get("Desktop Entry", "Exec")
                .is_some_and(|s| !s.is_empty());
            if !has_exec && !config.get_bool("Desktop Entry", "DBusActivatable", false) {
                continue;
            }
            let icon_raw = config.get("Desktop Entry", "Icon").unwrap_or("");
            let icon = if icon_raw.len() <= 4096 {
                icon_raw.to_owned()
            } else {
                String::new()
            };
            let name_raw = desktop_display_text(
                localized_desktop_value(&config, "Desktop Entry", "Name", &locales),
                256,
                false,
            );
            let name = if name_raw.is_empty() {
                desktop_display_text(&app_id, 256, false)
            } else {
                name_raw
            };
            apps.push(CatalogEntry {
                id: app_id,
                path: path.to_string_lossy().into_owned(),
                icon,
                name,
                generic_name: desktop_display_text(
                    localized_desktop_value(&config, "Desktop Entry", "GenericName", &locales),
                    160,
                    false,
                ),
                comment: desktop_display_text(
                    localized_desktop_value(&config, "Desktop Entry", "Comment", &locales),
                    320,
                    false,
                ),
                categories: display_list(config.get("Desktop Entry", "Categories").unwrap_or("")),
                keywords: display_list(localized_desktop_value(
                    &config,
                    "Desktop Entry",
                    "Keywords",
                    &locales,
                )),
                startup_wm_class: desktop_display_text(
                    config.get("Desktop Entry", "StartupWMClass").unwrap_or(""),
                    256,
                    false,
                ),
                actions: application_actions(&config, &locales),
            });
            if apps.len() >= 1024 {
                break;
            }
        }
    }
    apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    apps
}

pub fn public_application(app: &CatalogEntry) -> Value {
    let icon_clean = desktop_display_text(&app.icon, 256, false);
    let icon = if icon_clean.chars().any(|c| matches!(c, '/' | '\\' | ':')) {
        String::new()
    } else {
        icon_clean
    };
    let mut result = Map::new();
    result.insert("id".into(), Value::String(app.id.clone()));
    result.insert("name".into(), Value::String(app.name.clone()));
    result.insert("icon".into(), Value::String(icon));

    let byte_size = |map: &Map<String, Value>| -> usize {
        serde_json::to_vec(map).map(|v| v.len()).unwrap_or(usize::MAX)
    };

    let optional_fields: [(&str, Value); 6] = [
        ("startup_wm_class", json!(app.startup_wm_class)),
        ("generic_name", json!(app.generic_name)),
        ("comment", json!(app.comment)),
        ("categories", json!(app.categories)),
        ("actions", json!(app.actions)),
        ("keywords", json!(app.keywords)),
    ];

    for (key, value) in optional_fields {
        let empty = match &value {
            Value::String(s) => s.is_empty(),
            Value::Array(a) => a.is_empty(),
            _ => true,
        };
        if empty {
            continue;
        }
        result.insert(key.into(), value.clone());
        if let Value::Array(items) = value {
            let mut count = items.len();
            while count > 0 && byte_size(&result) > CATALOG_ENTRY_BYTES {
                count -= 1;
                result.insert(key.into(), Value::Array(items[..count].to_vec()));
            }
            if count == 0 {
                result.remove(key);
            }
        } else if byte_size(&result) > CATALOG_ENTRY_BYTES {
            result.remove(key);
        }
    }
    Value::Object(result)
}

// ---------------------------------------------------------------------------
// TOML desktop-overrides parsing and validation (using toml_edit)
// ---------------------------------------------------------------------------

fn toml_item_to_json(item: &toml_edit::Item) -> Result<Value> {
    match item {
        toml_edit::Item::Value(v) => toml_value_to_json(v),
        toml_edit::Item::Table(t) => {
            let mut map = Map::new();
            for (k, v) in t.iter() {
                map.insert(k.to_owned(), toml_item_to_json(v)?);
            }
            Ok(Value::Object(map))
        }
        toml_edit::Item::ArrayOfTables(arr) => {
            let mut list = Vec::new();
            for t in arr.iter() {
                let mut map = Map::new();
                for (k, v) in t.iter() {
                    map.insert(k.to_owned(), toml_item_to_json(v)?);
                }
                list.push(Value::Object(map));
            }
            Ok(Value::Array(list))
        }
        toml_edit::Item::None => Ok(Value::Null),
    }
}

fn toml_value_to_json(val: &toml_edit::Value) -> Result<Value> {
    Ok(match val {
        toml_edit::Value::String(s) => Value::String(s.value().clone()),
        toml_edit::Value::Integer(i) => json!(*i.value()),
        toml_edit::Value::Float(f) => json!(*f.value()),
        toml_edit::Value::Boolean(b) => Value::Bool(*b.value()),
        toml_edit::Value::Array(a) => {
            let mut list = Vec::new();
            for v in a.iter() {
                list.push(toml_value_to_json(v)?);
            }
            Value::Array(list)
        }
        toml_edit::Value::InlineTable(t) => {
            let mut map = Map::new();
            for (k, v) in t.iter() {
                map.insert(k.to_owned(), toml_value_to_json(v)?);
            }
            Value::Object(map)
        }
        toml_edit::Value::Datetime(d) => Value::String(d.value().to_string()),
    })
}

pub fn parse_toml_object(text: &str) -> Result<Value> {
    let doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| anyhow!("Invalid TOML: {e}"))?;
    let mut map = Map::new();
    for (k, v) in doc.iter() {
        map.insert(k.to_owned(), toml_item_to_json(v)?);
    }
    Ok(Value::Object(map))
}

pub fn environment_override(table: &Map<String, Value>) -> Result<(BTreeMap<String, String>, Vec<String>)> {
    let values = match table.get("env") {
        None => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => bail!("env must be a string table"),
    };
    let unset = match table.get("unset_env") {
        None => Vec::new(),
        Some(v) => string_array(Some(v), "unset_env", 128)?,
    };
    for key in values.keys().map(String::as_str).chain(unset.iter().map(String::as_str)) {
        if !is_valid_env_name(key) {
            bail!("Invalid environment variable name");
        }
    }
    let unset_set: HashSet<&str> = unset.iter().map(String::as_str).collect();
    if values.keys().any(|k| unset_set.contains(k.as_str())) {
        bail!("env and unset_env cannot contain the same variable");
    }
    if values.len() > 128 {
        bail!("Too many environment variables");
    }
    let mut out = BTreeMap::new();
    for (k, v) in values {
        let val = text_value(Some(&v), "environment value", 8192, false)?;
        out.insert(k, val);
    }
    Ok((out, unset))
}

pub fn override_table(value: &Value) -> Result<Map<String, Value>> {
    let Some(table) = value.as_object() else {
        bail!("Desktop override must be a table");
    };
    const ALLOWED: [&str; 10] = [
        "exec",
        "extra_argv",
        "cwd",
        "env",
        "unset_env",
        "launch_mode",
        "name",
        "icon",
        "terminal",
        "clear",
    ];
    let unknown: Vec<&str> = table
        .keys()
        .map(String::as_str)
        .filter(|k| !ALLOWED.contains(k))
        .collect();
    if !unknown.is_empty() {
        let mut sorted = unknown;
        sorted.sort_unstable();
        bail!("Unknown desktop override fields: {}", sorted.join(", "));
    }
    for key in ["exec", "cwd", "name", "icon"] {
        if let Some(v) = table.get(key) {
            let nonempty = matches!(key, "exec" | "cwd" | "name");
            let s = text_value(Some(v), key, 8192, nonempty)?;
            if s.contains('\n') || s.contains('\r') {
                bail!("{key} must fit one Desktop Entry line");
            }
        }
    }
    if let Some(cwd) = table.get("cwd").and_then(Value::as_str) {
        if !Path::new(cwd).is_absolute() {
            bail!("cwd must be an absolute directory; no shell or tilde expansion");
        }
    }
    if let Some(t) = table.get("terminal") {
        if !t.is_boolean() {
            bail!("terminal must be a boolean");
        }
    }
    if let Some(mode) = table.get("launch_mode") {
        if !matches!(mode.as_str(), Some("desktop" | "exec")) {
            bail!("launch_mode must be desktop or exec");
        }
    }
    if let Some(extra) = table.get("extra_argv") {
        string_array(Some(extra), "extra_argv", 128)?;
    }
    if let Some(clear_v) = table.get("clear") {
        let clear = string_array(Some(clear_v), "clear", 128)?;
        let allowed_clear = ["exec", "cwd", "icon"];
        if clear.iter().any(|c| !allowed_clear.contains(&c.as_str()))
            || clear.iter().any(|c| table.contains_key(c))
        {
            bail!("clear accepts exec/cwd/icon and cannot also replace that field");
        }
    }
    environment_override(table)?;
    Ok(table.clone())
}

pub fn validate_override(config: &Value) -> Result<Value> {
    let Some(obj) = config.as_object() else {
        bail!("Desktop override requires version=1 and only default/actions tables");
    };
    let bad_keys = obj
        .keys()
        .any(|k| !matches!(k.as_str(), "version" | "default" | "actions"));
    let version_ok = obj
        .get("version")
        .and_then(Value::as_i64)
        .is_some_and(|v| v == 1);
    if bad_keys || !version_ok {
        bail!("Desktop override requires version=1 and only default/actions tables");
    }
    if let Some(def) = obj.get("default") {
        override_table(def)?;
    }
    if let Some(actions) = obj.get("actions") {
        let Some(actions_obj) = actions.as_object() else {
            bail!("actions must be a table");
        };
        for (action_id, tbl) in actions_obj {
            if !is_valid_action_id(action_id) {
                bail!("Invalid desktop action ID");
            }
            override_table(tbl)?;
        }
    }
    Ok(config.clone())
}

pub fn desktop_override(app_id: &str, config_home: &Path) -> Result<(Value, Option<String>)> {
    let path = config_home
        .join("waybridge/desktop-overrides")
        .join(format!("{app_id}.toml"));
    if !path.exists() {
        return Ok((json!({}), None));
    }
    let meta = fs::metadata(&path)?;
    if meta.len() > 65536 {
        bail!("Desktop override exceeds size limit");
    }
    let text = fs::read_to_string(&path)?;
    let parsed = parse_toml_object(&text)?;
    let validated = validate_override(&parsed)?;
    Ok((validated, Some(path.to_string_lossy().into_owned())))
}

fn desktop_request_options(request: &Value, table: &Map<String, Value>) -> Result<Map<String, Value>> {
    let requested_cwd = request.get("cwd").filter(|v| !v.is_null());
    let requested_args = request.get("extra_argv").filter(|v| !v.is_null());
    let launch_mode = request.get("launch_mode").filter(|v| !v.is_null());
    if requested_cwd.is_none() && requested_args.is_none() && launch_mode.is_none() {
        return Ok(table.clone());
    }
    let mut merged = table.clone();
    if let Some(cwd) = requested_cwd {
        merged.insert("cwd".into(), cwd.clone());
        if let Some(Value::Array(clear)) = merged.get_mut("clear") {
            clear.retain(|v| v.as_str() != Some("cwd"));
        }
    }
    if let Some(raw_args) = requested_args {
        let arguments = string_array(Some(raw_args), "extra_argv", 128)?;
        if !arguments.is_empty() {
            let mut combined: Vec<Value> = merged
                .get("extra_argv")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for arg in arguments {
                combined.push(Value::String(arg));
            }
            merged.insert("extra_argv".into(), Value::Array(combined));
        }
    }
    if let Some(mode) = launch_mode {
        if mode.as_str() != Some("exec") {
            bail!("A launch request can only select exec mode");
        }
        merged.insert("launch_mode".into(), Value::String("exec".into()));
    }
    override_table(&Value::Object(merged))
}

fn has_uri_scheme(uri: &str) -> bool {
    let Some((scheme, _)) = uri.split_once(':') else {
        return false;
    };
    let mut chars = scheme.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

pub fn launch_plan(
    request: &Value,
    saved: &Value,
    draft: Option<&Value>,
    desktop_config_override: Option<DesktopConfig>,
) -> Result<(Value, HashMap<String, String>, Option<DesktopConfig>)> {
    let mut environment = session_environment(saved);
    let home = environment
        .get("HOME")
        .cloned()
        .unwrap_or_else(|| "/".to_owned());

    if let Some(app_val) = request.get("app").filter(|v| !v.is_null() && v.as_str() != Some("")) {
        if request.get("argv").is_some_and(|v| !v.is_null())
            || request.get("env").is_some_and(|v| !v.is_null())
            || request.get("unset_env").is_some_and(|v| !v.is_null())
        {
            bail!("Desktop launches use their scoped override for env; argv is a separate launch mode");
        }
        let app_id = text_value(Some(app_val), "app", 1024, true)?;
        let app = app_catalog(&environment)
            .into_iter()
            .find(|a| a.id == app_id)
            .ok_or_else(|| anyhow!("Application is not in the installed desktop catalog"))?;
        let mut config = match desktop_config_override {
            Some(c) => c,
            None => DesktopConfig::from_file(Path::new(&app.path))?,
        };
        if !config.has_section("Desktop Entry") {
            bail!("Desktop Entry section missing");
        }
        let declared_actions: HashSet<String> = config
            .get("Desktop Entry", "Actions")
            .unwrap_or("")
            .split(';')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();

        let action = match request.get("action").filter(|v| !v.is_null()) {
            Some(v) => {
                let act = text_value(Some(v), "action", 256, true)?;
                let sec = format!("Desktop Action {act}");
                if !is_valid_action_id(&act)
                    || !declared_actions.contains(&act)
                    || !config.has_section(&sec)
                {
                    bail!("Unknown desktop action");
                }
                Some(act)
            }
            None => None,
        };

        let config_home = xdg_directory("XDG_CONFIG_HOME", PathBuf::from(&home).join(".config"), &environment);
        let (overlay, overlay_path) = if let Some(d) = draft {
            (
                d.clone(),
                Some(
                    config_home
                        .join("waybridge/desktop-overrides")
                        .join(format!("{}.toml", app.id))
                        .to_string_lossy()
                        .into_owned(),
                ),
            )
        } else {
            desktop_override(&app.id, &config_home)?
        };

        if let Some(actions_obj) = overlay.get("actions").and_then(Value::as_object) {
            let mut unknown: Vec<&str> = actions_obj
                .keys()
                .map(String::as_str)
                .filter(|k| !declared_actions.contains(*k))
                .collect();
            if !unknown.is_empty() {
                unknown.sort_unstable();
                bail!(
                    "Override contains unknown desktop actions: {}",
                    unknown.join(", ")
                );
            }
        }

        let base_table = match &action {
            Some(act) => overlay
                .get("actions")
                .and_then(|a| a.get(act))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            None => overlay
                .get("default")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
        };
        let table = desktop_request_options(request, &base_table)?;
        let selected_section = match &action {
            Some(act) => format!("Desktop Action {act}"),
            None => "Desktop Entry".to_owned(),
        };

        let changes: Vec<String> = table
            .get("clear")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        for (field, key) in [("exec", "Exec"), ("name", "Name"), ("icon", "Icon")] {
            if let Some(val) = table.get(field).and_then(Value::as_str) {
                let encoded = if field == "exec" {
                    val.to_owned()
                } else {
                    desktop_escape(val).replace(' ', "\\s")
                };
                config.set(&selected_section, key, encoded);
                if matches!(field, "name" | "icon") {
                    config.remove_localized(&selected_section, key);
                }
            } else if changes.iter().any(|c| c == field) {
                config.remove(&selected_section, key);
                config.remove_localized(&selected_section, key);
            }
        }

        if let Some(cwd_val) = table.get("cwd").and_then(Value::as_str) {
            config.set("Desktop Entry", "Path", desktop_escape(cwd_val));
        } else if changes.iter().any(|c| c == "cwd") {
            config.remove("Desktop Entry", "Path");
        }
        if let Some(term) = table.get("terminal").and_then(Value::as_bool) {
            config.set("Desktop Entry", "Terminal", term.to_string());
        }

        let (updates, unset) = environment_override(&table)?;
        let extra_argv: Vec<String> = table
            .get("extra_argv")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        let process_change = table.contains_key("exec")
            || table.contains_key("cwd")
            || table.contains_key("terminal")
            || !extra_argv.is_empty()
            || !updates.is_empty()
            || !unset.is_empty()
            || changes.iter().any(|c| c == "cwd");

        let mut dbus = config.get_bool("Desktop Entry", "DBusActivatable", false);
        let mode = table
            .get("launch_mode")
            .and_then(Value::as_str)
            .unwrap_or("desktop");
        if dbus && process_change && mode != "exec" {
            bail!("DBusActivatable conflicts with process overrides; explicitly set launch_mode=\"exec\"");
        }
        if mode == "exec" {
            config.set("Desktop Entry", "DBusActivatable", "false".into());
            dbus = false;
        }
        let has_selected_exec = config
            .get(&selected_section, "Exec")
            .is_some_and(|s| !s.is_empty());
        if !dbus && !has_selected_exec {
            bail!("Exec launch requires an effective Exec field");
        }

        let cwd = match config.get("Desktop Entry", "Path").filter(|s| !s.is_empty()) {
            Some(p) => desktop_unescape(p, false)?,
            None => home.clone(),
        };
        if cwd.is_empty() || cwd.contains('\0') {
            bail!("Invalid effective cwd");
        }
        let cwd_path = Path::new(&cwd);
        if !cwd_path.is_absolute() || !cwd_path.is_dir() {
            bail!("Effective working directory must be an existing absolute directory");
        }

        let uris = match request.get("uris").filter(|v| !v.is_null()) {
            Some(v) => string_array(Some(v), "uris", 128)?,
            None => Vec::new(),
        };
        if action.is_some() && !uris.is_empty() {
            bail!("Desktop actions do not accept file/URI arguments in the GIO action contract");
        }
        for uri in &uris {
            if !has_uri_scheme(uri) {
                bail!("uris requires absolute URI values; use file:/// for files");
            }
        }

        let path_name_differs = Path::new(&app.path)
            .file_name()
            .and_then(|s| s.to_str())
            != Some(app.id.as_str());
        let derived = !table.is_empty() || (action.is_some() && !dbus) || path_name_differs;
        if derived {
            if let Some(sel_exec) = config
                .get(&selected_section, "Exec")
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
            {
                let eff = effective_exec(&sel_exec, &extra_argv, &app.path)?;
                config.set(&selected_section, "Exec", eff.clone());
                if action.is_some() && !dbus {
                    config.set("Desktop Entry", "Exec", eff);
                }
            }
            config.set(
                "Desktop Entry",
                "X-Waybridge-Original-Desktop-Id",
                desktop_escape(&app.id),
            );
            config.set(
                "Desktop Entry",
                "X-Waybridge-Original-Desktop-File",
                desktop_escape(&app.path),
            );
            if let Some(ref ov) = overlay_path {
                config.set(
                    "Desktop Entry",
                    "X-Waybridge-Override-File",
                    desktop_escape(ov),
                );
            }
            if let Some(ref act) = action {
                config.set("Desktop Entry", "X-Waybridge-Action", desktop_escape(act));
            }
        }

        let override_section = match &action {
            Some(act) => format!("actions.{act}"),
            None => "default".to_owned(),
        };
        let cwd_source = if request.get("cwd").is_some_and(|v| !v.is_null()) {
            "request"
        } else if table.contains_key("cwd") || changes.iter().any(|c| c == "cwd") {
            "override"
        } else if config.get("Desktop Entry", "Path").is_some_and(|s| !s.is_empty()) {
            "desktop"
        } else {
            "HOME"
        };

        let mut field_sources = Map::new();
        for field in ["exec", "name", "icon", "terminal"] {
            let src = if table.contains_key(field) || changes.iter().any(|c| c == field) {
                format!("override:{override_section}")
            } else {
                "desktop".to_owned()
            };
            field_sources.insert(field.into(), Value::String(src));
        }
        field_sources.insert("cwd".into(), Value::String(cwd_source.to_owned()));

        let env_keys: Vec<String> = updates.keys().cloned().collect();
        for (k, v) in &updates {
            environment.insert(k.clone(), v.clone());
        }
        for k in &unset {
            environment.remove(k);
        }

        let selected_exec = config.get(&selected_section, "Exec").map(str::to_owned);
        let selected_name = desktop_unescape(
            config.get(&selected_section, "Name").unwrap_or(""),
            false,
        )?;
        let selected_icon = desktop_unescape(
            config.get(&selected_section, "Icon").unwrap_or(""),
            false,
        )?;
        let terminal = config.get_bool("Desktop Entry", "Terminal", false);

        let plan = json!({
            "kind": "desktop",
            "desktop_id": app.id,
            "source": app.path,
            "override": overlay_path,
            "override_section": override_section,
            "action": action,
            "launch_mode": mode,
            "activation": if dbus { "dbus" } else { "exec" },
            "cwd": cwd,
            "cwd_source": cwd_source,
            "exec": selected_exec,
            "name": selected_name,
            "icon": selected_icon,
            "terminal": terminal,
            "extra_argv": extra_argv,
            "env_keys": env_keys,
            "unset_env": unset,
            "uris": uris,
            "derived": derived,
            "dbus_action": action.is_some() && dbus,
            "process_options_applied": !dbus,
            "readiness": "not-observed",
            "field_sources": field_sources,
        });
        return Ok((plan, environment, Some(config)));
    }

    // Raw argv mode
    if ["action", "uris", "extra_argv", "launch_mode"]
        .iter()
        .any(|f| request.get(*f).is_some_and(|v| !v.is_null()))
    {
        bail!("action/uris/extra_argv/launch_mode require an installed desktop application");
    }
    let argv = string_array(request.get("argv"), "argv", 128)?;
    if argv.is_empty() || argv[0].is_empty() {
        bail!("Launch requires a nonempty argument array");
    }
    let req_map = request
        .as_object()
        .ok_or_else(|| anyhow!("Invalid request"))?;
    let (updates, unset) = environment_override(req_map)?;
    let requested_cwd = request.get("cwd").filter(|v| !v.is_null());
    let cwd = match requested_cwd {
        Some(v) => text_value(Some(v), "cwd", 8192, true)?,
        None => text_value(Some(&Value::String(home.clone())), "cwd", 8192, true)?,
    };
    let cwd_path = Path::new(&cwd);
    if !cwd_path.is_absolute() || !cwd_path.is_dir() {
        bail!("cwd must be an existing absolute directory");
    }
    let env_keys: Vec<String> = updates.keys().cloned().collect();
    for (k, v) in updates {
        environment.insert(k, v);
    }
    for k in &unset {
        environment.remove(k);
    }
    let plan = json!({
        "kind": "argv",
        "argv": argv,
        "cwd": cwd,
        "cwd_source": if requested_cwd.is_some() { "request" } else { "HOME" },
        "env_keys": env_keys,
        "unset_env": unset,
        "readiness": "not-observed",
    });
    Ok((plan, environment, None))
}

fn is_valid_activation_token(token: &str) -> bool {
    token.len() == 32 && token.chars().all(|c| c.is_ascii_alphanumeric())
}

fn hex_sha256(bytes: &[u8]) -> String {
    let d = digest::digest(&digest::SHA256, bytes);
    let mut s = String::with_capacity(64);
    for b in d.as_ref() {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn check_private_dir(path: &Path, label: &str) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_dir()
        || meta.uid() != unsafe { libc::getuid() }
        || meta.permissions().mode() & 0o077 != 0
    {
        bail!("{label} must be private and owned by this user");
    }
    Ok(())
}

pub fn launch_application(
    request: &Value,
    saved: &Value,
    session: &str,
    diagnostic: bool,
) -> Result<Value> {
    let (mut plan, mut environment, mut config) = launch_plan(request, saved, None, None)?;
    let activation_token = match request.get("activation_token").filter(|v| !v.is_null()) {
        Some(v) => {
            let tok = v
                .as_str()
                .filter(|s| is_valid_activation_token(s))
                .ok_or_else(|| anyhow!("Invalid activation token"))?
                .to_owned();
            environment.insert("XDG_ACTIVATION_TOKEN".into(), tok.clone());
            environment.insert("DESKTOP_STARTUP_ID".into(), tok.clone());
            if let Some(ref mut cfg) = config {
                cfg.set("Desktop Entry", "StartupNotify", "true".into());
                plan["derived"] = Value::Bool(true);
                plan["startup_notification_context"] = Value::Bool(true);
            }
            Some(tok)
        }
        None => None,
    };

    if diagnostic {
        return Ok(plan);
    }

    let log_file = owned_log(session)?;
    let log_err = log_file.try_clone()?;

    if plan["kind"] == "argv" {
        let argv: Vec<String> = plan["argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        let cwd = plan["cwd"].as_str().unwrap();
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .env_clear()
            .envs(&environment)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err));
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().context("spawning application")?;
        return Ok(json!({
            "status": "spawned",
            "pid": child.id(),
            "pid_role": "spawned-process",
            "readiness": "not-observed",
            "plan": plan,
        }));
    }

    // Desktop GIO launch
    let mut entry_path = plan["source"].as_str().unwrap().to_owned();
    if plan["derived"] == Value::Bool(true) {
        let content = config.as_ref().unwrap().serialize();
        let content_bytes = content.as_bytes();
        let digest_hex = hex_sha256(content_bytes);
        let owned_runtime = saved
            .get("environment")
            .and_then(|e| e.get("WAYBRIDGE_SESSION_RUNTIME"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                anyhow!("Restart this Waybridge session to publish its owned desktop launch directory")
            })?;
        let mut directory = PathBuf::from(owned_runtime);
        if !directory.is_absolute() {
            bail!("Session runtime directory must be absolute");
        }
        check_private_dir(&directory, "Session runtime directory")?;
        for part in ["desktop-launches", digest_hex.as_str()] {
            directory.push(part);
            if !directory.exists() {
                fs::create_dir(&directory)?;
                fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
            }
            check_private_dir(&directory, "Desktop launch directory")?;
        }
        let desktop_id = plan["desktop_id"].as_str().unwrap();
        let target = directory.join(desktop_id);
        if !target.exists() {
            super::editor::atomic_write_text(&target, &content, 0o600)?;
        }
        if secure_read(&target, 131_072)? != content_bytes {
            bail!("Derived Desktop Entry does not match the effective plan");
        }
        entry_path = target.to_string_lossy().into_owned();
    }

    let mut env_set = BTreeMap::new();
    if let Some(keys) = plan["env_keys"].as_array() {
        for k in keys.iter().filter_map(Value::as_str) {
            if let Some(v) = environment.get(k) {
                env_set.insert(k.to_owned(), v.clone());
            }
        }
    }
    if let Some(ref tok) = activation_token {
        env_set.insert("XDG_ACTIVATION_TOKEN".into(), tok.clone());
        env_set.insert("DESKTOP_STARTUP_ID".into(), tok.clone());
    }

    let mut pipe_fds = [0i32; 2];
    if unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let pid_read_fd = pipe_fds[0];
    let pid_write_fd = pipe_fds[1];

    let work = json!({
        "entry": entry_path,
        "desktop_id": plan["desktop_id"],
        "activation_token": activation_token,
        "pid_fd": pid_write_fd,
        "environment_set": env_set,
        "environment_unset": plan["unset_env"],
        "dbus_action": plan["dbus_action"],
        "action": plan["action"],
        "uris": plan["uris"],
    });
    let work_bytes = serde_json::to_vec(&work)?;

    let exe = std::env::current_exe().context("resolving waybridge-service executable")?;
    let base_env = session_environment(saved);
    let cwd = plan["cwd"].as_str().unwrap();

    let mut cmd = Command::new(exe);
    cmd.arg("gio-launch")
        .env_clear()
        .envs(&base_env)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // Clear O_CLOEXEC on pid_write_fd so the gio-launch child inherits it.
            if libc::fcntl(pid_write_fd, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let spawn_result = cmd.spawn();
    // Always close the parent's copy of pid_write_fd immediately.
    unsafe {
        libc::close(pid_write_fd);
    }
    let mut pid_read = unsafe { fs::File::from_raw_fd(pid_read_fd) };

    let mut child = spawn_result.context("spawning gio-launch dispatcher")?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&work_bytes);
    }

    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("GIO launch request timed out; application readiness is unknown");
            }
            None => std::thread::sleep(Duration::from_millis(15)),
        }
    };

    // Set non-blocking before reading pid_read in case a grandchild still holds the write end.
    unsafe {
        let flags = libc::fcntl(pid_read.as_raw_fd(), libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(pid_read.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    let mut pid_buf = [0u8; 128];
    let launched_pid = match pid_read.read(&mut pid_buf) {
        Ok(n) if n > 0 => std::str::from_utf8(&pid_buf[..n])
            .ok()
            .and_then(|s| s.lines().next())
            .and_then(|line| line.trim().parse::<u32>().ok()),
        _ => None,
    };

    if !status.success() {
        let log_path = runtime_dir()
            .join("waybridge-control-center")
            .join(format!("{session}.log"));
        bail!("GIO launch failed; see {}", log_path.display());
    }

    let mut result = Map::new();
    result.insert(
        "status".into(),
        Value::String(
            if plan["activation"] == "dbus" {
                "activation-requested"
            } else {
                "dispatched"
            }
            .into(),
        ),
    );
    result.insert("readiness".into(), Value::String("not-observed".into()));
    result.insert("plan".into(), plan);
    if let Some(pid) = launched_pid {
        result.insert("pid".into(), json!(pid));
        result.insert("pid_role".into(), Value::String("gio-launched-process".into()));
    }
    Ok(Value::Object(result))
}

#[allow(dead_code)]
pub fn verify_identity(pid: u32, expected_started: &str) -> Result<bool> {
    Ok(identity(pid)? == expected_started)
}
