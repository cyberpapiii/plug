import Foundation

/// The daemon's rules for a server's name, checked here so the app never
/// offers a name or an address the daemon refuses.
/// `testdata/draft_rules.json` holds them to it.
enum ServerName {
    enum Refusal: Equatable {
        case blank
        case unchanged
        case reserved
        case taken
    }

    /// Why the daemon would not rename `old` to `new`, nil when it would.
    static func refusal(renaming old: String, to new: String, among servers: [String]) -> Refusal? {
        if new.isEmpty { return .blank }
        if new == old { return .unchanged }
        if new == "plug" { return .reserved }
        return servers.contains(new) ? .taken : nil
    }

    /// The part of an address that names a server, spelled the one way the
    /// daemon accepts: `URL` escapes brackets and bars, and the daemon does
    /// not. Nil for a name no address can carry.
    static func segment(_ name: String) -> String? {
        guard !name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              !name.unicodeScalars.contains(where: { $0.properties.generalCategory == .control }),
              !name.contains("/"), !name.contains("\\"),
              !name.hasPrefix("."), !name.contains(".."),
              name.utf8.count <= 255
        else { return nil }
        return name.addingPercentEncoding(withAllowedCharacters: unescaped)
    }

    private static let unescaped = CharacterSet(charactersIn: "!"..."~")
        .subtracting(CharacterSet(charactersIn: "\"#%<>?^`{}"))

    /// One server's own address under Plug's. Nil when its name cannot be
    /// part of an address.
    static func address(of name: String, under base: String) -> String? {
        segment(name).map { "\(base.hasSuffix("/") ? String(base.dropLast()) : base)/\($0)" }
    }
}
