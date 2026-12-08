//! Native Rust session control replacing the legacy Python `session-control.py` helper.

pub mod desktop;
pub mod editor;

use anyhow::{anyhow, bail, Context, Result};
use desktop::{
    app_catalog, launch_application, launch_plan, parse_toml_object, public_application,
    session_environment, validate_override, xdg_directory, DesktopConfig,
};
use editor::{apply_application_edit, build_application_details, resolve_application_context};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::CString,
    fs,
    io::{self, BufRead, Read, Seek, SeekFrom, Write},
    net::TcpListener,
    os::{
        fd::FromRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, PermissionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub const CATALOG_ENTRY_BYTES: usize = 3072;
pub const DESKTOP_FILE_BYTES: usize = 65536;

const INTERNAL_SESSION_COMMS: &[&str] = &[
    "waybridge",
    "waybridge-servi",
    "waybridge-notif",
    "Xwayland",
    "chrome_crashpad",
    "crashpad_handle",
    "dbus-daemon",
    "dbus-broker",
    "dbus-broker-lau",
    "xdg-desktop-por",
    "xdg-document-po",
    "xdg-permission-",
    "at-spi-bus-laun",
    "at-spi2-registr",
    "pipewire",
    "pipewire-pulse",
    "wireplumber",
    "gvfsd",
    "gvfsd-fuse",
    "gvfs-udisks2-vo",
    "dconf-service",
    "kwalletd6",
    "kwalletd5",
    "gnome-keyring-d",
];

pub fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })))
}

pub fn validate_session_name(value: &str) -> Result<&str> {
    let bytes = value.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 64
        || !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        bail!("Invalid session name");
    }
    Ok(value)
}

pub fn is_valid_action_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

pub fn is_valid_env_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

pub fn text_value(
    value: Option<&Value>,
    field: &str,
    limit: usize,
    nonempty: bool,
) -> Result<String> {
    let Some(s) = value.and_then(Value::as_str) else {
        bail!("Invalid {field}");
    };
    if s.contains('\0') || s.chars().count() > limit || (nonempty && s.is_empty()) {
        bail!("Invalid {field}");
    }
    Ok(s.to_owned())
}

pub fn string_array(value: Option<&Value>, field: &str, limit: usize) -> Result<Vec<String>> {
    let Some(arr) = value.and_then(Value::as_array) else {
        bail!("{field} must be an array with at most {limit} strings");
    };
    if arr.len() > limit {
        bail!("{field} must be an array with at most {limit} strings");
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        out.push(text_value(Some(item), field, 8192, false)?);
    }
    Ok(out)
}

