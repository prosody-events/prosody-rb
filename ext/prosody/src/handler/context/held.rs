//! Batch access, held sends, and the checkpoint of `Prosody::Context`.
//!
//! A held send or excise waits in Prosody until the next commit or the end of
//! the attempt, so a failed attempt sends nothing. `lib/prosody/batch.rb`
//! wraps the native batch access and commit in the Ruby scope rules.

use super::Context;
use crate::batch::{NativeLease, Registered, RubyBatch, batch_error};
use crate::handler::{run_state, state_error};
use crate::id;
use crate::tracing_util::extract_opentelemetry_context;
use magnus::{Error, Module, RClass, RString, Ruby, Value, method};
use opentelemetry::trace::FutureExt;
use prosody::batch::BatchAccessError;
use prosody::batch::erased::ErasedBatchError;
use serde_magnus::deserialize;
use std::any::Any;
use std::sync::Arc;
use tracing::Span;

/// Leases the attempt's object of `definition`. The fiber yields while core
/// makes the object or waits for an earlier lease.
///
/// # Errors
///
/// Raises a batch error if the subscription did not register `definition`,
/// if core refuses the access, or if the factory fails.
fn batch(ruby: &Ruby, this: &Context, definition: Value) -> Result<NativeLease, Error> {
    let unregistered = ErasedBatchError::Access(BatchAccessError::Unregistered);
    let handle = Registered::find(ruby, &this.batches, definition)?
        .ok_or_else(|| batch_error(ruby, &unregistered))?;

    let inner = this.inner.clone();
    let context = extract_opentelemetry_context(ruby, &this.propagator)?;
    let lease = this
        .bridge
        .wait_for(
            ruby,
            async move { inner.batch(&handle).await }.with_context(context),
            Span::current(),
        )?
        .map_err(|error| batch_error(ruby, &error))?;

    let object: &dyn Any = lease.object();
    let object = object
        .downcast_ref::<RubyBatch>()
        .map(|batch| Arc::clone(batch.object()))
        .ok_or_else(|| batch_error(ruby, &unregistered))?;
    Ok(NativeLease::new(lease, object))
}

/// Holds a record for `topic` and `key` until the next commit or the end of
/// the attempt.
///
/// # Errors
///
/// Raises if the payload has no JSON form, or a state error if Prosody
/// refuses the send.
fn send_message(
    ruby: &Ruby,
    this: &Context,
    topic: RString,
    key: RString,
    payload: Value,
) -> Result<(), Error> {
    let (topic, key) = (topic.to_string()?, key.to_string()?);
    let payload = deserialize(ruby, payload)?;
    this.inner
        .send(topic.as_str().into(), &key, payload)
        .map_err(|error| state_error(ruby, &error))
}

/// Holds an excise record for `topic` and `key`, as `send_message` holds a
/// record.
///
/// # Errors
///
/// Raises a state error if Prosody refuses the excise.
fn excise(ruby: &Ruby, this: &Context, topic: RString, key: RString) -> Result<(), Error> {
    let (topic, key) = (topic.to_string()?, key.to_string()?);
    this.inner
        .excise(topic.as_str().into(), &key)
        .map_err(|error| state_error(ruby, &error))
}

/// Saves the attempt so far. The fiber yields while core flushes.
///
/// # Errors
///
/// Raises a state error if the checkpoint fails.
fn commit(ruby: &Ruby, this: &Context) -> Result<(), Error> {
    let inner = this.inner.clone();
    run_state(ruby, &this.bridge, &this.propagator, async move {
        inner.commit().await
    })
}

/// Registers the batch, send, and commit methods on `Prosody::Context`.
///
/// # Errors
///
/// Returns a Magnus error if a method definition fails.
pub(super) fn define_methods(ruby: &Ruby, class: RClass) -> Result<(), Error> {
    class.define_method(id!(ruby, "native_batch"), method!(batch, 1))?;
    class.define_method(id!(ruby, "send_message"), method!(send_message, 3))?;
    class.define_method(id!(ruby, "excise"), method!(excise, 2))?;
    class.define_method(id!(ruby, "native_commit"), method!(commit, 0))?;
    Ok(())
}
