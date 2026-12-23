/// The last value worked out, kept while what it was worked out from is the
/// same. Comparing is cheap: a list that was not replaced is equal to itself
/// without being read.
@MainActor
final class Kept<Key: Equatable, Value> {
    private var last: (key: Key, value: Value)?

    func value(for key: Key, _ make: (Key) -> Value) -> Value {
        if let last, last.key == key { return last.value }
        let value = make(key)
        last = (key, value)
        return value
    }
}
