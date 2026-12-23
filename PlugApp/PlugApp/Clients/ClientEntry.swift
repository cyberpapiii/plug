import PlugIPC
import SwiftUI

struct ClientStatus: Equatable, Sendable {
    let text: String

    static func hasNetworkRepresentation(_ app: LinkableApp, grantTargets: [String]) -> Bool {
        app.linked && app.overNetwork && grantTargets.contains(app.target)
    }

    init(state: String, limit: String?) {
        text = limit.map { "\(state) · \($0)" } ?? state
    }

    static func connected(_ connections: Int) -> String {
        connections == 1 ? "Connected" : "\(connections) connections"
    }

    /// A client allowed in over the network. One with no sign-in left says
    /// so, because nothing else about it looks different.
    static func grant(connections: Int, needsSignIn: Bool, limit: String?) -> ClientStatus {
        let state = if connections > 0 {
            connected(connections)
        } else if needsSignIn {
            "Needs sign-in"
        } else {
            "Allowed over the network"
        }
        return ClientStatus(state: state, limit: limit)
    }

    /// A client on this Mac: connected, ready, or not using Plug.
    static func app(_ app: LinkableApp, connections: Int, limit: String?) -> ClientStatus {
        let state: String
        if connections > 0 {
            state = connected(connections)
        } else if !app.detected {
            state = "Not found on this Mac"
        } else if !app.linked {
            state = "No local Plug configuration"
        } else {
            state = app.overNetwork ? "Uses Plug over the network" : "Not open"
        }
        return ClientStatus(state: state, limit: limit)
    }
}

struct ClientEntry: Identifiable, Equatable, Sendable {
    /// Where a client is. The title is also what a connection row says.
    enum Group: String, Sendable {
        case onThisMac = "On This Mac"
        case network = "Over the Network"
        case notUsing = "No Local Plug Configuration"
        case unfinished = "Unfinished Sign-Ins"
    }

    enum Glyph: Equatable, Sendable {
        case app(target: String, name: String, appPath: String?)
        /// A client allowed in over the network, pictured as `target`.
        case grant(target: String, name: String)

        var iconKey: String {
            switch self {
            case let .app(target, _, _): IconStore.key(client: target)
            case let .grant(target, _): IconStore.key(client: target)
            }
        }
    }

    /// A new sign-in that gave a name earlier ones gave, and the question
    /// that settles which client it is.
    struct Asking: Equatable, Sendable {
        struct Choice: Identifiable, Equatable, Sendable {
            var id: String { signIn.clientId }
            let signIn: DownstreamClient
            let name: String
        }

        /// The day it signed in, as the row says it.
        let when: String
        let choices: [Choice]
        /// The new sign-in the question is about.
        let signIn: DownstreamClient
    }

    /// What pressing something on a client does. A value, so two entries can
    /// be compared.
    enum Press: Equatable, Sendable {
        case run(PlugIntent)
        /// Ask first, then remove this sign-in's access.
        case askToRevoke(id: String, name: String)
        /// The new sign-in is this earlier client, signed in again.
        case replace(old: DownstreamClient, new: DownstreamClient)
        /// The new sign-in is a client of its own.
        case keep(DownstreamClient)
    }

    let id: ClientRoster.Client.ID
    let group: Group
    let place: String
    let name: String
    let originalName: String
    let status: ClientStatus
    let isLive: Bool
    let dimmed: Bool
    let glyph: Glyph
    let isBusy: Bool
    let switchLabel: String
    /// Nil when this client has nothing to switch.
    let isOn: Bool?
    var turnOn: Press?
    var turnOff: Press?
    let about: String
    /// Nil when there are no server choices to offer for this client.
    let access: ClientAccess?
    /// Nil when Plug has nothing to store a name under.
    let renameKey: String?
    /// The key its place is stored under. An app set up on this Mac has one
    /// even when it reaches Plug over the network and cannot be renamed.
    let placeKey: String?
    var hasOwnPlace: Bool { place != group.rawValue }
    /// A few words that tell this client from another with the same name.
    /// Nil when its name is the only one like it.
    var disambiguator: String?
    /// Set for a client allowed in over the network.
    var grantID: String?
    var needsSignIn = false
    /// What Plug runs to sign it in again, when the client has a command.
    var signInCommand: String?
    /// Set while a new sign-in has not been told apart from earlier ones.
    var asking: Asking?
    var note: String?
    var forget: Press?
}