pub fn which_in_path(program: &str, path_env: Option<&str>) -> Option<PathBuf> {
    if program.is_empty() || program.contains('\0') {
        return None;
    }
    let is_executable = |p: &Path| -> bool {
        let Ok(meta) = fs::metadata(p) else {
            return false;
        };
        meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        let expanded = if let Some(rest) = program.strip_prefix("~/") {
            std::env::var_os("HOME")
                .map(|h| PathBuf::from(h).join(rest))
                .unwrap_or_else(|| PathBuf::from(program))
        } else {
            PathBuf::from(program)
        };
        return is_executable(&expanded).then_some(expanded);
    }
    let search_path = path_env
        .map(str::to_owned)
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".to_owned());
    for dir in search_path.split(':') {
        let candidate = if dir.is_empty() {
            PathBuf::from(program)
        } else {
            Path::new(dir).join(program)
        };
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

pub fn secure_read(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let cpath = CString::new(path.as_os_str().as_bytes()).context("invalid path")?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let file = unsafe { fs::File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    if meta.uid() != unsafe { libc::getuid() }
        || meta.permissions().mode() & 0o077 != 0
        || !meta.file_type().is_file()
    {
        bail!("Session metadata/token must be a private regular file owned by this user");
    }
    let mut data = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut data)?;
    if data.len() > limit {
        bail!("Session metadata exceeds limit");
    }
    Ok(data)
}

pub fn identity(pid: u32) -> Result<String> {
    let stat_text = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let tail = stat_text
        .rsplit_once(')')
        .map(|(_, t)| t)
        .ok_or_else(|| anyhow!("malformed /proc/{pid}/stat"))?;
    tail.split_whitespace()
        .nth(19)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("missing start time in /proc/{pid}/stat"))
}

fn json_stringified_field(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

pub fn descriptor(session: &str) -> Result<Value> {
    let session = validate_session_name(session)?;
    let path = runtime_dir().join(format!("{session}.session.json"));
    let data = secure_read(&path, 32768)?;
    let saved: Value = serde_json::from_slice(&data)?;
    let pid = saved
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| anyhow!("Session descriptor missing pid"))?;
    let expected_started = json_stringified_field(saved.get("started"));
    if saved.get("version").and_then(Value::as_i64) != Some(1)
        || identity(pid).ok().as_deref() != Some(expected_started.as_str())
    {
        bail!("Session descriptor is stale");
    }
    let Some(connection) = saved.get("connection").and_then(Value::as_object) else {
        bail!("Update/restart the Linux server to publish connection information");
    };
    let listen = connection
        .get("listen")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Invalid session listen address"))?;
    let (address, port_str) = listen
        .rsplit_once(':')
        .ok_or_else(|| anyhow!("Invalid session listen address"))?;
    if !matches!(address, "127.0.0.1" | "localhost" | "0.0.0.0" | "[::1]" | "[::]") {
        bail!("This session is not available through the loopback session gateway");
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| anyhow!("Invalid session port"))?;
    if port == 0 {
        bail!("Invalid session port");
    }
    Ok(saved)
}

fn clean_text(value: Option<&Value>, limit: usize) -> String {
    let Some(s) = value.and_then(Value::as_str) else {
        return String::new();
    };
    let clean: String = s
        .chars()
        .filter(|&c| !c.is_control() && !(0x7F..=0x9F).contains(&(c as u32)))
        .collect();
    let trimmed = clean.trim();
    if trimmed.len() <= limit {
        return trimmed.to_owned();
    }
    let mut end = limit;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_owned()
}

fn session_uptime_seconds(started_ticks: &str) -> Option<u64> {
    let uptime_text = fs::read_to_string("/proc/uptime").ok()?;
    let boot_seconds: f64 = uptime_text.split_whitespace().next()?.parse().ok()?;
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if ticks <= 0 {
        return None;
    }
    let started: f64 = started_ticks.parse().ok()?;
    let diff = boot_seconds - started / (ticks as f64);
    Some(if diff < 0.0 { 0 } else { diff as u64 })
}

fn session_state_snapshot(saved: &Value) -> Option<Map<String, Value>> {
    let owned_runtime = saved
        .get("environment")
        .and_then(|e| e.get("WAYBRIDGE_SESSION_RUNTIME"))
        .and_then(Value::as_str)?;
    let runtime_path = Path::new(owned_runtime);
    if !runtime_path.is_absolute() {
        return None;
    }
    let meta = fs::symlink_metadata(runtime_path).ok()?;
    if !meta.file_type().is_dir()
        || meta.uid() != unsafe { libc::getuid() }
        || meta.permissions().mode() & 0o077 != 0
    {
        return None;
    }
    let data = secure_read(&runtime_path.join("session-state.json"), 131_072).ok()?;
    let state: Value = serde_json::from_slice(&data).ok()?;
    if !state.is_object()
        || state.get("version").and_then(Value::as_i64) != Some(1)
        || state.get("pid") != saved.get("pid")
        || json_stringified_field(state.get("started"))
            != json_stringified_field(saved.get("started"))
    {
        return None;
    }

    let mut windows = Vec::new();
    if let Some(arr) = state.get("windows").and_then(Value::as_array) {
        for item in arr.iter().take(128) {
            let Some(id) = item.get("id").and_then(Value::as_i64) else {
                continue;
            };
            windows.push(json!({
                "id": id,
                "title": clean_text(item.get("title"), 256),
                "app_id": clean_text(item.get("app_id"), 255),
                "x11": item.get("x11").and_then(Value::as_bool).unwrap_or(false),
            }));
        }
    }

    let mut background_apps = Vec::new();
    if let Some(arr) = state.get("background_apps").and_then(Value::as_array) {
        for item in arr.iter().take(64) {
            if !item.is_object() {
                continue;
            }
            background_apps.push(json!({
                "id": clean_text(item.get("id"), 256),
                "app_id": clean_text(item.get("app_id"), 255),
                "title": clean_text(item.get("title"), 256),
                "status": clean_text(item.get("status"), 32),
            }));
        }
    }

    let viewer_connected = state
        .get("viewer_connected")
        .and_then(Value::as_bool)
        .map(Value::Bool)
        .unwrap_or(Value::Null);

    let mut out = Map::new();
    out.insert("state_available".into(), Value::Bool(true));
    out.insert("viewer_connected".into(), viewer_connected);
    out.insert("windows".into(), Value::Array(windows));
    out.insert("background_apps".into(), Value::Array(background_apps));
    Some(out)
}

fn session_processes(session_name: &str, saved: &Value) -> Vec<Value> {
    struct ProcInfo {
        ppid: u32,
        name: String,
        app_id: String,
        exe: String,
    }

    let uid = unsafe { libc::getuid() };
    let saved_pid = saved.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
    let self_pid = std::process::id();
    let parent_pid = unsafe { libc::getppid() } as u32;

    let runtime_marker = saved
        .get("environment")
        .and_then(|e| e.get("WAYBRIDGE_SESSION_RUNTIME"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let runtime_env = (!runtime_marker.is_empty())
        .then(|| format!("WAYBRIDGE_SESSION_RUNTIME={runtime_marker}").into_bytes());
    let id_env = (!runtime_marker.is_empty())
        .then(|| format!("WAYBRIDGE_SESSION_ID={runtime_marker}").into_bytes());
    let wayland_env = format!("WAYLAND_DISPLAY={session_name}").into_bytes();
    let desktop_env = b"XDG_CURRENT_DESKTOP=Waybridge".as_slice();

    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut matched: HashMap<u32, ProcInfo> = HashMap::new();
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(name_str) = fname.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if pid == saved_pid || pid == self_pid || pid == parent_pid {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if meta.uid() != uid {
            continue;
        }
        let env_path = format!("/proc/{pid}/environ");
        let Ok(cpath) = CString::new(env_path) else {
            continue;
        };
        let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK) };
        if fd < 0 {
            continue;
        }
        let mut raw_env = Vec::new();
        {
            let f = unsafe { fs::File::from_raw_fd(fd) };
            let _ = f.take(65536).read_to_end(&mut raw_env);
        }
        let parts: Vec<&[u8]> = raw_env.split(|&b| b == 0).collect();
        let belongs = runtime_env
            .as_deref()
            .is_some_and(|m| parts.contains(&m))
            || id_env.as_deref().is_some_and(|m| parts.contains(&m))
            || (parts.contains(&wayland_env.as_slice()) && parts.contains(&desktop_env));
        if !belongs {
            continue;
        }
        let Ok(stat_text) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let (Some(left), Some(right)) = (stat_text.find('('), stat_text.rfind(')')) else {
            continue;
        };
        if right <= left {
            continue;
        }
        let comm = clean_text(Some(&Value::String(stat_text[left + 1..right].to_owned())), 64);
        let tail: Vec<&str> = stat_text
            .get(right + 2..)
            .unwrap_or("")
            .split_whitespace()
            .collect();
        if tail.len() < 2 || tail[0] == "Z" {
            continue;
        }
        let Ok(ppid) = tail[1].parse::<u32>() else {
            continue;
        };
        if comm.is_empty() || INTERNAL_SESSION_COMMS.contains(&comm.as_str()) {
            continue;
        }
        let mut app_id = String::new();
        for part in &parts {
            if let Some(rest) = part.strip_prefix(b"GIO_LAUNCHED_DESKTOP_FILE=") {
                let decoded = String::from_utf8_lossy(rest);
                if let Some(candidate) = Path::new(decoded.as_ref()).file_name().and_then(|n| n.to_str()) {
                    if candidate.ends_with(".desktop")
                        && !candidate.contains('/')
                        && !candidate.contains('\\')
                    {
                        app_id = clean_text(Some(&Value::String(candidate.to_owned())), 255);
                    }
                }
                break;
            }
        }
        let exe = fs::read_link(format!("/proc/{pid}/exe"))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        matched.insert(
            pid,
            ProcInfo {
                ppid,
                name: comm,
                app_id,
                exe,
            },
        );
    }

    struct RootEntry {
        pid: u32,
        name: String,
        app_id: String,
        count: u32,
    }
    let mut roots: HashMap<u32, RootEntry> = HashMap::new();
    for (&pid, proc) in &matched {
        let mut ancestor = pid;
        let mut seen = HashSet::from([pid]);
        let mut current = proc.ppid;
        while let Some(parent) = matched.get(&current) {
            if !seen.insert(current) {
                break;
            }
            let same_app = (!proc.exe.is_empty() && parent.exe == proc.exe)
                || (!proc.app_id.is_empty() && parent.app_id == proc.app_id)
                || parent.name == proc.name;
            if same_app {
                ancestor = current;
            }
            current = parent.ppid;
        }
        let target = matched.get(&ancestor).unwrap_or(proc);
        let entry = roots.entry(ancestor).or_insert_with(|| RootEntry {
            pid: ancestor,
            name: target.name.clone(),
            app_id: target.app_id.clone(),
            count: 0,
        });
        entry.count += 1;
    }

    let mut ordered: Vec<RootEntry> = roots.into_values().collect();
    ordered.sort_by(|a, b| {
        a.app_id
            .is_empty()
            .cmp(&b.app_id.is_empty())
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.pid.cmp(&b.pid))
    });
    ordered
        .into_iter()
        .take(64)
        .map(|r| {
            json!({
                "pid": r.pid,
                "name": r.name,
                "app_id": r.app_id,
                "count": r.count,
            })
        })
        .collect()
}

