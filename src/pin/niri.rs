//! Minimal client for niri's IPC socket, used to drive the pin windows.
//!
//! Every call opens a fresh connection and performs exactly one request.
//! Callers poll from the GTK main thread, so all socket operations are
//! bounded by [`IPC_TIMEOUT`]: a stopped compositor makes a call fail
//! instead of freezing the UI.

use std::env;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde_json::{Value, json};

use crate::pin::geometry::{self, Rect};

/// Maximum time a single socket operation may block. Kept well below a
/// frame budget so polling never stalls the UI for long.
const IPC_TIMEOUT: Duration = Duration::from_millis(50);
/// Bounds niri accepts for a fixed window size.
const MIN_RESIZE: i32 = 1;
const MAX_RESIZE: i32 = u16::MAX as i32;

/// Sends one JSON request and returns niri's reply.
///
/// Returns `None` when niri is unreachable, does not answer in time, or the
/// reply is not valid JSON.
pub fn request(request: Value) -> Option<Value> {
    let socket = env::var_os("NIRI_SOCKET")?;
    let mut stream = UnixStream::connect(socket).ok()?;
    stream.set_read_timeout(Some(IPC_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(IPC_TIMEOUT)).ok()?;
    let mut line = serde_json::to_vec(&request).ok()?;
    line.push(b'\n');
    stream.write_all(&line).ok()?;
    let mut reply = String::new();
    let read = BufReader::new(stream).read_line(&mut reply).ok()?;
    if read == 0 {
        return None;
    }
    serde_json::from_str(&reply).ok()
}

/// Runs a niri action and reports whether the compositor accepted it.
pub fn action(action: Value) -> bool {
    request(json!({ "Action": action })).is_some_and(|reply| reply.get("Ok").is_some())
}

/// All windows niri currently knows about.
pub fn windows() -> Vec<Value> {
    let Some(reply) = request(json!("Windows")) else {
        return Vec::new();
    };
    reply
        .get("Ok")
        .and_then(|ok| ok.get("Windows"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// Logical rectangle of the focused output.
pub fn focused_output() -> Option<Value> {
    request(json!("FocusedOutput"))?
        .get("Ok")?
        .get("FocusedOutput")?
        .get("logical")
        .cloned()
}

/// Logical rectangles of all outputs.
pub fn outputs() -> Vec<Value> {
    let Some(reply) = request(json!("Outputs")) else {
        return Vec::new();
    };
    let Some(outputs) = reply
        .get("Ok")
        .and_then(|ok| ok.get("Outputs"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    outputs
        .values()
        .filter_map(|output| output.get("logical").cloned())
        .collect()
}

/// The niri window id of this process' window whose title starts with
/// `title`.
///
/// Titles change while the pin is used (for example on save), so matching a
/// prefix is more robust than an exact comparison.
pub fn find_window(title: &str) -> Option<u64> {
    let pid = u64::from(std::process::id());
    windows()
        .into_iter()
        .find(|window| {
            let same_process = window.get("pid").and_then(Value::as_u64) == Some(pid);
            let same_title = window
                .get("title")
                .and_then(Value::as_str)
                .is_some_and(|window_title| window_title.starts_with(title));
            same_process && same_title
        })
        .and_then(|window| window.get("id").and_then(Value::as_u64))
}

/// Asks niri to resize a window, keeping its top-left corner in place.
///
/// Wayland clients cannot resize their own mapped toplevel, so the pin asks
/// the compositor to do it.
pub fn resize(id: u64, width: i32, height: i32) -> bool {
    let width = width.clamp(MIN_RESIZE, MAX_RESIZE);
    let height = height.clamp(MIN_RESIZE, MAX_RESIZE);
    let width_ok = action(json!({
        "SetWindowWidth": { "id": id, "change": { "SetFixed": width } }
    }));
    let height_ok = action(json!({
        "SetWindowHeight": { "id": id, "change": { "SetFixed": height } }
    }));
    width_ok && height_ok
}

/// Parks the toolbar window under (or above) the pin window.
///
/// Geometry comes from niri's window layout and output rectangles; the move
/// is sent as an `AdjustFixed` delta from the toolbar's current position, so
/// a concurrent user move is not fought with absolute coordinates. Returns
/// `false` when the layout is not known yet or the windows sit on different
/// outputs, in which case the caller should simply retry later.
pub fn place_toolbar(pin_id: u64, bar_id: u64) -> bool {
    let windows = windows();
    let Some(pin) = window_rect(&windows, pin_id) else {
        return false;
    };
    let Some(bar) = window_rect(&windows, bar_id) else {
        return false;
    };
    // Either window can still be opening, with no usable geometry yet.
    if pin.width < 1 || pin.height < 1 || bar.width < 2 || bar.height < 2 {
        return false;
    }
    let outputs: Vec<Rect> = outputs().iter().filter_map(logical_rect).collect();
    let pin_output = geometry::output_containing(pin, &outputs);
    let bar_output = outputs
        .iter()
        .copied()
        .find(|output| output.contains(bar.x, bar.y));
    // Never drag the toolbar across outputs: the delta would be wrong.
    if let (Some(pin_output), Some(bar_output)) = (pin_output, bar_output)
        && pin_output != bar_output
    {
        return false;
    }
    // A pin dragged mostly off-screen has no output holding its centre; park
    // the toolbar relative to a generous virtual output instead of freezing.
    let output = pin_output.unwrap_or(Rect::new(0, 0, 4000, 4000));
    let (x, y) = geometry::toolbar_position(pin, bar.width, bar.height, Some(output));
    if (x, y) == (bar.x, bar.y) {
        return true;
    }
    action(json!({
        "MoveFloatingWindow": {
            "id": bar_id,
            "x": { "AdjustFixed": x - bar.x },
            "y": { "AdjustFixed": y - bar.y },
        }
    }))
}

/// Position and size of a window from its niri layout.
fn window_rect(windows: &[Value], id: u64) -> Option<Rect> {
    windows
        .iter()
        .find(|window| window.get("id").and_then(Value::as_u64) == Some(id))
        .and_then(|window| window.get("layout"))
        .and_then(layout_rect)
}

fn layout_rect(layout: &Value) -> Option<Rect> {
    let position = layout.get("tile_pos_in_workspace_view")?.as_array()?;
    let size = layout.get("window_size")?.as_array()?;
    Some(Rect::new(
        rounded(position.first()?)?,
        rounded(position.get(1)?)?,
        rounded(size.first()?)?,
        rounded(size.get(1)?)?,
    ))
}

/// Position and size from an output's logical rectangle.
fn logical_rect(logical: &Value) -> Option<Rect> {
    Some(Rect::new(
        rounded(logical.get("x")?)?,
        rounded(logical.get("y")?)?,
        rounded(logical.get("width")?)?,
        rounded(logical.get("height")?)?,
    ))
}

fn rounded(value: &Value) -> Option<i32> {
    let number = value.as_f64().filter(|number| number.is_finite())?;
    Some(number.round() as i32)
}
