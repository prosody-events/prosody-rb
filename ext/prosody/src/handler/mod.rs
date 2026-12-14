//! # Message Handler Module
//!
//! Provides functionality to handle Kafka messages in Ruby by bridging between
//! the Rust-based Prosody Kafka client and Ruby application code.
//!
//! This module implements a handler for Kafka consumer messages that:
//! 1. Receives messages from Kafka via the Prosody consumer
//! 2. Converts them to Ruby objects
//! 3. Schedules execution in the Ruby runtime
//! 4. Properly handles error cases and shutdown scenarios

use crate::batch::{self, Registered};
use crate::bridge::{Bridge, BridgeError};
use crate::handler::context::Context;
use crate::handler::message::{ExciseMessage, Message};
use crate::handler::trigger::Timer;
use crate::id;
use crate::scheduler::result::ProcessingError;
use crate::scheduler::{Scheduler, SchedulerError};
use crate::util::ThreadSafeValue;
use futures::pin_mut;
use magnus::value::ReprValue;
use magnus::{Error, IntoValue, Ruby, Value};
use opentelemetry::propagation::TextMapCompositePropagator;
use opentelemetry::trace::Status;
use prosody::batch::erased::{ErasedDefinition, ErasedHandle};
use prosody::consumer::event_context::EventContext;
use prosody::consumer::message::ConsumerMessage;
use prosody::consumer::middleware::FallibleHandler;
use prosody::consumer::{DemandType, Keyed};
use prosody::error::{ClassifyError, ErrorCategory};
use prosody::high_level::{ClientHandler, JsonCodecs};
use prosody::propagator::new_propagator;
use prosody::timers::{TimerType, Trigger as ProsodyTrigger};
use std::collections::HashMap;
use std::sync::Arc;
use thiserror::Error;
use tokio::select;
use tracing::{Instrument, Span, info_span};
use tracing_opentelemetry::OpenTelemetrySpanExt;

mod context;
mod message;
mod state;
mod trigger;

pub(crate) use state::{
    NativeJsonDequeScan, NativeJsonMapScan, NativeMapKeyScan, key_query, position_query,
    ruby_error, run_state, state_error,
};

/// A handler that bridges between Kafka messages and Ruby message processing
/// code.
///
/// This struct manages the execution of Ruby message handling code when Kafka
/// messages are received. It uses a scheduler to run the Ruby handler code
/// in the Ruby runtime environment, ensuring proper thread safety and error
/// handling.
#[derive(Clone, Debug)]
pub struct RubyHandler {
    /// Bridge for communicating between Rust and Ruby
    bridge: Bridge,

    /// Scheduler for running Ruby code in the Ruby runtime
    scheduler: Arc<Scheduler>,

    /// Thread-safe reference to the Ruby handler instance
    handler: Arc<ThreadSafeValue>,

    /// OpenTelemetry propagator shared across contexts
    propagator: Arc<TextMapCompositePropagator>,

    /// The batches that the subscription registered
    batches: Arc<[Registered]>,
}

impl RubyHandler {
    /// Creates a new handler that will dispatch Kafka messages to a Ruby
    /// handler instance.
    ///
    /// # Arguments
    ///
    /// * `bridge` - Bridge for communicating between Rust and Ruby threads
    /// * `ruby` - Reference to the Ruby VM
    /// * `handler_instance` - Ruby object that will handle Kafka messages
    ///
    /// # Errors
    ///
    /// Returns a `Magnus::Error` if creating the scheduler fails
    pub fn new(bridge: Bridge, ruby: &Ruby, handler_instance: Value) -> Result<Self, Error> {
        Ok(Self {
            bridge: bridge.clone(),
            handler: Arc::new(ThreadSafeValue::new(handler_instance, bridge.clone())),
            scheduler: Arc::new(Scheduler::new(ruby, bridge)?),
            propagator: Arc::new(new_propagator()),
            batches: Arc::from([]),
        })
    }

    /// Converts the Ruby batch definitions of a subscription. Their factories
    /// and methods run on this handler's task processor.
    ///
    /// # Errors
    ///
    /// Returns a Ruby error if a definition does not convert or core refuses
    /// it.
    pub fn batch_definitions(
        &self,
        ruby: &Ruby,
        definitions: &[Value],
    ) -> Result<Vec<ErasedDefinition>, Error> {
        definitions
            .iter()
            .map(|definition| batch::definition(ruby, *definition, &self.scheduler, &self.bridge))
            .collect()
    }

