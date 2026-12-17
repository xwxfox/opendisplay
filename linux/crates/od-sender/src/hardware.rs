//! Physical keyboard, mouse and multi-touch input from the iPad, injected as
//! real Linux input devices through `/dev/uinput`.
//!
//! The compositor protocols this sender already uses (`zwlr_virtual_pointer_v1`
//! and `zwp_virtual_keyboard_v1`) do not cover keyboard layout, raw relative
//! motion, high-resolution wheels or multi-touch gestures in one place, and the
//! X11 and GNOME/KDE paths do not share them. A synthetic evdev device does:
//! libinput, Xorg's libinput driver and every compositor see the same thing as
//! plugged-in hardware.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;

use opendisplay_proto::control::{
    GestureEvent, HardwareKey, HardwareScroll, PreciseScroll, RelativePointer, Scroll, Touch,
    TouchPhase,
};
use tracing::{debug, warn};

use crate::pen;

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const SYN_REPORT: u16 = 0;

const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_DESTROY: libc::c_ulong = 0x5502;
const UI_DEV_SETUP: libc::c_ulong = 0x405c_5503;
const UI_ABS_SETUP: libc::c_ulong = 0x401c_5504;
const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
const UI_SET_RELBIT: libc::c_ulong = 0x4004_5566;
const UI_SET_ABSBIT: libc::c_ulong = 0x4004_5567;
const UI_SET_PROPBIT: libc::c_ulong = 0x4004_556e;

const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_TOUCH: u16 = 0x14a;
const BTN_TOOL_FINGER: u16 = 0x145;
const INPUT_PROP_DIRECT: u16 = 0x01;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const REL_WHEEL: u16 = 0x08;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL_HI_RES: u16 = 0x0b;
const REL_HWHEEL_HI_RES: u16 = 0x0c;

const KEY_LEFTCTRL: u16 = 29;
const KEY_LEFTSHIFT: u16 = 42;
const KEY_LEFTALT: u16 = 56;
const KEY_LEFTMETA: u16 = 125;
const KEY_RIGHTCTRL: u16 = 97;
const KEY_RIGHTSHIFT: u16 = 54;
const KEY_RIGHTALT: u16 = 100;
const KEY_RIGHTMETA: u16 = 126;

const WHEEL_DETENT: i32 = 120;

#[repr(C)]
#[derive(Clone, Copy)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: InputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[repr(C)]
struct AbsSetup {
    code: u16,
    pad: u16,
    absinfo: AbsInfo,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct InputEvent {
    time: libc::timeval,
    type_: u16,
    code: u16,
    value: i32,
}

struct Device {
    file: File,
}

impl Device {
    fn open(
        name: &str,
        product: u16,
        keys: &[u16],
        rels: &[u16],
        abs: &[(u16, AbsInfo)],
        props: &[u16],
    ) -> io::Result<Self> {
        let file = OpenOptions::new().write(true).open("/dev/uinput")?;
        let fd = file.as_raw_fd();
        if !keys.is_empty() {
            set_bit(fd, UI_SET_EVBIT, EV_KEY)?;
        }
        if !rels.is_empty() {
            set_bit(fd, UI_SET_EVBIT, EV_REL)?;
        }
        if !abs.is_empty() {
            set_bit(fd, UI_SET_EVBIT, EV_ABS)?;
        }
        for key in keys {
            set_bit(fd, UI_SET_KEYBIT, *key)?;
        }
        for rel in rels {
            set_bit(fd, UI_SET_RELBIT, *rel)?;
        }
        for (code, info) in abs {
            set_bit(fd, UI_SET_ABSBIT, *code)?;
            let setup = AbsSetup {
                code: *code,
                pad: 0,
                absinfo: *info,
            };
            if unsafe { libc::ioctl(fd, UI_ABS_SETUP, &setup) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        for prop in props {
            set_bit(fd, UI_SET_PROPBIT, *prop)?;
        }
        let mut setup = UinputSetup {
            id: InputId {
                bustype: 0x03,
                vendor: 0x0d15,
                product,
                version: 1,
            },
            name: [0; 80],
            ff_effects_max: 0,
        };
        let bytes = name.as_bytes();
        if bytes.len() >= setup.name.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "input device name too long",
            ));
        }
        setup.name[..bytes.len()].copy_from_slice(bytes);
        if unsafe { libc::ioctl(fd, UI_DEV_SETUP, &setup) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::ioctl(fd, UI_DEV_CREATE) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // udev and libinput open the new node asynchronously.
        std::thread::sleep(std::time::Duration::from_millis(50));
        debug!("input: {name} added");
        Ok(Self { file })
    }

