//! Dual-scope application inspection and editing:
//! - `waybridge`: `~/.config/waybridge/desktop-overrides/<id>.toml`
//! - `user_desktop`: `~/.local/share/applications/<id>.desktop`

use super::{
    desktop::{
        app_catalog, desktop_display_text, desktop_escape, desktop_locale_keys, desktop_override,
        desktop_unescape, environment_override, exec_literal, launch_plan,
        localized_desktop_value, override_table, parse_toml_object, public_application,
        session_environment, validate_override, xdg_directory, DesktopConfig,
    },
    descriptor, is_valid_action_id, is_valid_env_name, list_sessions, string_array, text_value,
    validate_session_name, which_in_path, DESKTOP_FILE_BYTES,
};
use anyhow::{anyhow, bail, Context, Result};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

fn is_ascii_exec_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

fn is_simple_exec_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'_' | b'.' | b'/' | b':' | b'@' | b'+' | b',' | b'=' | b'-')
        })
}

pub fn parse_exec_tokens(raw_exec: &str) -> Result<(String, Vec<(String, usize, usize)>)> {
    let command = desktop_unescape(raw_exec, false)?;
    let chars: Vec<(usize, char)> = command.char_indices().collect();
    let mut tokens = Vec::new();
    let mut idx = 0usize;
    let len = chars.len();
    while idx < len {
        while idx < len && is_ascii_exec_space(chars[idx].1) {
            idx += 1;
        }
        if idx >= len {
            break;
        }
        let start_byte = chars[idx].0;
        let mut buf = String::new();
        let mut quoted = false;
        while idx < len {
            let ch = chars[idx].1;
            if quoted {
                if ch == '\\'
                    && idx + 1 < len
                    && matches!(chars[idx + 1].1, '\\' | '"' | '`' | '$')
                {
                    buf.push(chars[idx + 1].1);
                    idx += 2;
                    continue;
                }
                if ch == '"' {
                    quoted = false;
                    idx += 1;
                    continue;
                }
                buf.push(ch);
                idx += 1;
            } else {
                if ch == '"' {
                    quoted = true;
                    idx += 1;
                    continue;
                }
                if ch == '\\' && idx + 1 < len {
                    buf.push(chars[idx + 1].1);
                    idx += 2;
                    continue;
                }
                if is_ascii_exec_space(ch) {
                    break;
                }
                buf.push(ch);
                idx += 1;
            }
        }
        if quoted {
            bail!("Unterminated quote in Desktop Entry Exec");
        }
        let end_byte = if idx < len { chars[idx].0 } else { command.len() };
        tokens.push((buf, start_byte, end_byte));
    }
    Ok((command, tokens))
}

pub fn split_exec_env(raw_exec: &str) -> (BTreeMap<String, String>, String) {
    if raw_exec.is_empty() {
        return (BTreeMap::new(), String::new());
    }
    let Ok((command, tokens)) = parse_exec_tokens(raw_exec) else {
        return (BTreeMap::new(), raw_exec.to_owned());
    };
    if tokens.is_empty() || !matches!(tokens[0].0.as_str(), "env" | "/usr/bin/env") {
        return (BTreeMap::new(), raw_exec.to_owned());
    }
    let mut env_vars = BTreeMap::new();
    let mut pos = 1usize;
    while pos < tokens.len() {
        let tok = &tokens[pos].0;
        let Some((k, v)) = tok.split_once('=') else {
            break;
        };
        if !is_valid_env_name(k) {
            break;
        }
        env_vars.insert(k.to_owned(), v.to_owned());
        pos += 1;
    }
    if env_vars.is_empty() || pos >= tokens.len() {
        return (BTreeMap::new(), raw_exec.to_owned());
    }
    let remainder = command[tokens[pos].1..].trim();
    (env_vars, desktop_escape(remainder))
}

