import XCTest
@testable import Plug

final class AccountDraftTests: XCTestCase {
    /// What the owner types is trimmed and lowercased before the daemon's
    /// rule, which `DraftRulesTests` holds to the daemon, is applied.
    func testWhatIsTypedIsTrimmedAndLowercased() {
        XCTAssertEqual(AccountDraft.label(from: " Personal "), "personal")
        XCTAssertNil(AccountDraft.label(from: "work team"))
    }
}
