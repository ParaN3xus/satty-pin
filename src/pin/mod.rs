//! Frameless image pin: the image window plus its toolbars in a second window.
//!
//! A pin is a small copy of the editor that stays on the desktop. Wayland
//! clients cannot resize or move their own toplevel, so every size change goes
//! through niri's IPC socket and the toolbar window is kept parked next to the
//! pin by the compositor.
//!
//! Two modes:
//!
//! * view (the default) - a transparent input layer covers the image and the
//!   toolbar window is hidden. A drag moves the pin once the pointer travelled
//!   past the drag threshold, a double click closes it, the wheel resizes it
//!   and with Ctrl held changes its opacity, Ctrl+C/S/Z reach the board. The
//!   editor below gets no input at all.
//! * editing - the input layer is hidden so the editor receives pointer and
//!   keyboard input, and the toolbar window is shown. Escape or Space leaves
//!   the mode, but never while a tool edits text, whose keyboard input must
//!   stay untouched. A double click on the bare background with the pointer
//!   tool closes the pin, like it does in view mode.
//!
//! The layout follows niri's event stream: a thread reads the stream off the
//! compositor socket and only marks the layout dirty, the placement itself runs
//! on the GTK main loop at most once per [`COALESCE_INTERVAL`]. Nothing is
//! polled and no compositor request is made while the desktop is quiet.

mod geometry;
mod niri;

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use relm4::Sender;
use relm4::gtk::gdk;
use relm4::gtk::gdk::prelude::ToplevelExt as _;
use relm4::gtk::glib::{self, ControlFlow, Propagation};
use relm4::gtk::prelude::*;
use relm4::gtk::{self};

use crate::app::AppInput;
use crate::pin::geometry::Rect;
use crate::ui::toolbars::ToolbarEvent;

/// Title of the toolbar window, also the prefix niri is matched with.
const TOOLBAR_TITLE: &str = "Pinned toolbar";
/// CSS class of the toolbar window.
const TOOLBAR_CLASS: &str = "pin-root";
/// Window resizes are coalesced on this interval, which keeps a scroll, a pinch
/// or a burst of compositor events to at most one round trip per frame.
const COALESCE_INTERVAL: Duration = Duration::from_millis(16);
/// Width change per scroll unit.
const SCROLL_ZOOM: f64 = 0.05;
const TOUCHPAD_ZOOM: f64 = 0.0015;
const TOUCHPAD_OPACITY: f64 = 0.002;
/// Opacity change per scroll unit while Ctrl is held.
const OPACITY_STEP: f64 = 0.05;
/// A resize is retried only this often, so a compositor that refuses it is not
/// hammered.
const MAX_RESIZE_RETRIES: u8 = 3;
const MIN_OPACITY: f64 = 0.0;
const MAX_OPACITY: f64 = 1.0;
/// Pause before reconnecting to a niri event stream that ended.
const STREAM_RETRY: Duration = Duration::from_millis(500);
/// The stream is read with a timeout so the thread notices a shutdown.
const STREAM_TIMEOUT: Duration = Duration::from_millis(500);
/// Fallback drag threshold in case the settings cannot be read.
const DEFAULT_DRAG_THRESHOLD: f64 = 8.0;

/// The editor's minimum size is meant for the editor; a pin has to shrink much
/// further. The toolbar window carries no background of its own, only the
/// toolbars inside it are visible.
const PIN_CSS: &str = "
.root,
.pin-root {
    min-width: 1px;
    min-height: 1px;
}

.pin-root {
    background-color: transparent;
}
";

/// State shared with the signal handlers.
///
/// No widget is kept here: handlers hold this state strongly and the windows
/// weakly, so no reference cycle can form. The timers stop as soon as
/// [`PinState::closed`] is set, which makes removing their sources unnecessary.
struct PinState {
    sender: Sender<AppInput>,
    /// width divided by height of the image
    aspect: f64,
    /// logical size of the window the user or the compositor went with
    size: Cell<(i32, i32)>,
    /// last size the window had, to tell our own resizes from manual ones
    observed: Cell<(i32, i32)>,
    observed_at: Cell<Instant>,
    resized_at: Cell<Instant>,
    opacity: Cell<f64>,
    editing: Cell<bool>,
    /// a tool is editing text, so its keyboard input must not be intercepted
    tool_editing: Cell<bool>,
    background: Cell<bool>,
    pointer: Cell<Option<(f64, f64)>>,
    /// size waiting for the next tick
    pending_resize: Cell<Option<(i32, i32)>>,
    /// last size the compositor accepted, to not repeat it
    requested: Cell<Option<(i32, i32)>>,
    resize_failures: Cell<u8>,
    /// width at the begin of a pinch
    pinch_base: Cell<f64>,
    pin_id: Cell<Option<u64>>,
    bar_id: Cell<Option<u64>>,
    /// the toolbar has to be placed again
    dirty: Cell<bool>,
    /// niri reported a layout change, set from the event stream thread
    events: Arc<AtomicBool>,
    /// tells the event stream thread that the shell is gone
    stop: Arc<AtomicBool>,
    closed: Cell<bool>,
}