fn format_env_assignment(key: &str, value: &str) -> String {
    let pair = format!("{key}={value}");
    if is_simple_exec_token(&pair) && !pair.contains('%') {
        pair
    } else {
        exec_literal(&pair, true)
    }
}

pub fn compose_exec_with_env(base_exec: &str, env_vars: &BTreeMap<String, String>) -> Result<String> {
    let base = text_value(Some(&Value::String(base_exec.to_owned())), "exec", 8192, true)?;
    let base = base.trim();
    if base.is_empty() {
        bail!("Exec cannot be empty");
    }
    if base.contains('\n') || base.contains('\r') {
        bail!("exec must fit one Desktop Entry line");
    }
    parse_exec_tokens(base)?;
    if env_vars.is_empty() {
        return Ok(base.to_owned());
    }
    let assignments: Vec<String> = env_vars
        .iter()
        .map(|(k, v)| format_env_assignment(k, v))
        .collect();
    Ok(format!("{} {base}", desktop_escape(&format!("env {}", assignments.join(" ")))))
}

pub fn infer_try_exec(base_exec: &str) -> String {
    let Ok((_, tokens)) = parse_exec_tokens(base_exec) else {
        return String::new();
    };
    let Some((candidate, _, _)) = tokens.first() else {
        return String::new();
    };
    if candidate.is_empty()
        || matches!(candidate.as_str(), "env" | "/usr/bin/env")
        || candidate.starts_with('%')
    {
        return String::new();
    }
    candidate.clone()
}

fn find_desktop_in(base_dir: &Path, app_id: &str) -> Option<PathBuf> {
    let apps_dir = base_dir.join("applications");
    if !apps_dir.is_dir() {
        return None;
    }
    let direct = apps_dir.join(app_id);
    if direct.is_file() {
        return Some(direct);
    }
    fn walk(root: &Path, dir: &Path, target: &str) -> Option<PathBuf> {
        let mut entries: Vec<PathBuf> = fs::read_dir(dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .collect();
        entries.sort();
        for path in entries {
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_dir() {
                if let Some(found) = walk(root, &path, target) {
                    return Some(found);
                }
            } else if path.extension().and_then(|s| s.to_str()) == Some("desktop") {
                if let Ok(rel) = path.strip_prefix(root) {
                    if rel.to_str().map(|s| s.replace('/', "-")).as_deref() == Some(target) {
                        return Some(path);
                    }
                }
            }
        }
        None
    }
    walk(&apps_dir, &apps_dir, app_id)
}

pub fn locate_desktop_files(
    app_id: &str,
    env: &HashMap<String, String>,
) -> (PathBuf, PathBuf, Option<PathBuf>, Option<PathBuf>) {
    let home = env
        .get("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let data_home = xdg_directory("XDG_DATA_HOME", home.join(".local/share"), env);
    let data_dirs_raw = env
        .get("XDG_DATA_DIRS")
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .unwrap_or("/usr/local/share:/usr/share");
    let data_home_canon = fs::canonicalize(&data_home).unwrap_or_else(|_| data_home.clone());

    let user_path = find_desktop_in(&data_home, app_id);
    let mut system_path = None;
    for part in data_dirs_raw.split(':') {
        let p = PathBuf::from(part);
        if !p.is_absolute() {
            continue;
        }
        let canon = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
        if canon == data_home_canon {
            continue;
        }
        if let Some(found) = find_desktop_in(&p, app_id) {
            system_path = Some(found);
            break;
        }
    }
    let target_user_path = user_path
        .clone()
        .unwrap_or_else(|| data_home.join("applications").join(app_id));
    (data_home, target_user_path, user_path, system_path)
}

fn serialize_toml_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned())
}