pub fn info(session: &str, auth: bool, details: bool) -> Result<Value> {
    let saved = descriptor(session)?;
    let started = json_stringified_field(saved.get("started"));
    let listen = saved["connection"]["listen"].as_str().unwrap_or("");
    let port: u16 = listen
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse().ok())
        .ok_or_else(|| anyhow!("Invalid session port"))?;
    let mut result = Map::new();
    result.insert("name".into(), Value::String(session.to_owned()));
    result.insert("pid".into(), saved["pid"].clone());
    result.insert("started".into(), Value::String(started.clone()));
    result.insert("port".into(), json!(port));

    if auth {
        let token_file = saved["connection"]["token_file"]
            .as_str()
            .ok_or_else(|| anyhow!("Session descriptor missing token_file"))?;
        let token_bytes = secure_read(Path::new(token_file), 4096)?;
        let token = String::from_utf8(token_bytes)?.trim().to_owned();
        if !(16..=4096).contains(&token.len()) || token.chars().any(char::is_whitespace) {
            bail!("Invalid authentication token");
        }
        result.insert("token".into(), Value::String(token));
    }

    if details {
        if let Some(uptime) = session_uptime_seconds(&started) {
            result.insert("uptime_seconds".into(), json!(uptime));
        }
        if let Some(snapshot) = session_state_snapshot(&saved) {
            for (k, v) in snapshot {
                result.insert(k, v);
            }
        } else {
            result.insert("state_available".into(), Value::Bool(false));
            result.insert("viewer_connected".into(), Value::Null);
            result.insert("windows".into(), json!([]));
            result.insert("background_apps".into(), json!([]));
        }
        result.insert(
            "processes".into(),
            Value::Array(session_processes(session, &saved)),
        );
    }

    Ok(Value::Object(result))
}