impl PinState {
    fn new(image_dimensions: (i32, i32), sender: Sender<AppInput>) -> Self {
        let aspect = geometry::aspect(
            image_dimensions.0.max(0) as u32,
            image_dimensions.1.max(0) as u32,
        );
        Self {
            sender,
            aspect,
            size: Cell::new(image_dimensions),
            observed: Cell::new((0, 0)),
            observed_at: Cell::new(Instant::now()),
            resized_at: Cell::new(Instant::now()),
            opacity: Cell::new(MAX_OPACITY),
            editing: Cell::new(false),
            tool_editing: Cell::new(false),
            background: Cell::new(false),
            pointer: Cell::new(None),
            pending_resize: Cell::new(None),
            requested: Cell::new(None),
            resize_failures: Cell::new(0),
            pinch_base: Cell::new(f64::from(image_dimensions.0)),
            pin_id: Cell::new(None),
            bar_id: Cell::new(None),
            dirty: Cell::new(true),
            events: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(AtomicBool::new(false)),
            closed: Cell::new(false),
        }
    }

    /// Resizes the pin to `width` logical pixels, keeping the image aspect
    /// ratio. The request is only remembered here, the tick sends it.
    fn request_width(&self, width: f64) {
        let size = geometry::clamp_size(width, self.aspect);
        self.size.set(size);
        self.pending_resize.set(Some(size));
        self.resize_failures.set(0);
    }

    fn zoom(&self, factor: f64) {
        let (width, _) = self.size.get();
        self.request_width(f64::from(width) * factor);
    }

    /// Changes the opacity and returns the new value.
    fn adjust_opacity(&self, delta: f64) -> f64 {
        let opacity = opacity_after(self.opacity.get(), delta);
        self.opacity.set(opacity);
        opacity
    }
}

/// The pin window, its input layer and the separate toolbar window.
pub struct PinShell {
    state: Rc<PinState>,
    window: gtk::Window,
    input_layer: gtk::DrawingArea,
    toolbar_window: gtk::Window,
}

impl PinShell {
    /// Attaches a pin shell to the image window.
    ///
    /// `overlay` must be the overlay holding the editor, and `tools` and
    /// `style` must already be removed from their container: they are moved
    /// into the toolbar window here.
    pub fn new(
        window: &gtk::Window,
        overlay: &gtk::Overlay,
        tools: &impl IsA<gtk::Widget>,
        style: &impl IsA<gtk::Widget>,
        image_dimensions: (i32, i32),
        sender: Sender<AppInput>,
    ) -> Self {
        apply_css();

        let state = Rc::new(PinState::new(image_dimensions, sender));
        let toolbar_window = build_toolbar_window(tools, style);
        let input_layer = build_input_layer(overlay);

        // the pin is frameless, the toolbar is its only chrome
        window.set_decorated(false);

        let motion = gtk::EventControllerMotion::new();
        motion.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak_state = Rc::downgrade(&state);
        motion.connect_motion(move |_, x, y| {
            if let Some(state) = weak_state.upgrade() {
                state.pointer.set(Some((x, y)));
            }
        });
        window.add_controller(motion);
        install_input_controllers(&state, window, &input_layer);
        install_key_controller(&state, window, &toolbar_window, &input_layer);
        install_toolbar_key_controller(&state, window, &toolbar_window, &input_layer);
        install_close_handlers(&state, window, &toolbar_window);

        // The pin opens at the image size, capped to the focused output.
        let size = initial_size(window, image_dimensions);
        state.size.set(size);
        state.pending_resize.set(Some(size));
        window.set_default_size(size.0, size.1);

        start_layout_watcher(&state);
        start_tick(&state, window);

        Self {
            state,
            window: window.clone(),
            input_layer,
            toolbar_window,
        }
    }

    /// Switches between view and editing mode.
    pub fn toggle(&self) {
        self.set_editing(!self.state.editing.get());
    }

