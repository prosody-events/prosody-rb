//! The Ruby batch objects and factories behind the core's erased batch traits.
//!
//! Each call into Ruby runs as one task of the handler's `AsyncTaskProcessor`,
//! as a handler call does. Rust holds each Ruby object only through a
//! [`ThreadSafeValue`]. The core traits `DynFactory` and `DynBatch` fix the
//! `dyn` types in these signatures.

use crate::bridge::Bridge;
use crate::handler::RubyHandlerError;
use crate::id;
use crate::scheduler::Scheduler;
use crate::scheduler::result::ProcessingError;
use crate::util::ThreadSafeValue;
use futures::future::{BoxFuture, ready};
use futures::pin_mut;
use magnus::value::ReprValue;
use magnus::{Error, RClass, Ruby, TryConvert, Value};
use prosody::batch::CancelSignal;
use prosody::batch::erased::{BatchMethods, DynBatch, DynFactory, ErasedBatchError};
use prosody::consumer::event_context::ErasedCategory;
use prosody::error::{ClassifyError, ErrorCategory};
use serde_json::Value as JsonValue;
use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;
use thiserror::Error;
use tokio::select;
use tokio::sync::oneshot;
use tracing::{Span, debug};

/// The optional methods of a batch object, by their Ruby names.
const METHODS: [(&str, BatchMethods); 6] = [
    ("flush", BatchMethods::FLUSH),
    ("pre_flush", BatchMethods::PRE_FLUSH),
    ("post_flush", BatchMethods::POST_FLUSH),
    ("abort", BatchMethods::ABORT),
    ("size", BatchMethods::SIZE),
    ("merge!", BatchMethods::MERGE),
];

/// Runs the calls into the Ruby objects of one definition.
pub(super) struct Runner {
    /// The name of the definition, for task ids and error reports.
    name: Arc<str>,
    /// The task processor of the subscription's handler.
    scheduler: Arc<Scheduler>,
    bridge: Bridge,
}

/// The factory of a definition: a class, or an object that responds to
/// `call`.
pub(super) struct RubyFactory {
    factory: Arc<ThreadSafeValue>,
    /// The public methods of the class, or `None` for a `call` factory.
    class: Option<BatchMethods>,
    runner: Arc<Runner>,
}

/// One Ruby batch object, with the methods that it had when it was made.
pub(crate) struct RubyBatch {
    object: Arc<ThreadSafeValue>,
    methods: BatchMethods,
    runner: Arc<Runner>,
}

impl Runner {
    pub(super) fn new(name: Arc<str>, scheduler: Arc<Scheduler>, bridge: Bridge) -> Self {
        Self {
            name,
            scheduler,
            bridge,
        }
    }

    /// Runs `function` as a processor task and returns what it gives. When
    /// `cancel` fires first, the task gets `Async::Stop`.
    async fn run<T, F>(
        &self,
        method: &'static str,
        cancel: Option<CancelSignal<'_>>,
        function: F,
    ) -> Result<T, RubyHandlerError>
    where
        T: Send + 'static,
        F: FnOnce(&Ruby) -> Result<T, Error> + Send + 'static,
    {
        // The processor reports only success or failure, so the value that
        // `function` gives travels back on its own channel.
        let (sender, receiver) = oneshot::channel();
        let task = move |ruby: &Ruby| {
            if sender.send(function(ruby)?).is_err() {
                debug!("discarding a batch result; the caller went away");
            }
            Ok(ruby.qnil().as_value())
        };

        let event_context = HashMap::from([
            ("event_type".to_owned(), "batch".to_owned()),
            ("batch".to_owned(), self.name.to_string()),
            ("method".to_owned(), method.to_owned()),
        ]);
        let task_id = format!("batch/{}/{method}", self.name);
        let handle = self
            .scheduler
            .schedule(task_id, &Span::current(), event_context, task)
            .await?;

        let result = handle.result.receive();
        pin_mut!(result);
        let _: JsonValue = match cancel {
            None => result.await?,
            Some(cancel) => select! {
                result = &mut result => result?,
                () = cancel.on_cancel() => {
                    handle.cancellation_token.cancel(&self.bridge).await?;
                    result.await?
                }
            },
        };

        receiver
            .await
            .map_err(|_| RubyHandlerError::Processing(ProcessingError::Closed))
    }

    /// Calls the public `method` of `object`, with `other` as its argument
    /// when given. It discards the return value, which can be any object.
    async fn call(
        &self,
        object: &Arc<ThreadSafeValue>,
        method: &'static str,
        cancel: Option<CancelSignal<'_>>,
        other: Option<Arc<ThreadSafeValue>>,
    ) -> Result<(), ErasedBatchError> {
        let object = Arc::clone(object);
        self.run(method, cancel, move |ruby| {
            let object = object.get(ruby);
            let _: Value = match other {
                None => object.funcall_public(method, ())?,
                Some(other) => object.funcall_public(method, (*other.get(ruby),))?,
            };
            Ok(())
        })
        .await
        .map_err(method_error)
    }
}

impl RubyFactory {
    pub(super) fn new(
        factory: ThreadSafeValue,
        class: Option<BatchMethods>,
        runner: Runner,
    ) -> Self {
        Self {
            factory: Arc::new(factory),
            class,
            runner: Arc::new(runner),
        }
    }
}

