import CoreGraphics
import AppKit
import Darwin

/// System double-click thresholds. Interval is public API; distance is read from
/// AppKit's `NSDoubleClickDistance()` (same value the Window Server uses).
private enum SystemClickMetrics {
    static var interval: TimeInterval { NSEvent.doubleClickInterval }

    static var distance: CGFloat {
        doubleClickDistanceFn?() ?? 4
    }

    private typealias DoubleClickDistanceFn = @convention(c) () -> CGFloat
    private static let doubleClickDistanceFn: DoubleClickDistanceFn? = {
        guard let handle = dlopen("/System/Library/Frameworks/AppKit.framework/AppKit", RTLD_LAZY),
              let sym = dlsym(handle, "NSDoubleClickDistance") else { return nil }
        return unsafeBitCast(sym, to: DoubleClickDistanceFn.self)
    }()
}

/// Turns normalized touch coordinates from the phone into mouse events on a
/// target display. Touch semantics: finger down = left button down, finger
/// move = drag, finger up = button up — i.e. the phone acts as a touchscreen.
final class InputInjector {

    private let displayID: CGDirectDisplayID
    private var isDown = false
    private var rightDown = false
    private var middleDown = false
    private var penDown = false
    /// Tablet button bits from Pencil double-tap and squeeze. The tip is bit 0.
    private var penButtons: Int64 = 0
    private var lastPenPoint: CGPoint?
    private var lastPenPressure: Double = 0
    private var lastPenTilt: (Double, Double) = (0, 0)
    private var lastPenRotation: Double = 0
    // A real event source (vs nil) plus non-zero clickState on down/up: menu
    // tracking treats sourceless/zero-click synthetic clicks as malformed — menus
    // open but their tracking session breaks, leaving zombie menu windows
    // composited on the display (visible in the stream, unclickable).
    private let source = CGEventSource(stateID: .hidSystemState)
    // Synthetic OpenDisplay tablet — conspicuous in logs; not Wacom (0x056A) or
    // typical small driver IDs (1, 2, …).
    private let tabletVendorID: Int64 = 0x0D15       // "ODIS"
    private let tabletProductID: Int64 = 0x0101
    private let deviceID: Int64 = 424242
    private let pointerID: Int64 = 0x0D02              // pen tip
    private let vendorPointerType: Int64 = 0x0802    // Grip Pen (what apps expect)
    private let capabilityMask: Int64 = 0x05C7       // pressure + tilt + rotation + buttons
    private var inRange = false

    // Pencil-only synthetic click counting — tablet events don't get click
    // state from the Window Server, so we mirror macOS double-click prefs here.
    private struct PenClickSession {
        let downLocation: CGPoint
        let clickState: Int
    }

    private struct PenCompletedClick {
        let upTime: CFAbsoluteTime
        let downLocation: CGPoint
        let clickState: Int
    }

    private var penClickSession: PenClickSession?
    private var penLastClick: PenCompletedClick?

    init(displayID: CGDirectDisplayID) {
        self.displayID = displayID
    }

    static func ensureAccessibilityPermission() -> Bool {
        let options = [kAXTrustedCheckOptionPrompt.takeUnretainedValue(): true] as CFDictionary
        let trusted = AXIsProcessTrustedWithOptions(options)
        if !trusted {
            Log.info("Accessibility permission missing — prompt requested")
        }
        return trusted
    }

    private func validPoint(_ x: Double, _ y: Double) -> Bool {
        x.isFinite && y.isFinite && (0...1).contains(x) && (0...1).contains(y)
    }

    private func validDelta(_ dx: Double, _ dy: Double) -> Bool {
        dx.isFinite && dy.isFinite && abs(dx) <= 10000 && abs(dy) <= 10000
    }