    /// Shows the editing layer (`true`, the editor gets the input and the
    /// toolbar is shown) or the view layer (`false`, the pin handles the input
    /// itself and the toolbar is hidden).
    pub fn set_editing(&self, editing: bool) {
        apply_editing(
            &self.state,
            &self.window,
            &self.toolbar_window,
            &self.input_layer,
            editing,
        );
    }

    /// Tells the shell that a tool edits text, so no key is taken away from it.
    pub fn set_background(&self, background: bool) {
        self.state.background.set(background);
    }

    pub fn tool_editing(&self, editing: bool) {
        self.state.tool_editing.set(editing);
    }
}

impl Drop for PinShell {
    fn drop(&mut self) {
        // stops the tick and the event stream thread, no source to remove
        close(&self.state, Some(&self.toolbar_window));
    }
}

/// Installs the pin rules at a priority above the editor's stylesheet, which
/// sets a minimum size meant for the editor only.
fn apply_css() {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let provider = gtk::CssProvider::new();
    provider.load_from_data(PIN_CSS);
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_USER + 1,
    );
}

/// Builds the window the toolbars are moved into. It belongs to the same
/// application as the pin, otherwise the compositor sees two unrelated
/// programs.
fn build_toolbar_window(
    tools: &impl IsA<gtk::Widget>,
    style: &impl IsA<gtk::Widget>,
) -> gtk::Window {
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    // the classes the editor used, so the theme applies unchanged
    content.add_css_class("outer_box");
    content.append(tools);
    content.append(style);

    let toolbar = gtk::Window::builder()
        .title(TOOLBAR_TITLE)
        .decorated(false)
        .resizable(false)
        .build();
    toolbar.add_css_class(TOOLBAR_CLASS);
    toolbar.set_application(Some(&relm4::main_application()));
    toolbar.set_child(Some(&content));
    // view mode has no toolbar, showing it is up to apply_editing
    toolbar.set_visible(false);
    toolbar
}

/// Covers the editor with a transparent input layer.
fn build_input_layer(overlay: &gtk::Overlay) -> gtk::DrawingArea {
    let layer = gtk::DrawingArea::new();
    layer.set_hexpand(true);
    layer.set_vexpand(true);
    layer.set_cursor_from_name(Some("grab"));
    // nothing is drawn, the editor below stays visible through the layer
    layer.set_draw_func(|_, _, _, _| {});
    overlay.add_overlay(&layer);
    // the layer follows the editor's size instead of defining it
    overlay.set_measure_overlay(&layer, false);
    layer
}

/// Cursor state of the press that may end up moving the window.
#[derive(Default)]
struct PressInfo {
    device: Option<gdk::Device>,
    start: (f64, f64),
    /// time of the press: the compositor expects the time of the implicit
    /// grab, not the time of the motion that started the drag
    time: u32,
}

/// Distance a press has to travel before it moves the window instead of
/// counting as a click, as configured by the user's toolkit settings.
fn drag_threshold() -> f64 {
    gtk::Settings::default()
        .map(|settings| f64::from(settings.gtk_dnd_drag_threshold()))
        .filter(|threshold| *threshold > 0.0)
        .unwrap_or(DEFAULT_DRAG_THRESHOLD)
}

