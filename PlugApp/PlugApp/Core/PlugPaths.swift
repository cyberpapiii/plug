import Foundation
import PlugIPC

/// The `plug` binary shipped inside the app bundle. Services take its URL as an
/// initializer default, so tests can point one at a stub binary.
enum BundledPlug {
    static let clientVersion = PlugIPCClient.clientVersion(
        from: Bundle.main.infoDictionary ?? [:]
    )

    static var executable: URL? {
        Bundle.main.url(forResource: "plug", withExtension: nil)
    }
}

extension URL {
    /// The same file path with symlinks resolved, for comparing two URLs that may
    /// reach one file by different routes. Standardized on both sides on purpose:
    /// first to remove `..` and `.`, which would defeat resolution, then to
    /// normalize what resolution returns.
    var resolvedStandardized: URL {
        standardizedFileURL.resolvingSymlinksInPath().standardizedFileURL
    }
}