    /// x/y are normalized [0,1] in video space (origin top-left).
    func handleTouch(phase: String, x: Double, y: Double, button: String = "left") {
        guard validPoint(x, y) else { return }
        let bounds = CGDisplayBounds(displayID)   // global CG coords, y-down
        let point = CGPoint(
            x: bounds.origin.x + x * bounds.width,
            y: bounds.origin.y + y * bounds.height
        )
        let right = button == "right"
        let middle = button == "middle"
        let cgButton: CGMouseButton = right ? .right : (middle ? .center : .left)
        let held = right ? rightDown : (middle ? middleDown : isDown)

        let type: CGEventType
        // Click count on the release. A cancel means "a second finger joined,
        // this was a scroll, not a tap" — but there is no CGEvent for undoing a
        // press, and a plain up over the press point is indistinguishable from a
        // click, so every two-finger scroll opened whatever was under finger one.
        // Releasing with clickCount 0 keeps the button state honest while telling
        // AppKit and WebKit not to synthesize a click. Only the cancel path gets
        // 0: a zero-click *down* is what breaks menu tracking (see above).
        var clickState = 1
        switch phase {
        case "began":
            guard !held else { return }
            if right {
                type = .rightMouseDown
                rightDown = true
            } else if middle {
                type = .otherMouseDown
                middleDown = true
            } else {
                type = .leftMouseDown
                isDown = true
            }
        case "moved":
            if right {
                type = rightDown ? .rightMouseDragged : .mouseMoved
            } else if middle {
                type = middleDown ? .otherMouseDragged : .mouseMoved
            } else {
                type = isDown ? .leftMouseDragged : .mouseMoved
            }
        case "ended", "cancelled":
            guard held else { return }
            if right {
                type = .rightMouseUp
                rightDown = false
            } else if middle {
                type = .otherMouseUp
                middleDown = false
            } else {
                type = .leftMouseUp
                isDown = false
            }
            if phase == "cancelled" { clickState = 0 }
        default:
            return
        }

        guard let event = CGEvent(mouseEventSource: source, mouseType: type,
                                  mouseCursorPosition: point, mouseButton: cgButton) else { return }
        event.setIntegerValueField(.mouseEventClickState, value: Int64(clickState))
        event.post(tap: .cghidEventTap)
    }

    /// dx/dy in display pixels, natural-scrolling sign from the phone.
    /// Scroll events take points, so convert via the display's pixel scale.
    /// The optional phase turns a two-finger pan into a real continuous
    /// trackpad scroll instead of standalone wheel ticks.
    private var scrollRemainderX = 0.0
    private var scrollRemainderY = 0.0
    private var scrollActive = false

    func handleScroll(dx: Double, dy: Double, phase: String? = nil) {
        guard validDelta(dx, dy) else { return }
        let bounds = CGDisplayBounds(displayID)
        let scale = bounds.width > 0 ? Double(CGDisplayPixelsWide(displayID)) / bounds.width : 2
        guard phase != nil else {
            guard let event = CGEvent(scrollWheelEvent2Source: source, units: .pixel,
                                      wheelCount: 2,
                                      wheel1: Int32((dy / scale).rounded()),
                                      wheel2: Int32((dx / scale).rounded()),
                                      wheel3: 0) else { return }
            event.post(tap: .cghidEventTap)
            return
        }
        let phaseValue: Int64
        switch phase {
        case "began": phaseValue = 1
        case "changed": phaseValue = 2
        case "ended": phaseValue = 4
        case "cancelled": phaseValue = 8
        default: return
        }
        if phase == "began" {
            scrollRemainderX = 0
            scrollRemainderY = 0
            scrollActive = true
        }
        if phase == "ended" || phase == "cancelled" {
            guard scrollActive else { return }
            scrollActive = false
            postScroll(dx: 0, dy: 0, phase: phaseValue)
            scrollRemainderX = 0
            scrollRemainderY = 0
            return
        }
        scrollActive = true
        scrollRemainderX += dx / scale
        scrollRemainderY += dy / scale
        let wheelX = Int32(scrollRemainderX.rounded(.towardZero))
        let wheelY = Int32(scrollRemainderY.rounded(.towardZero))
        scrollRemainderX -= Double(wheelX)
        scrollRemainderY -= Double(wheelY)
        guard wheelX != 0 || wheelY != 0 else { return }
        postScroll(dx: wheelX, dy: wheelY, phase: phaseValue)
    }