/// Click, drag, wheel and pinch on the input layer.
fn install_input_controllers(state: &Rc<PinState>, window: &gtk::Window, layer: &gtk::DrawingArea) {
    // Set as soon as the pointer travelled past the drag threshold. It ends
    // the move for this press and disqualifies its double click.
    let dragging = Rc::new(Cell::new(false));
    let press = Rc::new(RefCell::new(PressInfo::default()));
    let threshold = drag_threshold();

    let click = gtk::GestureClick::new();
    click.set_button(gdk::BUTTON_PRIMARY);
    let drag = gtk::GestureDrag::new();
    drag.set_button(gdk::BUTTON_PRIMARY);
    // Grouped, both gestures see the same sequence: the click stays a double
    // click candidate while the pointer rests, the drag takes over after the
    // threshold.
    drag.group_with(&click);

    {
        let dragging = dragging.clone();
        let press = press.clone();
        let weak_window = window.downgrade();
        let weak_state = Rc::downgrade(state);
        click.connect_pressed(move |gesture, n_press, x, y| {
            if n_press > 1 {
                let was_dragging = dragging.replace(false);
                let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade())
                else {
                    return;
                };
                if !was_dragging && !state.closed.get() {
                    window.close();
                }
                return;
            }
            dragging.set(false);
            // The press owns the implicit grab that the drag hands to the
            // compositor later, so its device, position and time are kept.
            let event = gesture.current_event();
            *press.borrow_mut() = PressInfo {
                device: gesture
                    .current_event_device()
                    .or_else(|| event.as_ref().and_then(|event| event.device())),
                start: (x, y),
                time: event
                    .as_ref()
                    .map_or(gdk::CURRENT_TIME, |event| event.time()),
            };
        });
    }

    {
        let press = press.clone();
        drag.connect_drag_begin(move |gesture, x, y| {
            let event = gesture.current_event();
            let mut info = press.borrow_mut();
            info.start = (x, y);
            if let Some(event) = event {
                info.time = event.time();
                info.device = info.device.take().or_else(|| event.device());
            }
        });
    }

    {
        let dragging = dragging.clone();
        let press = press.clone();
        let weak_state = Rc::downgrade(state);
        let weak_window = window.downgrade();
        drag.connect_drag_update(move |_, offset_x, offset_y| {
            if dragging.get() || offset_x.hypot(offset_y) < threshold {
                return;
            }
            dragging.set(true);
            let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else {
                return;
            };
            if state.closed.get() {
                return;
            }
            begin_move(&window, &press.borrow());
        });
    }

    {
        let weak_state = Rc::downgrade(state);
        let weak_window = window.downgrade();
        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
        scroll.set_propagation_phase(gtk::PropagationPhase::Capture);
        scroll.connect_scroll(move |controller, _dx, dy| {
            let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else {
                return Propagation::Proceed;
            };
            if state.closed.get() || dy == 0.0 {
                return Propagation::Proceed;
            }
            if controller
                .current_event_state()
                .contains(gdk::ModifierType::CONTROL_MASK)
            {
                let unit = if controller.unit() == gdk::ScrollUnit::Wheel {
                    1.0
                } else {
                    TOUCHPAD_OPACITY / OPACITY_STEP
                };
                window.set_opacity(state.adjust_opacity(dy * unit));
            } else {
                let factor = if controller.unit() == gdk::ScrollUnit::Wheel {
                    zoom_factor(dy)
                } else {
                    (-dy * TOUCHPAD_ZOOM).exp().clamp(0.5, 2.0)
                };
                state.zoom(factor);
            }
            Propagation::Stop
        });
        window.add_controller(scroll);
    }

    {
        let weak_state = Rc::downgrade(state);
        let pinch = gtk::GestureZoom::new();
        pinch.set_propagation_phase(gtk::PropagationPhase::Capture);
        pinch.connect_begin(move |_, _| {
            if let Some(state) = weak_state.upgrade() {
                state.pinch_base.set(f64::from(state.size.get().0));
            }
        });
        let weak_state = Rc::downgrade(state);
        pinch.connect_scale_changed(move |_, scale| {
            if let Some(state) = weak_state.upgrade() {
                state.request_width(state.pinch_base.get() * scale);
            }
        });
        window.add_controller(pinch);
    }

    let background_drag = gtk::GestureDrag::new();
    background_drag.set_button(gdk::BUTTON_PRIMARY);
    background_drag.set_propagation_phase(gtk::PropagationPhase::Capture);
    let background_press = Rc::new(RefCell::new(PressInfo::default()));
    let eligible = Rc::new(Cell::new(false));
    {
        let state = Rc::downgrade(state);
        let press = background_press.clone();
        let eligible = eligible.clone();
        background_drag.connect_drag_begin(move |gesture, x, y| {
            let can_drag = state
                .upgrade()
                .is_some_and(|s| s.editing.get() && s.background.get());
            eligible.set(can_drag);
            if !can_drag {
                gesture.set_state(gtk::EventSequenceState::Denied);
                return;
            }
            *press.borrow_mut() = PressInfo {
                device: gesture.current_event_device(),
                start: (x, y),
                time: gesture
                    .current_event()
                    .map_or(gdk::CURRENT_TIME, |e| e.time()),
            };
        });
    }
    {
        let window = window.downgrade();
        background_drag.connect_drag_update(move |gesture, dx, dy| {
            if eligible.get() && dx.hypot(dy) >= threshold {
                eligible.set(false);
                gesture.set_state(gtk::EventSequenceState::Claimed);
                if let Some(window) = window.upgrade() {
                    begin_move(&window, &background_press.borrow());
                }
            }
        });
    }
    window.add_controller(background_drag);
    layer.add_controller(click);
    layer.add_controller(drag);
}

/// Moves the window, starting at the press so the window does not jump.
fn begin_move(window: &gtk::Window, press: &PressInfo) {
    let Some(surface) = window.surface() else {
        return;
    };
    let Ok(toplevel) = surface.downcast::<gdk::Toplevel>() else {
        return;
    };
    let Some(device) = press.device.clone() else {
        return;
    };
    // the drag gesture reports no button in drag-update, the press used the
    // primary one
    toplevel.begin_move(
        &device,
        gdk::BUTTON_PRIMARY as i32,
        press.start.0,
        press.start.1,
        press.time,
    );
}

