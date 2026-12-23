//! The request behind a call or a task, and a cancel that comes before it.

/// What is known of the request a call was sent on as. A cancel can come
/// before the request has gone out, when there is nothing yet to cancel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum UpstreamRequestSlot<T> {
    #[default]
    Unset,
    /// Cancelled before it was sent, for this reason.
    CancelledFirst(Option<String>),
    Set(T),
}

impl<T> UpstreamRequestSlot<T> {
    /// The request went out as `request`. Returns the reason to cancel it at
    /// once when a cancel came first.
    #[must_use = "a cancel that came first still has to reach the server"]
    pub(crate) fn set(&mut self, request: T) -> Option<Option<String>> {
        match std::mem::replace(self, Self::Set(request)) {
            Self::CancelledFirst(reason) => Some(reason),
            Self::Unset | Self::Set(_) => None,
        }
    }

    pub(crate) fn get(&self) -> Option<&T> {
        match self {
            Self::Set(request) => Some(request),
            Self::Unset | Self::CancelledFirst(_) => None,
        }
    }

    /// The request to cancel now. With none sent yet, `reason` waits for it.
    pub(crate) fn cancel(&mut self, reason: Option<String>) -> Option<&T> {
        if !matches!(self, Self::Set(_)) {
            *self = Self::CancelledFirst(reason);
        }
        self.get()
    }

    /// The request, forgetting it.
    pub(crate) fn take(&mut self) -> Option<T> {
        match std::mem::take(self) {
            Self::Set(request) => Some(request),
            Self::Unset | Self::CancelledFirst(_) => None,
        }
    }
}
