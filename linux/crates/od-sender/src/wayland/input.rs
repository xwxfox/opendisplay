//! Input injection for `touch` / `scroll` (§6.1) through
//! `zwlr_virtual_pointer_v1`, targeted at the virtual output so normalised
//! coordinates (§7) map onto it directly. Runs on its own thread because a
//! Wayland event queue is not `Send`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use opendisplay_proto::control::{
    GestureEvent, HardwareKey, HardwarePointer, HardwareScroll, Pencil, PencilButton, PencilPhase,
    PreciseScroll, Proximity, RelativePointer, Scroll, Touch, TouchPhase,
};
use tracing::{debug, warn};

use crate::backend::niri::ipc::{NiriGestureClient, PointerGesturePhase};
use crate::backend::{DisplayInfo, InputSink, LayoutRect};
use crate::bounded::{BoundedThread, DROP_JOIN};
use crate::hardware::Hardware;
use crate::pen;
use crate::wayland::registry;
use wayland_client::protocol::{wl_output, wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const PALM_COOLDOWN: Duration = Duration::from_millis(300);

#[derive(Default)]
struct PalmRejection {
    explicit: bool,
    in_range: bool,
    until: Option<Instant>,
    needs_touch_begin: bool,
}

impl PalmRejection {
    fn observe(&mut self, cmd: &InputCmd, now: Instant) -> bool {
        let entering = match cmd {
            InputCmd::Proximity(p) => {
                self.explicit = p.entering;
                p.entering
            }
            InputCmd::Pencil(p) if p.phase != PencilPhase::Up => true,
            InputCmd::Pencil(_) if !self.explicit => false,
            InputCmd::PencilButton(_) if !self.explicit => false,
            InputCmd::PencilButton(_) => self.in_range,
            _ => return false,
        };
        let entered = entering && !self.in_range;
        if entered {
            self.needs_touch_begin = true;
        } else if !entering && self.in_range {
            self.until = Some(now + PALM_COOLDOWN);
        }
        self.in_range = entering;
        entered
    }

    fn blocks(&self, now: Instant) -> bool {
        self.in_range || self.until.is_some_and(|until| now < until)
    }
}

#[derive(Debug, PartialEq)]
enum PinchAction {
    Commit {
        center: Option<(f64, f64)>,
        scale: f64,
        rotation: f64,
    },
    Update {
        scale: f64,
        rotation: f64,
    },
    Finish(PointerGesturePhase),
}

struct PinchSession {
    zoom_active: bool,
    rotate_active: bool,
    committed: bool,
    cancelled: bool,
    scale: f64,
    accum_rotation: f64,
    pending_center: Option<(f64, f64)>,
}

impl Default for PinchSession {
    fn default() -> Self {
        Self {
            zoom_active: false,
            rotate_active: false,
            committed: false,
            cancelled: false,
            scale: 1.0,
            accum_rotation: 0.0,
            pending_center: None,
        }
    }
}

impl PinchSession {
    fn event(&mut self, event: &GestureEvent) -> Option<PinchAction> {
        let zoom = match event.gesture.as_str() {
            "zoom" => true,
            "rotate" => false,
            _ => return None,
        };
        let active = if zoom {
            &mut self.zoom_active
        } else {
            &mut self.rotate_active
        };
        match event.phase.as_str() {
            "began" => {
                *active = true;
                self.pending_center.get_or_insert((event.x, event.y));
                return None;
            }
            "changed" if *active && event.value.is_finite() => {}
            "ended" | "cancelled" if *active => {
                *active = false;
                self.cancelled |= event.phase == "cancelled";
                return if self.zoom_active || self.rotate_active {
                    None
                } else {
                    self.finish(if self.cancelled {
                        PointerGesturePhase::Cancel
                    } else {
                        PointerGesturePhase::End
                    })
                };
            }
            _ => return None,
        }
        if zoom {
            self.scale = (self.scale * (1.0 + event.value)).clamp(0.02, 50.0);
        } else {
            self.accum_rotation += event.value;
        }
        if self.committed {
            Some(PinchAction::Update {
                scale: self.scale,
                rotation: std::mem::take(&mut self.accum_rotation),
            })
        } else if self.scale.ln().abs() >= 0.04 || self.accum_rotation.abs() >= 4.0 {
            self.committed = true;
            Some(PinchAction::Commit {
                center: self.pending_center.take(),
                scale: self.scale,
                rotation: std::mem::take(&mut self.accum_rotation),
            })
        } else {
            None
        }
    }

    fn cancel(&mut self) -> Option<PinchAction> {
        self.finish(PointerGesturePhase::Cancel)
    }

    fn finish(&mut self, phase: PointerGesturePhase) -> Option<PinchAction> {
        std::mem::take(self)
            .committed
            .then_some(PinchAction::Finish(phase))
    }
}

fn stop_finger_scroll(
    pointer: &zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
    time: u32,
    active: &mut bool,
) {
    if std::mem::take(active) {
        pointer.axis_source(wl_pointer::AxisSource::Finger);
        pointer.axis_stop(time, wl_pointer::Axis::VerticalScroll);
        pointer.axis_stop(time, wl_pointer::Axis::HorizontalScroll);
        pointer.frame();
    }
}

#[derive(Debug)]
enum InputCmd {
    Touch(Touch),
    Scroll(Scroll),
    Pencil(Pencil),
    PencilButton(PencilButton),
    Gesture(GestureEvent),
    Key(HardwareKey),
    Pointer(HardwarePointer),
    RelativePointer(RelativePointer),
    PreciseScroll(PreciseScroll),
    HardwareScroll(HardwareScroll),
    Reset,
    Proximity(Proximity),
    /// Move without pressing (used by the self-test).
    Move {
        x: f64,
        y: f64,
    },
    CursorHint,
    Stop,
}

struct State {
    seat: Option<wl_seat::WlSeat>,
    outputs: HashMap<u32, (wl_output::WlOutput, String, (i32, i32))>,
    manager: Option<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1>,
    manager_version: u32,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, 1, qh, ()))
                }
                "wl_output" if version >= 4 => {
                    let o: wl_output::WlOutput = registry.bind(name, 4, qh, name);
                    state.outputs.insert(name, (o, String::new(), (0, 0)));
                }
                "zwlr_virtual_pointer_manager_v1" => {
                    let v = version.min(2);
                    state.manager_version = v;
                    state.manager = Some(registry.bind(name, v, qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(o) = state.outputs.get_mut(global) else {
            return;
        };
        match event {
            wl_output::Event::Name { name } => o.1 = name,
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } if flags
                .into_result()
                .is_ok_and(|f| f.contains(wl_output::Mode::Current)) =>
            {
                o.2 = (width, height);
            }
            _ => {}
        }
    }
}

