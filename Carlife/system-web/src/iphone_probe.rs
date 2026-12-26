use crate::{State, diagnostics::read_bounded, helper, unavailable};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::Duration,
};

const LOG_LIMIT: usize = 64 * 1024;
pub(crate) const USB_ACTIONS: &[&str] = &["lsusb", "audio-list", "tone"];

fn optional<T>(path: &Path, result: io::Result<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            unavailable(&format!("read {}", path.display()), error);
            None
        }
    }
}

fn read_text(path: &Path, limit: usize) -> Option<String> {
    let (bytes, truncated) = optional(path, read_bounded(path, limit))?;
    let mut text = String::from_utf8_lossy(&bytes).trim().to_owned();
    if truncated {
        text.push('…');
    }
    Some(text)
}

fn usb_role() -> Option<String> {
    let dir = Path::new("/sys/class/usb_role");
    for entry in optional(dir, fs::read_dir(dir))? {
        let path = optional(dir, entry)?.path().join("role");
        if let Some(role) = read_text(&path, 64) {
            return Some(role);
        }
    }
    None
}

fn write_mode(dir: &Path, mode: &str) -> io::Result<()> {
    // Serialized by the system action lock. Sync the rename before replying to the phone.
    let tmp = dir.join(".usb-mode.tmp");
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    writeln!(file, "{mode}")?;
    file.sync_all()?;
    fs::rename(tmp, dir.join("usb-mode"))?;
    File::open(dir)?.sync_all()
}

fn probe_available(state: &State) -> bool {
    state.config.iphone_probe_helper.is_file() && state.config.usb_probe_helper.is_file()
}

fn iphone_mode(state: &State) -> bool {
    state.config.runtime.join("iphone-mode").is_file()
}

pub(crate) fn usb_mode_status(state: &State) -> Value {
    let persist_ready = state.config.runtime.join("persist-ready").is_file();
    let current = if iphone_mode(state) { "iphone" } else { "aoa" };
    let saved = if persist_ready && read_text(&state.config.persist_dir.join("usb-mode"), 32).as_deref() == Some("iphone") {
        "iphone"
    } else {
        "aoa"
    };
    let cached_channel = if persist_ready {
        read_text(&state.config.persist_dir.join("carlife-channel"), 64).filter(|s| !s.is_empty())
    } else {
        None
    };
    json!({
        "available": probe_available(state),
        "persist_ready": persist_ready,
        "current_mode": current,
        "saved_mode": saved,
        "requires_reboot": current != saved,
        "cached_channel": cached_channel,
    })
}

pub(crate) fn set_usb_mode(state: &State, body: &Value) -> Result<Value, (u16, String)> {
    let mode = match body.get("mode").and_then(Value::as_str) {
        Some(mode @ ("aoa" | "iphone")) => mode,
        _ => return Err((400, "mode must be aoa or iphone".into())),
    };
    if !state.config.runtime.join("persist-ready").is_file() {
        return Err((503, "persistent storage is not ready".into()));
    }
    if mode == "iphone" && !probe_available(state) {
        return Err((503, "iPhone probe tools are not installed".into()));
    }
    write_mode(&state.config.persist_dir, mode).map_err(|error| (503, unavailable("save USB mode", error)))?;
    Ok(usb_mode_status(state))
}

pub(crate) fn status(state: &State) -> Value {
    let mut value = usb_mode_status(state);
    if !iphone_mode(state) {
        return value;
    }
    let runtime = &state.config.runtime;
    let gadget = Path::new("/sys/class/iphone/probe");
    let link = gadget.join("iap2_devnode");
    value["role"] = json!(usb_role());
    value["gadget_status"] = json!(read_text(&gadget.join("status"), 64));
    value["iap2_devnode"] = json!(optional(&link, fs::read_link(&link)).and_then(|target| {
        target
            .file_name()
            .map(|name| format!("/dev/{}", name.to_string_lossy()))
    }));
    value["asound_cards"] = json!(read_text(Path::new("/proc/asound/cards"), 4096));
    // p2l-log-run already rotates the USB service log and includes it in the diagnostic archive.
    value["log_tail"] = json!(read_text(&runtime.join("logs/adb.log"), LOG_LIMIT));
    value
}

pub(crate) fn usb(state: &State, body: &Value) -> Result<Value, (u16, String)> {
    let action = body
        .get("action")
        .and_then(Value::as_str)
        .filter(|action| USB_ACTIONS.contains(action))
        .ok_or_else(|| (400, "action must be lsusb, audio-list, or tone".to_string()))?;
    if !iphone_mode(state) {
        return Err((409, "reboot into iPhone mode before running USB probes".into()));
    }
    let timeout = Duration::from_secs(if action == "tone" { 10 } else { 4 });
    let result = helper::command(&state.config.usb_probe_helper, &[action], timeout, LOG_LIMIT);
    let output = match &result {
        Ok(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        Err(error) => unavailable(&format!("USB probe {action}"), error),
    };
    // Retain the last result of each operation so a tone test cannot erase the descriptors.
    let path = state
        .config
        .runtime
        .join(format!("iphone-probe-{action}.log"));
    fs::write(&path, &output).map_err(|error| (503, unavailable(&format!("save {}", path.display()), error)))?;
    if result.is_err() {
        return Err((503, output));
    }
    Ok(json!({"ok": true, "action": action, "output": output}))
}
