//! The sender's half of a session (§1, §5, §6, §8, Appendix A).

use std::time::Duration;

use opendisplay_proto::control::{
    ControlMessage, Cursor, CursorImg, GestureEvent, HardwareKey, HardwarePointer, HardwareScroll,
    Hello, Pencil, PencilButton, Ping, Pong, PreciseScroll, Proximity, RelativePointer, Scroll,
    StreamConfig, Touch, UpdateRequired, Welcome,
};
use opendisplay_proto::video::{Telemetry, encode_video_frame};
use opendisplay_proto::{Deframer, encode_frame, version};

use crate::{CloseReason, LIVENESS_TIMEOUT, Now, PING_INTERVAL, Warned};

#[derive(Debug, Clone)]
pub struct SenderConfig {
    /// Oldest receiver `pv` we support (`welcome.min`).
    pub min_receiver_pv: u32,
    /// Sent when `hello.pv < min_receiver_pv` (§6.2). Required if the floor is above 1.
    pub update_required: Option<UpdateRequired>,
    pub ping_interval: Duration,
    pub liveness_timeout: Duration,
    /// Offer the UDP cursor channel when the receiver advertises `cursorPort`.
    /// Must be false on the USB binding (§6.3).
    pub use_cursor_udp: bool,
    /// Give up on UDP if no `cursorAck` arrives within this (§6.3: "a few seconds").
    pub cursor_ack_timeout: Duration,
}

impl Default for SenderConfig {
    fn default() -> Self {
        Self {
            min_receiver_pv: version::MIN_PEER_PV,
            update_required: None,
            ping_interval: PING_INTERVAL,
            liveness_timeout: LIVENESS_TIMEOUT,
            use_cursor_udp: true,
            cursor_ack_timeout: Duration::from_secs(3),
        }
    }
}