    private func postScroll(dx: Int32, dy: Int32, phase: Int64) {
        guard let event = CGEvent(scrollWheelEvent2Source: source, units: .pixel,
                                  wheelCount: 2, wheel1: dy, wheel2: dx, wheel3: 0) else { return }
        if let field = CGEventField(rawValue: 88) {
            event.setIntegerValueField(field, value: 1)   // continuous
        }
        if let field = CGEventField(rawValue: 99) {
            event.setIntegerValueField(field, value: phase)
        }
        if let field = CGEventField(rawValue: 100) {
            event.setIntegerValueField(field, value: 1)   // one scroll gesture
        }
        event.post(tap: .cghidEventTap)
    }

    func handleProximity(entering: Bool, x: Double, y: Double) {
        guard validPoint(x, y) else { return }
        if !entering {
            penDown = false
            penButtons = 0
        }
        setProximity(entering: entering, at: screenPoint(nx: x, ny: y))
    }

    func handlePencil(phase: String, x: Double, y: Double,
                      pressure: Double, azimuth: Double, altitude: Double,
                      rotation: Double) {
        guard validPoint(x, y),
              pressure.isFinite, azimuth.isFinite, altitude.isFinite, rotation.isFinite else { return }
        let p = screenPoint(nx: x, ny: y)
        if phase == "down", !inRange {
            setProximity(entering: true, at: p)
        }
        let (tiltX, tiltY) = deriveTilt(azimuth: azimuth, altitude: altitude)
        lastPenPoint = p
        lastPenPressure = pressure
        lastPenTilt = (tiltX, tiltY)
        lastPenRotation = rotation

        switch phase {
        case "down":
            postTabletPoint(phase: .down, x: x, y: y, pressure: pressure,
                            tiltX: tiltX, tiltY: tiltY, rotation: rotation,
                            buttons: penButtons)
            penDown = true
        case "move":
            if penDown {
                postTabletPoint(phase: .drag, x: x, y: y, pressure: pressure,
                                tiltX: tiltX, tiltY: tiltY, rotation: rotation,
                                buttons: penButtons)
            } else {
                postTabletPoint(phase: .hover, x: x, y: y, pressure: 0,
                                tiltX: tiltX, tiltY: tiltY, rotation: rotation,
                                buttons: penButtons)
            }
        case "up":
            if penDown {
                postTabletPoint(phase: .up, x: x, y: y, pressure: 0,
                                tiltX: tiltX, tiltY: tiltY, rotation: rotation,
                                buttons: penButtons)
                penDown = false
            }
        case "hover":
            if penDown {
                postTabletPoint(phase: .up, x: x, y: y, pressure: 0,
                                tiltX: tiltX, tiltY: tiltY, rotation: rotation,
                                buttons: penButtons)
                penDown = false
            }
            postTabletPoint(phase: .hover, x: x, y: y, pressure: 0,
                            tiltX: tiltX, tiltY: tiltY, rotation: rotation,
                            buttons: penButtons)
        default:
            return
        }
    }

    /// A Pencil side gesture as a tablet button. "tap" is the first stylus
    /// button, "squeeze" the second; apps map them like Wacom barrel buttons.
    func handlePencilButton(button: String, down: Bool,
                            x: Double?, y: Double?, rotation: Double?) {
        let bit: Int64
        switch button {
        case "tap": bit = 1 << 1
        case "squeeze": bit = 1 << 2
        default: return
        }
        if down {
            penButtons |= bit
        } else {
            penButtons &= ~bit
        }
        let p: CGPoint
        if let x, let y {
            guard validPoint(x, y) else { return }
            p = screenPoint(nx: x, ny: y)
            lastPenPoint = p
        } else {
            p = lastPenPoint ?? currentCursor()
        }
        if let rotation, !rotation.isFinite { return }
        if !inRange { setProximity(entering: true, at: p) }
        if let rotation { lastPenRotation = rotation }
        let phase: PointPhase = penDown ? .drag : .hover
        postTabletPoint(phase: phase,
                        x: x, y: y,
                        pressure: penDown ? lastPenPressure : 0,
                        tiltX: lastPenTilt.0, tiltY: lastPenTilt.1,
                        rotation: lastPenRotation,
                        buttons: penButtons)
    }