fn serialize_override_section(lines: &mut Vec<String>, header: &str, table: &Map<String, Value>) {
    let scalar_keys = ["name", "icon", "exec", "cwd", "terminal", "launch_mode"];
    let list_keys = ["extra_argv", "unset_env", "clear"];
    let env_table = table.get("env").and_then(Value::as_object);
    let has_main = scalar_keys.iter().any(|k| table.contains_key(*k))
        || list_keys.iter().any(|k| {
            table
                .get(*k)
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
        });
    if has_main {
        lines.push(format!("[{header}]"));
        for key in scalar_keys {
            let Some(val) = table.get(key) else {
                continue;
            };
            if let Some(b) = val.as_bool() {
                lines.push(format!("{key} = {}", if b { "true" } else { "false" }));
            } else if let Some(s) = val.as_str() {
                lines.push(format!("{key} = {}", serialize_toml_string(s)));
            }
        }
        for key in list_keys {
            if let Some(items) = table.get(key).and_then(Value::as_array).filter(|a| !a.is_empty())
            {
                let rendered: Vec<String> = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(serialize_toml_string)
                    .collect();
                lines.push(format!("{key} = [{}]", rendered.join(", ")));
            }
        }
        lines.push(String::new());
    }
    if let Some(env_map) = env_table.filter(|m| !m.is_empty()) {
        lines.push(format!("[{header}.env]"));
        let mut keys: Vec<&String> = env_map.keys().collect();
        keys.sort();
        for key in keys {
            if let Some(val) = env_map.get(key).and_then(Value::as_str) {
                lines.push(format!("{key} = {}", serialize_toml_string(val)));
            }
        }
        lines.push(String::new());
    }
}

pub fn serialize_override_toml(config: &Value) -> Result<String> {
    let mut lines = vec!["version = 1".to_owned(), String::new()];
    if let Some(def) = config
        .get("default")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
    {
        serialize_override_section(&mut lines, "default", def);
    }
    if let Some(actions) = config.get("actions").and_then(Value::as_object) {
        let mut keys: Vec<&String> = actions.keys().collect();
        keys.sort();
        for action_id in keys {
            if let Some(tbl) = actions
                .get(action_id)
                .and_then(Value::as_object)
                .filter(|m| !m.is_empty())
            {
                serialize_override_section(&mut lines, &format!("actions.{action_id}"), tbl);
            }
        }
    }
    let text = format!("{}\n", lines.join("\n").trim_end());
    if text.len() > 65536 {
        bail!("Desktop override exceeds size limit");
    }
    let reparsed = parse_toml_object(&text)?;
    validate_override(&reparsed)?;
    Ok(text)
}

pub fn atomic_write_text(path: &Path, content: &str, mode: u32) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("target path has no parent directory"))?;
    fs::create_dir_all(parent)?;
    let mut suffix = [0u8; 8];
    SystemRandom::new()
        .fill(&mut suffix)
        .map_err(|_| anyhow!("random generator failed"))?;
    let hex: String = suffix.iter().map(|b| format!("{b:02x}")).collect();
    let tmp = parent.join(format!(".waybridge-{hex}.tmp"));
    let write_res = (|| -> Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.flush()?;
        f.sync_all()?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
}

