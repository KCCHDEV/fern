import Foundation

struct Request {
    var method: String
    var path: String
    var query: [String: String]
    var headers: [String: String]
    var body: Data
}

enum ParseResult {
    case incomplete
    case bad
    case request(Request)
}

private let maxRequestBytes = 1_000_000

/// Parses one HTTP/1.1 request from the bytes received so far.
func parseRequest(_ data: Data) -> ParseResult {
    if data.count > maxRequestBytes { return .bad }
    guard let end = data.range(of: Data("\r\n\r\n".utf8)) else { return .incomplete }
    guard let head = String(data: data[..<end.lowerBound], encoding: .utf8) else { return .bad }
    var lines = head.components(separatedBy: "\r\n")
    let first = lines.removeFirst().split(separator: " ")
    guard first.count == 3, let url = URLComponents(string: String(first[1])) else { return .bad }
    var headers: [String: String] = [:]
    for line in lines {
        guard let colon = line.firstIndex(of: ":") else { return .bad }
        headers[line[..<colon].lowercased()] = line[line.index(after: colon)...].trimmingCharacters(in: .whitespaces)
    }
    let length = Int(headers["content-length"] ?? "0") ?? -1
    if length < 0 { return .bad }
    let bodyStart = end.upperBound
    if data.count - bodyStart < length { return .incomplete }
    var query: [String: String] = [:]
    for item in url.queryItems ?? [] { query[item.name] = item.value ?? "" }
    return .request(Request(method: String(first[0]), path: url.path, query: query, headers: headers,
                            body: data[bodyStart..<(bodyStart + length)]))
}

struct Response {
    var status: Int
    var body: Data

    static func json(_ object: Any, status: Int = 200) -> Response {
        let data = (try? JSONSerialization.data(withJSONObject: object, options: [.sortedKeys])) ?? Data("{}".utf8)
        return Response(status: status, body: data)
    }

    static func error(_ status: Int, _ code: String, _ message: String) -> Response {
        .json(["error": code, "message": message], status: status)
    }

    var bytes: Data {
        let head = "HTTP/1.1 \(status) \(HTTPURLResponse.localizedString(forStatusCode: status))\r\n"
            + "Content-Type: application/json\r\nContent-Length: \(body.count)\r\nConnection: close\r\n\r\n"
        return Data(head.utf8) + body
    }
}