    /// A recognized pinch, rotation or two-finger double-tap. macOS has no
    /// public CGEvent for these; the field numbers are the ones its own
    /// trackpad events use (see PortalInjector and PROTOCOL.md 6.8).
    func handleGesture(kind: String, phase: String, value: Double,
                       x: Double, y: Double) {
        guard validPoint(x, y), value.isFinite else { return }
        let phaseValue: Double
        switch phase {
        case "began": phaseValue = 1
        case "changed": phaseValue = 2
        case "ended": phaseValue = 4
        case "cancelled": phaseValue = 8
        default: return
        }
        let p = screenPoint(nx: x, ny: y)
        func event(_ fields: [(UInt32, Double)]) -> CGEvent? {
            guard let event = CGEvent(source: source) else { return nil }
            event.location = p
            for (number, value) in [(55, 29.0)] + fields {
                guard let field = CGEventField(rawValue: number) else { return nil }
                event.setDoubleValueField(field, value: value)
            }
            return event
        }
        let gesture: CGEvent?
        switch kind {
        case "zoom":
            gesture = event([(110, 8), (132, phaseValue), (113, value)])
        case "rotate":
            gesture = event([(110, 5), (132, phaseValue), (114, value)])
        case "smartZoom":
            gesture = event([(110, 22), (133, 2)])
        default:
            return
        }
        gesture?.post(tap: .cgSessionEventTap)
    }

    /// Release everything this injector owns. Called when the receiver goes
    /// away, because a stranded mouse button or pen is worse than a missed
    /// final event.
    func reset() {
        if isDown {
            isDown = false
            releaseMouse(.left)
        }
        if rightDown {
            rightDown = false
            releaseMouse(.right)
        }
        if middleDown {
            middleDown = false
            releaseMouse(.center)
        }
        if penDown {
            penDown = false
            postTabletPoint(phase: .up, x: nil, y: nil, pressure: 0,
                            tiltX: lastPenTilt.0, tiltY: lastPenTilt.1,
                            rotation: lastPenRotation, buttons: 0)
        }
        penButtons = 0
        if inRange {
            setProximity(entering: false, at: lastPenPoint ?? currentCursor())
        }
        if scrollActive {
            handleScroll(dx: 0, dy: 0, phase: "cancelled")
        }
    }

    private func releaseMouse(_ button: CGMouseButton) {
        let type: CGEventType
        switch button {
        case .right: type = .rightMouseUp
        case .center: type = .otherMouseUp
        default: type = .leftMouseUp
        }
        guard let event = CGEvent(mouseEventSource: source, mouseType: type,
                                  mouseCursorPosition: currentCursor(),
                                  mouseButton: button) else { return }
        event.setIntegerValueField(.mouseEventClickState, value: 0)
        event.post(tap: .cghidEventTap)
    }

    private func setProximity(entering: Bool, at p: CGPoint) {
        guard entering != inRange else { return }
        inRange = entering
        postProximityEvent(entering: entering, at: p)
    }

    private func postProximityEvent(entering: Bool, at p: CGPoint) {
        guard let ev = CGEvent(source: source) else { return }
        ev.type = .tabletProximity
        ev.location = p
        ev.setIntegerValueField(.tabletProximityEventVendorID, value: tabletVendorID)
        ev.setIntegerValueField(.tabletProximityEventTabletID, value: tabletProductID)
        ev.setIntegerValueField(.tabletProximityEventPointerID, value: pointerID)
        ev.setIntegerValueField(.tabletProximityEventDeviceID, value: deviceID)
        ev.setIntegerValueField(.tabletProximityEventSystemTabletID, value: 0)
        ev.setIntegerValueField(.tabletProximityEventPointerType, value: entering ? 1 : 0)
        ev.setIntegerValueField(.tabletProximityEventVendorPointerType, value: vendorPointerType)
        ev.setIntegerValueField(.tabletProximityEventCapabilityMask, value: capabilityMask)
        ev.setIntegerValueField(.tabletProximityEventEnterProximity, value: entering ? 1 : 0)
        ev.flags = .maskNonCoalesced
        ev.post(tap: .cghidEventTap)
    }

    private enum PointPhase { case down, drag, up, hover }