pub fn update_desktop_entry_text(
    source_text: &str,
    section_name: &str,
    updates: &BTreeMap<String, String>,
    remove_keys: &HashSet<String>,
    strip_localized_keys: &HashSet<String>,
) -> Result<String> {
    let section_header = format!("[{section_name}]");
    let mut result: Vec<String> = Vec::new();
    let mut in_section = false;
    let mut section_found = false;
    let mut written: HashSet<String> = HashSet::new();

    let flush_missing = |result: &mut Vec<String>, written: &mut HashSet<String>| {
        for (k, v) in updates {
            if !written.contains(k) {
                result.push(format!("{k}={v}"));
                written.insert(k.clone());
            }
        }
    };

    for line in source_text.lines() {
        let stripped = line.trim();
        if stripped.starts_with('[') && stripped.ends_with(']') {
            if in_section {
                flush_missing(&mut result, &mut written);
                in_section = false;
            }
            if stripped == section_header {
                in_section = true;
                section_found = true;
            }
            result.push(line.to_owned());
            continue;
        }
        if in_section && !stripped.starts_with('#') {
            if let Some((raw_key, _)) = line.split_once('=') {
                let key = raw_key.trim();
                let base_key = key.split('[').next().unwrap_or(key);
                if key.contains('[') && strip_localized_keys.contains(base_key) {
                    continue;
                }
                if remove_keys.contains(key) {
                    continue;
                }
                if let Some(new_val) = updates.get(key) {
                    if !written.contains(key) {
                        result.push(format!("{key}={new_val}"));
                        written.insert(key.to_owned());
                    }
                    continue;
                }
            }
        }
        result.push(line.to_owned());
    }

    if in_section {
        flush_missing(&mut result, &mut written);
    } else if !section_found {
        if result.last().is_some_and(|l| !l.is_empty()) {
            result.push(String::new());
        }
        result.push(section_header);
        flush_missing(&mut result, &mut written);
    }

    let output = format!("{}\n", result.join("\n").trim_end_matches('\n'));
    if output.len() > DESKTOP_FILE_BYTES {
        bail!("Desktop Entry exceeds size limit");
    }
    Ok(output)
}

pub fn resolve_application_context(request: &Value) -> Result<(Value, HashMap<String, String>)> {
    let saved = if let Some(s) = request
        .get("session")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        descriptor(validate_session_name(s)?)?
    } else {
        let sessions = list_sessions(false);
        if sessions.len() == 1 {
            if let Some(sname) = sessions[0]["name"].as_str() {
                descriptor(sname).unwrap_or_else(|_| json!({}))
            } else {
                json!({})
            }
        } else {
            json!({})
        }
    };
    let env = session_environment(&saved);
    Ok((saved, env))
}

fn clean_override_section(raw_fields: &Value) -> Result<Map<String, Value>> {
    let Some(raw) = raw_fields.as_object() else {
        bail!("fields must be an object");
    };
    let mut table = Map::new();
    for key in ["name", "icon", "exec", "cwd"] {
        if let Some(v) = raw.get(key).filter(|v| !v.is_null()) {
            let s = match v {
                Value::String(st) => st.trim().to_owned(),
                other => other.to_string().trim().to_owned(),
            };
            if !s.is_empty() {
                table.insert(key.into(), Value::String(s));
            }
        }
    }
    if let Some(t) = raw.get("terminal").filter(|v| !v.is_null()) {
        let b = t.as_bool().ok_or_else(|| anyhow!("terminal must be a boolean"))?;
        table.insert("terminal".into(), Value::Bool(b));
    }
    if let Some(m) = raw.get("launch_mode").filter(|v| !v.is_null()) {
        let mode = m.as_str().unwrap_or("").trim();
        if !mode.is_empty() && mode != "desktop" {
            table.insert("launch_mode".into(), Value::String(mode.to_owned()));
        }
    }
    if let Some(extra) = raw.get("extra_argv").filter(|v| !v.is_null()) {
        let arr = string_array(Some(extra), "extra_argv", 128)?;
        if !arr.is_empty() {
            table.insert("extra_argv".into(), json!(arr));
        }
    }
    if let Some(env_val) = raw.get("env").filter(|v| !v.is_null()) {
        let Some(env_obj) = env_val.as_object() else {
            bail!("env must be a string table");
        };
        let mut env_clean = Map::new();
        for (k, v) in env_obj {
            let kt = k.trim();
            if !kt.is_empty() {
                let vs = v
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v.to_string());
                env_clean.insert(kt.to_owned(), Value::String(vs));
            }
        }
        if !env_clean.is_empty() {
            table.insert("env".into(), Value::Object(env_clean));
        }
    }
    if let Some(unset_val) = raw.get("unset_env").filter(|v| !v.is_null()) {
        let list: Vec<String> = string_array(Some(unset_val), "unset_env", 128)?
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        if !list.is_empty() {
            table.insert("unset_env".into(), json!(list));
        }
    }
    if let Some(clear_val) = raw.get("clear").filter(|v| !v.is_null()) {
        let list: Vec<String> = string_array(Some(clear_val), "clear", 128)?
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        if !list.is_empty() {
            table.insert("clear".into(), json!(list));
        }
    }
    override_table(&Value::Object(table))
}

