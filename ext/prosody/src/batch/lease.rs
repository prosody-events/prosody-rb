//! The native lease that `Prosody::Context#batch` holds for its block.

use crate::util::ThreadSafeValue;
use atomic_take::AtomicTake;
use magnus::{Module, RModule, Ruby, Value, method};
use prosody::batch::erased::ErasedLease;
use std::sync::Arc;

/// The access to the attempt's object of one definition, for one Ruby block.
///
/// Core holds the object's access lock while the lease lives. A second access
/// of the same definition, a commit, and the end of the attempt wait for it.
/// `Context#batch` closes the lease when its block ends.
#[magnus::wrap(class = "Prosody::BatchLease")]
pub(crate) struct NativeLease {
    lease: AtomicTake<ErasedLease>,
    object: Arc<ThreadSafeValue>,
}

impl NativeLease {
    pub(crate) fn new(lease: ErasedLease, object: Arc<ThreadSafeValue>) -> Self {
        Self {
            lease: AtomicTake::new(lease),
            object,
        }
    }

    /// The Ruby batch object.
    fn object(ruby: &Ruby, this: &Self) -> Value {
        *this.object.get(ruby)
    }

    /// Releases the lease. A second call does nothing.
    fn close(&self) {
        drop(self.lease.take());
    }
}

/// Defines `Prosody::BatchLease`.
///
/// # Errors
///
/// Returns a Magnus error if a definition fails.
pub(super) fn init(ruby: &Ruby, module: RModule) -> Result<(), magnus::Error> {
    let class = module.define_class("BatchLease", ruby.class_object())?;
    class.define_method("object", method!(NativeLease::object, 0))?;
    class.define_method("close", method!(NativeLease::close, 0))?;
    Ok(())
}
