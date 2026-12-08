//! Native dynamic-loaded GIO launcher (`libgio-2.0.so.0`) executed in an isolated child process.
//!
//! Runs via the hidden `waybridge-service gio-launch` subcommand so session environment,
//! working directory, setsid isolation, activation token GType subclassing, and timeout
//! enforcement never leak into the long-lived service process.

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    ffi::{c_char, c_int, c_uint, c_ulong, c_void, CStr, CString},
    io::Read,
    ptr,
    sync::OnceLock,
};

#[derive(Deserialize)]
struct GioWork {
    entry: String,
    desktop_id: String,
    #[serde(default)]
    activation_token: Option<String>,
    #[serde(default)]
    pid_fd: Option<c_int>,
    #[serde(default)]
    environment_set: BTreeMap<String, String>,
    #[serde(default)]
    environment_unset: Vec<String>,
    #[serde(default)]
    dbus_action: bool,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    uris: Vec<String>,
}

#[repr(C)]
struct GError {
    domain: c_uint,
    code: c_int,
    message: *const c_char,
}

#[repr(C)]
struct GTypeQuery {
    r#type: usize,
    type_name: *const c_char,
    class_size: c_uint,
    instance_size: c_uint,
}

type GStrdupFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type GVariantLookupValueFn =
    unsafe extern "C" fn(*mut c_void, *const c_char, *const c_void) -> *mut c_void;
type GVariantGetTypeStringFn = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type GVariantGetInt32Fn = unsafe extern "C" fn(*mut c_void) -> i32;
type GVariantGetUint32Fn = unsafe extern "C" fn(*mut c_void) -> u32;
type GVariantUnrefFn = unsafe extern "C" fn(*mut c_void);

struct ActivationState {
    token: CString,
    g_strdup: GStrdupFn,
    object_class_size: usize,
}

struct LaunchedState {
    pid_fd: c_int,
    lookup: GVariantLookupValueFn,
    get_type_string: GVariantGetTypeStringFn,
    get_int32: GVariantGetInt32Fn,
    get_uint32: GVariantGetUint32Fn,
    unref: GVariantUnrefFn,
}

static ACTIVATION_STATE: OnceLock<ActivationState> = OnceLock::new();
static LAUNCHED_STATE: OnceLock<LaunchedState> = OnceLock::new();

unsafe extern "C" fn get_startup_notify_id(
    _context: *mut c_void,
    _info: *mut c_void,
    _files: *mut c_void,
) -> *mut c_void {
    let Some(state) = ACTIVATION_STATE.get() else {
        return ptr::null_mut();
    };
    (state.g_strdup)(state.token.as_ptr())
}

unsafe extern "C" fn init_activation_context_class(context_class: *mut c_void, _data: *mut c_void) {
    let Some(state) = ACTIVATION_STATE.get() else {
        return;
    };
    let slot_offset = state.object_class_size + std::mem::size_of::<*const c_void>();
    let slot = (context_class as *mut u8).add(slot_offset) as *mut *const c_void;
    *slot = get_startup_notify_id as *const c_void;
}

unsafe extern "C" fn on_launched(
    _context: *mut c_void,
    _info: *mut c_void,
    platform: *mut c_void,
    _user_data: *mut c_void,
) {
    let Some(state) = LAUNCHED_STATE.get() else {
        return;
    };
    if platform.is_null() {
        return;
    }
    let key = c"pid";
    let value = (state.lookup)(platform, key.as_ptr(), ptr::null());
    if value.is_null() {
        return;
    }
    let sig_ptr = (state.get_type_string)(value);
    let pid: Option<i64> = if !sig_ptr.is_null() {
        match CStr::from_ptr(sig_ptr).to_bytes() {
            b"i" => Some((state.get_int32)(value) as i64),
            b"u" => Some((state.get_uint32)(value) as i64),
            _ => None,
        }
    } else {
        None
    };
    (state.unref)(value);
    if let Some(pid) = pid.filter(|&p| p > 1) {
        let line = format!("{pid}\n");
        let _ = libc::write(
            state.pid_fd,
            line.as_ptr() as *const c_void,
            line.len(),
        );
    }
}