    private func postTabletPoint(phase: PointPhase, x: Double?, y: Double?,
                                 pressure: Double, tiltX: Double, tiltY: Double,
                                 rotation: Double, buttons: Int64 = 0) {
        let p: CGPoint
        if let nx = x, let ny = y { p = screenPoint(nx: nx, ny: ny) }
        else { p = currentCursor() }

        let type: CGEventType
        switch phase {
        case .down:  type = .leftMouseDown
        case .drag:  type = .leftMouseDragged
        case .up:    type = .leftMouseUp
        case .hover: type = .mouseMoved
        }

        guard let ev = CGEvent(mouseEventSource: source, mouseType: type,
                               mouseCursorPosition: p, mouseButton: .left) else { return }
        ev.setIntegerValueField(.mouseEventDeltaX, value: 0)
        ev.setIntegerValueField(.mouseEventDeltaY, value: 0)
        ev.setIntegerValueField(.mouseEventSubtype, value: Int64(CGEventMouseSubtype.tabletPoint.rawValue))
        ev.setIntegerValueField(.tabletEventDeviceID, value: deviceID)
        ev.setDoubleValueField(.mouseEventPressure, value: pressure)
        ev.setIntegerValueField(.tabletEventPointPressure, value: Int64((pressure * 65535.0).rounded()))
        ev.setDoubleValueField(.tabletEventTiltX, value: tiltX)
        ev.setDoubleValueField(.tabletEventTiltY, value: tiltY)
        ev.setDoubleValueField(.tabletEventRotation, value: rotation)
        // Bit 0 is the tip. Double-tap and squeeze arrive as the two side
        // buttons so a drawing app can bind them without knowing the Pencil.
        var pointButtons = buttons
        if phase == .down || phase == .drag { pointButtons |= 1 }
        ev.setIntegerValueField(.tabletEventPointButtons, value: pointButtons)
        switch phase {
        case .down:
            ev.setIntegerValueField(.mouseEventClickState, value: Int64(beginPenClickSession(at: p)))
        case .up:
            ev.setIntegerValueField(.mouseEventClickState, value: Int64(finishPenClickSession(at: p)))
        case .drag, .hover:
            break
        }
        ev.flags = .maskNonCoalesced
        ev.post(tap: .cghidEventTap)
    }

    private func penClickStateForMouseDown(at point: CGPoint) -> Int {
        let now = CFAbsoluteTimeGetCurrent()
        guard let last = penLastClick,
              now - last.upTime <= SystemClickMetrics.interval else {
            return 1
        }
        let dx = point.x - last.downLocation.x
        let dy = point.y - last.downLocation.y
        guard hypot(dx, dy) <= SystemClickMetrics.distance else { return 1 }
        return last.clickState + 1
    }

    private func beginPenClickSession(at point: CGPoint) -> Int {
        let state = penClickStateForMouseDown(at: point)
        penClickSession = PenClickSession(downLocation: point, clickState: state)
        return state
    }

    /// Returns click state for the matching pen mouse-up. Extends the multi-click
    /// chain only when down→up displacement is within the system threshold.
    private func finishPenClickSession(at upLocation: CGPoint) -> Int {
        guard let session = penClickSession else { return 1 }
        penClickSession = nil

        let dx = upLocation.x - session.downLocation.x
        let dy = upLocation.y - session.downLocation.y
        if hypot(dx, dy) <= SystemClickMetrics.distance {
            penLastClick = PenCompletedClick(
                upTime: CFAbsoluteTimeGetCurrent(),
                downLocation: session.downLocation,
                clickState: session.clickState
            )
        } else {
            penLastClick = nil
        }
        return session.clickState
    }

    /// UIKit altitude is radians from the surface (pi/2 = upright); CGEvent tilt
    /// is a unit vector in -1...1, so normalize rather than pass radians through
    /// (unnormalized, a flat pen reads 1.57 and apps that scale tilt by 90 report
    /// impossible angles).
    private func deriveTilt(azimuth: Double, altitude: Double) -> (Double, Double) {
        let mag = min(max(0, Double.pi / 2 - altitude) / (Double.pi / 2), 1)
        return (sin(azimuth) * mag, cos(azimuth) * mag)
    }

    private func screenPoint(nx: Double, ny: Double) -> CGPoint {
        let bounds = CGDisplayBounds(displayID)
        return CGPoint(x: bounds.minX + nx * bounds.width,
                       y: bounds.minY + ny * bounds.height)
    }

    private func currentCursor() -> CGPoint {
        CGEvent(source: source)?.location ?? .zero
    }
}