    /// Gives the handler the core handle of each Ruby batch definition.
    #[must_use]
    pub fn with_batches(
        mut self,
        definitions: Vec<ThreadSafeValue>,
        handles: Vec<ErasedHandle>,
    ) -> Self {
        self.batches = Registered::pair(definitions, handles);
        self
    }

    async fn handle_record<C, P, M>(
        &self,
        context: C,
        message: ConsumerMessage<P>,
        demand: DemandType,
        method: &'static str,
        event_type: &'static str,
        span: Span,
    ) -> Result<serde_json::Value, RubyHandlerError>
    where
        C: EventContext<Payload = serde_json::Value>,
        M: From<ConsumerMessage<P>> + IntoValue + Send + 'static,
        P: Send + Sync + 'static,
    {
        let cancel_future = context.clone().on_cancel();
        let handler = self.handler.clone();
        let task_id = format!(
            "{}/{}:{}",
            message.topic(),
            message.partition(),
            message.offset()
        );
        let event_context = HashMap::from([
            ("event_type".into(), event_type.into()),
            ("topic".into(), message.topic().to_string()),
            ("partition".into(), message.partition().to_string()),
            ("key".into(), message.key().to_string()),
            ("offset".into(), message.offset().to_string()),
        ]);
        let context = Context::new(
            context.boxed(),
            self.bridge.clone(),
            self.propagator.clone(),
            Arc::clone(&self.batches),
            demand,
        );
        let response_requested = message.response_requested();
        let message = M::from(message);
        let cloned_span = span.clone();

        async move {
            let task_handle = self
                .scheduler
                .schedule(task_id, &cloned_span, event_context, move |ruby| {
                    let result = handler.get(ruby).funcall(method, (context, message))?;
                    Ok(if response_requested {
                        result
                    } else {
                        ruby.qnil().as_value()
                    })
                })
                .await?;
            let result_future = task_handle.result.receive();
            pin_mut!(result_future);
            let result = select! {
                result = &mut result_future => {
                    result.inspect_err(|error| cloned_span.set_status(Status::error(error.to_string())))?
                }
                () = cancel_future => {
                    task_handle.cancellation_token.cancel(&self.bridge).await
                        .inspect_err(|error| cloned_span.set_status(Status::error(error.to_string())))?;
                    result_future.await?
                }
            };
            Ok(result)
        }
        .instrument(span)
        .await
    }
}

impl FallibleHandler for RubyHandler {
    type Error = RubyHandlerError;
    type Output = serde_json::Value;
    type Payload = serde_json::Value;

    /// Processes a Kafka message by dispatching it to the Ruby handler.
    ///
    /// This method:
    /// 1. Creates a unique task ID from the message metadata
    /// 2. Schedules the handler execution in the Ruby runtime
    /// 3. Waits for the result or responds to shutdown signals
    /// 4. Handles cancellation if a shutdown is requested
    ///
    /// # Arguments
    ///
    /// * `context` - Kafka message context containing metadata and control
    ///   signals
    /// * `message` - The Kafka message to be processed
    ///
    /// # Errors
    ///
    /// Returns a `RubyHandlerError` if any of the following fail:
    /// - Scheduling the task
    /// - Communication with the Ruby runtime
    /// - The Ruby handler throws an exception
    async fn on_message<C>(
        &self,
        context: C,
        message: ConsumerMessage<Self::Payload>,
        demand: DemandType,
    ) -> Result<Self::Output, Self::Error>
    where
        C: EventContext<Payload = Self::Payload>,
    {
        let span = info_span!(
            parent: message.span(),
            "on_message",
            topic = %message.topic(),
            partition = message.partition(),
            offset = message.offset(),
            key = %message.key()
        );
        self.handle_record::<_, _, Message>(context, message, demand, "on_message", "message", span)
            .await
    }

    async fn on_excise<C>(
        &self,
        context: C,
        message: ConsumerMessage<()>,
        demand: DemandType,
    ) -> Result<Self::Output, Self::Error>
    where
        C: EventContext<Payload = Self::Payload>,
    {
        let span = info_span!(
            parent: message.span(),
            "on_excise",
            topic = %message.topic(),
            partition = message.partition(),
            offset = message.offset(),
            key = %message.key()
        );
        self.handle_record::<_, _, ExciseMessage>(
            context,
            message,
            demand,
            "on_excise",
            "excise",
            span,
        )
        .await
    }