impl DynFactory for RubyFactory {
    fn make(&self) -> BoxFuture<'static, Result<Box<dyn DynBatch>, ErasedBatchError>> {
        let factory = Arc::clone(&self.factory);
        let class = self.class;
        let runner = Arc::clone(&self.runner);
        Box::pin(async move {
            let bridge = runner.bridge.clone();
            let (object, methods) = runner
                .run("make", None, move |ruby| {
                    let factory = *factory.get(ruby);
                    let (object, methods) = if let Some(methods) = class {
                        (factory.funcall(id!(ruby, "new"), ())?, methods)
                    } else {
                        let object: Value = factory.funcall(id!(ruby, "call"), ())?;
                        (object, object_methods(object)?)
                    };
                    Ok((ThreadSafeValue::new(object, bridge), methods))
                })
                .await
                .map_err(method_error)?;
            let batch = RubyBatch {
                object: Arc::new(object),
                methods,
                runner,
            };
            Ok(Box::new(batch) as Box<dyn DynBatch>)
        })
    }
}

impl RubyBatch {
    /// The Ruby batch object behind `batch`. Core gives a binding only the
    /// objects of its own factories, so the error does not occur.
    pub(crate) fn of(batch: &dyn DynBatch) -> Result<&Self, ErasedBatchError> {
        let batch: &dyn Any = batch;
        batch
            .downcast_ref()
            .ok_or_else(|| ErasedBatchError::Method {
                category: ErasedCategory::Transient,
                source: Box::new(ForeignObject),
            })
    }

    /// The Ruby object.
    pub(crate) fn object(&self) -> &Arc<ThreadSafeValue> {
        &self.object
    }
}

impl DynBatch for RubyBatch {
    fn methods(&self) -> BatchMethods {
        self.methods
    }

    fn flush<'a>(
        &'a self,
        cancel: CancelSignal<'a>,
    ) -> BoxFuture<'a, Result<(), ErasedBatchError>> {
        Box::pin(self.runner.call(&self.object, "flush", Some(cancel), None))
    }

    fn pre_flush<'a>(
        &'a self,
        cancel: CancelSignal<'a>,
    ) -> BoxFuture<'a, Result<(), ErasedBatchError>> {
        Box::pin(
            self.runner
                .call(&self.object, "pre_flush", Some(cancel), None),
        )
    }

    fn size(&self) -> BoxFuture<'static, Result<usize, ErasedBatchError>> {
        let object = Arc::clone(&self.object);
        let runner = Arc::clone(&self.runner);
        Box::pin(async move {
            runner
                .run("size", None, move |ruby| {
                    let size: Value = object.get(ruby).funcall_public(id!(ruby, "size"), ())?;
                    usize::try_convert(size)
                })
                .await
                .map_err(method_error)
        })
    }

    fn merge<'a>(&'a self, other: &'a dyn DynBatch) -> BoxFuture<'a, Result<(), ErasedBatchError>> {
        let other = match Self::of(other) {
            Ok(other) => Some(Arc::clone(&other.object)),
            Err(error) => return Box::pin(ready(Err(error))),
        };
        Box::pin(self.runner.call(&self.object, "merge!", None, other))
    }

    fn post_flush(&self) -> BoxFuture<'static, Result<(), ErasedBatchError>> {
        let object = Arc::clone(&self.object);
        let runner = Arc::clone(&self.runner);
        Box::pin(async move { runner.call(&object, "post_flush", None, None).await })
    }

    fn abort(&self) -> BoxFuture<'static, Result<(), ErasedBatchError>> {
        let object = Arc::clone(&self.object);
        let runner = Arc::clone(&self.runner);
        Box::pin(async move { runner.call(&object, "abort", None, None).await })
    }
}

/// The public batch methods of `class`.
///
/// # Errors
///
/// Returns the Ruby error of `public_method_defined?`.
pub(super) fn class_methods(ruby: &Ruby, class: RClass) -> Result<BatchMethods, Error> {
    METHODS
        .iter()
        .try_fold(BatchMethods::default(), |methods, &(name, method)| {
            let defined: bool =
                class.funcall(id!(ruby, "public_method_defined?"), (ruby.to_symbol(name),))?;
            Ok(if defined { methods | method } else { methods })
        })
}

/// The public batch methods of `object`, by `respond_to?`. A private method,
/// such as `Kernel#abort`, does not count.
fn object_methods(object: Value) -> Result<BatchMethods, Error> {
    METHODS
        .iter()
        .try_fold(BatchMethods::default(), |methods, &(name, method)| {
            Ok(if object.respond_to(name, false)? {
                methods | method
            } else {
                methods
            })
        })
}

/// A failed call into Ruby, with the category that the handler error
/// classification gives.
fn method_error(error: RubyHandlerError) -> ErasedBatchError {
    let category = match error.classify_error() {
        ErrorCategory::Permanent => ErasedCategory::Permanent,
        ErrorCategory::Transient | ErrorCategory::Terminal => ErasedCategory::Transient,
    };
    ErasedBatchError::Method {
        category,
        source: Box::new(error),
    }
}

/// Core gave an object that is not a Ruby batch object.
#[derive(Debug, Error)]
#[error("Prosody gave an object that is not a Ruby batch object")]
struct ForeignObject;