    fn emit(&mut self, events: &[(u16, u16, i32)]) -> io::Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let zero = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        let mut frame = Vec::with_capacity(events.len() + 1);
        for &(type_, code, value) in events {
            frame.push(InputEvent {
                time: zero,
                type_,
                code,
                value,
            });
        }
        frame.push(InputEvent {
            time: zero,
            type_: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        });
        let bytes = unsafe {
            std::slice::from_raw_parts(
                frame.as_ptr().cast::<u8>(),
                std::mem::size_of_val(frame.as_slice()),
            )
        };
        self.file.write_all(bytes)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        unsafe {
            libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY);
        }
    }
}

fn set_bit(fd: i32, request: libc::c_ulong, bit: u16) -> io::Result<()> {
    if unsafe { libc::ioctl(fd, request, bit as libc::c_int) } < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

struct Keyboard {
    device: Device,
    pressed: HashSet<u16>,
}

impl Keyboard {
    fn open() -> io::Result<Self> {
        let mut keys: Vec<u16> = (1..=127).filter(|&code| code != 116).collect();
        keys.extend(183..=194);
        let device = Device::open("OpenDisplay Keyboard", 0x0103, &keys, &[], &[], &[])?;
        Ok(Self {
            device,
            pressed: HashSet::new(),
        })
    }

    fn key(&mut self, usage: u16, down: bool) -> io::Result<()> {
        let Some(code) = linux_key(usage) else {
            return Ok(());
        };
        if down {
            if !self.pressed.insert(code) {
                debug!("INJECT key hid=0x{usage:04x} evdev={code} down ignored duplicate");
                return Ok(());
            }
        } else if !self.pressed.remove(&code) {
            debug!("INJECT key hid=0x{usage:04x} evdev={code} up ignored orphan");
            return Ok(());
        }
        debug!("INJECT key hid=0x{usage:04x} evdev={code} down={down}");
        self.device.emit(&[(EV_KEY, code, i32::from(down))])
    }

    fn release_all(&mut self) -> io::Result<()> {
        let codes: Vec<u16> = self.pressed.drain().collect();
        for code in codes {
            self.device.emit(&[(EV_KEY, code, 0)])?;
        }
        Ok(())
    }
}

struct Mouse {
    device: Device,
    pressed: HashSet<u16>,
    motion_x: f64,
    motion_y: f64,
    wheel_x: f64,
    wheel_y: f64,
    high_x: f64,
    high_y: f64,
}

impl Mouse {
    fn open() -> io::Result<Self> {
        let keys = [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE];
        let rels = [
            REL_X,
            REL_Y,
            REL_WHEEL,
            REL_HWHEEL,
            REL_WHEEL_HI_RES,
            REL_HWHEEL_HI_RES,
        ];
        let device = Device::open("OpenDisplay Mouse", 0x0104, &keys, &rels, &[], &[])?;
        Ok(Self {
            device,
            pressed: HashSet::new(),
            motion_x: 0.0,
            motion_y: 0.0,
            wheel_x: 0.0,
            wheel_y: 0.0,
            high_x: 0.0,
            high_y: 0.0,
        })
    }

    fn motion(&mut self, dx: f64, dy: f64) -> io::Result<()> {
        if !dx.is_finite() || !dy.is_finite() {
            return Ok(());
        }
        self.motion_x += dx;
        self.motion_y += dy;
        let x = self.motion_x.trunc().clamp(-32767.0, 32767.0) as i32;
        let y = self.motion_y.trunc().clamp(-32767.0, 32767.0) as i32;
        self.motion_x -= x as f64;
        self.motion_y -= y as f64;
        let mut events = Vec::new();
        if x != 0 {
            events.push((EV_REL, REL_X, x));
        }
        if y != 0 {
            events.push((EV_REL, REL_Y, y));
        }
        if events.is_empty() {
            return Ok(());
        }
        self.device.emit(&events)
    }

    fn button(&mut self, number: u8, down: bool) -> io::Result<()> {
        let code = match number {
            1 => BTN_LEFT,
            2 => BTN_RIGHT,
            3 => BTN_MIDDLE,
            _ => return Ok(()),
        };
        if down {
            if !self.pressed.insert(code) {
                return Ok(());
            }
        } else if !self.pressed.remove(&code) {
            return Ok(());
        }
        self.device.emit(&[(EV_KEY, code, i32::from(down))])
    }

    fn scroll(&mut self, dx: f64, dy: f64, high_res: bool) -> io::Result<()> {
        if !dx.is_finite() || !dy.is_finite() {
            return Ok(());
        }
        let mut events = Vec::new();
        if high_res {
            self.high_x += dx;
            self.high_y += dy;
            let x = self.high_x.trunc() as i32;
            let y = self.high_y.trunc() as i32;
            self.high_x -= x as f64;
            self.high_y -= y as f64;
            if x != 0 {
                events.push((EV_REL, REL_HWHEEL_HI_RES, x));
            }
            if y != 0 {
                events.push((EV_REL, REL_WHEEL_HI_RES, y));
            }
        } else {
            self.wheel_x += dx;
            self.wheel_y += dy;
            let x = (self.wheel_x / WHEEL_DETENT as f64).trunc() as i32;
            let y = (self.wheel_y / WHEEL_DETENT as f64).trunc() as i32;
            self.wheel_x -= (x * WHEEL_DETENT) as f64;
            self.wheel_y -= (y * WHEEL_DETENT) as f64;
            if x != 0 {
                events.push((EV_REL, REL_HWHEEL, x));
            }
            if y != 0 {
                events.push((EV_REL, REL_WHEEL, y));
            }
        }
        self.device.emit(&events)
    }

    fn release_all(&mut self) -> io::Result<()> {
        let buttons: Vec<u16> = self.pressed.drain().collect();
        for code in buttons {
            self.device.emit(&[(EV_KEY, code, 0)])?;
        }
        Ok(())
    }
}

struct Touchscreen {
    device: Device,
    map: pen::Map,
    aspect: f64,
    active: bool,
    contacts: u8,
    center: (f64, f64),
    spread: f64,
    angle: f64,
    /// A contact change is waiting for the batch flush: the input thread drains all
    /// queued control messages before writing one touchscreen report, so pan + pinch
    /// + rotate arriving from the iPad together become one uinput frame instead of three.
    dirty: bool,
    last: Option<(bool, u8, f64, f64, f64, f64)>,
}

impl Touchscreen {
    fn open(map: pen::Map, aspect: f64) -> io::Result<Self> {
        let mut abs = vec![
            (ABS_MT_SLOT, AbsInfo::new(0, 1)),
            (ABS_MT_TRACKING_ID, AbsInfo::new(-1, 65535)),
            (ABS_MT_POSITION_X, AbsInfo::new(0, 65535)),
            (ABS_MT_POSITION_Y, AbsInfo::new(0, 65535)),
            (ABS_X, AbsInfo::new(0, 65535)),
            (ABS_Y, AbsInfo::new(0, 65535)),
        ];
        abs.sort_by_key(|(code, _)| *code);
        let keys = [BTN_TOUCH, BTN_TOOL_FINGER];
        let device = Device::open(
            "OpenDisplay Touch",
            0x0105,
            &keys,
            &[],
            &abs,
            &[INPUT_PROP_DIRECT],
        )?;
        Ok(Self {
            device,
            map,
            aspect: if aspect.is_finite() && aspect > 0.0 {
                aspect.clamp(0.1, 10.0)
            } else {
                4.0 / 3.0
            },
            active: false,
            contacts: 0,
            center: (0.5, 0.5),
            spread: 0.08,
            angle: 0.0,
            dirty: false,
            last: None,
        })
    }

    /// Two contacts: zoom and rotate. A fresh two-finger gesture starts from
    /// the neutral spread and angle; adding a second finger to an active
    /// one-finger pan does too.
    fn begin(&mut self, center: (f64, f64)) -> io::Result<()> {
        self.center = center;
        if !self.active || self.contacts < 2 {
            self.spread = 0.08;
            self.angle = 0.0;
        }
        self.active = true;
        self.contacts = 2;
        self.emit()
    }

    /// One contact: a touchscreen pan/scroll drag. Desktop touchscreens and
    /// Krita pan with one finger; two moving contacts are zoom/rotate there.
    fn single_begin(&mut self, center: (f64, f64)) -> io::Result<()> {
        self.center = center;
        if !self.active {
            self.spread = 0.08;
            self.angle = 0.0;
        }
        self.active = true;
        self.contacts = 1;
        self.emit()
    }

    fn single_move(&mut self, center: (f64, f64)) -> io::Result<()> {
        if !self.active || self.contacts != 1 {
            return Ok(());
        }
        self.center = center;
        self.emit()
    }

    fn move_to(&mut self, center: (f64, f64)) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        self.center = center;
        self.emit()
    }

    fn zoom(&mut self, delta: f64) -> io::Result<()> {
        if !delta.is_finite() {
            return Ok(());
        }
        self.spread = (self.spread * (1.0 + delta)).clamp(0.01, 0.45);
        self.emit()
    }

    fn rotate(&mut self, degrees: f64) -> io::Result<()> {
        if !degrees.is_finite() {
            return Ok(());
        }
        self.angle += degrees.to_radians();
        self.emit()
    }

    fn end(&mut self) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        self.active = false;
        self.emit()?;
        self.contacts = 0;
        self.spread = 0.08;
        self.angle = 0.0;
        Ok(())
    }

    fn emit(&mut self) -> io::Result<()> {
        self.dirty = true;
        Ok(())
    }

    /// Write the latest contact state once for a batch of queued input messages.
    fn flush(&mut self) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        self.dirty = false;
        let state = (
            self.active,
            self.contacts,
            self.center.0,
            self.center.1,
            self.spread,
            self.angle,
        );
        if self.last == Some(state) {
            return Ok(());
        }
        self.last = Some(state);
        // spread is a fraction of the output height; dividing x by the output
        // aspect keeps the two contacts the same physical distance apart in
        // every direction, so rotating cannot change their distance and look
        // like an unintended pinch.
        let dx = self.spread * self.angle.cos() / self.aspect;
        let dy = self.spread * self.angle.sin();
        let (ax, ay) = self.map.point(self.center.0 - dx, self.center.1 - dy);
        let (bx, by) = self.map.point(self.center.0 + dx, self.center.1 + dy);
        debug!(
            "INJECT touchframe active={} contacts={} center=({:.4},{:.4}) spread={:.4} angle={:.2} p0=({ax},{ay}) p1=({bx},{by})",
            self.active,
            self.contacts,
            self.center.0,
            self.center.1,
            self.spread,
            self.angle.to_degrees()
        );
        let mut events = Vec::with_capacity(16);
        for (slot, x, y) in [(0u16, ax, ay), (1, bx, by)] {
            let present = self.active && (slot == 0 || self.contacts >= 2);
            events.push((EV_ABS, ABS_MT_SLOT, slot as i32));
            if present {
                events.push((EV_ABS, ABS_MT_TRACKING_ID, 100 + slot as i32));
                events.push((EV_ABS, ABS_MT_POSITION_X, x));
                events.push((EV_ABS, ABS_MT_POSITION_Y, y));
            } else {
                events.push((EV_ABS, ABS_MT_TRACKING_ID, -1));
            }
        }
        events.push((EV_KEY, BTN_TOUCH, i32::from(self.active)));
        events.push((EV_KEY, BTN_TOOL_FINGER, i32::from(self.active)));
        if self.active {
            events.push((EV_ABS, ABS_X, ax));
            events.push((EV_ABS, ABS_Y, ay));
        }
        self.device.emit(&events)
    }
}