fn effective_summary(plan: &Value) -> Value {
    json!({
        "exec": plan.get("exec").and_then(Value::as_str).unwrap_or(""),
        "cwd": plan.get("cwd").and_then(Value::as_str).unwrap_or(""),
        "activation": plan.get("activation").and_then(Value::as_str).unwrap_or("exec"),
        "launch_mode": plan.get("launch_mode").and_then(Value::as_str).unwrap_or("desktop"),
        "env_keys": plan.get("env_keys").cloned().unwrap_or_else(|| json!([])),
        "unset_env": plan.get("unset_env").cloned().unwrap_or_else(|| json!([])),
        "field_sources": plan.get("field_sources").cloned().unwrap_or_else(|| json!({})),
    })
}

pub fn build_application_details(
    app_id: &str,
    saved: &Value,
    env: &HashMap<String, String>,
) -> Result<Value> {
    let app = app_catalog(env)
        .into_iter()
        .find(|item| item.id == app_id)
        .ok_or_else(|| anyhow!("Application is not in the installed desktop catalog"))?;
    let home = env
        .get("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let config_home = xdg_directory("XDG_CONFIG_HOME", home.join(".config"), env);
    let locales = desktop_locale_keys(env);
    let (_, target_user_path, user_path, system_path) = locate_desktop_files(app_id, env);

    let config = DesktopConfig::from_file(Path::new(&app.path))?;
    let raw_exec = config.get("Desktop Entry", "Exec").unwrap_or("");
    let (desktop_env, base_exec) = split_exec_env(raw_exec);

    let (overlay, overlay_path) = desktop_override(app_id, &config_home)?;
    let has_override = overlay_path.is_some();
    let expected_override_path = config_home
        .join("waybridge/desktop-overrides")
        .join(format!("{app_id}.toml"))
        .to_string_lossy()
        .into_owned();

    let (plan, _, _) = launch_plan(&json!({"app": app_id}), saved, None, None)?;

    let has_user_desktop = user_path.is_some();
    let has_system_desktop = system_path.is_some();
    let default_scope = if has_user_desktop && !has_override {
        "user_desktop"
    } else {
        "waybridge"
    };

    let cwd_val = config
        .get("Desktop Entry", "Path")
        .filter(|s| !s.is_empty())
        .and_then(|p| desktop_unescape(p, false).ok())
        .unwrap_or_default();
    let try_exec_val = config
        .get("Desktop Entry", "TryExec")
        .filter(|s| !s.is_empty())
        .and_then(|p| desktop_unescape(p, false).ok())
        .unwrap_or_default();

    Ok(json!({
        "app": public_application(&app),
        "desktop_id": app_id,
        "active_path": app.path,
        "user_desktop_path": target_user_path.to_string_lossy(),
        "has_user_desktop": has_user_desktop,
        "system_desktop_path": system_path.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        "has_system_desktop": has_system_desktop,
        "can_reset_user_desktop": has_user_desktop && has_system_desktop,
        "override_path": overlay_path.unwrap_or(expected_override_path),
        "has_override": has_override,
        "default_scope": default_scope,
        "desktop_entry": {
            "name": desktop_display_text(localized_desktop_value(&config, "Desktop Entry", "Name", &locales), 256, false),
            "comment": desktop_display_text(localized_desktop_value(&config, "Desktop Entry", "Comment", &locales), 320, false),
            "icon": config.get("Desktop Entry", "Icon").unwrap_or(""),
            "exec": if base_exec.is_empty() { String::new() } else { desktop_unescape(&base_exec, false).unwrap_or(base_exec) },
            "raw_exec": if raw_exec.is_empty() { String::new() } else { desktop_unescape(raw_exec, false).unwrap_or_else(|_| raw_exec.to_owned()) },
            "env": desktop_env,
            "cwd": cwd_val,
            "terminal": config.get_bool("Desktop Entry", "Terminal", false),
            "dbus_activatable": config.get_bool("Desktop Entry", "DBusActivatable", false),
            "try_exec": try_exec_val,
        },
        "waybridge_override": {
            "default": overlay.get("default").cloned().unwrap_or_else(|| json!({})),
            "actions": overlay.get("actions").cloned().unwrap_or_else(|| json!({})),
        },
        "effective": effective_summary(&plan),
    }))
}

fn refresh_desktop_database(data_home: &Path, env: &HashMap<String, String>) {
    let path_env = env.get("PATH").map(String::as_str);
    if let Some(bin) = which_in_path("update-desktop-database", path_env) {
        let _ = Command::new(bin)
            .arg(data_home.join("applications"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

pub fn apply_application_edit(request: &Value, persist: bool) -> Result<Value> {
    let app_id = text_value(request.get("app"), "app", 1024, true)?;
    let scope = text_value(request.get("scope"), "scope", 32, true)?;
    if !matches!(scope.as_str(), "waybridge" | "user_desktop") {
        bail!("scope must be waybridge or user_desktop");
    }
    let action = match request.get("action").filter(|v| !v.is_null()) {
        Some(v) => {
            let act = text_value(Some(v), "action", 128, true)?;
            if !is_valid_action_id(&act) {
                bail!("Invalid desktop action ID");
            }
            Some(act)
        }
        None => None,
    };
    let reset = request
        .get("reset")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (saved, env) = resolve_application_context(request)?;
    let app = app_catalog(&env)
        .into_iter()
        .find(|item| item.id == app_id)
        .ok_or_else(|| anyhow!("Application is not in the installed desktop catalog"))?;

    let home = env
        .get("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let config_home = xdg_directory("XDG_CONFIG_HOME", home.join(".config"), &env);
    let (data_home, target_user_path, user_path, system_path) = locate_desktop_files(&app_id, &env);
    let override_path = config_home
        .join("waybridge/desktop-overrides")
        .join(format!("{app_id}.toml"));

    if scope == "waybridge" {
        let (existing, _) = desktop_override(&app_id, &config_home)?;
        let mut def_map = existing
            .get("default")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut actions_map = existing
            .get("actions")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        if reset {
            if let Some(ref act) = action {
                actions_map.remove(act);
            } else {
                def_map.clear();
                actions_map.clear();
            }
        } else {
            let fields = request.get("fields").cloned().unwrap_or_else(|| json!({}));
            let section = clean_override_section(&fields)?;
            if let Some(ref act) = action {
                if section.is_empty() {
                    actions_map.remove(act);
                } else {
                    actions_map.insert(act.clone(), Value::Object(section));
                }
            } else {
                def_map = section;
            }
        }

        let (draft_for_plan, toml_text) = if def_map.is_empty() && actions_map.is_empty() {
            (json!({}), None)
        } else {
            let cfg = json!({
                "version": 1,
                "default": Value::Object(def_map),
                "actions": Value::Object(actions_map),
            });
            let text = serialize_override_toml(&cfg)?;
            (cfg, Some(text))
        };

        let mut plan_req = json!({"app": app_id});
        if let Some(ref act) = action {
            plan_req["action"] = Value::String(act.clone());
        }
        let (plan, _, _) = launch_plan(&plan_req, &saved, Some(&draft_for_plan), None)?;

        if persist {
            if let Some(text) = toml_text {
                atomic_write_text(&override_path, &text, 0o600)?;
            } else if override_path.exists() {
                fs::remove_file(&override_path)?;
            }
            return build_application_details(&app_id, &saved, &env);
        }

        return Ok(json!({
            "scope": scope,
            "target_path": override_path.to_string_lossy(),
            "will_delete": toml_text.is_none(),
            "effective": effective_summary(&plan),
        }));
    }

    // scope == "user_desktop"
    if action.is_some() {
        bail!("Editing individual Desktop Actions is only supported in the Waybridge override scope");
    }

    if reset {
        let Some(ref u_path) = user_path else {
            bail!("No user desktop file exists to reset");
        };
        let Some(ref s_path) = system_path else {
            bail!("Cannot reset a user-only desktop file that has no system counterpart");
        };
        let sys_cfg = DesktopConfig::from_file(s_path)?;
        let (plan, _, _) = launch_plan(&json!({"app": app_id}), &saved, None, Some(sys_cfg))?;
        if persist {
            fs::remove_file(u_path)?;
            refresh_desktop_database(&data_home, &env);
            return build_application_details(&app_id, &saved, &env);
        }
        return Ok(json!({
            "scope": scope,
            "target_path": u_path.to_string_lossy(),
            "will_delete": true,
            "effective": effective_summary(&plan),
        }));
    }

    let raw_val = request.get("fields").cloned().unwrap_or_else(|| json!({}));
    let Some(raw) = raw_val.as_object() else {
        bail!("fields must be an object");
    };
    let source_path = user_path
        .as_deref()
        .unwrap_or_else(|| Path::new(&app.path));
    let source_text = fs::read_to_string(source_path).context("reading source desktop file")?;
    let source_cfg = DesktopConfig::parse_str(&source_text)?;
    let locales = desktop_locale_keys(&env);

    let mut updates: BTreeMap<String, String> = BTreeMap::new();
    let mut remove_keys: HashSet<String> = HashSet::new();
    let mut strip_localized: HashSet<String> = HashSet::new();

    if let Some(v) = raw.get("name").filter(|v| !v.is_null()) {
        let new_name = text_value(Some(v), "name", 8192, true)?.trim().to_owned();
        if new_name.contains('\n') || new_name.contains('\r') {
            bail!("name must fit one Desktop Entry line");
        }
        let current = desktop_display_text(
            localized_desktop_value(&source_cfg, "Desktop Entry", "Name", &locales),
            256,
            false,
        );
        if new_name != current {
            updates.insert("Name".into(), desktop_escape(&new_name));
            strip_localized.insert("Name".into());
        }
    }

    if let Some(v) = raw.get("comment").filter(|v| !v.is_null()) {
        let new_comment = text_value(Some(v), "comment", 8192, false)?.trim().to_owned();
        if new_comment.contains('\n') || new_comment.contains('\r') {
            bail!("comment must fit one Desktop Entry line");
        }
        let current = desktop_display_text(
            localized_desktop_value(&source_cfg, "Desktop Entry", "Comment", &locales),
            320,
            false,
        );
        if new_comment != current {
            if new_comment.is_empty() {
                remove_keys.insert("Comment".into());
            } else {
                updates.insert("Comment".into(), desktop_escape(&new_comment));
            }
            strip_localized.insert("Comment".into());
        }
    }

    if let Some(v) = raw.get("icon").filter(|v| !v.is_null()) {
        let new_icon = text_value(Some(v), "icon", 8192, false)?.trim().to_owned();
        if new_icon.contains('\n') || new_icon.contains('\r') {
            bail!("icon must fit one Desktop Entry line");
        }
        if new_icon != source_cfg.get("Desktop Entry", "Icon").unwrap_or("") {
            if new_icon.is_empty() {
                remove_keys.insert("Icon".into());
            } else {
                updates.insert("Icon".into(), desktop_escape(&new_icon));
            }
            strip_localized.insert("Icon".into());
        }
    }

    let env_clean = if let Some(env_val) = raw.get("env").filter(|v| !v.is_null()) {
        let Some(env_obj) = env_val.as_object() else {
            bail!("env must be a string table");
        };
        let mut clean_map = Map::new();
        for (k, v) in env_obj {
            let kt = k.trim();
            if !kt.is_empty() {
                clean_map.insert(kt.to_owned(), v.clone());
            }
        }
        let mut wrapper = Map::new();
        wrapper.insert("env".into(), Value::Object(clean_map));
        environment_override(&wrapper)?.0
    } else {
        BTreeMap::new()
    };

    let existing_raw_exec = source_cfg.get("Desktop Entry", "Exec").unwrap_or("");
    let (_, existing_base_exec) = split_exec_env(existing_raw_exec);
    let base_exec_raw = match raw.get("exec").filter(|v| !v.is_null()) {
        Some(v) => text_value(Some(v), "exec", 8192, true)?.trim().to_owned(),
        None => desktop_unescape(&existing_base_exec, false)?,
    };
    if base_exec_raw.is_empty() {
        bail!("Exec cannot be empty");
    }
    let composed = compose_exec_with_env(&desktop_escape(&base_exec_raw), &env_clean)?;
    updates.insert("Exec".into(), composed);

    if source_cfg
        .get("Desktop Entry", "TryExec")
        .is_none_or(|s| s.is_empty())
        && system_path.is_some()
    {
        let fallback = desktop_escape(&base_exec_raw);
        let source_for_try = if existing_base_exec.is_empty() {
            fallback.as_str()
        } else {
            existing_base_exec.as_str()
        };
        let inferred = infer_try_exec(source_for_try);
        if !inferred.is_empty() {
            updates.insert("TryExec".into(), desktop_escape(&inferred));
        }
    }

    if let Some(v) = raw.get("cwd").filter(|v| !v.is_null()) {
        let new_cwd = text_value(Some(v), "cwd", 8192, false)?.trim().to_owned();
        if new_cwd.is_empty() {
            remove_keys.insert("Path".into());
        } else {
            if new_cwd.contains('\n') || new_cwd.contains('\r') {
                bail!("cwd must fit one Desktop Entry line");
            }
            if !Path::new(&new_cwd).is_absolute() {
                bail!("cwd must be an absolute directory; no shell or tilde expansion");
            }
            updates.insert("Path".into(), desktop_escape(&new_cwd));
        }
    }

    if let Some(t) = raw.get("terminal").filter(|v| !v.is_null()) {
        let b = t.as_bool().ok_or_else(|| anyhow!("terminal must be a boolean"))?;
        updates.insert("Terminal".into(), if b { "true" } else { "false" }.into());
    }

    if let Some(m) = raw.get("launch_mode").filter(|v| !v.is_null()) {
        let mode = m.as_str().unwrap_or("").trim();
        if mode == "exec" {
            updates.insert("DBusActivatable".into(), "false".into());
        } else if mode == "desktop"
            && source_cfg.get_bool("Desktop Entry", "DBusActivatable", false)
            && env_clean.is_empty()
        {
            updates.insert("DBusActivatable".into(), "true".into());
        }
    }

    let new_text = update_desktop_entry_text(
        &source_text,
        "Desktop Entry",
        &updates,
        &remove_keys,
        &strip_localized,
    )?;
    let new_cfg = DesktopConfig::parse_str(&new_text)?;
    let (plan, _, _) = launch_plan(&json!({"app": app_id}), &saved, None, Some(new_cfg))?;

    if persist {
        atomic_write_text(&target_user_path, &new_text, 0o644)?;
        refresh_desktop_database(&data_home, &env);
        return build_application_details(&app_id, &saved, &env);
    }

    Ok(json!({
        "scope": scope,
        "target_path": target_user_path.to_string_lossy(),
        "will_delete": false,
        "effective": effective_summary(&plan),
    }))
}