pub fn list_sessions(details: bool) -> Vec<Value> {
    let mut result = Vec::new();
    let Ok(entries) = fs::read_dir(runtime_dir()) else {
        return result;
    };
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(name_str) = fname.to_str() else {
            continue;
        };
        let Some(session) = name_str.strip_suffix(".session.json") else {
            continue;
        };
        if let Ok(item) = info(session, false, details) {
            result.push(item);
        }
    }
    result.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap_or("")
            .cmp(b["name"].as_str().unwrap_or(""))
    });
    result
}

fn resolve_program(value: Option<&Value>) -> Result<PathBuf> {
    let program = match value {
        Some(v) => text_value(Some(v), "server binary", 4096, true)?,
        None => "waybridge".to_owned(),
    };
    which_in_path(&program, None)
        .ok_or_else(|| anyhow!("Waybridge server not found; set the installed server binary path"))
}

fn settings_args(request: &Value) -> Result<Vec<String>> {
    let mut args = Vec::new();
    for (key, low, high) in [("fps", 1i64, 120i64), ("bitrate", 1000, 200_000)] {
        if let Some(val) = request.get(key) {
            let Some(num) = val.as_i64() else {
                bail!("{key} must be {low}–{high}");
            };
            if !(low..=high).contains(&num) {
                bail!("{key} must be {low}–{high}");
            }
            args.push(format!("--{key}"));
            args.push(num.to_string());
        }
    }
    if let Some(val) = request.get("codec") {
        let codec = val
            .as_str()
            .filter(|s| matches!(*s, "auto" | "png" | "h264-nvenc" | "hevc-nvenc" | "av1-nvenc"))
            .ok_or_else(|| anyhow!("Unsupported codec"))?;
        args.push("--codec".into());
        args.push(codec.into());
    }
    if let Some(val) = request.get("gpu_input") {
        let mode = val
            .as_str()
            .filter(|s| matches!(*s, "cpu" | "cuda"))
            .ok_or_else(|| anyhow!("Invalid GPU input mode"))?;
        args.push("--gpu-input".into());
        args.push(mode.into());
    }
    if let Some(val) = request.get("hdr") {
        let Some(hdr) = val.as_bool() else {
            bail!("hdr must be a boolean");
        };
        args.push("--hdr".into());
        args.push(if hdr { "experimental-scrgb" } else { "off" }.into());
    }
    Ok(args)
}

