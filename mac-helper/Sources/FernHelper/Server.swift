import Foundation
import Network

/// Loopback-only HTTP server for core. Every request needs the bearer token.
final class Server {
    private let token: String
    private let bridge = Bridge()
    private let queue = DispatchQueue(label: "fern.http")
    private var listener: NWListener?

    init(token: String) { self.token = token }

    func start(onReady: @escaping (UInt16) -> Void) throws {
        let params = NWParameters.tcp
        params.requiredLocalEndpoint = NWEndpoint.hostPort(host: "127.0.0.1", port: .any)
        let l = try NWListener(using: params)
        l.newConnectionHandler = { [weak self] c in
            c.start(queue: self?.queue ?? .main)
            self?.receive(c, Data())
        }
        l.stateUpdateHandler = { [weak l] state in
            if case .ready = state, let port = l?.port?.rawValue { onReady(port) }
        }
        l.start(queue: queue)
        listener = l
    }

    private func receive(_ c: NWConnection, _ buffer: Data) {
        c.receive(minimumIncompleteLength: 1, maximumLength: 65536) { [weak self] data, _, finished, error in
            guard let self else { return }
            var buf = buffer
            if let data { buf.append(data) }
            switch parseRequest(buf) {
            case .incomplete:
                if finished || error != nil { c.cancel() } else { self.receive(c, buf) }
            case .bad:
                self.send(c, .error(400, "bad_request", "malformed request"))
            case .request(let r):
                self.route(r) { self.send(c, $0) }
            }
        }
    }

    private func send(_ c: NWConnection, _ r: Response) {
        c.send(content: r.bytes, completion: .contentProcessed { _ in c.cancel() })
    }

    private func fail(_ e: Error) -> Response {
        switch e {
        case HelperError.accessDenied: return .error(403, "access_denied", "grant Calendar/Reminders access to Fern Helper in System Settings")
        case HelperError.notFound: return .error(404, "not_found", "no such item")
        case HelperError.bad(let m): return .error(400, "bad_request", m)
        default: return .error(500, "failed", "\(e)")
        }
    }

    private func body(_ r: Request) -> [String: Any]? {
        (try? JSONSerialization.jsonObject(with: r.body)) as? [String: Any]
    }

    func route(_ r: Request, _ done: @escaping (Response) -> Void) {
        guard r.headers["authorization"] == "Bearer \(token)" else { return done(.error(401, "unauthorized", "bad token")) }
        let parts = r.path.split(separator: "/").map(String.init)
        guard parts.count >= 2, parts[0] == "v1" else { return done(.error(404, "not_found", "unknown path")) }
        let id = parts.count == 3 ? parts[2] : nil
        func run(_ work: () throws -> Response) { do { done(try work()) } catch { done(fail(error)) } }
        switch (r.method, parts[1], id) {
        case ("GET", "status", nil): done(.json(bridge.statusJSON()))
        case ("POST", "access", nil): bridge.requestAccess { done(.json(self.bridge.statusJSON())) }
        case ("GET", "calendars", nil): run { .json(try bridge.calendars()) }
        case ("GET", "events", nil):
            run { .json(try bridge.events(from: parseDate(r.query["from"]), to: parseDate(r.query["to"]), calendarId: r.query["calendar"])) }
        case ("POST", "events", nil):
            run { guard let b = body(r) else { throw HelperError.bad("JSON body required") }; return .json(["id": try bridge.createEvent(b)]) }
        case ("PUT", "events", .some(let id)):
            run { guard let b = body(r) else { throw HelperError.bad("JSON body required") }; try bridge.updateEvent(id, b); return .json([:]) }
        case ("DELETE", "events", .some(let id)): run { try bridge.deleteEvent(id); return .json([:]) }
        case ("GET", "reminders", nil):
            bridge.reminders(list: r.query["list"], includeCompleted: r.query["completed"] == "1") {
                switch $0 { case .success(let l): done(.json(l)); case .failure(let e): done(self.fail(e)) }
            }
        case ("POST", "reminders", nil):
            run { guard let b = body(r) else { throw HelperError.bad("JSON body required") }; return .json(["id": try bridge.createReminder(b)]) }
        case ("PUT", "reminders", .some(let id)):
            run { guard let b = body(r) else { throw HelperError.bad("JSON body required") }; try bridge.updateReminder(id, b); return .json([:]) }
        case ("DELETE", "reminders", .some(let id)): run { try bridge.deleteReminder(id); return .json([:]) }
        case ("GET", "changes", nil):
            bridge.waitForChange(since: Int(r.query["cursor"] ?? "0") ?? 0, timeout: Double(r.query["timeout"] ?? "25") ?? 25) {
                done(.json(["cursor": $0]))
            }
        default: done(.error(404, "not_found", "unknown endpoint"))
        }
    }
}
