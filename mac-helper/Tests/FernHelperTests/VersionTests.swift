import XCTest
@testable import FernHelper

final class VersionTests: XCTestCase {
    func testVersionIsSet() { XCTAssertFalse(helperVersion.isEmpty) }
}