impl AbsInfo {
    const fn new(minimum: i32, maximum: i32) -> Self {
        Self {
            value: 0,
            minimum,
            maximum,
            fuzz: 0,
            flat: 0,
            resolution: 0,
        }
    }
}

pub struct Hardware {
    keyboard: Option<Keyboard>,
    mouse: Option<Mouse>,
    touch: Option<Touchscreen>,
    zooming: bool,
    panning: bool,
    zoom_active: bool,
    rotate_active: bool,
}

impl Hardware {
    /// No uinput devices: for a remote display where local input would hit
    /// the wrong seat.
    pub fn disabled() -> Self {
        Self {
            keyboard: None,
            mouse: None,
            touch: None,
            zooming: false,
            panning: false,
            zoom_active: false,
            rotate_active: false,
        }
    }

    pub fn open(touch_map: Option<pen::Map>, aspect: f64) -> Self {
        let keyboard = Keyboard::open()
            .map_err(|e| warn!("keyboard injection unavailable: {e}"))
            .ok();
        let mouse = Mouse::open()
            .map_err(|e| warn!("mouse injection unavailable: {e}"))
            .ok();
        let touch = touch_map.and_then(|map| match Touchscreen::open(map, aspect) {
            Ok(t) => Some(t),
            Err(e) => {
                warn!("touch injection unavailable: {e}");
                None
            }
        });
        debug!(
            "hardware opened keyboard={} mouse={} touch={}",
            keyboard.is_some(),
            mouse.is_some(),
            touch.is_some()
        );
        Self {
            keyboard,
            mouse,
            touch,
            zooming: false,
            panning: false,
            zoom_active: false,
            rotate_active: false,
        }
    }

