//! Batch objects of Ruby handlers.
//!
//! `Prosody.batch` makes a `Prosody::BatchDefinition`. `Client#subscribe`
//! converts each definition into an [`ErasedDefinition`], and the handler's
//! contexts find the core handle of a definition through [`Registered`]. The
//! `object` module runs the factory and the batch methods as tasks of the
//! handler's `AsyncTaskProcessor`, as it runs handler calls.

mod lease;
mod object;

pub(crate) use lease::NativeLease;
pub(crate) use object::RubyBatch;

use crate::bridge::Bridge;
use crate::handler::ruby_error;
use crate::scheduler::Scheduler;
use crate::util::{ThreadSafeValue, seconds};
use crate::{ROOT_MOD, id};
use magnus::value::ReprValue;
use magnus::{Error, RClass, RHash, Ruby, Value};
use object::{RubyFactory, Runner, class_methods};
use prosody::batch::BatchAccessError;
use prosody::batch::erased::{ErasedBatchError, ErasedDefinition, ErasedHandle};
use prosody::consumer::event_context::ErasedCategory;
use std::sync::Arc;

/// One batch that a subscription registered: the Ruby definition and the
/// core handle of that definition.
#[derive(Debug)]
pub(crate) struct Registered {
    definition: ThreadSafeValue,
    handle: ErasedHandle,
}

impl Registered {
    /// Pairs each Ruby definition with its handle. Core gives the handles in
    /// the order of the definitions.
    pub(crate) fn pair(
        definitions: Vec<ThreadSafeValue>,
        handles: Vec<ErasedHandle>,
    ) -> Arc<[Self]> {
        definitions
            .into_iter()
            .zip(handles)
            .map(|(definition, handle)| Self { definition, handle })
            .collect()
    }

    /// The handle of `definition`, by object identity. It calls `equal?`,
    /// because magnus has no identity check without its `rb-sys` feature.
    ///
    /// # Errors
    ///
    /// Raises a batch error when the subscription did not register
    /// `definition`, or the Ruby error of `equal?`.
    pub(crate) fn find(
        ruby: &Ruby,
        registered: &[Self],
        definition: Value,
    ) -> Result<ErasedHandle, Error> {
        for entry in registered {
            let same: bool = entry
                .definition
                .get(ruby)
                .funcall(id!(ruby, "equal?"), (definition,))?;
            if same {
                return Ok(entry.handle.clone());
            }
        }
        let unregistered = ErasedBatchError::Access(BatchAccessError::Unregistered);
        Err(batch_error(ruby, &unregistered))
    }
}

/// Converts one `Prosody::BatchDefinition` into a core definition whose
/// calls run on `scheduler`.
///
/// # Errors
///
/// Returns a Ruby error if a field does not convert, or an `ArgumentError`
/// if core refuses the definition.
pub(crate) fn definition(
    ruby: &Ruby,
    value: Value,
    scheduler: &Arc<Scheduler>,
    bridge: &Bridge,
) -> Result<ErasedDefinition, Error> {
    let factory: Value = value.funcall(id!(ruby, "factory"), ())?;
    let name: String = value.funcall(id!(ruby, "name"), ())?;
    let options: RHash = value.funcall(id!(ruby, "options"), ())?;

    let keys: Vec<String> = options.funcall(id!(ruby, "keys"), ())?;
    let max_wait = options
        .aref::<_, Option<f64>>("max_wait")?
        .map(|max_wait| seconds("max_wait", max_wait))
        .transpose()
        .map_err(|error| Error::new(ruby.exception_arg_error(), error))?;
    let max_size: Option<usize> = options.aref("max_size")?;
    let max_messages: Option<usize> = options.aref("max_messages")?;

    let class = RClass::from_value(factory)
        .map(|class| class_methods(ruby, class))
        .transpose()?;
    let runner = Runner::new(
        Arc::from(name.as_str()),
        Arc::clone(scheduler),
        bridge.clone(),
    );
    let factory = RubyFactory::new(ThreadSafeValue::new(factory, bridge.clone()), class, runner);

    ErasedDefinition::new(
        &name,
        Box::new(factory),
        class,
        keys,
        max_wait,
        max_size,
        max_messages,
    )
    .map_err(|error| Error::new(ruby.exception_arg_error(), error.to_string()))
}

/// Maps a core batch error to `Prosody::PermanentBatchError` or
/// `Prosody::TransientBatchError` by its category.
pub(crate) fn batch_error(ruby: &Ruby, error: &ErasedBatchError) -> Error {
    let class = match error.category() {
        ErasedCategory::Permanent => "PermanentBatchError",
        ErasedCategory::Transient => "TransientBatchError",
    };
    ruby_error(ruby, class, error.message())
}

/// Defines the native batch classes.
///
/// # Errors
///
/// Returns a Magnus error if a definition fails.
pub(crate) fn init(ruby: &Ruby) -> Result<(), Error> {
    lease::init(ruby, ruby.get_inner(&ROOT_MOD))
}