macro_rules! noop_dispatch {
    ($($t:ty),*) => {$(
        impl Dispatch<$t, ()> for State {
            fn event(_: &mut Self, _: &$t, _: <$t as wayland_client::Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}
noop_dispatch!(
    wl_seat::WlSeat,
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1
);

pub struct InputInjector {
    tx: mpsc::Sender<InputCmd>,
    cursor_hint: crate::latest::Sender<(f64, f64)>,
    cursor_hint_pending: Arc<AtomicBool>,
    thread: BoundedThread,
}

impl InputInjector {
    /// Start the injector thread for the output named `output_name`;
    /// `scale` is the output scale, used to turn video pixels into logical pixels
    /// for scroll deltas. `pen_map` aims the virtual pen at the output's share
    /// of the compositor's layout; `pen_aspect` is its width/height, for the
    /// physical size libinput reports.
    pub fn start(
        output_name: &str,
        scale: f64,
        pen_map: Option<pen::Map>,
        pen_aspect: f64,
    ) -> Result<InputInjector> {
        let (tx, rx) = mpsc::channel::<InputCmd>();
        let (cursor_hint, cursor_hints) = crate::latest::channel::<(f64, f64)>();
        let cursor_hint_pending = Arc::new(AtomicBool::new(false));
        let pending = cursor_hint_pending.clone();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        let name = output_name.to_string();
        let thread = BoundedThread::spawn("input", move || {
            let r = injector_thread(
                &name,
                scale,
                pen_map,
                pen_aspect,
                rx,
                cursor_hints,
                pending,
                &ready_tx,
            );
            if let Err(e) = r {
                let _ = ready_tx.send(Err(e));
            }
        })?;
        ready_rx.recv().context("input thread died")??;
        Ok(InputInjector {
            tx,
            cursor_hint,
            cursor_hint_pending,
            thread,
        })
    }

    fn send(&self, cmd: InputCmd) {
        let _ = self.tx.send(cmd);
    }

    /// Move the pointer without pressing; `x`/`y` normalised to the output.
    pub fn move_to(&self, x: f64, y: f64) {
        self.send(InputCmd::Move { x, y });
    }

    fn cursor_hint(&self, x: f64, y: f64) {
        self.cursor_hint.send((x, y));
        // Keep at most one wakeup queued while hints replace each other in
        // the latest slot, so a slow niri pinch IPC cannot grow the queue.
        if !self.cursor_hint_pending.swap(true, Ordering::AcqRel) {
            self.send(InputCmd::CursorHint);
        }
    }
}

impl InputSink for InputInjector {
    fn touch(&mut self, t: &Touch) {
        self.send(InputCmd::Touch(t.clone()));
    }

    fn scroll(&mut self, s: &Scroll) {
        self.send(InputCmd::Scroll(s.clone()));
    }

    fn pencil(&mut self, p: &Pencil) {
        self.send(InputCmd::Pencil(p.clone()));
    }

    fn pencil_button(&mut self, p: &PencilButton) {
        self.send(InputCmd::PencilButton(p.clone()));
    }

    fn gesture(&mut self, g: &GestureEvent) {
        self.send(InputCmd::Gesture(g.clone()));
    }

    fn key(&mut self, k: &HardwareKey) {
        self.send(InputCmd::Key(k.clone()));
    }

    fn pointer(&mut self, p: &HardwarePointer) {
        self.send(InputCmd::Pointer(p.clone()));
    }

    fn relative_pointer(&mut self, p: &RelativePointer) {
        self.send(InputCmd::RelativePointer(p.clone()));
    }

    fn precise_scroll(&mut self, s: &PreciseScroll) {
        self.send(InputCmd::PreciseScroll(s.clone()));
    }

    fn hardware_scroll(&mut self, s: &HardwareScroll) {
        self.send(InputCmd::HardwareScroll(s.clone()));
    }

    fn reset_input(&mut self) {
        self.send(InputCmd::Reset);
    }

    fn proximity(&mut self, p: &Proximity) {
        self.send(InputCmd::Proximity(p.clone()));
    }

    fn cursor_moved(&mut self, x: f64, y: f64) {
        self.cursor_hint(x, y);
    }
}

impl Drop for InputInjector {
    /// Waits (bounded) for the thread to release a held button and destroy
    /// the pointer: the compositor keeps the seat's button count, and the
    /// process may exit right after this.
    fn drop(&mut self) {
        let _ = self.tx.send(InputCmd::Stop);
        self.thread.join_within(DROP_JOIN);
    }
}

#[allow(clippy::too_many_arguments)]
fn injector_thread(
    output_name: &str,
    scale: f64,
    pen_map: Option<pen::Map>,
    pen_aspect: f64,
    rx: mpsc::Receiver<InputCmd>,
    cursor_hints: crate::latest::Receiver<(f64, f64)>,
    cursor_hint_pending: Arc<AtomicBool>,
    ready: &mpsc::Sender<Result<()>>,
) -> Result<()> {
    let conn = Connection::connect_to_env().context("connecting to Wayland")?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut st = State {
        seat: None,
        outputs: HashMap::new(),
        manager: None,
        manager_version: 0,
    };
    queue.roundtrip(&mut st)?;
    queue.roundtrip(&mut st)?;
    let manager = st
        .manager
        .clone()
        .context("compositor lacks zwlr_virtual_pointer_manager_v1")?;
    let (output, _, (w, h)) = st
        .outputs
        .values()
        .find(|(_, n, _)| n == output_name)
        .cloned()
        .with_context(|| format!("no output {output_name}"))?;
    if w <= 0 || h <= 0 {
        bail!("output {output_name} has no mode yet");
    }
    let pointer = if st.manager_version >= 2 {
        manager.create_virtual_pointer_with_output(st.seat.as_ref(), Some(&output), &qh, ())
    } else {
        warn!(
            "virtual pointer manager v1: cannot bind to the output; absolute motion uses the whole layout"
        );
        manager.create_virtual_pointer(st.seat.as_ref(), &qh, ())
    };
    // Pointer input is ready now; the pen is optional and is created after,
    // so a slow /dev/uinput add cannot delay touch and scroll.
    let _ = ready.send(Ok(()));
    let mut pen = match pen_map {
        Some(map) => match pen::Pen::open(map, pen_aspect) {
            Ok(p) => Some(p),
            Err(e) => {
                warn!(
                    "pen injection unavailable ({e}); touch and scroll still work. \
                     Make /dev/uinput writable: install the udev rule from the README, or join the input group"
                );
                None
            }
        },
        None => {
            debug!("pen: no output layout; pen injection disabled");
            None
        }
    };
    let aspect = w as f64 / (h.max(1) as f64);
    let mut hardware = Hardware::open(Some(pen::Map::full()), aspect);
    let direct_touch = std::env::var("OD_WAYLAND_TOUCH").as_deref() == Ok("direct");
    let mut gestures = if direct_touch {
        None
    } else {
        std::env::var_os("NIRI_SOCKET")
            .and_then(|socket| NiriGestureClient::connect_if_supported(socket.into()))
    };
    tracing::info!(
        native_pinch = gestures.is_some(),
        direct_touch,
        "Wayland gesture routing"
    );
    debug!(
        "INPUT start output={output_name} {w}x{h} scale={scale} manager_v={} pointer=bound-output keyboard={} mouse={} touch={} pen={} aspect={aspect:.3}",
        st.manager_version,
        hardware.has_keyboard(),
        hardware.has_mouse(),
        hardware.has_touch(),
        pen.is_some()
    );
    let start = Instant::now();
    let time = |start: Instant| start.elapsed().as_millis() as u32;
    // Extents are the output's physical size; x/y are normalised (§7).
    let (xe, ye) = (w as u32, h as u32);
    let to_abs = |x: f64, y: f64| {
        (
            (x.clamp(0.0, 1.0) * xe as f64).round() as u32,
            (y.clamp(0.0, 1.0) * ye as f64).round() as u32,
        )
    };
    let mut pressed: Option<u32> = None;
    let mut finger_button = None;
    let mut finger_scroll_active = false;
    let mut ignore_scroll_tail = false;
    let mut pinch = PinchSession::default();
    let mut palm = PalmRejection::default();
    let mut trackpad_button: Option<u32> = None;
    let mut virtual_cursor = (0.5_f64, 0.5_f64);
    let mut last_remote_move = Instant::now() - Duration::from_secs(1);
    let logical_w = (w as f64 / scale.max(0.01)).max(1.0);
    let logical_h = (h as f64 / scale.max(0.01)).max(1.0);
    // The isolated integration probe has no access to the host's uinput node.
    // Always false in release builds.
    let test_pen = cfg!(test) && std::env::var_os("OD_TEST_ISOLATED_PEN").is_some();
    let cancel_pinch = |gestures: &mut Option<NiriGestureClient>, pinch: &mut PinchSession| {
        if pinch.cancel().is_some() {
            if let Some(client) = gestures {
                if let Err(e) = client.send_pinch(PointerGesturePhase::Cancel, 2, 0., 0., 1., 0.) {
                    warn!("cancelling niri pinch: {e:#}");
                }
            }
        }
    };
    let mut queued = std::collections::VecDeque::new();
    'commands: loop {
        if queued.is_empty() {
            match rx.recv() {
                Ok(cmd) => queued.push_back(cmd),
                Err(_) => break,
            }
            while let Ok(cmd) = rx.try_recv() {
                queued.push_back(cmd);
            }
        }
        while let Some(cmd) = queued.pop_front() {
            let now = Instant::now();
            if palm.blocks(now)
                && matches!(
                    &cmd,
                    InputCmd::Touch(_) | InputCmd::Scroll(_) | InputCmd::Gesture(_)
                )
            {
                continue;
            }
            if (pen.is_some() || test_pen) && palm.observe(&cmd, now) {
                cancel_pinch(&mut gestures, &mut pinch);
                stop_finger_scroll(&pointer, time(start), &mut finger_scroll_active);
                ignore_scroll_tail = true;
                hardware.stop_touch();
                if let Some(button) = finger_button.take() {
                    pointer.button(time(start), button, wl_pointer::ButtonState::Released);
                    pointer.frame();
                }
                conn.flush()?;
            }
            match cmd {
                InputCmd::Stop => break 'commands,
                InputCmd::Move { x, y } => {
                    last_remote_move = Instant::now();
                    virtual_cursor = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
                    let (ax, ay) = to_abs(x, y);
                    pointer.motion_absolute(time(start), ax, ay, xe, ye);
                    pointer.frame();
                    debug!("INJECT move norm=({x:.4},{y:.4}) -> abs=({ax},{ay})");
                }
                InputCmd::CursorHint => {
                    cursor_hint_pending.store(false, Ordering::Release);
                    if let Ok((x, y)) = cursor_hints.recv_timeout(Duration::ZERO) {
                        // Only resync while remote input is idle. During motion the
                        // cursor capture echoes positions one or more steps behind,
                        // and applying those would pull the local cursor backwards.
                        if last_remote_move.elapsed() >= Duration::from_millis(150) {
                            let (x, y) = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
                            let error = (x - virtual_cursor.0)
                                .abs()
                                .max((y - virtual_cursor.1).abs());
                            if error > 0.02 {
                                debug!(
                                    "INJECT cursor hint ({x:.4},{y:.4}) corrects ({:.4},{:.4})",
                                    virtual_cursor.0, virtual_cursor.1
                                );
                            }
                            virtual_cursor = (x, y);
                        }
                    }
                }
                InputCmd::Pencil(p) => {
                    if let Some(pn) = pen.as_mut() {
                        if let Err(e) = pn.pencil(&p) {
                            warn!("pen: {e}; dropping the virtual pen");
                            pen = None;
                            palm = PalmRejection::default();
                        }
                    }
                }
                InputCmd::PencilButton(p) => {
                    if let Some(pn) = pen.as_mut() {
                        if let Err(e) = pn.pencil_button(&p) {
                            warn!("pen: {e}; dropping the virtual pen");
                            pen = None;
                        }
                    }
                }
                InputCmd::Gesture(g) => {
                    if let Some(client) = &mut gestures {
                        let result = match pinch.event(&g) {
                            Some(PinchAction::Commit {
                                center,
                                scale,
                                rotation,
                            }) => {
                                stop_finger_scroll(
                                    &pointer,
                                    time(start),
                                    &mut finger_scroll_active,
                                );
                                ignore_scroll_tail = true;
                                if let Some((x, y)) = center {
                                    virtual_cursor = (x.clamp(0., 1.), y.clamp(0., 1.));
                                    last_remote_move = now;
                                    let (ax, ay) = to_abs(x, y);
                                    pointer.motion_absolute(time(start), ax, ay, xe, ye);
                                    pointer.frame();
                                }
                                // The separate IPC connection must not overtake the pointer move.
                                queue.roundtrip(&mut st)?;
                                client
                                    .send_pinch(PointerGesturePhase::Begin, 2, 0., 0., 1., 0.)
                                    .and_then(|()| {
                                        client.send_pinch(
                                            PointerGesturePhase::Update,
                                            2,
                                            0.,
                                            0.,
                                            scale,
                                            rotation,
                                        )
                                    })
                            }
                            Some(PinchAction::Update { scale, rotation }) => client.send_pinch(
                                PointerGesturePhase::Update,
                                2,
                                0.,
                                0.,
                                scale,
                                rotation,
                            ),
                            Some(PinchAction::Finish(phase)) => {
                                client.send_pinch(phase, 2, 0., 0., 1., 0.)
                            }
                            None => Ok(()),
                        };
                        if let Err(e) = result {
                            warn!(
                                "niri pinch IPC failed: {e:#}; falling back to touchscreen gestures"
                            );
                            cancel_pinch(&mut gestures, &mut pinch);
                            gestures = None;
                        }
                    } else {
                        hardware.gesture(&g);
                    }
                }
                InputCmd::Key(k) => hardware.key(&k),
                InputCmd::Pointer(p) => {
                    last_remote_move = Instant::now();
                    virtual_cursor = (p.x.clamp(0.0, 1.0), p.y.clamp(0.0, 1.0));
                    let (ax, ay) = to_abs(p.x, p.y);
                    pointer.motion_absolute(time(start), ax, ay, xe, ye);
                    pointer.frame();
                    debug!(
                        "INJECT pointer phase={} norm=({:.4},{:.4}) -> abs=({ax},{ay}) button={}",
                        p.phase, p.x, p.y, p.button
                    );
                    match p.phase.as_str() {
                        "began" if pressed.is_none() && finger_button.is_none() => {
                            let button = match p.button {
                                2 => BTN_RIGHT,
                                3 => BTN_MIDDLE,
                                _ => BTN_LEFT,
                            };
                            pointer.button(time(start), button, wl_pointer::ButtonState::Pressed);
                            pointer.frame();
                            pressed = Some(button);
                            debug!("INJECT pointer button {button:#x} down");
                        }
                        "ended" | "cancelled" => {
                            if let Some(button) = pressed.take() {
                                pointer.button(
                                    time(start),
                                    button,
                                    wl_pointer::ButtonState::Released,
                                );
                                pointer.frame();
                                debug!("INJECT pointer button {button:#x} up");
                            }
                        }
                        _ => {}
                    }
                }
                InputCmd::RelativePointer(p) => {
                    // A trackpad drives the virtual pointer on the iPad output.
                    // This avoids the host cursor being stranded on a physical
                    // monitor where a relative device would otherwise move it.
                    let before = virtual_cursor;
                    let moved = p.dx != 0.0 || p.dy != 0.0;
                    if moved {
                        last_remote_move = Instant::now();
                        virtual_cursor.0 = (virtual_cursor.0 + p.dx / logical_w).clamp(0.0, 1.0);
                        virtual_cursor.1 = (virtual_cursor.1 + p.dy / logical_h).clamp(0.0, 1.0);
                        let (ax, ay) = to_abs(virtual_cursor.0, virtual_cursor.1);
                        pointer.motion_absolute(time(start), ax, ay, xe, ye);
                        pointer.frame();
                        debug!(
                            "INJECT relative phase={} dx={:.2} dy={:.2} cursor=({:.4},{:.4})->({:.4},{:.4}) abs=({ax},{ay})",
                            p.phase,
                            p.dx,
                            p.dy,
                            before.0,
                            before.1,
                            virtual_cursor.0,
                            virtual_cursor.1
                        );
                    } else {
                        debug!(
                            "INJECT relative phase={} dx=0 dy=0 cursor=({:.4},{:.4}) button={}",
                            p.phase, virtual_cursor.0, virtual_cursor.1, p.button
                        );
                    }
                    match p.phase.as_str() {
                        "began" if trackpad_button.is_none() => {
                            if moved {
                                // Keep the pointer at the reported cursor when a
                                // button event carries no delta.
                                let (ax, ay) = to_abs(virtual_cursor.0, virtual_cursor.1);
                                pointer.motion_absolute(time(start), ax, ay, xe, ye);
                                pointer.frame();
                            }
                            let button = match p.button {
                                2 => BTN_RIGHT,
                                3 => BTN_MIDDLE,
                                _ => BTN_LEFT,
                            };
                            pointer.button(time(start), button, wl_pointer::ButtonState::Pressed);
                            pointer.frame();
                            trackpad_button = Some(button);
                            debug!(
                                "INJECT relative button {button:#x} down at ({:.4},{:.4})",
                                virtual_cursor.0, virtual_cursor.1
                            );
                        }
                        "ended" | "cancelled" => {
                            if let Some(button) = trackpad_button.take() {
                                pointer.button(
                                    time(start),
                                    button,
                                    wl_pointer::ButtonState::Released,
                                );
                                pointer.frame();
                                debug!("INJECT relative button {button:#x} up");
                            }
                        }
                        _ => {}
                    }
                }
                InputCmd::PreciseScroll(s) => match s.phase.as_str() {
                    "ended" | "cancelled" => {
                        pointer.axis_stop(time(start), wl_pointer::Axis::VerticalScroll);
                        pointer.axis_stop(time(start), wl_pointer::Axis::HorizontalScroll);
                        pointer.frame();
                        debug!("INJECT trackpadScroll {} -> axis_stop", s.phase);
                    }
                    _ => {
                        pointer.axis_source(wl_pointer::AxisSource::Finger);
                        if s.dy != 0.0 {
                            pointer.axis(time(start), wl_pointer::Axis::VerticalScroll, -s.dy);
                        }
                        if s.dx != 0.0 {
                            pointer.axis(time(start), wl_pointer::Axis::HorizontalScroll, -s.dx);
                        }
                        pointer.frame();
                        debug!(
                            "INJECT trackpadScroll {} dx={:.2} dy={:.2} -> axis({:.2},{:.2})",
                            s.phase, s.dx, s.dy, -s.dx, -s.dy
                        );
                    }
                },
                InputCmd::HardwareScroll(s) => {
                    pointer.axis_source(wl_pointer::AxisSource::Finger);
                    if s.dy != 0.0 {
                        pointer.axis(time(start), wl_pointer::Axis::VerticalScroll, -s.dy);
                    }
                    if s.dx != 0.0 {
                        pointer.axis(time(start), wl_pointer::Axis::HorizontalScroll, -s.dx);
                    }
                    pointer.frame();
                    debug!("INJECT pointerScroll dx={:.2} dy={:.2}", s.dx, s.dy);
                }
                InputCmd::Reset => {
                    debug!("INJECT reset");
                    palm = PalmRejection::default();
                    ignore_scroll_tail = false;
                    cancel_pinch(&mut gestures, &mut pinch);
                    stop_finger_scroll(&pointer, time(start), &mut finger_scroll_active);
                    if let Some(pn) = &mut pen {
                        if let Err(e) = pn.proximity(&Proximity {
                            entering: false,
                            x: 0.,
                            y: 0.,
                        }) {
                            warn!("pen reset: {e}; dropping the virtual pen");
                            pen = None;
                        }
                    }
                    if let Some(button) = finger_button.take() {
                        pointer.button(time(start), button, wl_pointer::ButtonState::Released);
                        pointer.frame();
                    }
                    hardware.reset();
                    if let Some(button) = pressed.take() {
                        pointer.button(time(start), button, wl_pointer::ButtonState::Released);
                        pointer.frame();
                    }
                    if let Some(button) = trackpad_button.take() {
                        pointer.button(time(start), button, wl_pointer::ButtonState::Released);
                        pointer.frame();
                    }
                }
                InputCmd::Proximity(p) => {
                    if let Some(pn) = pen.as_mut() {
                        if let Err(e) = pn.proximity(&p) {
                            warn!("pen: {e}; dropping the virtual pen");
                            pen = None;
                            palm = PalmRejection::default();
                        }
                    }
                }
                InputCmd::Touch(t) => {
                    if t.phase == TouchPhase::Began {
                        palm.needs_touch_begin = false;
                    } else if palm.needs_touch_begin {
                        continue;
                    }
                    if direct_touch && hardware.has_touch() && t.button.is_none() {
                        // Direct touchscreen mode: the ordinary finger is a real
                        // touchscreen contact so SubCraft can use it for camera
                        // navigation. Button-carrying touches (two-finger tap for
                        // right click) stay on the virtual pointer below.
                        hardware.touch(&t);
                    } else {
                        last_remote_move = Instant::now();
                        virtual_cursor = (t.x.clamp(0.0, 1.0), t.y.clamp(0.0, 1.0));
                        let (ax, ay) = to_abs(t.x, t.y);
                        pointer.motion_absolute(time(start), ax, ay, xe, ye);
                        pointer.frame();
                        debug!(
                            "INJECT touch phase={:?} norm=({:.4},{:.4}) -> abs=({ax},{ay}) button={:?}",
                            t.phase, t.x, t.y, t.button
                        );
                        match t.phase {
                            TouchPhase::Began => {
                                if finger_button.is_none() && pressed.is_none() {
                                    let button = match t.button.as_deref() {
                                        Some("right") => BTN_RIGHT,
                                        Some("middle") => BTN_MIDDLE,
                                        _ => BTN_LEFT,
                                    };
                                    pointer.button(
                                        time(start),
                                        button,
                                        wl_pointer::ButtonState::Pressed,
                                    );
                                    pointer.frame();
                                    finger_button = Some(button);
                                    debug!("INJECT touch button {button:#x} down");
                                }
                            }
                            TouchPhase::Moved => {}
                            TouchPhase::Ended | TouchPhase::Cancelled => {
                                if let Some(button) = finger_button.take() {
                                    pointer.button(
                                        time(start),
                                        button,
                                        wl_pointer::ButtonState::Released,
                                    );
                                    pointer.frame();
                                    debug!("INJECT touch button {button:#x} up");
                                }
                            }
                        }
                    }
                }
                InputCmd::Scroll(s) => {
                    if gestures.is_some() {
                        if pinch.committed {
                            let phase = s.phase.as_deref();
                            if matches!(phase, Some("ended" | "cancelled")) {
                                ignore_scroll_tail = false;
                            } else if matches!(phase, Some("began" | "changed")) {
                                ignore_scroll_tail = true;
                            }
                            if phase == Some("changed") && (s.dx != 0. || s.dy != 0.) {
                                // Keep translating fingers in the pinch stream, not in pointer axes.
                                if let Some(client) = &mut gestures {
                                    if let Err(e) = client.send_pinch(
                                        PointerGesturePhase::Update,
                                        2,
                                        s.dx / scale,
                                        s.dy / scale,
                                        pinch.scale,
                                        pinch.accum_rotation,
                                    ) {
                                        warn!("niri pinch translation failed: {e:#}");
                                        cancel_pinch(&mut gestures, &mut pinch);
                                        gestures = None;
                                    }
                                }
                            }
                            continue;
                        }
                        match s.phase.as_deref() {
                            Some("began") => {
                                ignore_scroll_tail = false;
                                if let (Some(x), Some(y)) = (s.x, s.y) {
                                    virtual_cursor = (x.clamp(0., 1.), y.clamp(0., 1.));
                                    last_remote_move = now;
                                    let (ax, ay) = to_abs(x, y);
                                    pointer.motion_absolute(time(start), ax, ay, xe, ye);
                                    pointer.frame();
                                }
                                finger_scroll_active = true;
                            }
                            Some("ended" | "cancelled") => {
                                stop_finger_scroll(
                                    &pointer,
                                    time(start),
                                    &mut finger_scroll_active,
                                );
                                ignore_scroll_tail = false;
                            }
                            Some("changed") if ignore_scroll_tail => {}
                            Some("changed") | None => {
                                finger_scroll_active |= s.phase.is_some();
                                pointer.axis_source(wl_pointer::AxisSource::Finger);
                                if s.dx != 0. {
                                    pointer.axis(
                                        time(start),
                                        wl_pointer::Axis::HorizontalScroll,
                                        -s.dx / scale,
                                    );
                                }
                                if s.dy != 0. {
                                    pointer.axis(
                                        time(start),
                                        wl_pointer::Axis::VerticalScroll,
                                        -s.dy / scale,
                                    );
                                }
                                pointer.frame();
                            }
                            _ => {}
                        }
                    } else if hardware.has_touch() && s.phase.is_some() {
                        debug!(
                            "INJECT scroll phase={:?} -> touchscreen center=({:.4},{:.4})",
                            s.phase,
                            s.x.unwrap_or(0.5),
                            s.y.unwrap_or(0.5)
                        );
                        hardware.scroll(&s);
                    } else {
                        // §6.1: deltas in video pixels with natural-scrolling sign
                        // (content follows the fingers). wl_pointer's positive vertical
                        // axis scrolls content up, so the sign flips; units are logical pixels.
                        pointer.axis_source(wl_pointer::AxisSource::Finger);
                        if s.dy != 0.0 {
                            pointer.axis(
                                time(start),
                                wl_pointer::Axis::VerticalScroll,
                                -s.dy / scale,
                            );
                        }
                        if s.dx != 0.0 {
                            pointer.axis(
                                time(start),
                                wl_pointer::Axis::HorizontalScroll,
                                -s.dx / scale,
                            );
                        }
                        pointer.frame();
                        debug!(
                            "INJECT scroll fallback dx={:.2} dy={:.2} scale={scale}",
                            s.dx, s.dy
                        );
                    }
                }
            }
        }
        hardware.flush_touch();
        conn.flush()?;
        queue.dispatch_pending(&mut st)?;
    }
    cancel_pinch(&mut gestures, &mut pinch);
    stop_finger_scroll(&pointer, time(start), &mut finger_scroll_active);
    if let Some(button) = finger_button.take() {
        pointer.button(time(start), button, wl_pointer::ButtonState::Released);
        pointer.frame();
    }
    if let Some(button) = pressed.take() {
        pointer.button(time(start), button, wl_pointer::ButtonState::Released);
        pointer.frame();
    }
    if let Some(button) = trackpad_button.take() {
        pointer.button(time(start), button, wl_pointer::ButtonState::Released);
        pointer.frame();
    }
    hardware.reset();
    hardware.flush_touch();
    // Remove the pen before the final roundtrip, which can stall.
    drop(pen);
    pointer.destroy();
    let _ = queue.roundtrip(&mut st);
    debug!("input thread done");
    Ok(())
}

/// The pen's device rectangle: the output inside the bounding box of every
/// output. niri maps an absolute tablet over that box unless its config pins
/// tablets to one output (`input { tablet { map-to-output } }`), so this lands
/// the pen on the virtual display without any desktop config. Hyprland and
/// Sway are expected to do the same; their pen mapping is not tested.
///
/// `None` when the output or the layout is not in the snapshot: the pen then
/// stays off instead of guessing a rectangle. Read once per display; a moved
/// output is picked up when the session reopens or reconfigures the display.
pub fn pen_map(info: &DisplayInfo) -> Option<pen::Map> {
    for attempt in 0..3 {
        let snap = match registry::snapshot() {
            Ok(s) => s,
            Err(e) => {
                debug!("pen: no layout ({e:#}); not mapping the pen");
                return None;
            }
        };
        // One output is the whole device range, with or without xdg-output.
        if snap.outputs.len() == 1 && snap.outputs[0].name == info.name {
            return Some(pen::Map::full());
        }
        // With several outputs, every one needs xdg-output geometry; the
        // fallback (wl_output geometry) is 0,0 on wlroots and would put a
        // stroke on the wrong monitor.
        let target = match snap.output(&info.name).and_then(|o| o.xdg_logical_rect()) {
            Some(target) => target,
            None => {
                if attempt < 2 {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    continue;
                }
                debug!(
                    "pen: no xdg-output rect for {}; not mapping the pen",
                    info.name
                );
                return None;
            }
        };
        let rects: Vec<LayoutRect> = snap
            .outputs
            .iter()
            .map(|o| o.xdg_logical_rect())
            .collect::<Option<_>>()?;
        let layout = union(rects.into_iter())?;
        if target.width <= 0 || target.height <= 0 {
            return None;
        }
        let map = pen::Map::within(target, layout);
        debug!("pen: {target:?} inside {layout:?} -> {map:?}");
        return Some(map);
    }
    None
}

/// The smallest rectangle containing every output, in logical pixels.
fn union(rects: impl Iterator<Item = LayoutRect>) -> Option<LayoutRect> {
    let mut rects = rects.filter(|r| r.width > 0 && r.height > 0);
    let first = rects.next()?;
    let (mut x0, mut y0) = (first.x, first.y);
    let (mut x1, mut y1) = (first.x + first.width, first.y + first.height);
    for r in rects {
        x0 = x0.min(r.x);
        y0 = y0.min(r.y);
        x1 = x1.max(r.x + r.width);
        y1 = y1.max(r.y + r.height);
    }
    Some(LayoutRect {
        x: x0,
        y: y0,
        width: x1 - x0,
        height: y1 - y0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gesture(kind: &str, phase: &str, value: f64) -> GestureEvent {
        GestureEvent {
            gesture: kind.into(),
            phase: phase.into(),
            value,
            x: 0.5,
            y: 0.5,
        }
    }

    #[test]
    fn pinch_wobble_does_not_commit_but_zoom_and_rotation_share_a_session() {
        let mut pinch = PinchSession::default();
        assert_eq!(pinch.event(&gesture("zoom", "began", 0.)), None);
        assert_eq!(pinch.event(&gesture("rotate", "began", 0.)), None);
        for _ in 0..20 {
            assert_eq!(pinch.event(&gesture("zoom", "changed", 0.015)), None);
            assert_eq!(pinch.event(&gesture("zoom", "changed", -0.015)), None);
        }
        assert!(!pinch.committed);
        assert!(matches!(pinch.event(&gesture("zoom", "changed", 0.2)),
            Some(PinchAction::Commit { scale, .. }) if scale > 1.));
        assert!(
            matches!(pinch.event(&gesture("zoom", "changed", 0.25 / pinch.scale - 1.)),
            Some(PinchAction::Update { scale, rotation: 0. }) if (scale - 0.25).abs() < 1e-9)
        );
        assert_eq!(
            pinch.event(&gesture("rotate", "changed", -12.)),
            Some(PinchAction::Update {
                scale: pinch.scale,
                rotation: -12.
            })
        );
        assert_eq!(pinch.event(&gesture("zoom", "ended", 0.)), None);
        assert_eq!(
            pinch.event(&gesture("rotate", "ended", 0.)),
            Some(PinchAction::Finish(PointerGesturePhase::End))
        );
        assert!(!pinch.committed);
    }

    #[test]
    fn proximity_cancels_pinch_and_tip_up_only_ends_implicit_range() {
        let mut pinch = PinchSession::default();
        pinch.event(&gesture("rotate", "began", 0.));
        assert!(matches!(
            pinch.event(&gesture("rotate", "changed", 4.)),
            Some(PinchAction::Commit { .. })
        ));
        let mut palm = PalmRejection::default();
        let now = Instant::now();
        let proximity = |entering| {
            InputCmd::Proximity(Proximity {
                entering,
                x: 0.5,
                y: 0.5,
            })
        };
        let pencil = |phase| {
            InputCmd::Pencil(Pencil {
                phase,
                x: 0.5,
                y: 0.5,
                pressure: 0.5,
                azimuth: 0.,
                altitude: 1.,
                rotation: 0.,
                t: None,
            })
        };
        assert!(palm.observe(&proximity(true), now));
        assert_eq!(
            pinch.cancel(),
            Some(PinchAction::Finish(PointerGesturePhase::Cancel))
        );
        assert_eq!(pinch.cancel(), None);
        assert!(!palm.observe(&pencil(PencilPhase::Down), now));
        assert!(!palm.observe(&pencil(PencilPhase::Up), now));
        assert!(palm.blocks(now + Duration::from_secs(1)));
        assert!(!palm.observe(&proximity(false), now));
        assert!(palm.blocks(now + Duration::from_millis(299)));
        assert!(!palm.blocks(now + PALM_COOLDOWN));
        assert!(palm.observe(&pencil(PencilPhase::Move), now));
        assert!(!palm.observe(&pencil(PencilPhase::Up), now));
        assert!(palm.blocks(now));
        assert!(!palm.blocks(now + PALM_COOLDOWN));
    }

    #[test]
    #[ignore = "requires an isolated niri output with Blender focused"]
    fn live_niri_pinch_probe() {
        assert!(
            !std::path::Path::new("/dev/uinput").exists(),
            "run in an isolated /dev"
        );
        assert!(std::env::var_os("OD_TEST_ISOLATED_PEN").is_some());
        let output = std::env::var("OD_TEST_INPUT_OUTPUT").expect("isolated test output");
        let mut input = InputInjector::start(&output, 1., Some(pen::Map::full()), 4. / 3.).unwrap();
        let wait = |ms| std::thread::sleep(Duration::from_millis(ms));
        let mark = |name: &str| {
            eprintln!(
                "{:.3} {name}",
                std::time::UNIX_EPOCH.elapsed().unwrap().as_secs_f64()
            );
        };
        let scroll = |phase: &str, dx, dy| Scroll {
            dx,
            dy,
            phase: Some(phase.into()),
            x: Some(0.5),
            y: Some(0.5),
        };
        let pinch = |input: &mut InputInjector, name, kind, delta, drift| {
            if drift {
                input.scroll(&scroll("began", 0., 0.));
                input.scroll(&scroll("changed", 0.5, -0.5));
                wait(80);
            }
            mark(name);
            input.gesture(&gesture(kind, "began", 0.));
            if drift {
                input.gesture(&gesture("rotate", "began", 0.));
            }
            for _ in 0..14 {
                input.gesture(&gesture(kind, "changed", delta));
                if drift {
                    input.scroll(&scroll("changed", 0.5, -0.5));
                }
                wait(24);
            }
            input.gesture(&gesture(kind, "ended", 0.));
            if drift {
                input.gesture(&gesture("rotate", "ended", 0.));
                input.scroll(&scroll("ended", 0., 0.));
            }
        };
        input.move_to(0.5, 0.5);
        wait(400);
        pinch(&mut input, "zoom-in", "zoom", 0.025, true);
        wait(450);
        pinch(&mut input, "zoom-out", "zoom", -0.10, true);
        wait(450);
        pinch(&mut input, "roll-positive", "rotate", 2.5, false);
        wait(450);
        pinch(&mut input, "roll-negative", "rotate", -2.5, false);
        wait(450);

        for (shift, mode) in [(false, "orbit"), (true, "pan")] {
            let mut keyboard = shift.then(|| {
                let mut child =
                    std::process::Command::new(std::env::var_os("OD_TEST_SHIFT").unwrap())
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::piped())
                        .spawn()
                        .unwrap();
                use std::io::Read as _;
                let mut ready = [0];
                child
                    .stdout
                    .as_mut()
                    .unwrap()
                    .read_exact(&mut ready)
                    .unwrap();
                assert_eq!(ready, [b'R']);
                child
            });
            for (direction, dx, dy) in [
                ("+X", 10., 0.),
                ("-X", -10., 0.),
                ("+Y", 0., 10.),
                ("-Y", 0., -10.),
            ] {
                mark(&format!("{mode}{direction}"));
                input.scroll(&scroll("began", 0., 0.));
                input.gesture(&gesture("zoom", "began", 0.));
                input.gesture(&gesture("rotate", "began", 0.));
                for i in 0..14 {
                    let sign = if i % 2 == 0 { 1. } else { -1. };
                    input.gesture(&gesture("zoom", "changed", sign * 0.015));
                    input.gesture(&gesture("rotate", "changed", sign));
                    input.scroll(&scroll("changed", dx, dy));
                    wait(22);
                }
                input.gesture(&gesture("zoom", "ended", 0.));
                input.gesture(&gesture("rotate", "ended", 0.));
                input.scroll(&scroll("ended", 0., 0.));
                wait(440);
            }
            if let Some(child) = &mut keyboard {
                drop(child.stdin.take());
                assert!(child.wait().unwrap().success());
            }
        }

        let palm = |input: &mut InputInjector| {
            for phase in [TouchPhase::Began, TouchPhase::Moved, TouchPhase::Ended] {
                input.touch(&Touch {
                    phase,
                    x: 0.5,
                    y: 0.5,
                    button: None,
                    t: None,
                });
            }
            input.scroll(&scroll("began", 0., 0.));
            input.scroll(&scroll("changed", 60., 60.));
            input.scroll(&scroll("ended", 0., 0.));
            for (phase, delta) in [("began", 0.), ("changed", 0.4), ("ended", 0.)] {
                input.gesture(&gesture("zoom", phase, delta));
            }
        };
        mark("hover-palm");
        input.proximity(&Proximity {
            entering: true,
            x: 0.5,
            y: 0.5,
        });
        palm(&mut input);
        wait(400);
        mark("draw-palm");
        for phase in [PencilPhase::Down, PencilPhase::Move, PencilPhase::Up] {
            input.pencil(&Pencil {
                phase,
                x: 0.5,
                y: 0.5,
                pressure: 0.5,
                azimuth: 0.,
                altitude: 1.,
                rotation: 0.,
                t: None,
            });
            palm(&mut input);
            wait(60);
        }
        mark("cooldown-palm");
        input.proximity(&Proximity {
            entering: false,
            x: 0.5,
            y: 0.5,
        });
        wait(60);
        palm(&mut input);
        wait(400);
        pinch(&mut input, "post-cooldown", "zoom", 0.07, false);
        wait(400);
        mark("done");
        input.reset_input();
    }

    fn r(x: i32, y: i32, width: i32, height: i32) -> LayoutRect {
        LayoutRect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn the_layout_box_contains_every_output() {
        let both = union([r(0, 0, 1512, 982), r(-1920, -100, 1920, 1080)].into_iter()).unwrap();
        assert_eq!(both, r(-1920, -100, 3432, 1082));
        assert_eq!(union([r(0, 0, 0, 0)].into_iter()), None);
        assert_eq!(union(std::iter::empty()), None);
    }
}