    pub fn has_keyboard(&self) -> bool {
        self.keyboard.is_some()
    }

    pub fn has_mouse(&self) -> bool {
        self.mouse.is_some()
    }

    pub fn has_touch(&self) -> bool {
        self.touch.is_some()
    }

    pub fn key(&mut self, input: &HardwareKey) {
        if linux_key(input.code).is_none() {
            warn!(
                "key: unmapped HID usage 0x{:04x} down={} mod={:#x}",
                input.code, input.down, input.modifiers
            );
            return;
        }
        if let Some(keyboard) = self.keyboard.as_mut() {
            if let Err(e) = keyboard.key(input.code, input.down) {
                warn!("keyboard: {e}");
            }
        } else {
            warn!(
                "key: keyboard device unavailable HID 0x{:04x} down={}",
                input.code, input.down
            );
        }
    }

    pub fn relative_pointer(&mut self, input: &RelativePointer) {
        let Some(mouse) = self.mouse.as_mut() else {
            return;
        };
        debug!(
            "INJECT uinput relative phase={} dx={:.2} dy={:.2} button={}",
            input.phase, input.dx, input.dy, input.button
        );
        if let Err(e) = mouse.motion(input.dx, input.dy) {
            warn!("mouse motion: {e}");
        }
        match input.phase.as_str() {
            "began" => {
                if let Err(e) = mouse.button(input.button, true) {
                    warn!("mouse button: {e}");
                }
            }
            "ended" | "cancelled" => {
                if let Err(e) = mouse.button(input.button, false) {
                    warn!("mouse button: {e}");
                }
            }
            _ => {}
        }
    }