/// Keyboard behaviour of the pin.
///
/// The controller sits in the capture phase on the pin window, so it sees the
/// keys before the editor does. Keys typed into the toolbar never reach this
/// window and stay untouched.
fn install_key_controller(
    state: &Rc<PinState>,
    window: &gtk::Window,
    toolbar: &gtk::Window,
    layer: &gtk::DrawingArea,
) {
    let controller = gtk::EventControllerKey::new();
    controller.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    let weak_toolbar = toolbar.downgrade();
    let weak_layer = layer.downgrade();
    controller.connect_key_pressed(move |_, key, _, modifier| {
        let (Some(state), Some(window), Some(toolbar), Some(layer)) = (
            weak_state.upgrade(),
            weak_window.upgrade(),
            weak_toolbar.upgrade(),
            weak_layer.upgrade(),
        ) else {
            return Propagation::Proceed;
        };
        if state.closed.get() {
            return Propagation::Proceed;
        }
        handle_key(&state, &window, &toolbar, &layer, key, modifier)
    });
    window.add_controller(controller);
}

fn handle_key(
    state: &PinState,
    window: &gtk::Window,
    toolbar: &gtk::Window,
    layer: &gtk::DrawingArea,
    key: gdk::Key,
    modifier: gdk::ModifierType,
) -> Propagation {
    if state.editing.get() {
        // The editor owns the keyboard while editing; only leaving the mode is
        // taken away from it, and never while a tool edits text.
        if state.tool_editing.get() {
            return Propagation::Proceed;
        }
        if key == gdk::Key::Escape || key == gdk::Key::space {
            apply_editing(state, window, toolbar, layer, false);
            return Propagation::Stop;
        }
        return Propagation::Proceed;
    }

    if key == gdk::Key::Escape || key == gdk::Key::q || key == gdk::Key::Q {
        window.close();
        return Propagation::Stop;
    }
    if key == gdk::Key::space {
        apply_editing(state, window, toolbar, layer, true);
        return Propagation::Stop;
    }
    if let Some(action) = board_action(key, modifier) {
        let _ = state.sender.send(AppInput::PinAction(action));
    }
    // View mode hides the board's shapes from the user, so none of its
    // shortcuts may act on the hidden selection: everything else is swallowed.
    Propagation::Stop
}

/// Escape leaves editing mode from the toolbar window too, in the bubble phase
/// so an entry that is being edited cancels itself first.
fn install_toolbar_key_controller(
    state: &Rc<PinState>,
    window: &gtk::Window,
    toolbar: &gtk::Window,
    layer: &gtk::DrawingArea,
) {
    let controller = gtk::EventControllerKey::new();
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    let weak_toolbar = toolbar.downgrade();
    let weak_layer = layer.downgrade();
    controller.connect_key_pressed(move |_, key, _, _| {
        if key != gdk::Key::Escape {
            return Propagation::Proceed;
        }
        let (Some(state), Some(window), Some(toolbar), Some(layer)) = (
            weak_state.upgrade(),
            weak_window.upgrade(),
            weak_toolbar.upgrade(),
            weak_layer.upgrade(),
        ) else {
            return Propagation::Proceed;
        };
        if state.closed.get() || !state.editing.get() || state.tool_editing.get() {
            return Propagation::Proceed;
        }
        apply_editing(&state, &window, &toolbar, &layer, false);
        Propagation::Stop
    });
    toolbar.add_controller(controller);
}

/// Switches between view and editing mode.
fn apply_editing(
    state: &PinState,
    window: &gtk::Window,
    toolbar: &gtk::Window,
    layer: &gtk::DrawingArea,
    editing: bool,
) {
    if state.closed.get() || state.editing.get() == editing {
        return;
    }
    // A compositor move can consume the release. Do not carry its gesture
    // sequence across a mode change into the next drag.
    reset_gestures(window.upcast_ref());
    state.editing.set(editing);
    // hidden, the layer stops swallowing the pointer and the editor below it
    // receives the input again
    layer.set_visible(!editing);
    if editing {
        // niri hands out a fresh window id whenever the toolbar is mapped
        state.bar_id.set(None);
        // visible, the pin window keeps the keyboard: the editor needs it
        toolbar.set_visible(true);
        window.present();
    } else {
        toolbar.set_visible(false);
        // the toolbar may have held the keyboard, so the pin takes it back
        window.present();
    }
    if editing && let Some((x, y)) = state.pointer.get() {
        let _ = state.sender.send(AppInput::PinPointer(x, y));
    }
    state.dirty.set(true);
    // the canvas, not the toolbar, owns the focus when the mode changes
    let _ = state
        .sender
        .send(AppInput::PinAction(ToolbarEvent::FocusCanvas));
}

