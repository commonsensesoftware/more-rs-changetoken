use std::{any::Any, ops::Deref, sync::Arc};

/// Represents the state associated with a change notification.
pub type State = Option<Arc<dyn Any + Send + Sync>>;

/// Represents a change notification callback.
pub type Callback = Box<dyn Fn(State) + Send + Sync>;

type CallbackRef = Arc<dyn Fn(State) + Send + Sync>;

/// Represents a [`ChangeToken`](crate::ChangeToken) registration.
///
/// # Remarks
///
/// When the registration is dropped, the underlying callback is unregistered.
pub struct Registration(#[allow(dead_code)] CallbackRef);

impl Registration {
    /// Initializes a new change token registration.
    #[inline]
    pub fn new(callback: CallbackRef) -> Self {
        Self(callback)
    }

    /// Initializes a new, empty change token registration.
    #[inline]
    pub fn none() -> Self {
        Self::default()
    }
}

impl Default for Registration {
    #[inline]
    fn default() -> Self {
        Self(Arc::new(|_| {}))
    }
}

/// Propagates notifications that a change has occurred.
pub trait ChangeToken: Send + Sync {
    /// Gets a value that indicates if a change has occurred.
    fn changed(&self) -> bool;

    /// Indicates if the consumer must poll this token to detect changes.
    ///
    /// # Remarks
    ///
    /// If `false`, which is the default, any callback specified in [`register`](ChangeToken::register) is invoked when
    /// a change occurs. If `true`, callbacks are not guaranteed to be invoked and the token consumer must poll
    /// [`changed`](ChangeToken::changed) to detect changes.
    ///
    /// A token composed of other tokens, such as [`CompositeChangeToken`](crate::CompositeChangeToken), can support
    /// callbacks for only some of them.
    fn must_poll(&self) -> bool {
        false
    }

    /// Registers for a callback that will be invoked when the token has changed.
    ///
    /// # Arguments
    ///
    /// * `callback` - The callback to invoke
    /// * `state` - The optional [state](State) provided to the callback, if any
    ///
    /// # Returns
    ///
    /// An opaque change token [registration](Registration). When it
    /// is dropped, the callback function is unregistered.
    #[must_use]
    fn register(&self, callback: Callback, state: State) -> Registration;
}

// this allows Box<dyn ChangeToken> to be used for T: ChangeToken
impl ChangeToken for Box<dyn ChangeToken> {
    #[inline]
    fn changed(&self) -> bool {
        self.deref().changed()
    }

    #[inline]
    fn must_poll(&self) -> bool {
        self.deref().must_poll()
    }

    #[inline]
    fn register(&self, callback: Callback, state: State) -> Registration {
        self.deref().register(callback, state)
    }
}
