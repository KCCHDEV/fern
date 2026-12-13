import XCTest
@testable import FernHelper

final class HelperTests: XCTestCase {
    func testVersionIsSet() { XCTAssertFalse(helperVersion.isEmpty) }

    func testParsesRequestWithBodyAcrossChunks() {
        let raw = "POST /v1/events?x=1 HTTP/1.1\r\nHost: a\r\nAuthorization: Bearer t\r\nContent-Length: 5\r\n\r\nhello"
        guard case .incomplete = parseRequest(Data(raw.dropLast(2).utf8)) else { return XCTFail("should wait for more") }
        guard case .request(let r) = parseRequest(Data(raw.utf8)) else { return XCTFail("should parse") }
        XCTAssertEqual(r.method, "POST")
        XCTAssertEqual(r.path, "/v1/events")
        XCTAssertEqual(r.query["x"], "1")
        XCTAssertEqual(r.headers["authorization"], "Bearer t")
        XCTAssertEqual(String(data: r.body, encoding: .utf8), "hello")
    }

    func testRejectsGarbage() {
        guard case .bad = parseRequest(Data("nonsense\r\n\r\n".utf8)) else { return XCTFail("should be bad") }
    }

    func testParsesBothDateShapes() {
        XCTAssertEqual(parseDate("2030-05-01T15:00:00+07:00"), parseDate("2030-05-01T08:00:00.000Z"))
    }
}