fn config_arguments(request: &Value) -> Result<Vec<String>> {
    let Some(val) = request.get("config") else {
        return Ok(Vec::new());
    };
    let path = text_value(Some(val), "config path", 4096, true)?;
    Ok(vec!["--config".into(), path])
}

pub fn owned_log(session: &str) -> Result<fs::File> {
    let session = validate_session_name(session)?;
    let dir = runtime_dir().join("waybridge-control-center");
    if !dir.exists() {
        fs::create_dir(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    let meta = fs::symlink_metadata(&dir)?;
    if !meta.file_type().is_dir()
        || meta.uid() != unsafe { libc::getuid() }
        || meta.permissions().mode() & 0o077 != 0
    {
        bail!("Session control directory must be private and owned by this user");
    }
    let path = dir.join(format!("{session}.log"));
    let cpath = CString::new(path.as_os_str().as_bytes())?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0o600,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let file = unsafe { fs::File::from_raw_fd(fd) };
    let fmeta = file.metadata()?;
    if !fmeta.file_type().is_file()
        || fmeta.uid() != unsafe { libc::getuid() }
        || fmeta.permissions().mode() & 0o077 != 0
    {
        bail!("Invalid session log");
    }
    Ok(file)
}

pub fn recent_log(session: &str, limit: usize) -> Result<String> {
    let session = validate_session_name(session)?;
    let dir = runtime_dir().join("waybridge-control-center");
    let meta = fs::symlink_metadata(&dir)?;
    if !meta.file_type().is_dir()
        || meta.uid() != unsafe { libc::getuid() }
        || meta.permissions().mode() & 0o077 != 0
    {
        bail!("Session control directory must be private and owned by this user");
    }
    let path = dir.join(format!("{session}.log"));
    let cpath = CString::new(path.as_os_str().as_bytes())?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut file = unsafe { fs::File::from_raw_fd(fd) };
    let fmeta = file.metadata()?;
    if !fmeta.file_type().is_file()
        || fmeta.uid() != unsafe { libc::getuid() }
        || fmeta.permissions().mode() & 0o077 != 0
    {
        bail!("Invalid session log");
    }
    let offset = fmeta.len().saturating_sub(limit as u64);
    file.seek(SeekFrom::Start(offset))?;
    let mut data = Vec::new();
    file.take(limit as u64).read_to_end(&mut data)?;
    let slice = if offset > 0 {
        if let Some(pos) = data.iter().position(|&b| b == b'\n') {
            &data[pos + 1..]
        } else {
            &data[..]
        }
    } else {
        &data[..]
    };
    Ok(String::from_utf8_lossy(slice).into_owned())
}

fn is_not_found_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
}

fn random_hex_8() -> Result<String> {
    let mut buf = [0u8; 4];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| anyhow!("random generator failed"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

fn ensure_session(request: &Value) -> Result<Value> {
    let raw_session = match request.get("session") {
        Some(v) => v
            .as_str()
            .ok_or_else(|| anyhow!("Invalid session name"))?,
        None => "waybridge-0",
    };
    let mut session = validate_session_name(raw_session)?.to_owned();
    let mode = request
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    if !matches!(mode, "auto" | "attach" | "new") {
        bail!("Invalid session policy");
    }

    if mode != "new" {
        match info(&session, true, false) {
            Ok(mut existing) => {
                existing["created"] = Value::Bool(false);
                return Ok(existing);
            }
            Err(err) if is_not_found_error(&err) => {
                if mode == "attach" {
                    bail!("Requested session is not running");
                }
            }
            Err(err) => return Err(err),
        }
    } else {
        let prefix = &session[..session.len().min(48)];
        session = validate_session_name(&format!("{prefix}-{}", random_hex_8()?))?.to_owned();
    }

    let existing = list_sessions(false);
    if !existing.is_empty() {
        if mode == "auto" {
            let first = existing[0]["name"].as_str().unwrap_or("");
            let mut attached = info(first, true, false)?;
            attached["created"] = Value::Bool(false);
            return Ok(attached);
        }
        bail!("A Waybridge session already exists. Reconnect to it, or end it before creating another session.");
    }

    let binary = resolve_program(request.get("binary"))?;
    let mut port: u16 = match request.get("port") {
        None => 0,
        Some(v) => v
            .as_u64()
            .and_then(|p| u16::try_from(p).ok())
            .ok_or_else(|| anyhow!("Invalid listen port"))?,
    };
    if mode == "new" {
        port = 0;
    }
    if port == 0 {
        let free = TcpListener::bind(("127.0.0.1", 0))?;
        port = free.local_addr()?.port();
    }

    let dir = runtime_dir().join("waybridge-control-center");
    let token = dir.join(format!("{session}.token"));
    let mut args = config_arguments(request)?;
    args.extend([
        "--socket".into(),
        session.clone(),
        "--listen".into(),
        format!("127.0.0.1:{port}"),
        "--token-file".into(),
        token.to_string_lossy().into_owned(),
    ]);
    args.extend(settings_args(request)?);
    if request.get("audio") == Some(&Value::Bool(false)) {
        args.push("--no-audio".into());
    }
    if request.get("xwayland") == Some(&Value::Bool(false)) {
        args.push("--no-xwayland".into());
    }
    if request.get("udp") == Some(&Value::Bool(true)) {
        args.push("--udp-listen".into());
        args.push(format!("0.0.0.0:{port}"));
    }

    // Validate configuration once using the exact launch argv.
    let report = Command::new(&binary)
        .args(&args)
        .arg("--print-config")
        .output()
        .context("running compositor --print-config")?;
    if !report.status.success() {
        let stderr = String::from_utf8_lossy(&report.stderr);
        let tail = stderr.trim();
        let tail = if tail.len() > 1536 {
            &tail[tail.len() - 1536..]
        } else {
            tail
        };
        bail!("Invalid session configuration: {tail}");
    }
    let mut configuration: Value = serde_json::from_slice(&report.stdout)?;
    if let Some(vals) = configuration.get_mut("values").and_then(Value::as_object_mut) {
        vals.remove("service");
    }
    if let Some(srcs) = configuration.get_mut("sources").and_then(Value::as_object_mut) {
        srcs.retain(|k, _| !k.starts_with("service."));
        for field in ["fps", "bitrate", "codec", "gpu_input", "hdr"] {
            if request.get(field).is_some() {
                srcs.insert(format!("session.{field}"), json!({"kind": "client_request"}));
            }
        }
        for field in ["socket", "listen"] {
            srcs.insert(
                format!("session.{field}"),
                json!({"kind": "session_manager"}),
            );
        }
    }
    configuration["scope"] = json!("session_startup_request");
    configuration["persisted"] = json!(false);

    let check = Command::new(&binary)
        .args(&args)
        .arg("--check-session")
        .output()
        .context("running compositor --check-session")?;
    if !check.status.success() {
        let stderr = String::from_utf8_lossy(&check.stderr);
        let tail = stderr.trim();
        let tail = if tail.len() > 1536 {
            &tail[tail.len() - 1536..]
        } else {
            tail
        };
        bail!("Cannot check session availability: {tail}");
    }
    let availability: Value = serde_json::from_slice(&check.stdout)?;
    if availability.get("available") != Some(&Value::Bool(true)) {
        let msg = availability
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Cannot create a new Waybridge session");
        bail!("{msg}");
    }

    let log_file = owned_log(&session)?;
    let log_err = log_file.try_clone()?;
    let mut cmd = Command::new(&binary);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut process = cmd.spawn().context("spawning waybridge compositor")?;
    let child_pid = process.id();

    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        if process.try_wait()?.is_some() {
            bail!(
                "Server startup failed; see {}",
                dir.join(format!("{session}.log")).display()
            );
        }
        match info(&session, true, false) {
            Ok(mut result) => {
                if result["pid"].as_u64() != Some(child_pid as u64) {
                    bail!("Another process owns the requested session");
                }
                result["created"] = Value::Bool(true);
                result["configuration"] = configuration;
                return Ok(result);
            }
            Err(err) if is_not_found_error(&err) => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => {
                let _ = process.kill();
                let _ = process.wait();
                return Err(err);
            }
        }
    }

    unsafe {
        libc::kill(child_pid as libc::pid_t, libc::SIGTERM);
    }
    let wait_end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_end {
        if process.try_wait()?.is_some() {
            bail!("Server did not become ready");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = process.kill();
    let _ = process.wait();
    bail!("Server did not become ready");
}

fn end_session(request: &Value, saved: &Value) -> Result<Value> {
    let pid = saved["pid"]
        .as_u64()
        .and_then(|p| u32::try_from(p).ok())
        .ok_or_else(|| anyhow!("Missing session PID"))?;
    let started = json_stringified_field(saved.get("started"));

    if let Some(expected_pid) = request.get("expected_pid") {
        let exp_started = request
            .get("expected_started")
            .and_then(Value::as_str)
            .unwrap_or("");
        if expected_pid.as_u64() != Some(pid as u64) || started != exp_started {
            bail!("Selected Waybridge session was replaced");
        }
    }

    let pidfd = unsafe {
        libc::syscall(
            libc::SYS_pidfd_open,
            pid as libc::c_long,
            0 as libc::c_ulong,
        ) as libc::c_int
    };
    if pidfd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let res = (|| -> Result<()> {
        if identity(pid)? != started {
            bail!("Server process identity changed");
        }
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd as libc::c_long,
                libc::SIGTERM as libc::c_long,
                std::ptr::null::<libc::c_void>(),
                0 as libc::c_ulong,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    })();
    unsafe {
        libc::close(pidfd);
    }
    res?;
    Ok(json!({"stopping": true}))
}

fn launcher_app_icons(request: &Value) -> Result<Value> {
    let Some(ids_arr) = request.get("apps").and_then(Value::as_array) else {
        bail!("Expected at most 24 application IDs");
    };
    if ids_arr.len() > 24 {
        bail!("Expected at most 24 application IDs");
    }
    let mut ids = Vec::with_capacity(ids_arr.len());
    let mut distinct = HashSet::new();
    for item in ids_arr {
        let app_id = text_value(Some(item), "application ID", 1024, true)?;
        if app_id.len() > 1024
            || !app_id.ends_with(".desktop")
            || app_id.contains('/')
            || app_id.contains('\\')
            || app_id
                .chars()
                .any(|c| (c as u32) < 32 || (127..=159).contains(&(c as u32)))
        {
            bail!("Invalid desktop application ID");
        }
        if !distinct.insert(app_id.clone()) {
            bail!("Application IDs in a batch must be distinct");
        }
        ids.push(app_id);
    }
    if ids.is_empty() {
        return Ok(json!({"icons": {}, "omitted": []}));
    }

    let env: HashMap<String, String> = std::env::vars().collect();
    let catalog: HashMap<String, String> = app_catalog(&env)
        .into_iter()
        .map(|a| (a.id, a.icon))
        .collect();
    let mut selections = Map::new();
    for app_id in ids {
        let icon = catalog.get(&app_id).and_then(|ic| {
            if ic.is_empty()
                || ic.len() > 4096
                || ic
                    .chars()
                    .any(|c| (c as u32) < 32 || (127..=159).contains(&(c as u32)))
            {
                None
            } else {
                Some(Value::String(ic.clone()))
            }
        });
        selections.insert(app_id, icon.unwrap_or(Value::Null));
    }

    let binary = resolve_program(request.get("binary"))?;
    let payload = serde_json::to_vec(&Value::Object(selections))?;
    let mut child = Command::new(&binary)
        .arg("--resolve-app-icons")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| anyhow!("Application icon resolver unavailable"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&payload);
    }
    let output = child
        .wait_with_output()
        .map_err(|_| anyhow!("Application icon resolver unavailable"))?;
    if !output.status.success() {
        bail!("Application icon resolver unavailable");
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|_| anyhow!("Application icon resolver unavailable"))
}

fn local_application_context() -> Result<(Value, Value)> {
    let sessions = list_sessions(false);
    if sessions.len() > 1 {
        bail!("Application settings need a single active Waybridge session");
    }
    let session = sessions.first().cloned();
    let saved = match &session {
        Some(s) => {
            let sname = s["name"].as_str().unwrap_or("");
            let desc = descriptor(sname)?;
            if desc["pid"] != s["pid"]
                || json_stringified_field(desc.get("started"))
                    != json_stringified_field(s.get("started"))
            {
                bail!("The Waybridge session changed. Refresh the application catalog.");
            }
            desc
        }
        None => json!({}),
    };
    let env = session_environment(&saved);
    let home = env
        .get("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let config_home = xdg_directory("XDG_CONFIG_HOME", home.join(".config"), &env);
    Ok((
        saved,
        json!({
            "session": session,
            "config_home": config_home.to_string_lossy(),
        }),
    ))
}

fn local_validate_portal(request: &Value) -> Result<Value> {
    let draft = text_value(request.get("draft"), "draft", 32768, false)?;
    let parsed = DesktopConfig::parse_str(&draft)?;
    let Some((_, entries)) = parsed.sections.iter().find(|(sec, _)| sec == "preferred") else {
        bail!("Portal preferences require a [preferred] section");
    };
    for (key, backends) in entries {
        if key != "default" && !key.starts_with("org.freedesktop.impl.portal.") {
            bail!("Use default or an org.freedesktop.impl.portal interface name");
        }
        for name in backends.strip_suffix(';').unwrap_or(backends).split(';') {
            let n = name.trim();
            let ok = n == "*"
                || (!n.is_empty()
                    && n.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')
                    }));
            if !ok {
                bail!("Use semicolon-separated Portal backend identifiers");
            }
        }
    }
    Ok(json!({"valid": true}))
}

pub fn dispatch(request: &Value) -> Result<Value> {
    let operation = request
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or("");
    match operation {
        "hello" => Ok(json!({
            "version": 1,
            "platform": "linux",
            "features": [
                "sessions",
                "launch",
                "applications",
                "launch-plan",
                "desktop-overrides",
                "application_edit"
            ]
        })),
        "list" => Ok(Value::Array(list_sessions(
            request.get("details") == Some(&Value::Bool(true)),
        ))),
        "ensure" => ensure_session(request),
        "app_icons" => launcher_app_icons(request),
        "applications" => {
            let env: HashMap<String, String> = std::env::vars().collect();
            Ok(Value::Array(
                app_catalog(&env).iter().map(public_application).collect(),
            ))
        }
        "application_details" => {
            let (saved, env) = resolve_application_context(request)?;
            let app_id = text_value(request.get("app"), "app", 1024, true)?;
            build_application_details(&app_id, &saved, &env)
        }
        "preview_application_edit" => apply_application_edit(request, false),
        "save_application_edit" => apply_application_edit(request, true),
        "local-override-catalog" => {
            let (saved, context) = local_application_context()?;
            let env = session_environment(&saved);
            let apps: Vec<Value> = app_catalog(&env).iter().map(public_application).collect();
            Ok(json!({"context": context, "apps": apps}))
        }
        "local-preview-override" => {
            let draft_text = text_value(request.get("draft"), "draft", 32768, false)?;
            let draft = validate_override(&parse_toml_object(&draft_text)?)?;
            let app = text_value(request.get("app"), "app", 1024, true)?;
            let (saved, context) = local_application_context()?;
            if request.get("context") != Some(&context) {
                bail!("The application environment changed. Refresh the application catalog.");
            }
            let (primary, _, _) = launch_plan(&json!({"app": app}), &saved, Some(&draft), None)?;
            let mut actions = BTreeMap::new();
            if let Some(act_obj) = draft.get("actions").and_then(Value::as_object) {
                for action in act_obj.keys() {
                    let (act_plan, _, _) = launch_plan(
                        &json!({"app": app, "action": action}),
                        &saved,
                        Some(&draft),
                        None,
                    )?;
                    actions.insert(action.clone(), act_plan);
                }
            }
            Ok(json!({"default": primary, "actions": actions}))
        }
        "local-session-log" => {
            let session = request
                .get("session")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Invalid session name"))?;
            Ok(json!({"log": recent_log(session, 16_384)?}))
        }
        "local-validate-portal" => local_validate_portal(request),
        "info" | "launch" | "launch-plan" | "end" => {
            let raw_session = match request.get("session") {
                Some(v) => v
                    .as_str()
                    .ok_or_else(|| anyhow!("Invalid session name"))?,
                None => "waybridge-0",
            };
            let session = validate_session_name(raw_session)?;
            let saved = descriptor(session)?;
            match operation {
                "info" => info(
                    session,
                    false,
                    request.get("details") == Some(&Value::Bool(true)),
                ),
                "launch" | "launch-plan" => {
                    launch_application(request, &saved, session, operation == "launch-plan")
                }
                "end" => end_session(request, &saved),
                _ => unreachable!(),
            }
        }
        _ => bail!("Unknown operation"),
    }
}

/// JSON-lines stdin/stdout session control loop (`waybridge-service control`).
pub fn run_stdio() -> Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = io::BufReader::new(stdin.lock());
    let mut out = stdout.lock();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        let mut request_id = Value::Null;
        let reply = match (|| -> Result<Value> {
            if buf.len() > 65536 || !buf.ends_with(b"\n") {
                bail!("Control request exceeds limit");
            }
            let request: Value = serde_json::from_slice(&buf)?;
            if !request.is_object() {
                bail!("Control request must be an object");
            }
            request_id = request.get("id").cloned().unwrap_or(Value::Null);
            dispatch(&request)
        })() {
            Ok(result) => json!({"id": request_id, "ok": true, "result": result}),
            Err(err) => {
                let mut msg = err.to_string();
                if msg.len() > 2048 {
                    let mut end = 2048;
                    while end > 0 && !msg.is_char_boundary(end) {
                        end -= 1;
                    }
                    msg.truncate(end);
                }
                json!({"id": request_id, "ok": false, "error": msg})
            }
        };
        serde_json::to_writer(&mut out, &reply)?;
        out.write_all(b"\n")?;
        out.flush()?;
    }
    Ok(())
}