    pub fn precise_scroll(&mut self, input: &PreciseScroll) {
        if let Some(mouse) = self.mouse.as_mut() {
            debug!(
                "INJECT uinput preciseScroll phase={} dx={:.2} dy={:.2}",
                input.phase, input.dx, input.dy
            );
            if let Err(e) = mouse.scroll(input.dx, input.dy, true) {
                warn!("mouse scroll: {e}");
            }
        }
    }

    pub fn hardware_scroll(&mut self, input: &HardwareScroll) {
        if let Some(mouse) = self.mouse.as_mut() {
            debug!(
                "INJECT uinput hardwareScroll dx={:.2} dy={:.2}",
                input.dx, input.dy
            );
            if let Err(e) = mouse.scroll(input.dx, input.dy, false) {
                warn!("mouse scroll: {e}");
            }
        }
    }

    /// A single finger from the iPad, as one touchscreen contact. Touch in
    /// the applications is navigation (the pencil paints), so the contact
    /// reaches them through `wl_touch` instead of a virtual mouse button.
    pub fn touch(&mut self, input: &Touch) {
        let center = (input.x.clamp(0.0, 1.0), input.y.clamp(0.0, 1.0));
        let two_finger = self.panning || self.zoom_active || self.rotate_active;
        debug!(
            "INJECT touchscreen finger phase={:?} center=({:.4},{:.4}) two_finger={two_finger} button={:?}",
            input.phase, center.0, center.1, input.button
        );
        if two_finger {
            return;
        }
        let Some(touch) = self.touch.as_mut() else {
            debug!("INJECT touchscreen finger ignored: no touch device");
            return;
        };
        match input.phase {
            TouchPhase::Began => {
                let _ = touch.single_begin(center);
            }
            TouchPhase::Moved => {
                let _ = touch.single_move(center);
            }
            TouchPhase::Ended | TouchPhase::Cancelled => {
                if touch.active && touch.contacts == 1 {
                    let _ = touch.end();
                }
            }
        }
    }