fn reset_gestures(widget: &gtk::Widget) {
    let controllers = widget.observe_controllers();
    for i in 0..controllers.n_items() {
        if let Some(controller) = controllers.item(i)
            && let Ok(gesture) = controller.downcast::<gtk::Gesture>()
        {
            gesture.reset();
        }
    }
    let mut child = widget.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        reset_gestures(&widget);
    }
}

/// Board action of a shortcut in view mode.
fn board_action(key: gdk::Key, modifier: gdk::ModifierType) -> Option<ToolbarEvent> {
    if !modifier.contains(gdk::ModifierType::CONTROL_MASK) {
        return None;
    }
    let shift = modifier.contains(gdk::ModifierType::SHIFT_MASK);
    match key {
        gdk::Key::c | gdk::Key::C => Some(ToolbarEvent::CopyClipboard),
        gdk::Key::s | gdk::Key::S if shift => Some(ToolbarEvent::SaveFileAs),
        gdk::Key::s | gdk::Key::S => Some(ToolbarEvent::SaveFile),
        gdk::Key::z | gdk::Key::Z if shift => Some(ToolbarEvent::Redo),
        gdk::Key::z | gdk::Key::Z => Some(ToolbarEvent::Undo),
        _ => None,
    }
}

/// Size the pin opens with: the image in logical pixels, capped to the focused
/// output.
fn initial_size(window: &gtk::Window, image_dimensions: (i32, i32)) -> (i32, i32) {
    let focused = niri::focused_output();
    let output = focused.as_ref().and_then(rect_from_logical);
    // niri reports the output scale next to its logical rectangle. Only when
    // it is missing does the window's own scale factor have to do: it is the
    // default before the window is mapped and must not be preferred.
    let scale = focused
        .as_ref()
        .and_then(|logical| logical.get("scale"))
        .and_then(serde_json::Value::as_f64)
        .filter(|scale| scale.is_finite() && *scale > 0.0)
        .unwrap_or_else(|| f64::from(window.scale_factor()));
    geometry::initial_size(
        image_dimensions.0.max(0) as u32,
        image_dimensions.1.max(0) as u32,
        output,
        scale,
    )
}

/// niri's logical output rectangle as a [`Rect`].
fn rect_from_logical(logical: &serde_json::Value) -> Option<Rect> {
    let number = |key: &str| logical.get(key)?.as_f64().filter(|value| value.is_finite());
    Some(Rect::new(
        number("x")?.round() as i32,
        number("y")?.round() as i32,
        number("width")?.round() as i32,
        number("height")?.round() as i32,
    ))
}

/// niri id of the pin window.
///
/// niri reports the toplevel title that GTK knows as well, matched as a prefix
/// because the pin renames itself while saving. A pin without a title falls
/// back to any other window of this process.
fn pin_window_id(window: &gtk::Window) -> Option<u64> {
    if let Some(title) = window.title() {
        let title = title.as_str();
        if !title.is_empty()
            && !title.starts_with(TOOLBAR_TITLE)
            && let Some(id) = niri::find_window(title)
        {
            return Some(id);
        }
    }
    let pid = u64::from(std::process::id());
    niri::windows()
        .into_iter()
        .find(|candidate| {
            let same_process =
                candidate.get("pid").and_then(serde_json::Value::as_u64) == Some(pid);
            let is_toolbar = candidate
                .get("title")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|title| title.starts_with(TOOLBAR_TITLE));
            same_process && !is_toolbar
        })
        .and_then(|candidate| candidate.get("id").and_then(serde_json::Value::as_u64))
}

/// Follows niri's window layout on a separate thread.
///
/// Every event only sets [`PinState::events`]; placing happens on the GTK main
/// loop, so no socket read and no compositor call blocks the UI.
fn start_layout_watcher(state: &Rc<PinState>) {
    let Some(socket) = std::env::var_os("NIRI_SOCKET") else {
        return;
    };
    let events = state.events.clone();
    let stop = state.stop.clone();
    let _ = thread::Builder::new()
        .name("niri-layout".into())
        .spawn(move || watch_niri(&socket, &events, &stop));
}

