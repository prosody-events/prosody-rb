# frozen_string_literal: true

module Prosody
  # Configuration class for the Prosody messaging client.
  #
  # This class provides a flexible configuration system for the Prosody client,
  # with strong typing, validation, and convenient default values. It handles
  # various parameter types including strings, arrays, durations, integers,
  # and special case configurations like operation mode and health probe settings.
  #
  # @example Basic usage
  #   config = Prosody::Configuration.new(
  #     bootstrap_servers: "kafka:9092",
  #     group_id: "my-consumer-group"
  #   )
  #
  # @example With block syntax
  #   config = Prosody::Configuration.new do |c|
  #     c.bootstrap_servers = ["kafka1:9092", "kafka2:9092"]
  #     c.group_id = "my-consumer-group"
  #     c.max_concurrency = 10
  #   end
  class Configuration
    # Defines a configuration parameter with type conversion and optional default value.
    #
    # This DSL helper creates getter and setter methods for a configuration parameter,
    # with the setter applying type conversion. The getter returns the default value
    # when the parameter hasn't been set.
    #
    # @param name [Symbol, String] The parameter name
    # @param converter [Proc] A lambda that converts and validates the input value
    # @param default [Object, nil] The default value returned when parameter is unset
    # @return [void]
    def self.config_param(name, converter: ->(v) { v }, default: nil)
      name_sym = name.to_sym
      define_method(name) { @config.key?(name_sym) ? @config[name_sym] : default }
      define_method(:"#{name}=") { |value| @config[name_sym] = value.nil? ? nil : converter.call(value) }
    end

    # Converts a duration value to float seconds.
    #
    # Handles ActiveSupport::Duration objects (if available) and numeric values,
    # converting them to floating-point seconds.
    #
    # @param v [Numeric, ActiveSupport::Duration] The duration value to convert
    # @return [Float] The duration in seconds as a float
    # @raise [ArgumentError] If the input is not a valid duration type
    def self.duration_converter(v)
      if defined?(ActiveSupport::Duration) && v.is_a?(ActiveSupport::Duration)
        v.to_f
      elsif v.is_a?(Numeric)
        v.to_f
      else
        raise ArgumentError, "Invalid type for duration: #{v.inspect}"
      end
    end

    # Initializes a new Configuration instance.
    #
    # @param kwargs [Hash] Initial configuration parameters as keyword arguments
    # @yield [self] Yields self for block-based configuration
    # @return [Configuration] The new configuration instance
    def initialize(kwargs = {})
      @config = {}
      kwargs.each { |k, v| public_send(:"#{k}=", v) }
      yield self if block_given?
    end

    # List of Kafka bootstrap server addresses.
    # Accepts a string (single server) or array of strings (multiple servers).
    config_param :bootstrap_servers,
      converter: lambda { |v|
        if v.is_a?(String)
          [v.to_s]
        elsif v.respond_to?(:to_a)
          v.to_a.map(&:to_s)
        else
          raise ArgumentError, "Invalid type for bootstrap_servers"
        end
      }

    # List of Kafka topics to subscribe to.
    # Accepts a string (single topic) or array of strings (multiple topics).
    config_param :subscribed_topics,
      converter: lambda { |v|
        if v.is_a?(String)
          [v.to_s]
        elsif v.respond_to?(:to_a)
          v.to_a.map(&:to_s)
        else
          raise ArgumentError, "Invalid type for subscribed_topics"
        end
      }

    # List of event types the consumer is allowed to process.
    # Accepts a string (single event type) or array of strings (multiple event types).
    config_param :allowed_events,
      converter: lambda { |v|
        if v.is_a?(String)
          [v.to_s]
        elsif v.respond_to?(:to_a)
          v.to_a.map(&:to_s)
        else
          raise ArgumentError, "Invalid type for allowed_events"
        end
      }

    # Whether to use mock mode (for testing).
    # When enabled, creates a mock Kafka implementation instead of connecting to real servers.
    config_param :mock, converter: ->(v) { v.nil? ? nil : !!v }

    # Maximum time to wait for a send operation to complete (in seconds).
    config_param :send_timeout, converter: ->(v) { duration_converter(v) }

    # Threshold in seconds after which a stalled consumer is detected.
    # From 1 millisecond to 24 hours. Default: 5 minutes.
    config_param :stall_threshold, converter: ->(v) { duration_converter(v) }

    # Shutdown budget; handlers run freely until cancellation fires near the end of the timeout.
    config_param :shutdown_timeout, converter: ->(v) { duration_converter(v) }

    # Interval between Kafka poll operations (in seconds).
    config_param :poll_interval, converter: ->(v) { duration_converter(v) }

    # Interval between offset commit operations (in seconds).
    config_param :commit_interval, converter: ->(v) { duration_converter(v) }

    # Interval between librdkafka statistics reports (in seconds).
    # Env: PROSODY_STATISTICS_INTERVAL. Default: 5 seconds.
    config_param :statistics_interval, converter: ->(v) { duration_converter(v) }

    # Bytes of fetched records that wait for each assigned partition, such as
    # "128 KiB". Fetched memory grows with the number of assigned partitions:
    # about two times this value, plus one batch, per partition.
    # Env: PROSODY_PARTITION_PREFETCH. Default: 128 KiB.
    config_param :partition_prefetch, converter: lambda(&:to_s)

    # Maximum bytes in one fetch response from one broker, such as "50 MiB".
    # Env: PROSODY_FETCH_MAX_BYTES. Default: 50 MiB.
    config_param :fetch_max_bytes, converter: lambda(&:to_s)

    # How long a broker can hold a fetch request when no new records are
    # available (in seconds). A shorter wait lowers the delay for a partition
    # that is behind, but an idle consumer sends more fetch requests.
    # Env: PROSODY_FETCH_WAIT. Default: 0.5 seconds.
    config_param :fetch_wait, converter: ->(v) { duration_converter(v) }

    # Availability zone (rack) of this process. Sent to Kafka as client.rack so
    # the consumer and the deferred-message loader fetch from a replica in the
    # same zone. Env: PROSODY_KAFKA_RACK. Default: fetch from the partition leader.
    config_param :kafka_rack, converter: lambda(&:to_s)

    # Time without traffic after which each Kafka client closes a broker
    # connection (in seconds). Set it only if the network drops idle
    # connections and you cannot tune the kernel keep-alive interval. At least
    # 62 seconds. Env: PROSODY_KAFKA_CONNECTIONS_MAX_IDLE. Default: no limit.
    config_param :kafka_connections_max_idle, converter: ->(v) { duration_converter(v) }

    # Base delay for retry operations (in seconds).
    config_param :retry_base, converter: ->(v) { duration_converter(v) }

    # Maximum delay between retries (in seconds).
    config_param :max_retry_delay, converter: ->(v) { duration_converter(v) }

    # Capacity of the consumer duplicate cache. Must be at least 1.
    # Default: 8192.
    config_param :idempotence_cache_size, converter: ->(v) { Integer(v) }

    # Version string for cache-busting deduplication hashes. Changing this
    # invalidates all previously recorded dedup entries.
    config_param :idempotence_version, converter: lambda(&:to_s)

    # TTL for deduplication records in Cassandra.
    config_param :idempotence_ttl, converter: ->(v) { duration_converter(v) }

    # Maximum number of concurrent message processing tasks.
    config_param :max_concurrency, converter: ->(v) { Integer(v) }

    # Maximum number of messages to process before committing offsets, at
    # most 1024. Default: the largest of 64, two times max_concurrency, and
    # two times max_run_length. A set value must be at least two times a set
    # max_run_length.
    config_param :max_uncommitted, converter: ->(v) { Integer(v) }

    # Maximum number of queued messages of one key that Prosody processes as
    # one run, from 1 to 512. The value 1 turns runs off.
    # Env: PROSODY_MAX_RUN_LENGTH. Default: half of max_uncommitted.
    config_param :max_run_length, converter: ->(v) { Integer(v) }

    # Low-latency retries before Prosody routes the failure to the failure
    # topic. Pipeline mode retries a transient error with no limit and does
    # not use this value. Env: PROSODY_MAX_RETRIES. Default: 3.
    config_param :max_retries, converter: ->(v) { Integer(v) }

    # Kafka consumer group ID.
    config_param :group_id, converter: lambda(&:to_s)

    # Identifier for the system producing messages.
    config_param :source_system, converter: lambda(&:to_s)

    # Address for the peer listener.
    config_param :peer_bind_address, converter: lambda(&:to_s)

    # gRPC connect URI that other clients use for this client.
    config_param :peer_advertised_connect, converter: lambda(&:to_s)

    # Network name used to identify direct routes.
    config_param :peer_network_name, converter: lambda(&:to_s)

    # Maximum number of peer channels and registrations in each cache.
    config_param :peer_cache_capacity, converter: ->(v) { Integer(v) }

    # Duration of each peer registration lease.
    config_param :peer_registration_ttl, converter: ->(v) { duration_converter(v) }

    # Topic to send failed messages to.
    config_param :failure_topic, converter: lambda(&:to_s)

    # List of Cassandra contact nodes (hostnames or IPs).
    # Accepts a string (single node) or array of strings (multiple nodes).
    config_param :cassandra_nodes,
      converter: lambda { |v|
        if v.is_a?(String)
          [v.to_s]
        elsif v.respond_to?(:to_a)
          v.to_a.map(&:to_s)
        else
          raise ArgumentError, "Invalid type for cassandra_nodes"
        end
      }

    # Keyspace used for persistent Prosody data in Cassandra.
    config_param :cassandra_keyspace, converter: lambda(&:to_s)

    # Preferred datacenter for Cassandra query routing.
    config_param :cassandra_datacenter, converter: lambda(&:to_s)

    # Preferred rack identifier for Cassandra topology-aware routing.
    config_param :cassandra_rack, converter: lambda(&:to_s)

    # Username for authenticating with Cassandra.
    config_param :cassandra_user, converter: lambda(&:to_s)

    # Password for authenticating with Cassandra.
    config_param :cassandra_password, converter: lambda(&:to_s)

    # Retention period for persistent timer and deferral data in Cassandra.
    # Accepts duration objects or numeric values (in seconds). At least 1 minute.
    config_param :cassandra_retention, converter: ->(v) { duration_converter(v) }

    # Timer slab partitioning duration in seconds.
    # Controls how timers are grouped for storage and retrieval.
    config_param :slab_size, converter: ->(v) { duration_converter(v) }

    # Scheduler configuration
    #
    # Target proportion of execution time for failure/retry task processing (0.0 to 1.0).
    # Controls bandwidth allocation between Normal and Failure task classes.
    config_param :scheduler_failure_weight, converter: ->(v) { Float(v) }

    # Wait duration at which urgency boost reaches maximum intensity (in seconds).
    config_param :scheduler_max_wait, converter: ->(v) { duration_converter(v) }

    # Maximum urgency boost (in seconds of virtual time) for waiting tasks.
    config_param :scheduler_wait_weight, converter: ->(v) { Float(v) }

    # Cache capacity for tracking per-key virtual time in the scheduler.
    config_param :scheduler_cache_size, converter: ->(v) { Integer(v) }

    # Monopolization configuration
    #
    # Whether monopolization detection is enabled. Default: false.
    config_param :monopolization_enabled, converter: ->(v) { v.nil? ? nil : !!v }

    # Threshold for monopolization detection (0.0 to 1.0).
    config_param :monopolization_threshold, converter: ->(v) { Float(v) }

    # Rolling window duration (in seconds) for monopolization detection.
    config_param :monopolization_window, converter: ->(v) { duration_converter(v) }

    # Cache size for tracking key execution intervals.
    config_param :monopolization_cache_size, converter: ->(v) { Integer(v) }

    # Defer configuration
    #
    # Whether deferral is enabled for new messages.
    config_param :defer_enabled, converter: ->(v) { v.nil? ? nil : !!v }

    # Base exponential backoff delay for deferred retries (in seconds).
    config_param :defer_base, converter: ->(v) { duration_converter(v) }

    # Maximum delay between deferred retries (in seconds).
    config_param :defer_max_delay, converter: ->(v) { duration_converter(v) }

    # Failure rate threshold for disabling deferral (0.0 to 1.0).
    config_param :defer_failure_threshold, converter: ->(v) { Float(v) }

    # Sliding window duration (in seconds) for failure rate tracking.
    config_param :defer_failure_window, converter: ->(v) { duration_converter(v) }

    # Capacity of each of the two defer caches of a consumer (deferred
    # messages and deferred timers). All partitions of the consumer share them.
    # Env: PROSODY_DEFER_STORE_CACHE_SIZE. Default: 8192.
    config_param :defer_store_cache_size, converter: ->(v) { Integer(v) }

    # Kafka message loader configuration
    #
    # Maximum messages retained by the shared Kafka loader.
    # Env: PROSODY_LOADER_CACHE_SIZE. Default: 1024.
    config_param :loader_cache_size, converter: ->(v) { Integer(v) }

    # How long the Cassandra cache of the loader keeps a message (in seconds).
    # From 1 minute to 20 years. Env: PROSODY_LOADER_CASSANDRA_TTL. Default: 7 days.
    config_param :loader_cassandra_ttl, converter: ->(v) { duration_converter(v) }

    # Timeout for Kafka loader seek operations (in seconds).
    # Env: PROSODY_LOADER_SEEK_TIMEOUT. Default: 30 seconds.
    config_param :loader_seek_timeout, converter: ->(v) { duration_converter(v) }

    # Sequential-read distance before the loader seeks.
    # Env: PROSODY_LOADER_DISCARD_THRESHOLD. Default: 100.
    config_param :loader_discard_threshold, converter: ->(v) { Integer(v) }

    # Timeout configuration
    #
    # Fixed timeout duration for handler execution (in seconds). It must be
    # below stall_threshold. If unset, defaults to 80% of stall_threshold.
    config_param :timeout, converter: ->(v) { duration_converter(v) }

    # Telemetry emitter configuration
    #
    # Kafka topic to produce internal telemetry events to.
    # Overrides the PROSODY_TELEMETRY_TOPIC environment variable.
    config_param :telemetry_topic, converter: lambda(&:to_s)

    # Whether the telemetry emitter is enabled.
    # Overrides the PROSODY_TELEMETRY_ENABLED environment variable.
    config_param :telemetry_enabled, converter: ->(v) { v.nil? ? nil : !!v }

    # Span linking for message execution spans.
    # Controls how the receive span connects to the OTel context from the Kafka producer.
    # Accepted values: "child" (child-of relationship) or "follows_from".
    # Overrides the PROSODY_MESSAGE_SPANS environment variable. Default: "child".
    config_param :message_spans, converter: ->(v) { v.to_s }

    # Span linking for timer execution spans.
    # Controls how timer spans connect to the OTel context stored at schedule time.
    # Accepted values: "child" (child-of relationship) or "follows_from".
    # Overrides the PROSODY_TIMER_SPANS environment variable. Default: "follows_from".
    config_param :timer_spans, converter: ->(v) { v.to_s }

    # Keyed-state collections to register before subscribe.
    #
    # Accepts an array of StateDefinition objects (from Prosody.value/map/set/deque
    # and their message_* siblings) or already-serialized registration hashes.
    # Duplicate names within the set are rejected by the native layer.
    config_param :state_collections,
      converter: lambda { |v|
        list = v.is_a?(Hash) ? [v] : Array(v)
        list.map { |d| d.respond_to?(:to_state_config) ? d.to_state_config : d }
      }

    # Subsystem under which published JSON and set collections are advertised.
    # Uses PROSODY_SUBSYSTEM when omitted. Published collections require it.
    config_param :subsystem, converter: lambda(&:to_s)

    # Directory for the local keyed-state caches. Each consumer opens its
    # cache in a new subdirectory and removes it when the consumer stops, so
    # clients can share the directory. Falls back to the
    # PROSODY_STATE_CACHE_DIR environment variable, then to
    # <temp>/prosody/keyed-state. Must not be an empty string.
    config_param :state_cache_dir, converter: lambda(&:to_s)

    # Capacity of the owning keyed-state cache, such as "64 MiB". Uses
    # PROSODY_STATE_OWNED_CACHE_SIZE when omitted. Otherwise, the engine
    # selects its default.
    config_param :state_owned_cache_size, converter: lambda(&:to_s)

    # Budget for the in-memory writes of the local keyed-state cache, for all
    # assigned partitions together, such as "192 MiB". At least 8 MiB. Each
    # partition uses at most 64 MiB of it. Uses PROSODY_STATE_MEMTABLE_SIZE
    # when omitted. Otherwise, the budget is 192 MiB.
    config_param :state_memtable_size, converter: lambda(&:to_s)

    # Capacity of the published-state read-through cache, such as "1 MiB".
    # Uses PROSODY_STATE_READ_CACHE_SIZE when omitted. It then uses the owned
    # cache size when set, or 1 MiB when both sizes are unset.
    config_param :state_read_cache_size, converter: lambda(&:to_s)

    # Default published-read cache policy in seconds, or false to bypass it.
    # Uses PROSODY_STATE_READ_CACHE_TTL when omitted, then 5 seconds.
    config_param :state_read_cache,
      converter: ->(v) { (v == true || v == false) ? v : Float(v) }

    # Operation mode of the client.
    #
    # Valid values:
    # - "pipeline" or :pipeline - Prioritizes throughput and ordering
    # - "low_latency" or :low_latency - Prioritizes latency over throughput
    # - "best_effort" or :best_effort - Makes best effort tradeoffs
    config_param :mode,
      converter: lambda { |v|
        return nil if v.nil?

        s = v.to_s.downcase
        case s
        when "pipeline"
          :pipeline
        when "low_latency"
          :low_latency
        when "best_effort"
          :best_effort
        else
          raise ArgumentError, "Invalid mode: #{v}"
        end
      }

    # Configuration for the health probe port.
    #
    # Accepts:
    # - nil (uses default configuration)
    # - false or :disabled (explicitly disables the probe port)
    # - Port number (0-65535) to use for the health probe
    config_param :probe_port,
      converter: lambda { |v|
        if v.nil?
          nil
        elsif v == false
          false
        elsif (v.is_a?(Symbol) || v.is_a?(String)) && v.to_sym == :disabled
          false
        else
          port = Integer(v)
          raise ArgumentError, "Invalid port number" unless port.between?(0, 65_535)

          port
        end
      }

    # Returns a Ruby hash with only non-nil values, suitable for Rust deserialization.
    #
    # @return [Hash] Configuration hash with all nil values removed
    def to_hash
      @config.dup.compact
    end
  end
end