    async fn on_timer<C>(
        &self,
        context: C,
        trigger: ProsodyTrigger,
        demand: DemandType,
    ) -> Result<Self::Output, Self::Error>
    where
        C: EventContext<Payload = Self::Payload>,
    {
        // Only process application timers; internal timers are handled by
        // middleware
        if trigger.timer_type != TimerType::Application {
            return Ok(serde_json::Value::Null);
        }

        // Create a new span for the on_timer operation as a child of the
        // trigger's span
        let span = info_span!(
            parent: trigger.span(),
            "on_timer",
            key = %trigger.key,
            time = %trigger.time
        );

        // Get a future that completes when cancellation is signaled
        let cloned_context = context.clone();
        let cancel_future = cloned_context.on_cancel();

        // Clone the handler reference for use in the closure
        let handler = self.handler.clone();

        // Create a unique task ID for this timer
        let task_id = format!("timer/{}/{}", trigger.key, trigger.time);

        let event_context = HashMap::from([
            ("event_type".into(), "timer".into()),
            ("key".into(), trigger.key.to_string()),
            ("time".into(), trigger.time.to_string()),
        ]);

        // Convert the timer trigger and context to Ruby-compatible types
        let context = Context::new(
            context.boxed(),
            self.bridge.clone(),
            self.propagator.clone(),
            Arc::clone(&self.batches),
            demand,
        );
        let timer: Timer = trigger.into();

        // Execute the entire timer handling operation within the span
        let cloned_span = span.clone();
        async move {
            // Schedule the task to run in Ruby
            let task_handle = self
                .scheduler
                .schedule(task_id, &cloned_span, event_context, move |ruby| {
                    let _: Value = handler
                        .get(ruby)
                        .funcall(id!(ruby, "on_timer"), (context, timer))?;
                    Ok(ruby.qnil().as_value())
                })
                .await?;

            // Get the future that will complete when the task is done
            let result_future = task_handle.result.receive();
            pin_mut!(result_future);

            // Wait for either task completion or shutdown signal
            let result = select! {
                result = &mut result_future => {
                    result.inspect_err(|e| cloned_span.set_status(Status::error(e.to_string())))?
                }
                () = cancel_future => {
                    // A cancel() failure is a genuine bridge error; mark the span.
                    // The subsequent result_future error is expected cancellation, not a handler bug.
                    task_handle.cancellation_token.cancel(&self.bridge).await
                        .inspect_err(|e| cloned_span.set_status(Status::error(e.to_string())))?;
                    result_future.await?
                }
            };

            Ok(result)
        }
        .instrument(span)
        .await
    }

    /// Shuts down the handler.
    ///
    /// This is a no-op for the Ruby handler since resources are managed
    /// by the Ruby runtime through garbage collection.
    async fn shutdown(self) {
        // No cleanup required - Ruby handles resource cleanup via GC
    }
}

impl ClientHandler for RubyHandler {
    type Codecs = JsonCodecs;
}

impl ClassifyError for RubyHandlerError {
    /// Categorizes errors for proper retry handling in the Kafka consumer.
    ///
    /// Maps error types to their appropriate categories:
    /// - Scheduler and Bridge errors are considered transient (retryable)
    /// - Processing errors are categorized according to their own
    ///   classification
    fn classify_error(&self) -> ErrorCategory {
        match self {
            RubyHandlerError::Scheduler(_) | RubyHandlerError::Bridge(_) => {
                ErrorCategory::Transient
            }
            RubyHandlerError::Processing(error) => error.classify_error(),
        }
    }
}

/// Errors that can occur when handling Kafka messages in Ruby.
#[derive(Debug, Error)]
pub enum RubyHandlerError {
    /// Error from the task scheduler
    #[error(transparent)]
    Scheduler(#[from] SchedulerError),

    /// Error communicating with the Ruby runtime
    #[error(transparent)]
    Bridge(#[from] BridgeError),

    /// Error from the Ruby handler code
    #[error(transparent)]
    Processing(#[from] ProcessingError),
}

/// Initializes the handler module by registering Ruby classes for message
/// context and content.
///
/// # Arguments
///
/// * `ruby` - Reference to the Ruby VM
///
/// # Errors
///
/// Returns a `Magnus::Error` if class initialization fails
pub fn init(ruby: &Ruby) -> Result<(), Error> {
    context::init(ruby)?;
    message::init(ruby)?;
    state::register(ruby)?;
    trigger::init(ruby)?;

    Ok(())
}
