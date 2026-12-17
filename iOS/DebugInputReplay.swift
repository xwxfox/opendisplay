#if DEBUG
import Foundation
import UIKit

/// Local benchmark trace. Coordinates use osu!standard's 512 × 384 playfield.
@MainActor
enum DebugInputReplay {
    private struct Event: Sendable {
        let ms: Int
        let kind: Int
        let a: Int
        let b: Int

        init?(_ line: Substring) {
            let values = line.split(separator: ",", omittingEmptySubsequences: false).map { Int($0) }
            guard values.count == 4, let time = values[0], let type = values[1],
                  let first = values[2], let second = values[3],
                  (0...3_600_000).contains(time) else { return nil }
            (ms, kind, a, b) = (time, type, first, second)
            switch kind {
            case 0:
                guard (0...512).contains(a), (0...384).contains(b) else { return nil }
            case 1:
                guard [27, 29].contains(a), (0...1).contains(b) else { return nil }
            default:
                return nil
            }
        }
    }

    static func run(receiver: StreamReceiver) async {
        let defaults = UserDefaults.standard
        guard defaults.bool(forKey: "debugInputReplay"),
              let geometry = defaults.string(forKey: "debugInputReplayPlayfield") else { return }
        let rect = geometry.split(separator: ",").compactMap { Double($0) }
        guard rect.count == 4, rect.allSatisfy({ (0...1).contains($0) }),
              rect[2] > 0, rect[3] > 0, rect[0] + rect[2] <= 1, rect[1] + rect[3] <= 1 else {
            Log.info("input replay: invalid normalized playfield")
            return
        }

        let events: [Event]
        do {
            events = try await Task.detached(priority: .utility) { try load() }.value
        } catch {
            Log.info("input replay: cannot read trace: \(error)")
            return
        }

        let pencil = defaults.bool(forKey: "debugInputReplayPencil")
        while !receiver.connected || !receiver.macSupportsHardwareInput {
            guard !Task.isCancelled else { return }
            try? await Task.sleep(nanoseconds: 100_000_000)
        }
        guard let connection = receiver.debugInputReplayConnection else { return }
        let requestedDelay = defaults.object(forKey: "debugInputReplayDelay") == nil
            ? 5 : defaults.integer(forKey: "debugInputReplayDelay")
        let delay = UInt64(min(60, max(0, requestedDelay)))
        Log.info("input replay: armed, starts in \(delay)s")
        try? await Task.sleep(nanoseconds: delay * 1_000_000_000)
        guard receiver.connected, receiver.debugInputReplayConnection == connection,
              UIApplication.shared.applicationState == .active,
              !Task.isCancelled else { return }

        let started = DispatchTime.now().uptimeNanoseconds
        var keys: Set<Int> = []
        var point: (Double, Double)?
        var sent = 0
        var lateAim = 0
        defer {
            // On disconnect the sender resets owned input; only release keys
            // while this same connection is still live.
            if receiver.debugInputReplayConnection == connection {
                for key in keys {
                    receiver.sendHardwareKey(.init(code: key, down: false, mod: 0))
                }
                if pencil, let point {
                    receiver.sendProximity(entering: false, x: point.0, y: point.1)
                }
            }
            Log.info("input replay: sent \(sent)/\(events.count), skipped late aim \(lateAim)")
        }

        for event in events {
            let deadline = started + UInt64(event.ms) * 1_000_000
            let now = DispatchTime.now().uptimeNanoseconds
            if now < deadline { try? await Task.sleep(nanoseconds: deadline - now) }
            guard receiver.connected, receiver.debugInputReplayConnection == connection,
                  UIApplication.shared.applicationState == .active,
                  !Task.isCancelled else { return }
            let actual = DispatchTime.now().uptimeNanoseconds
            let lateness = actual > deadline ? actual - deadline : 0
            guard lateness <= 100_000_000 else { return }
            if event.kind == 0 {
                if lateness > 12_000_000 {
                    lateAim += 1
                    continue
                }
                let x = rect[0] + Double(event.a) / 512 * rect[2]
                let y = rect[1] + Double(event.b) / 384 * rect[3]
                if pencil {
                    receiver.sendPencil(phase: "hover", x: x, y: y, pressure: 0,
                                        azimuth: 0, altitude: .pi / 2, rotation: 0)
                } else {
                    receiver.sendHardwarePointer(.init(phase: .moved, x: x, y: y,
                                                       button: 1, clicks: 1, mod: 0))
                }
                point = (x, y)
            } else {
                let down = event.b == 1
                if down { keys.insert(event.a) } else { keys.remove(event.a) }
                receiver.sendHardwareKey(.init(code: event.a, down: down, mod: 0))
            }
            sent += 1
        }
    }

    private nonisolated static func load() throws -> [Event] {
        let directory = try FileManager.default.url(for: .documentDirectory, in: .userDomainMask,
                                                    appropriateFor: nil, create: false)
        let url = directory.appendingPathComponent("input-replay.csv")
        let data = try FileHandle(forReadingFrom: url).read(upToCount: 64 * 1024 * 1024) ?? Data()
        guard data.count < 64 * 1024 * 1024, let text = String(data: data, encoding: .utf8) else {
            throw CocoaError(.fileReadCorruptFile)
        }
        var events: [Event] = []
        for line in text.split(whereSeparator: \.isNewline) {
            guard let event = Event(line), event.ms >= (events.last?.ms ?? 0) else {
                throw CocoaError(.fileReadCorruptFile)
            }
            events.append(event)
        }
        guard !events.isEmpty else { throw CocoaError(.fileReadCorruptFile) }
        return events
    }
}
#endif