/// Reads niri's event stream until `stop` is set, reconnecting when it ends.
///
/// Only the arrival of an event matters: the events themselves are not parsed,
/// because every one of them means the same for the pin - look at the layout
/// again.
fn watch_niri(socket: &OsString, events: &AtomicBool, stop: &AtomicBool) {
    while !stop.load(Ordering::Relaxed) {
        let Ok(mut stream) = UnixStream::connect(socket) else {
            thread::sleep(STREAM_RETRY);
            continue;
        };
        let _ = stream.set_read_timeout(Some(STREAM_TIMEOUT));
        if stream.write_all(b"\"EventStream\"\n").is_err() {
            thread::sleep(STREAM_RETRY);
            continue;
        }
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        while !stop.load(Ordering::Relaxed) {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if let Ok(event) = serde_json::from_str::<serde_json::Value>(&line)
                        && (event.get("WindowLayoutsChanged").is_some()
                            || event.get("WindowsChanged").is_some()
                            || event.get("WindowOpenedOrChanged").is_some()
                            || event.get("WindowClosed").is_some())
                    {
                        events.store(true, Ordering::Relaxed);
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) => {}
                Err(_) => break,
            }
        }
        if !stop.load(Ordering::Relaxed) {
            thread::sleep(STREAM_RETRY);
        }
    }
}

/// One coalescing tick: adopts the window size the compositor went with, sends
/// a pending resize and places the toolbar when niri or the shell moved.
fn tick(state: &PinState, window: &gtk::Window) {
    if state.closed.get() {
        return;
    }
    if state.pin_id.get().is_none() {
        state.pin_id.set(pin_window_id(window));
    }
    adopt_actual_size(state, window);
    let actual = state.observed.get();
    if actual.0 > 0
        && actual.1 > 0
        && state.pending_resize.get().is_none()
        && state.observed_at.get().elapsed() >= Duration::from_millis(250)
        && state.resized_at.get().elapsed() >= Duration::from_millis(500)
        && (f64::from(actual.1) - f64::from(actual.0) / state.aspect).abs() > 1.0
    {
        state.request_width(f64::from(actual.0));
    }
    flush_resize(state);
    let event = state.events.swap(false, Ordering::Relaxed);
    if !state.editing.get() || (!event && !state.dirty.get()) {
        return;
    }
    state.dirty.set(false);
    place_toolbar(state, window);
}

/// Takes over a size the window has but the shell did not ask for, so a zoom
/// continues from the size the user dragged the border to.
fn adopt_actual_size(state: &PinState, window: &gtk::Window) {
    let actual = (window.width(), window.height());
    if actual.0 <= 0 || actual.1 <= 0 || actual == state.observed.get() {
        return;
    }
    state.observed.set(actual);
    state.observed_at.set(Instant::now());
    // our own resize is still on its way to the compositor
    if state.pending_resize.get().is_some() || state.requested.get() == Some(actual) {
        return;
    }
    state.size.set(actual);
    state.requested.set(Some(actual));
}

/// Sends the coalesced resize, if the compositor has not seen that size yet.
fn flush_resize(state: &PinState) {
    let Some(size) = state.pending_resize.get() else {
        return;
    };
    let Some(id) = state.pin_id.get() else {
        return;
    };
    state.pending_resize.set(None);
    if state.requested.get() == Some(size) {
        return;
    }
    if niri::resize(id, size.0, size.1) {
        state.requested.set(Some(size));
        state.resized_at.set(Instant::now());
        state.resize_failures.set(0);
        state.dirty.set(true);
        return;
    }
    // A transient failure (compositor busy) is retried, a refused resize is
    // not repeated endlessly.
    let failures = state.resize_failures.get().saturating_add(1);
    state.resize_failures.set(failures);
    if failures < MAX_RESIZE_RETRIES {
        state.pending_resize.set(Some(size));
    }
}

/// Keeps the toolbar window attached to the pin.
fn place_toolbar(state: &PinState, window: &gtk::Window) {
    if state.pin_id.get().is_none() {
        state.pin_id.set(pin_window_id(window));
    }
    if state.bar_id.get().is_none() {
        state.bar_id.set(niri::find_window(TOOLBAR_TITLE));
    }
    let (Some(pin), Some(bar)) = (state.pin_id.get(), state.bar_id.get()) else {
        return;
    };
    if !niri::place_toolbar(pin, bar) {
        // a window was mapped again or moved to another output: look the ids
        // up afresh with the next event
        state.pin_id.set(None);
        state.bar_id.set(None);
    }
}