struct DynLib {
    handle: *mut c_void,
}

impl DynLib {
    fn open(candidates: &[&str]) -> Result<Self> {
        for name in candidates {
            let cname = CString::new(*name)?;
            let handle = unsafe { libc::dlopen(cname.as_ptr(), libc::RTLD_LAZY | libc::RTLD_GLOBAL) };
            if !handle.is_null() {
                return Ok(Self { handle });
            }
        }
        let err = unsafe {
            let p = libc::dlerror();
            if p.is_null() {
                "unknown dlopen error".to_owned()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        bail!("failed to load {}: {}", candidates[0], err)
    }

    unsafe fn sym<T: Copy>(&self, name: &str) -> Result<T> {
        let cname = CString::new(name)?;
        let ptr = libc::dlsym(self.handle, cname.as_ptr());
        if ptr.is_null() {
            bail!("missing symbol {name}");
        }
        Ok(std::mem::transmute_copy(&ptr))
    }
}

unsafe fn gerror_message(error: *mut GError, fallback: &str) -> String {
    if !error.is_null() && !(*error).message.is_null() {
        CStr::from_ptr((*error).message)
            .to_string_lossy()
            .into_owned()
    } else {
        fallback.to_owned()
    }
}

pub fn run_from_stdin() -> Result<()> {
    let mut input = String::new();
    std::io::stdin()
        .take(512 * 1024)
        .read_to_string(&mut input)
        .context("reading GIO launch payload")?;
    let plan: GioWork = serde_json::from_str(&input).context("parsing GIO launch payload")?;

    let gio = DynLib::open(&["libgio-2.0.so.0", "libgio-2.0.so"])?;
    let glib = DynLib::open(&["libglib-2.0.so.0", "libglib-2.0.so"])?;

    unsafe {
        let new_from_filename: unsafe extern "C" fn(*const c_char) -> *mut c_void =
            gio.sym("g_desktop_app_info_new_from_filename")?;
        let get_id: unsafe extern "C" fn(*mut c_void) -> *const c_char =
            gio.sym("g_app_info_get_id")?;
        let setenv: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) =
            gio.sym("g_app_launch_context_setenv")?;
        let unsetenv: unsafe extern "C" fn(*mut c_void, *const c_char) =
            gio.sym("g_app_launch_context_unsetenv")?;

        let entry_c = CString::new(plan.entry.as_str()).context("invalid entry path")?;
        let app = new_from_filename(entry_c.as_ptr());
        if app.is_null() {
            bail!("GIO rejected the effective Desktop Entry");
        }
        let actual_id_ptr = get_id(app);
        if actual_id_ptr.is_null()
            || CStr::from_ptr(actual_id_ptr).to_str().ok() != Some(plan.desktop_id.as_str())
        {
            bail!("GIO desktop identity differs from the original desktop ID");
        }

        let context: *mut c_void = if let Some(ref token) = plan.activation_token {
            let gobject = DynLib::open(&["libgobject-2.0.so.0", "libgobject-2.0.so"])?;
            let g_type_query: unsafe extern "C" fn(usize, *mut GTypeQuery) =
                gobject.sym("g_type_query")?;
            let g_app_launch_context_get_type: unsafe extern "C" fn() -> usize =
                gio.sym("g_app_launch_context_get_type")?;
            let g_object_get_type: unsafe extern "C" fn() -> usize =
                gobject.sym("g_object_get_type")?;
            let g_strdup: GStrdupFn = glib.sym("g_strdup")?;
            let register: unsafe extern "C" fn(
                usize,
                *const c_char,
                c_uint,
                *const c_void,
                c_uint,
                *const c_void,
                c_uint,
            ) -> usize = gobject.sym("g_type_register_static_simple")?;
            let g_object_new: unsafe extern "C" fn(usize, *const c_void) -> *mut c_void =
                gobject.sym("g_object_new")?;

            let parent = g_app_launch_context_get_type();
            let mut parent_info = GTypeQuery {
                r#type: 0,
                type_name: ptr::null(),
                class_size: 0,
                instance_size: 0,
            };
            let mut object_info = GTypeQuery {
                r#type: 0,
                type_name: ptr::null(),
                class_size: 0,
                instance_size: 0,
            };
            g_type_query(parent, &mut parent_info);
            g_type_query(g_object_get_type(), &mut object_info);

            let _ = ACTIVATION_STATE.set(ActivationState {
                token: CString::new(token.as_str()).context("invalid activation token")?,
                g_strdup,
                object_class_size: object_info.class_size as usize,
            });
            let derived = register(
                parent,
                c"WaybridgeActivationLaunchContext".as_ptr(),
                parent_info.class_size,
                init_activation_context_class as *const c_void,
                parent_info.instance_size,
                ptr::null(),
                0,
            );
            g_object_new(derived, ptr::null())
        } else {
            let new_context: unsafe extern "C" fn() -> *mut c_void =
                gio.sym("g_app_launch_context_new")?;
            new_context()
        };
        if context.is_null() {
            bail!("failed to create GAppLaunchContext");
        }

        if let Some(pid_fd) = plan.pid_fd {
            let gobject = DynLib::open(&["libgobject-2.0.so.0", "libgobject-2.0.so"])?;
            let _ = LAUNCHED_STATE.set(LaunchedState {
                pid_fd,
                lookup: glib.sym("g_variant_lookup_value")?,
                get_type_string: glib.sym("g_variant_get_type_string")?,
                get_int32: glib.sym("g_variant_get_int32")?,
                get_uint32: glib.sym("g_variant_get_uint32")?,
                unref: glib.sym("g_variant_unref")?,
            });
            let connect: unsafe extern "C" fn(
                *mut c_void,
                *const c_char,
                *const c_void,
                *mut c_void,
                *const c_void,
                c_uint,
            ) -> c_ulong = gobject.sym("g_signal_connect_data")?;
            connect(
                context,
                c"launched".as_ptr(),
                on_launched as *const c_void,
                ptr::null_mut(),
                ptr::null(),
                0,
            );
        }

        for (key, value) in &plan.environment_set {
            let k = CString::new(key.as_str())?;
            let v = CString::new(value.as_str())?;
            setenv(context, k.as_ptr(), v.as_ptr());
        }
        for key in &plan.environment_unset {
            let k = CString::new(key.as_str())?;
            unsetenv(context, k.as_ptr());
        }

        let mut error: *mut GError = ptr::null_mut();
        if plan.dbus_action {
            let action = plan
                .action
                .as_deref()
                .ok_or_else(|| anyhow!("missing action for dbus_action"))?;
            let action_c = CString::new(action)?;
            let launch_action: unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) =
                gio.sym("g_desktop_app_info_launch_action")?;
            launch_action(app, action_c.as_ptr(), context);

            let bus_get_sync: unsafe extern "C" fn(
                c_int,
                *mut c_void,
                *mut *mut GError,
            ) -> *mut c_void = gio.sym("g_bus_get_sync")?;
            let connection = bus_get_sync(2, ptr::null_mut(), &mut error);
            if !connection.is_null() {
                let flush: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut *mut GError) -> c_int =
                    gio.sym("g_dbus_connection_flush_sync")?;
                if flush(connection, ptr::null_mut(), &mut error) == 0 {
                    bail!("{}", gerror_message(error, "D-Bus flush failed"));
                }
            } else if !error.is_null() {
                bail!("{}", gerror_message(error, "D-Bus connection failed"));
            }
        } else {
            let g_list_append: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                glib.sym("g_list_append")?;
            let launch_uris: unsafe extern "C" fn(
                *mut c_void,
                *mut c_void,
                *mut c_void,
                *mut *mut GError,
            ) -> c_int = gio.sym("g_app_info_launch_uris")?;
            let c_uris: Vec<CString> = plan
                .uris
                .iter()
                .map(|u| CString::new(u.as_str()))
                .collect::<std::result::Result<_, _>>()?;
            let mut list: *mut c_void = ptr::null_mut();
            for u in &c_uris {
                list = g_list_append(list, u.as_ptr() as *mut c_void);
            }
            if launch_uris(app, list, context, &mut error) == 0 {
                bail!("{}", gerror_message(error, "GIO launch failed"));
            }
        }
    }
    Ok(())
}
