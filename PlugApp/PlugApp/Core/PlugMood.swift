enum PlugMood: Equatable, Sendable, CaseIterable {
    case awake
    case happy
    /// A first: a server, a client, a tool call, a step done.
    case cheering
    case wink
    /// Waiting for a first something, on a page with nothing on it yet.
    case curious
    case surprised
    case working
    case thinking
    /// A page is loading: the three parts are three dots.
    case loading
    case needsYou
    case unsure
    /// Several things are wrong at once: its eyes are swirls.
    case dizzy
    case worried
    /// Plug cannot go on: the three parts are an exclamation mark.
    case alert
    /// Plug itself is stopped: its eyes are crosses.
    case out
    case asleep
    /// Out of the way: the three parts are one dot.
    case tucked

    init(_ tone: Verdict.Tone) {
        switch tone {
        case .good: self = .awake
        case .quiet: self = .asleep
        case .busy: self = .working
        case .attention: self = .needsYou
        case .blocked: self = .alert
        }
    }
}