fn start_tick(state: &Rc<PinState>, window: &gtk::Window) {
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    let _ = glib::timeout_add_local(COALESCE_INTERVAL, move || {
        let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else {
            return ControlFlow::Break;
        };
        if state.closed.get() {
            return ControlFlow::Break;
        }
        tick(&state, &window);
        ControlFlow::Continue
    });
}

/// Shuts the shell down: the tick sees the flag and stops on its next run.
fn close(state: &PinState, toolbar: Option<&gtk::Window>) {
    if state.closed.replace(true) {
        return;
    }
    state.stop.store(true, Ordering::Relaxed);
    if let Some(toolbar) = toolbar {
        toolbar.destroy();
    }
}

fn install_close_handlers(state: &Rc<PinState>, window: &gtk::Window, toolbar: &gtk::Window) {
    {
        let state = state.clone();
        let weak_toolbar = toolbar.downgrade();
        window.connect_close_request(move |_| {
            close(&state, weak_toolbar.upgrade().as_ref());
            Propagation::Proceed
        });
    }
    {
        let state = state.clone();
        let weak_window = window.downgrade();
        toolbar.connect_close_request(move |_| {
            // the pin is useless without its toolbars
            if !state.closed.get()
                && let Some(window) = weak_window.upgrade()
            {
                window.close();
            }
            Propagation::Proceed
        });
    }
}

/// Width multiplier for a vertical scroll delta.
fn zoom_factor(delta: f64) -> f64 {
    (1.0 - SCROLL_ZOOM * delta).clamp(0.5, 2.0)
}

/// Opacity after scrolling `delta` units.
fn opacity_after(current: f64, delta: f64) -> f64 {
    (current - delta * OPACITY_STEP).clamp(MIN_OPACITY, MAX_OPACITY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrolling_up_grows_and_down_shrinks() {
        assert!(zoom_factor(-1.0) > 1.0);
        assert!(zoom_factor(1.0) < 1.0);
        assert_eq!(zoom_factor(0.0), 1.0);
        // a burst of scroll events cannot jump in one step
        assert_eq!(zoom_factor(-1000.0), 2.0);
        assert_eq!(zoom_factor(1000.0), 0.5);
    }

    #[test]
    fn opacity_stays_inside_the_range() {
        assert_eq!(opacity_after(1.0, -1.0), 1.0);
        assert_eq!(opacity_after(0.5, -2.0), 0.6);
        assert_eq!(opacity_after(0.5, 2.0), 0.4);
        assert_eq!(opacity_after(0.1, 100.0), 0.0);
        assert_eq!(opacity_after(0.9, -100.0), 1.0);
    }

    #[test]
    fn board_shortcuts_are_the_editor_ones() {
        let plain = gdk::ModifierType::CONTROL_MASK;
        let shift = gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK;
        assert!(matches!(
            board_action(gdk::Key::c, plain),
            Some(ToolbarEvent::CopyClipboard)
        ));
        assert!(matches!(
            board_action(gdk::Key::s, plain),
            Some(ToolbarEvent::SaveFile)
        ));
        assert!(matches!(
            board_action(gdk::Key::S, shift),
            Some(ToolbarEvent::SaveFileAs)
        ));
        assert!(matches!(
            board_action(gdk::Key::z, plain),
            Some(ToolbarEvent::Undo)
        ));
        assert!(matches!(
            board_action(gdk::Key::Z, shift),
            Some(ToolbarEvent::Redo)
        ));
        assert!(board_action(gdk::Key::x, plain).is_none());
    }

    #[test]
    fn board_shortcuts_need_the_control_modifier() {
        // a plain letter belongs to the editor, never to a board action
        let none = gdk::ModifierType::empty();
        assert!(board_action(gdk::Key::c, none).is_none());
        assert!(board_action(gdk::Key::s, none).is_none());
        assert!(board_action(gdk::Key::z, none).is_none());
        // Shift alone is not enough either, it starts a capital letter
        let shift = gdk::ModifierType::SHIFT_MASK;
        assert!(board_action(gdk::Key::C, shift).is_none());
    }

    #[test]
    fn logical_output_rectangles_are_read() {
        let logical = serde_json::json!({
            "x": -1920.0,
            "y": 0.0,
            "width": 1920.0,
            "height": 1080.0,
            "scale": 1.5
        });
        assert_eq!(
            rect_from_logical(&logical),
            Some(Rect::new(-1920, 0, 1920, 1080))
        );
        assert_eq!(rect_from_logical(&serde_json::json!({})), None);
        assert_eq!(
            rect_from_logical(&serde_json::json!({"x": 0.0, "y": 0.0, "width": "1"})),
            None
        );
    }
}
