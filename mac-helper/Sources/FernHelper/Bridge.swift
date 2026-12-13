import EventKit
import Foundation

enum HelperError: Error {
    case accessDenied
    case notFound
    case bad(String)
}

private let iso: ISO8601DateFormatter = {
    let f = ISO8601DateFormatter()
    f.formatOptions = [.withInternetDateTime]
    f.timeZone = TimeZone.current
    return f
}()
private let isoFraction: ISO8601DateFormatter = {
    let f = ISO8601DateFormatter()
    f.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
    return f
}()

func parseDate(_ s: String?) -> Date? {
    guard let s else { return nil }
    return iso.date(from: s) ?? isoFraction.date(from: s)
}

func formatDate(_ d: Date?) -> Any {
    guard let d else { return NSNull() }
    return iso.string(from: d)
}

/// EventKit only. No business logic: core decides what to write and where.
final class Bridge {
    private let store = EKEventStore()
    private let queue = DispatchQueue(label: "fern.bridge")
    private var cursor = 0
    private var waiters: [(since: Int, done: (Int) -> Void, id: UUID)] = []

    init() {
        NotificationCenter.default.addObserver(forName: .EKEventStoreChanged, object: store, queue: nil) { [weak self] _ in
            self?.bump()
        }
    }

    // MARK: access

    private func status(_ type: EKEntityType) -> String {
        switch EKEventStore.authorizationStatus(for: type) {
        case .notDetermined: return "notDetermined"
        case .restricted: return "restricted"
        case .denied: return "denied"
        default: return "granted" // .authorized (macOS 13) and .fullAccess (14+)
        }
    }

    func statusJSON() -> [String: Any] {
        ["version": helperVersion, "calendarAccess": status(.event), "remindersAccess": status(.reminder)]
    }