#[derive(Debug)]
pub enum SenderEvent<'a> {
    /// The TCP dial succeeded.
    Connected,
    Bytes(&'a [u8]),
    Tick,
    Disconnected,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SenderAction {
    /// Write this complete wire frame to the receiver.
    Send(Vec<u8>),
    /// Send this datagram to the receiver's `hello.cursorPort` (§6.3).
    SendCursorDatagram(Vec<u8>),
    /// A `hello` arrived: create (first time) or rebuild (repeat) the virtual
    /// display from it and restart capture. The stream must restart with an IDR.
    Hello(Hello),
    /// The next encoded frame must be an IDR carrying SPS/PPS (§5.3).
    RequestKeyframe,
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
    InputReset,
    Proximity(Proximity),
    Stats(serde_json::Value),
    /// Receiver locked; it will come back (§6.1).
    ReceiverSleeping,
    /// Receiver quit for good (§6.1).
    ReceiverClosing,
    Close(CloseReason),
    Warn(String),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SenderCounters {
    pub video_frames: u64,
    pub video_bytes: u64,
    /// Frames dropped while waiting for the encoder to produce the requested IDR.
    pub dropped_awaiting_idr: u64,
    pub kf_requests: u64,
    pub control_ignored: u64,
}

#[derive(Debug)]
pub struct SenderSession {
    cfg: SenderConfig,
    connected: bool,
    deframer: Deframer,
    hello: Option<Hello>,
    receiver_pv: u32,
    need_idr: bool,
    last_rx: Duration,
    next_ping: Duration,
    health: Ping,
    cursor_seq: u64,
    udp_port: Option<u16>,
    udp_started: Option<Duration>,
    udp_acked: bool,
    warned: Warned,
    pub counters: SenderCounters,
}

impl SenderSession {
    pub fn new(cfg: SenderConfig) -> Self {
        Self {
            cfg,
            connected: false,
            deframer: Deframer::for_sender(),
            hello: None,
            receiver_pv: version::IMPLICIT_PV,
            need_idr: true,
            last_rx: Duration::ZERO,
            next_ping: Duration::ZERO,
            health: Ping::default(),
            cursor_seq: 0,
            udp_port: None,
            udp_started: None,
            udp_acked: false,
            warned: Warned::default(),
            counters: SenderCounters::default(),
        }
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    /// The receiver's current `hello`, once it arrived.
    pub fn hello(&self) -> Option<&Hello> {
        self.hello.as_ref()
    }

    pub fn receiver_pv(&self) -> u32 {
        self.receiver_pv
    }

    /// Whether video may be sent yet (§6.1: nothing before `hello`).
    pub fn ready_for_video(&self) -> bool {
        self.connected && self.hello.is_some()
    }

    /// Whether the encoder must produce an IDR next (§5.3).
    pub fn needs_idr(&self) -> bool {
        self.need_idr
    }

    /// Health counters to piggyback on our next `ping` (§6.2).
    pub fn set_health(&mut self, health: Ping) {
        self.health = Ping { t: None, ..health };
    }

    /// The UDP cursor port to send datagrams to while the channel is active.
    pub fn cursor_udp_port(&self) -> Option<u16> {
        self.udp_port
    }

    pub fn handle(&mut self, now: Now, event: SenderEvent<'_>) -> Vec<SenderAction> {
        let mut out = Vec::new();
        match event {
            SenderEvent::Connected => {
                self.connected = true;
                self.deframer.reset();
                self.hello = None;
                self.receiver_pv = version::IMPLICIT_PV;
                self.need_idr = true;
                self.last_rx = now.mono;
                self.next_ping = now.mono + self.cfg.ping_interval;
                self.cursor_seq = 0;
                self.udp_port = None;
                self.udp_started = None;
                self.udp_acked = false;
                self.warned.clear();
                self.counters = SenderCounters::default();
            }
            SenderEvent::Bytes(bytes) => self.on_bytes(now, bytes, &mut out),
            SenderEvent::Tick => self.on_tick(now, &mut out),
            SenderEvent::Disconnected => self.connected = false,
        }
        out
    }

    /// An encoded access unit is ready. `annexb` must use 4-byte start codes
    /// and, for IDR frames, carry SPS and PPS (§5.1); `captured_wall_ms` is the
    /// capture timestamp on our clock. Frames are dropped while an IDR is
    /// pending and before `hello`.
    pub fn push_encoded_frame(
        &mut self,
        now: Now,
        annexb: &[u8],
        is_idr: bool,
        captured_wall_ms: Option<f64>,
    ) -> Vec<SenderAction> {
        if !self.ready_for_video() {
            return vec![];
        }
        if self.need_idr && !is_idr {
            self.counters.dropped_awaiting_idr += 1;
            return vec![];
        }
        if is_idr {
            self.need_idr = false;
        }
        let telemetry = Telemetry {
            cap: captured_wall_ms,
            snd: Some(now.wall_ms),
        };
        let payload = encode_video_frame(Some(&telemetry), annexb);
        self.counters.video_frames += 1;
        self.counters.video_bytes += payload.len() as u64;
        vec![SenderAction::Send(encode_frame(&payload))]
    }

    /// Announce the selected operating point before the first frame and after
    /// each reconfiguration (§6.2).
    pub fn stream_config(&self, cfg: StreamConfig) -> SenderAction {
        self.control(&ControlMessage::StreamConfig(cfg))
    }

    pub fn cursor_image(&self, img: CursorImg) -> SenderAction {
        self.control(&ControlMessage::CursorImg(img))
    }

    /// A cursor position update (§6.2/6.3). Goes over UDP when the channel is
    /// active, mirrored onto TCP until the receiver acknowledged the flow.
    pub fn cursor(&mut self, now: Now, x: f64, y: f64, visible: bool) -> Vec<SenderAction> {
        if !self.ready_for_video() {
            return vec![];
        }
        self.cursor_seq += 1;
        let msg = ControlMessage::Cursor(Cursor {
            x: visible.then_some(x),
            y: visible.then_some(y),
            v: visible as u32,
            s: Some(self.cursor_seq),
        });
        let payload = msg.to_payload().expect("cursor serialises");
        let mut out = Vec::new();
        if self.udp_port.is_some() {
            if self.udp_started.is_none() {
                self.udp_started = Some(now.mono);
            }
            out.push(SenderAction::SendCursorDatagram(payload.clone()));
            if self.udp_acked {
                return out;
            }
        }
        out.push(SenderAction::Send(encode_frame(&payload)));
        out
    }

    fn control(&self, msg: &ControlMessage) -> SenderAction {
        SenderAction::Send(encode_frame(
            &msg.to_payload().expect("well-formed control message"),
        ))
    }

    fn on_bytes(&mut self, now: Now, bytes: &[u8], out: &mut Vec<SenderAction>) {
        if !self.connected {
            return;
        }
        self.last_rx = now.mono;
        self.deframer.push(bytes);
        loop {
            match self.deframer.next_frame() {
                Ok(Some(payload)) => self.on_control(now, &payload, out),
                Ok(None) => break,
                Err(e) => {
                    self.connected = false;
                    out.push(SenderAction::Close(CloseReason::Framing(e)));
                    break;
                }
            }
        }
    }

    fn on_control(&mut self, now: Now, payload: &[u8], out: &mut Vec<SenderAction>) {
        // All receiver-to-sender frames are control messages (§4).
        let msg = match ControlMessage::parse(payload) {
            Ok(m) => m,
            Err(e) => {
                self.counters.control_ignored += 1;
                self.warn_once(format!("ignoring control frame: {e}"), out);
                return;
            }
        };
        match msg {
            ControlMessage::Hello(h) => {
                self.receiver_pv = version::effective_pv(h.pv);
                let port = if self.cfg.use_cursor_udp {
                    h.cursor_port.and_then(|p| u16::try_from(p).ok())
                } else {
                    None
                };
                // An ack was for the old port: datagrams to a new one start
                // over (TCP mirror, ack timer). The same port keeps its ack.
                if port != self.udp_port {
                    self.udp_started = None;
                    self.udp_acked = false;
                }
                self.udp_port = port;
                // No cursor_seq reset here: the sequence is per TCP session
                // (§6.3) and receivers keep their `s > last` floor across a
                // re-sent hello (rotation, `addrs` change); restarting at 1
                // would freeze the cursor until it passed the old mark.
                self.hello = Some(h.clone());
                out.push(SenderAction::Hello(h));
                out.push(self.control(&ControlMessage::Welcome(Welcome {
                    pv: version::PV,
                    min: self.cfg.min_receiver_pv,
                })));
                if self.receiver_pv < self.cfg.min_receiver_pv {
                    let u = self
                        .cfg
                        .update_required
                        .clone()
                        .unwrap_or_else(|| UpdateRequired {
                            target: "receiver".into(),
                            store: String::new(),
                            message: "This receiver is too old for this sender. Please update it."
                                .into(),
                        });
                    out.push(self.control(&ControlMessage::UpdateRequired(u)));
                }
                self.need_idr = true;
                self.counters.kf_requests += 1;
                out.push(SenderAction::RequestKeyframe);
            }
            ControlMessage::Ping(p) => {
                if let Some(t) = p.t {
                    out.push(self.control(&ControlMessage::Pong(Pong { t, mt: now.wall_ms })));
                }
            }
            ControlMessage::Kf => {
                if !self.need_idr {
                    self.need_idr = true;
                    self.counters.kf_requests += 1;
                    out.push(SenderAction::RequestKeyframe);
                }
            }
            ControlMessage::Touch(t) => out.push(SenderAction::Touch(t)),
            ControlMessage::Scroll(s) => out.push(SenderAction::Scroll(s)),
            ControlMessage::Pencil(p) => out.push(SenderAction::Pencil(p)),
            ControlMessage::PencilButton(p) => {
                if self.receiver_pv >= 4 && valid_pencil_button(&p) {
                    out.push(SenderAction::PencilButton(p));
                }
            }
            ControlMessage::Gesture(g) => {
                if self.receiver_pv >= 4 && valid_gesture(&g) {
                    out.push(SenderAction::Gesture(g));
                }
            }
            ControlMessage::Key(k) => {
                if self.receiver_pv >= 4 && valid_modifiers(k.modifiers) {
                    out.push(SenderAction::Key(k));
                }
            }
            ControlMessage::Pointer(p) => {
                if self.receiver_pv >= 4 && valid_pointer(&p) {
                    out.push(SenderAction::Pointer(p));
                }
            }
            ControlMessage::RelativePointer(p) => {
                if self.receiver_pv >= 5 && valid_relative(&p) {
                    out.push(SenderAction::RelativePointer(p));
                }
            }
            ControlMessage::PreciseScroll(s) => {
                if self.receiver_pv >= 6 && valid_precise_scroll(&s) {
                    out.push(SenderAction::PreciseScroll(s));
                }
            }
            ControlMessage::HardwareScroll(s) => {
                if self.receiver_pv >= 4
                    && valid_scroll(&s.dx, &s.dy)
                    && valid_modifiers(s.modifiers)
                {
                    out.push(SenderAction::HardwareScroll(s));
                }
            }
            ControlMessage::InputReset => {
                if self.receiver_pv >= 4 {
                    out.push(SenderAction::InputReset);
                }
            }
            ControlMessage::Proximity(p) => out.push(SenderAction::Proximity(p)),
            ControlMessage::Stats(v) => out.push(SenderAction::Stats(v)),
            ControlMessage::Sleeping => out.push(SenderAction::ReceiverSleeping),
            ControlMessage::Closing => out.push(SenderAction::ReceiverClosing),
            ControlMessage::CursorAck => self.udp_acked = true,
            ControlMessage::Unknown { kind, .. } => {
                self.counters.control_ignored += 1;
                self.warn_once(format!("unknown control type `{kind}`"), out);
            }
            other => {
                self.counters.control_ignored += 1;
                self.warn_once(format!("unexpected `{}` from receiver", other.kind()), out);
            }
        }
    }

    fn on_tick(&mut self, now: Now, out: &mut Vec<SenderAction>) {
        if !self.connected {
            return;
        }
        if now.mono.saturating_sub(self.last_rx) > self.cfg.liveness_timeout {
            self.connected = false;
            out.push(SenderAction::Close(CloseReason::Timeout));
            return;
        }
        if now.mono >= self.next_ping {
            out.push(self.control(&ControlMessage::Ping(self.health.clone())));
            self.next_ping = now.mono + self.cfg.ping_interval;
        }
        if let (Some(started), false, Some(_)) = (self.udp_started, self.udp_acked, self.udp_port) {
            if now.mono.saturating_sub(started) > self.cfg.cursor_ack_timeout {
                self.udp_port = None;
                self.udp_started = None;
                self.warn_once("no cursorAck; cursor stays on TCP".into(), out);
            }
        }
    }

    fn warn_once(&mut self, msg: String, out: &mut Vec<SenderAction>) {
        if let Some(msg) = self.warned.first(msg) {
            out.push(SenderAction::Warn(msg));
        }
    }
}

fn valid_modifiers(m: u32) -> bool {
    m & !0x003f_0000 == 0
}

fn valid_unit(v: f64) -> bool {
    v.is_finite() && (0.0..=1.0).contains(&v)
}

fn valid_scroll(dx: &f64, dy: &f64) -> bool {
    dx.is_finite() && dy.is_finite() && dx.abs() <= 10_000.0 && dy.abs() <= 10_000.0
}

fn valid_phase(phase: &str) -> bool {
    matches!(phase, "began" | "moved" | "ended" | "cancelled")
}

fn valid_pencil_button(p: &PencilButton) -> bool {
    (p.button == "tap" || p.button == "squeeze")
        && p.x.is_none_or(valid_unit)
        && p.y.is_none_or(valid_unit)
        && p.rotation.is_none_or(f64::is_finite)
}

fn valid_gesture(g: &GestureEvent) -> bool {
    matches!(g.gesture.as_str(), "zoom" | "rotate" | "smartZoom")
        && valid_unit(g.x)
        && valid_unit(g.y)
        && g.value.is_finite()
        && matches!(
            g.phase.as_str(),
            "began" | "changed" | "ended" | "cancelled"
        )
}

fn valid_pointer(p: &HardwarePointer) -> bool {
    valid_phase(&p.phase)
        && valid_unit(p.x)
        && valid_unit(p.y)
        && (1..=3).contains(&p.button)
        && (1..=3).contains(&p.clicks)
        && valid_modifiers(p.modifiers)
}

fn valid_relative(p: &RelativePointer) -> bool {
    valid_phase(&p.phase)
        && valid_scroll(&p.dx, &p.dy)
        && (1..=3).contains(&p.button)
        && (1..=3).contains(&p.clicks)
        && valid_modifiers(p.modifiers)
}

fn valid_precise_scroll(s: &PreciseScroll) -> bool {
    matches!(
        s.phase.as_str(),
        "began" | "changed" | "ended" | "cancelled"
    ) && valid_scroll(&s.dx, &s.dy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use opendisplay_proto::control::{
        GestureEvent, HardwareKey, HardwarePointer, HardwareScroll, PencilButton, PreciseScroll,
        RelativePointer, TouchPhase,
    };

    fn session_at(pv: u32) -> (SenderSession, Now) {
        let now = Now::new(Duration::from_secs(1), 1.0);
        let mut session = SenderSession::new(SenderConfig {
            use_cursor_udp: false,
            ..SenderConfig::default()
        });
        session.handle(now, SenderEvent::Connected);
        let hello = format!(r#"{{"type":"hello","pv":{pv}}}"#);
        let mut out = Vec::new();
        session.on_control(now, hello.as_bytes(), &mut out);
        (session, now)
    }

    fn forward(
        session: &mut SenderSession,
        now: Now,
        message: ControlMessage,
    ) -> Vec<SenderAction> {
        let payload = message.to_payload().unwrap();
        let mut out = Vec::new();
        session.on_control(now, &payload, &mut out);
        out
    }

    fn messages() -> Vec<(ControlMessage, u32)> {
        vec![
            (
                ControlMessage::Key(HardwareKey {
                    code: 4,
                    down: true,
                    modifiers: 0,
                }),
                4,
            ),
            (
                ControlMessage::Pointer(HardwarePointer {
                    phase: "moved".into(),
                    x: 0.5,
                    y: 0.5,
                    button: 1,
                    clicks: 1,
                    modifiers: 0,
                }),
                4,
            ),
            (
                ControlMessage::HardwareScroll(HardwareScroll {
                    dx: 1.0,
                    dy: 2.0,
                    modifiers: 0,
                }),
                4,
            ),
            (
                ControlMessage::PencilButton(PencilButton {
                    button: "tap".into(),
                    down: true,
                    x: None,
                    y: None,
                    rotation: None,
                }),
                4,
            ),
            (
                ControlMessage::Gesture(GestureEvent {
                    gesture: "zoom".into(),
                    phase: "changed".into(),
                    value: 0.1,
                    x: 0.5,
                    y: 0.5,
                }),
                4,
            ),
            (
                ControlMessage::RelativePointer(RelativePointer {
                    phase: "moved".into(),
                    dx: 1.0,
                    dy: 2.0,
                    button: 1,
                    clicks: 1,
                    modifiers: 0,
                }),
                5,
            ),
            (
                ControlMessage::PreciseScroll(PreciseScroll {
                    dx: 1.0,
                    dy: 2.0,
                    modifiers: 0,
                    phase: "changed".into(),
                }),
                6,
            ),
        ]
    }

    #[test]
    fn invalid_hardware_payloads_are_dropped() {
        let (mut session, now) = session_at(6);
        let bad = [
            ControlMessage::Pointer(HardwarePointer {
                phase: "began".into(),
                x: 2.0,
                y: 0.5,
                button: 1,
                clicks: 1,
                modifiers: 0,
            }),
            ControlMessage::RelativePointer(RelativePointer {
                phase: "moved".into(),
                dx: 20_000.0,
                dy: 0.0,
                button: 1,
                clicks: 1,
                modifiers: 0,
            }),
            ControlMessage::PreciseScroll(PreciseScroll {
                dx: 0.0,
                dy: 20_000.0,
                modifiers: 0,
                phase: "changed".into(),
            }),
            ControlMessage::Gesture(GestureEvent {
                gesture: "zoom".into(),
                phase: "changed".into(),
                value: 0.5,
                x: 2.0,
                y: 0.5,
            }),
            ControlMessage::PencilButton(PencilButton {
                button: "other".into(),
                down: true,
                x: Some(0.5),
                y: Some(0.5),
                rotation: None,
            }),
        ];
        for message in bad {
            let out = forward(&mut session, now, message.clone());
            assert!(out.is_empty(), "{message:?}: {out:?}");
        }
    }

    #[test]
    fn hardware_messages_follow_the_pv_tier_gates() {
        for pv in 1..=6 {
            let (mut session, now) = session_at(pv);
            for (message, tier) in messages() {
                let out = forward(&mut session, now, message.clone());
                assert_eq!(
                    out.is_empty(),
                    pv < tier,
                    "pv {pv} received {message:?}: {out:?}"
                );
            }
            // Legacy messages still work below every hardware tier.
            let touch = forward(
                &mut session,
                now,
                ControlMessage::Touch(Touch {
                    phase: TouchPhase::Began,
                    x: 0.5,
                    y: 0.5,
                    button: None,
                    t: None,
                }),
            );
            assert!(
                matches!(touch.as_slice(), [SenderAction::Touch(_)]),
                "pv {pv}: {touch:?}"
            );
        }
    }
}
