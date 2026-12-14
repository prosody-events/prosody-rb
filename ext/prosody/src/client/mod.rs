//! # Client Module
//!
//! Provides the Ruby interface to the Prosody messaging system. This module
//! defines the `Client` class that allows Ruby applications to send messages
//! and process events from Kafka topics using the Prosody library.
//!
//! The client supports:
//! - Sending messages to Kafka topics
//! - Subscribing to topics with Ruby handler objects
//! - OpenTelemetry context propagation for distributed tracing
//! - Different operation modes (`Pipeline`, `LowLatency`, `BestEffort`)

use crate::bridge::Bridge;
use crate::client::config::NativeConfiguration;
use crate::handler::RubyHandler;
use crate::tracing_util::extract_opentelemetry_context;
use crate::util::{ForkGuard, ThreadSafeValue, ensure_runtime_context};
use crate::{BRIDGE, ROOT_MOD, id};
use educe::Educe;
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use magnus::value::ReprValue;
use magnus::{
    Class, Error, Module, Object, RClass, RModule, Ruby, StaticSymbol, Value, function, kwargs,
    method,
};
use opentelemetry::propagation::TextMapCompositePropagator;
use prosody::cassandra::config::CassandraConfigurationBuilder;
use prosody::high_level::erased::{ErasedConsumerState, SharedHighLevelClient, new_erased};
use prosody::high_level::mode::Mode;
use prosody::high_level::{ConsumerBuilders, HighLevelClientError};
use prosody::producer::ProducerConfigurationBuilder;
use prosody::propagator::new_propagator;
use prosody::requester::ResponseError;
use prosody::subsystem::SubsystemName;
use serde::Deserialize;
use serde_magnus::deserialize;
use serde_magnus::serialize;
use std::sync::Arc;
use std::time::Duration;
use tracing::{Span, debug, info_span};
use tracing_opentelemetry::OpenTelemetrySpanExt;

/// Configuration types and conversion between Ruby and Rust representations
mod config;
mod readers;
mod request;
mod support;

pub use support::init;
use support::{response_error, shutdown, validate_handler};

type Shutdown = Shared<BoxFuture<'static, Result<(), Arc<str>>>>;

/// A Ruby-compatible wrapper around the Prosody high-level client.
///
/// This struct bridges Ruby applications with the Prosody messaging system,
/// providing methods for sending messages to Kafka topics and subscribing to
/// events with Ruby handlers.
#[derive(Educe)]
#[educe(Debug)]
#[magnus::wrap(class = "Prosody::Client")]
pub struct Client {
    /// The underlying Prosody client
    #[educe(Debug(ignore))]
    inner: SharedHighLevelClient<RubyHandler>,
    /// One shutdown operation shared by all callers
    #[educe(Debug(ignore))]
    shutdown: Shutdown,
    /// Bridge for communicating between Rust and Ruby
    bridge: Bridge,
    /// OpenTelemetry propagator for distributed tracing
    propagator: Arc<TextMapCompositePropagator>,
    /// Refuses use in a forked child process
    fork: ForkGuard,
}

impl Client {
    /// Creates a new Prosody client with the given configuration.
    ///
    /// # Arguments
    ///
    /// * `ruby` - The Ruby VM context
    /// * `config` - A Ruby Configuration object or hash containing client
    ///   configuration options
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The OpenTelemetry API gem cannot be loaded
    /// - The configuration mode is invalid
    /// - The client cannot be initialized with the given configuration
    /// - The bridge is not initialized
    fn new(ruby: &Ruby, config: Value) -> Result<Self, Error> {
        ruby.require("opentelemetry-api")?;

        let _guard = ensure_runtime_context(ruby);

        // Check if config is already a Configuration object, if not create one
        let config_class: RClass = ruby
            .get_inner(&ROOT_MOD)
            .const_get(id!(ruby, "Configuration"))?;
        let config_obj = if config.is_kind_of(config_class) {
            config
        } else {
            config_class.funcall(id!(ruby, "new"), (config,))?
        };

        let config_hash: Value = config_obj.funcall(id!(ruby, "to_hash"), ())?;
        let native_config: NativeConfiguration = deserialize(ruby, config_hash)?;
        let config_ref = &native_config;
        let arg_error = |error: String| Error::new(ruby.exception_arg_error(), error);

        let mode: Mode = config_ref.try_into().map_err(arg_error)?;
        let consumer_builders: ConsumerBuilders = config_ref.try_into().map_err(arg_error)?;

        let bridge = BRIDGE
            .get()
            .ok_or(Error::new(
                ruby.exception_runtime_error(),
                "Bridge not initialized",
            ))?
            .clone();
        let cassandra: CassandraConfigurationBuilder = config_ref.try_into().map_err(arg_error)?;
        let mut producer: ProducerConfigurationBuilder =
            config_ref.try_into().map_err(arg_error)?;
        let client = bridge
            .wait_for(
                ruby,
                async move {
                    Box::pin(new_erased(
                        mode,
                        &mut producer,
                        &consumer_builders,
                        &cassandra,
                    ))
                    .await
                },
                Span::current(),
            )?
            .map_err(|error| Error::new(ruby.exception_runtime_error(), error.to_string()))?;

        Ok(Self {
            shutdown: shutdown(&client),
            inner: client,
            bridge,
            propagator: Arc::new(new_propagator()),
            fork: ForkGuard::new("Prosody::Client"),
        })
    }