    /// Two-finger pan from the iPad. It is two touchscreen contacts moving
    /// together, the same contact pair pinch/rotation uses with a neutral
    /// spread and angle, so an application can tell pan (two contacts) from
    /// a single finger (one contact).
    pub fn scroll(&mut self, input: &Scroll) {
        let Some(phase) = input.phase.as_deref() else {
            debug!("INJECT scroll missing phase");
            return;
        };
        let center = (input.x.unwrap_or(0.5), input.y.unwrap_or(0.5));
        debug!(
            "INJECT touch pan phase={phase} center=({:.4},{:.4}) panning={} zoom={} rotate={}",
            center.0, center.1, self.panning, self.zoom_active, self.rotate_active
        );
        match phase {
            "began" => {
                self.panning = true;
                if let Some(touch) = self.touch.as_mut() {
                    if self.zoom_active || self.rotate_active {
                        let _ = touch.move_to(center);
                    } else {
                        let _ = touch.begin(center);
                    }
                }
            }
            "changed" => {
                if let Some(touch) = self.touch.as_mut() {
                    if touch.active {
                        let _ = touch.move_to(center);
                    } else if !self.zoom_active && !self.rotate_active {
                        let _ = touch.begin(center);
                    }
                }
            }
            "ended" | "cancelled" => {
                self.panning = false;
                self.end_touch_if_idle();
            }
            _ => {}
        }
    }

    /// Pinch and rotation. With a virtual touchscreen the app receives the
    /// same two-finger gesture as a real panel; without one, fall back to
    /// Control + high-resolution wheel steps for canvas zoom.
    pub fn gesture(&mut self, gesture: &GestureEvent) {
        let center = (gesture.x, gesture.y);
        debug!(
            "INJECT touch gesture kind={} phase={} value={:.4} center=({:.4},{:.4}) touch={}",
            gesture.gesture,
            gesture.phase,
            gesture.value,
            center.0,
            center.1,
            self.touch.is_some()
        );
        if self.touch.is_some() {
            match gesture.gesture.as_str() {
                "zoom" => match gesture.phase.as_str() {
                    "began" => {
                        self.zoom_active = true;
                        if let Some(touch) = self.touch.as_mut() {
                            let _ = touch.begin(center);
                        }
                    }
                    "changed" => {
                        if let Some(touch) = self.touch.as_mut() {
                            touch.center = center;
                            let _ = touch.zoom(gesture.value);
                        }
                    }
                    "ended" | "cancelled" => {
                        self.zoom_active = false;
                        self.end_touch_if_idle();
                    }
                    _ => {}
                },
                "rotate" => match gesture.phase.as_str() {
                    "began" => {
                        self.rotate_active = true;
                        if let Some(touch) = self.touch.as_mut() {
                            let _ = touch.begin(center);
                        }
                    }
                    "changed" => {
                        if let Some(touch) = self.touch.as_mut() {
                            touch.center = center;
                            let _ = touch.rotate(gesture.value);
                        }
                    }
                    "ended" | "cancelled" => {
                        self.rotate_active = false;
                        self.end_touch_if_idle();
                    }
                    _ => {}
                },
                other => debug!("INJECT gesture ignored: unknown kind {other}"),
            }
            return;
        }
        let Some(keyboard) = self.keyboard.as_mut() else {
            debug!("INJECT gesture fallback: no keyboard");
            return;
        };
        let Some(mouse) = self.mouse.as_mut() else {
            debug!("INJECT gesture fallback: no mouse");
            return;
        };
        if gesture.gesture == "zoom" {
            match gesture.phase.as_str() {
                "began" => {
                    if !self.zooming {
                        self.zooming = true;
                        let _ = keyboard.key(0xE0, true); // Left Control
                    }
                }
                "changed" => {
                    let amount = gesture.value * 24.0;
                    if amount.is_finite() && amount != 0.0 {
                        let _ = mouse.scroll(0.0, amount, true);
                    }
                }
                "ended" | "cancelled" if self.zooming => {
                    self.zooming = false;
                    let _ = keyboard.key(0xE0, false);
                }
                _ => {}
            }
        }
    }

    fn end_touch_if_idle(&mut self) {
        if self.panning || self.zoom_active || self.rotate_active {
            return;
        }
        if let Some(touch) = self.touch.as_mut() {
            let _ = touch.end();
        }
    }

    /// Emit the touchscreen report for all input commands processed in this batch.
    pub fn flush_touch(&mut self) {
        if let Some(touch) = self.touch.as_mut()
            && let Err(e) = touch.flush()
        {
            warn!("touch: {e}");
        }
    }