    func requestAccess(_ done: @escaping () -> Void) {
        let group = DispatchGroup()
        if #available(macOS 14.0, *) {
            group.enter(); store.requestFullAccessToEvents { _, _ in group.leave() }
            group.enter(); store.requestFullAccessToReminders { _, _ in group.leave() }
        } else {
            group.enter(); store.requestAccess(to: .event) { _, _ in group.leave() }
            group.enter(); store.requestAccess(to: .reminder) { _, _ in group.leave() }
        }
        group.notify(queue: queue, execute: done)
    }

    private func require(_ type: EKEntityType) throws {
        if status(type) != "granted" { throw HelperError.accessDenied }
    }

    // MARK: changes (long poll)

    private func bump() {
        queue.async {
            self.cursor += 1
            let ready = self.waiters.filter { $0.since != self.cursor }
            self.waiters.removeAll { $0.since != self.cursor }
            ready.forEach { $0.done(self.cursor) }
        }
    }

    func waitForChange(since: Int, timeout: Double, done: @escaping (Int) -> Void) {
        queue.async {
            if since != self.cursor { return done(self.cursor) }
            let id = UUID()
            self.waiters.append((since, done, id))
            self.queue.asyncAfter(deadline: .now() + min(max(timeout, 1), 60)) {
                guard let i = self.waiters.firstIndex(where: { $0.id == id }) else { return }
                self.waiters.remove(at: i).done(self.cursor)
            }
        }
    }

    // MARK: calendars

    func calendars() throws -> [[String: Any]] {
        var out: [[String: Any]] = []
        for (type, kind) in [(EKEntityType.event, "event"), (.reminder, "reminder")] where status(type) == "granted" {
            for c in store.calendars(for: type) {
                out.append(["id": c.calendarIdentifier, "title": c.title, "source": c.source.title,
                            "sourceType": Int(c.source.sourceType.rawValue), "allowsModifications": c.allowsContentModifications, "kind": kind])
            }
        }
        return out
    }

    private func calendar(_ id: String?, _ type: EKEntityType) throws -> EKCalendar {
        guard let id else {
            guard let d = (type == .event ? store.defaultCalendarForNewEvents : store.defaultCalendarForNewReminders()) else {
                throw HelperError.bad("no default calendar")
            }
            return d
        }
        guard let c = store.calendar(withIdentifier: id) else { throw HelperError.notFound }
        return c
    }

    // MARK: events

    private func eventJSON(_ e: EKEvent) -> [String: Any] {
        ["id": e.eventIdentifier ?? "", "externalId": e.calendarItemExternalIdentifier ?? "", "calendarId": e.calendar.calendarIdentifier,
         "title": e.title ?? "", "notes": e.notes ?? "", "start": formatDate(e.startDate), "end": formatDate(e.endDate),
         "allDay": e.isAllDay, "modified": formatDate(e.lastModifiedDate)]
    }

    func events(from: Date?, to: Date?, calendarId: String?) throws -> [[String: Any]] {
        try require(.event)
        let cals = try calendarId.map { [try calendar($0, .event)] }
        let start = from ?? Date().addingTimeInterval(-30 * 86400)
        let end = to ?? Date().addingTimeInterval(365 * 86400)
        // shortcut: EventKit caps one predicate at four years; fine for the default window.
        return store.events(matching: store.predicateForEvents(withStart: start, end: end, calendars: cals)).map(eventJSON)
    }

    private func apply(_ e: EKEvent, _ b: [String: Any]) throws {
        guard let title = b["title"] as? String, let start = parseDate(b["start"] as? String), let end = parseDate(b["end"] as? String) else {
            throw HelperError.bad("title, start and end are required")
        }
        e.title = title
        e.notes = b["notes"] as? String
        e.startDate = start
        e.endDate = end
        e.isAllDay = b["allDay"] as? Bool ?? false
    }

    func createEvent(_ b: [String: Any]) throws -> String {
        try require(.event)
        let e = EKEvent(eventStore: store)
        e.calendar = try calendar(b["calendarId"] as? String, .event)
        try apply(e, b)
        try store.save(e, span: .thisEvent, commit: true)
        return e.eventIdentifier ?? ""
    }

    func updateEvent(_ id: String, _ b: [String: Any]) throws {
        try require(.event)
        guard let e = store.event(withIdentifier: id) else { throw HelperError.notFound }
        try apply(e, b)
        try store.save(e, span: .thisEvent, commit: true)
    }

    func deleteEvent(_ id: String) throws {
        try require(.event)
        guard let e = store.event(withIdentifier: id) else { throw HelperError.notFound }
        try store.remove(e, span: .thisEvent, commit: true)
    }

    // MARK: reminders

    private func reminderJSON(_ r: EKReminder) -> [String: Any] {
        let due = r.dueDateComponents.flatMap { Calendar(identifier: .gregorian).date(from: $0) }
        return ["id": r.calendarItemIdentifier, "calendarId": r.calendar.calendarIdentifier, "title": r.title ?? "",
                "notes": r.notes ?? "", "due": formatDate(due), "completed": r.isCompleted, "modified": formatDate(r.lastModifiedDate)]
    }

    func reminders(list: String?, includeCompleted: Bool, done: @escaping (Result<[[String: Any]], HelperError>) -> Void) {
        do {
            try require(.reminder)
            let cals = try list.map { [try calendar($0, .reminder)] }
            store.fetchReminders(matching: store.predicateForReminders(in: cals)) { found in
                done(.success((found ?? []).filter { includeCompleted || !$0.isCompleted }.map(self.reminderJSON)))
            }
        } catch { done(.failure(error as? HelperError ?? .bad("\(error)"))) }
    }

    private func apply(_ r: EKReminder, _ b: [String: Any]) throws {
        guard let title = b["title"] as? String else { throw HelperError.bad("title is required") }
        r.title = title
        r.notes = b["notes"] as? String
        r.isCompleted = b["completed"] as? Bool ?? false
        if let due = parseDate(b["due"] as? String) {
            r.dueDateComponents = Calendar(identifier: .gregorian).dateComponents(in: .current, from: due)
        } else {
            r.dueDateComponents = nil
        }
    }

    func createReminder(_ b: [String: Any]) throws -> String {
        try require(.reminder)
        let r = EKReminder(eventStore: store)
        r.calendar = try calendar(b["listId"] as? String, .reminder)
        try apply(r, b)
        try store.save(r, commit: true)
        return r.calendarItemIdentifier
    }

    private func reminder(_ id: String) throws -> EKReminder {
        guard let r = store.calendarItem(withIdentifier: id) as? EKReminder else { throw HelperError.notFound }
        return r
    }

    func updateReminder(_ id: String, _ b: [String: Any]) throws {
        try require(.reminder)
        let r = try reminder(id)
        try apply(r, b)
        try store.save(r, commit: true)
    }

    func deleteReminder(_ id: String) throws {
        try require(.reminder)
        try store.remove(try reminder(id), commit: true)
    }
}