    /// Returns the current state of the consumer.
    ///
    /// The consumer can be in one of four states:
    /// - `:shut_down` - The client is shut down
    /// - `:unconfigured` - The consumer has not been configured yet
    /// - `:configured` - The consumer is configured but not running
    /// - `:running` - The consumer is actively consuming messages
    ///
    /// # Arguments
    ///
    /// * `ruby` - The Ruby VM context
    /// * `this` - The client instance
    ///
    /// # Returns
    ///
    /// A Ruby symbol representing the current consumer state.
    ///
    /// # Errors
    ///
    /// Raises `RuntimeError` if the consumer configuration failed during
    /// build, with the full error message from the underlying
    /// `ModeConfigurationError`.
    pub fn consumer_state(ruby: &Ruby, this: &Self) -> Result<StaticSymbol, Error> {
        this.fork.check(ruby)?;
        let inner = this.inner.clone();
        let state: Result<&'static str, String> = this.bridge.wait_for(
            ruby,
            async move {
                match inner.consumer_state().await {
                    ErasedConsumerState::Shutdown => Ok("shut_down"),
                    ErasedConsumerState::Unconfigured => Ok("unconfigured"),
                    ErasedConsumerState::ConfigurationFailed(error) => {
                        Err(format!("consumer configuration failed: {error}"))
                    }
                    ErasedConsumerState::Configured(_) => Ok("configured"),
                    ErasedConsumerState::Running { .. } => Ok("running"),
                }
            },
            Span::current(),
        )?;

        let state = state.map_err(|msg| Error::new(ruby.exception_runtime_error(), msg))?;

