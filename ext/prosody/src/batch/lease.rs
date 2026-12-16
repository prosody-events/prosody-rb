//! The native lease that `Prosody::Context#batch` holds for its block.

use crate::handler::ruby_error;
use crate::util::ThreadSafeValue;
use atomic_take::AtomicTake;
use magnus::{Error, Module, RModule, Ruby, Value, method};
use prosody::batch::erased::ErasedLease;
use std::sync::Arc;

/// The access to the attempt's object of one definition, for one Ruby block.
///
/// Core holds the object's access lock while the lease lives. A second access
/// of the same definition, a commit, and the end of the attempt wait for it.
/// `Context#batch` closes the lease when its block ends. `object` is a copy
/// of the lease's object, because `AtomicTake` lends no borrow of the lease.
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
    ///
    /// # Errors
    ///
    /// Raises `Prosody::TransientBatchError` after `close`, because Prosody
    /// flushes no work that is added after the block.
    fn object(ruby: &Ruby, this: &Self) -> Result<Value, Error> {
        if this.lease.is_taken() {
            return Err(ruby_error(
                ruby,
                "TransientBatchError",
                "the block of this batch ended. Prosody flushes no work that is added after the \
                 block, so use the object only inside the block."
                    .to_owned(),
            ));
        }
        Ok(*this.object.get(ruby))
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
pub(super) fn init(ruby: &Ruby, module: RModule) -> Result<(), Error> {
    let class = module.define_class("BatchLease", ruby.class_object())?;
    class.define_method("object", method!(NativeLease::object, 0))?;
    class.define_method("close", method!(NativeLease::close, 0))?;
    Ok(())
}