    /// End only touchscreen contacts and gestures. Palm rejection must not
    /// release keys or mouse buttons the user is still holding.
    pub fn stop_touch(&mut self) {
        if let Some(touch) = self.touch.as_mut() {
            let _ = touch.end();
        }
        self.panning = false;
        self.zoom_active = false;
        self.rotate_active = false;
    }

    pub fn reset(&mut self) {
        debug!(
            "INJECT hardware reset keys={} buttons={} panning={} zoom={} rotate={}",
            self.keyboard.as_ref().map_or(0, |k| k.pressed.len()),
            self.mouse.as_ref().map_or(0, |m| m.pressed.len()),
            self.panning,
            self.zoom_active,
            self.rotate_active
        );
        if let Some(keyboard) = self.keyboard.as_mut() {
            let _ = keyboard.release_all();
        }
        if let Some(mouse) = self.mouse.as_mut() {
            let _ = mouse.release_all();
        }
        if let Some(touch) = self.touch.as_mut() {
            let _ = touch.end();
        }
        self.zooming = false;
        self.panning = false;
        self.zoom_active = false;
        self.rotate_active = false;
    }
}

impl Drop for Hardware {
    fn drop(&mut self) {
        self.reset();
        self.flush_touch();
    }
}

/// HID Keyboard/Keypad usage → Linux evdev key code.
fn linux_key(usage: u16) -> Option<u16> {
    let letters = [
        30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17,
        45, 21, 44,
    ];
    if (4..=29).contains(&usage) {
        return Some(letters[(usage - 4) as usize]);
    }
    let digits = [2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
    if (30..=39).contains(&usage) {
        return Some(digits[(usage - 30) as usize]);
    }
    let code = match usage {
        40 => 28, // Return
        41 => 1,  // Escape
        42 => 14, // Backspace
        43 => 15, // Tab
        44 => 57, // Space
        45 => 12, // -
        46 => 13, // =
        47 => 26, // [
        48 => 27, // ]
        49 => 43, // backslash
        51 => 39, // ;
        52 => 40, // '
        53 => 41, // `
        54 => 51, // ,
        55 => 52, // .
        56 => 53, // /
        57 => 58, // Caps Lock
        58..=68 => 59 + (usage - 58),
        69 => 70,  // Num Lock
        70 => 69,  // Scroll Lock
        73 => 110, // Insert
        74 => 102, // Home
        75 => 104, // Page Up
        76 => 111, // Delete
        77 => 107, // End
        78 => 109, // Page Down
        79 => 106, // Right
        80 => 105, // Left
        81 => 108, // Down
        82 => 103, // Up
        85 => 55,  // keypad *
        86 => 74,  // keypad -
        87 => 78,  // keypad +
        89..=98 => [79, 80, 81, 75, 76, 77, 71, 72, 73, 82][(usage - 89) as usize],
        99 => 83, // keypad .
        100 => 117,
        103 => 127, // Application
        224 => KEY_LEFTCTRL,
        225 => KEY_LEFTSHIFT,
        226 => KEY_LEFTALT,
        227 => KEY_LEFTMETA,
        228 => KEY_RIGHTCTRL,
        229 => KEY_RIGHTSHIFT,
        230 => KEY_RIGHTALT,
        231 => KEY_RIGHTMETA,
        135 => 99,  // Print Screen
        137 => 70,  // Scroll Lock
        144 => 119, // Pause
        _ => return None,
    };
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hid_letters_digits_and_modifiers_map_to_evdev() {
        assert_eq!(linux_key(4), Some(30)); // A
        assert_eq!(linux_key(29), Some(44)); // Z
        assert_eq!(linux_key(30), Some(2)); // 1
        assert_eq!(linux_key(39), Some(11)); // 0
        assert_eq!(linux_key(40), Some(28)); // Return
        assert_eq!(linux_key(44), Some(57)); // Space
        assert_eq!(linux_key(227), Some(KEY_LEFTMETA));
        assert_eq!(linux_key(79), Some(106)); // Right
    }

    #[test]
    fn unknown_usages_are_ignored() {
        assert_eq!(linux_key(0), None);
        assert_eq!(linux_key(0xFFFF), None);
        assert_eq!(linux_key(104), None); // Power is not forwarded.
    }
}