        Ok(ruby.sym_new(state))
    }

    /// Sends a message to the specified Kafka topic.
    ///
    /// # Arguments
    ///
    /// * `ruby` - The Ruby VM context
    /// * `this` - The client instance
    /// * `topic` - The destination topic name
    /// * `key` - The message key for partitioning
    /// * `payload` - The message payload (will be serialized)
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The payload cannot be deserialized
    /// - OpenTelemetry context extraction fails
    /// - The message cannot be sent to Kafka
    fn send(
        ruby: &Ruby,
        this: &Self,
        topic: String,
        key: String,
        payload: Value,
    ) -> Result<(), Error> {
        this.fork.check(ruby)?;
        let _guard = ensure_runtime_context(ruby);
        let client = this.inner.clone();
        let value = deserialize(ruby, payload)?;
        let context = extract_opentelemetry_context(ruby, &this.propagator)?;

        // Create span for tracing and set parent context
        let span = info_span!("ruby-send", %topic, %key);
        if let Err(err) = span.set_parent(context) {
            debug!("failed to set parent span: {err:#}");
        }

        // Wait for the async send operation to complete
        this.bridge
            .wait_for(
                ruby,
                async move { client.send(topic.as_str().into(), key, value).await },
                span,
            )?
            .map_err(|error| Error::new(ruby.exception_runtime_error(), format!("{error:#}")))
    }

    /// Sends an excise record for a key.
    fn excise(ruby: &Ruby, this: &Self, topic: String, key: String) -> Result<(), Error> {
        this.fork.check(ruby)?;
        let _guard = ensure_runtime_context(ruby);
        let client = this.inner.clone();
        let context = extract_opentelemetry_context(ruby, &this.propagator)?;
        let span = info_span!("ruby-excise", %topic, %key);
        if let Err(err) = span.set_parent(context) {
            debug!("failed to set parent span: {err:#}");
        }
        this.bridge
            .wait_for(
                ruby,
                async move { client.excise(topic.as_str().into(), key).await },
                span,
            )?
            .map_err(|error| Error::new(ruby.exception_runtime_error(), format!("{error:#}")))
    }

    /// Subscribes with a complete Ruby event handler and the batch
    /// definitions that its handler methods use. Ruby calls it as
    /// `subscribe(handler, *batches)`.
    ///
    /// # Errors
    ///
    /// Returns an error if the handler is incomplete, a batch definition is
    /// invalid, or subscription fails.
    fn subscribe(ruby: &Ruby, this: &Self, args: &[Value]) -> Result<(), Error> {
        this.fork.check(ruby)?;
        let Some((&handler, batches)) = args.split_first() else {
            return Err(Error::new(
                ruby.exception_arg_error(),
                "subscribe needs a handler",
            ));
        };
        validate_handler(ruby, handler)?;
        let _guard = ensure_runtime_context(ruby);
        let wrapper = RubyHandler::new(this.bridge.clone(), ruby, handler)?;
        let definitions = wrapper.batch_definitions(ruby, batches)?;
        let keys: Vec<ThreadSafeValue> = batches
            .iter()
            .map(|batch| ThreadSafeValue::new(*batch, this.bridge.clone()))
            .collect();
        let inner = this.inner.clone();

        this.bridge
            .wait_for(
                ruby,
                async move {
                    inner
                        .subscribe_with(definitions, move |handles| {
                            wrapper.with_batches(keys, handles)
                        })
                        .await
                },
                Span::current(),
            )?
            .map_err(|error| {
                let class = match error {
                    HighLevelClientError::Batch(_) => ruby.exception_arg_error(),
                    _ => ruby.exception_runtime_error(),
                };
                Error::new(class, error.to_string())
            })?;

        Ok(())
    }

    /// Returns the number of Kafka partitions currently assigned to this
    /// consumer.
    ///
    /// This method can be used to monitor the consumer's workload and ensure
    /// proper load balancing across multiple consumer instances.
    ///
    /// # Arguments
    ///
    /// * `self` - The client instance
    ///
    /// # Returns
    ///
    /// The number of assigned partitions as a u32.
    pub fn assigned_partition_count(ruby: &Ruby, this: &Self) -> Result<u32, Error> {
        this.fork.check(ruby)?;
        let inner = this.inner.clone();
        this.bridge.wait_for(
            ruby,
            async move { inner.assigned_partition_count().await },
            Span::current(),
        )
    }

    /// Checks if the consumer is stalled.
    ///
    /// A stalled consumer is one that has stopped processing messages due to
    /// errors or reaching processing limits. This can be used to detect
    /// unhealthy consumers that need attention.
    ///
    /// # Arguments
    ///
    /// * `self` - The client instance
    ///
    /// # Returns
    ///
    /// `true` if the consumer is stalled, `false` otherwise.
    pub fn is_stalled(ruby: &Ruby, this: &Self) -> Result<bool, Error> {
        this.fork.check(ruby)?;
        let inner = this.inner.clone();
        this.bridge.wait_for(
            ruby,
            async move { inner.is_stalled().await },
            Span::current(),
        )
    }

    /// Unsubscribes from all topics, stopping message processing.
    ///
    /// This method gracefully shuts down the consumer, completing any in-flight
    /// messages before stopping.
    ///
    /// # Arguments
    ///
    /// * `ruby` - The Ruby VM context
    /// * `this` - The client instance
    ///
    /// # Errors
    ///
    /// Returns an error if the unsubscribe operation fails.
    fn unsubscribe(ruby: &Ruby, this: &Self) -> Result<(), Error> {
        this.fork.check(ruby)?;
        let _guard = ensure_runtime_context(ruby);
        let client = this.inner.clone();

        this.bridge
            .wait_for(
                ruby,
                async move { client.unsubscribe().await },
                Span::current(),
            )?
            .map_err(|error| Error::new(ruby.exception_runtime_error(), format!("{error:#}")))
    }

    /// Shuts down the client and all its services.
    /// Concurrent and repeated calls wait for the same operation.
    ///
    /// # Errors
    ///
    /// Returns an error if shutdown fails.
    fn shutdown(ruby: &Ruby, this: &Self) -> Result<(), Error> {
        this.fork.check(ruby)?;
        let _guard = ensure_runtime_context(ruby);
        let shutdown = this.shutdown.clone();

        this.bridge
            .wait_for(ruby, shutdown, Span::current())?
            .map_err(|error| Error::new(ruby.exception_runtime_error(), format!("{error:#}")))
    }

    /// Returns the configured source system identifier.
    ///
    /// The source system is used to identify the originating service or
    /// component in produced messages, enabling loop detection.
    ///
    /// # Arguments
    ///
    /// * `this` - The client instance
    ///
    /// # Returns
    ///
    /// The source system identifier.
    fn source_system(this: &Self) -> &str {
        this.inner.source_system()
    }
}
