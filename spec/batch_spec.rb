# frozen_string_literal: true

require "spec_helper"

# Mock-mode coverage for batch definitions, subscription checks, the Ruby
# scope rules, held sends, and the checkpoint. No example needs a broker.
RSpec.describe "Prosody batches" do
  # A batch class whose objects record each flush in `calls`.
  def rows_class(calls)
    Class.new do
      attr_reader :rows

      define_method(:initialize) { @rows = [] }
      define_method(:flush) { calls << rows.dup }
    end
  end

  def mock_client(**options)
    Prosody::Client.new(mock: true, group_id: TestConfig.unique_group_id, bootstrap_servers: "localhost:9094",
      source_system: TestConfig::SOURCE_NAME, **options)
  end

  describe "Prosody.batch" do
    it "names a class by its name and a factory by inspect" do
      expect(Prosody.batch(String).name).to eq("String")

      factory = -> { Object.new }
      expect(Prosody.batch(factory).name).to eq(factory.inspect)
    end

    it "keeps each option under a String key and converts max_wait to seconds" do
      definition = Prosody.batch(String, max_wait: Rational(1, 20), max_size: 10, max_messages: nil, max_rows: 1)

      expect(definition.options).to eq("max_wait" => 0.05, "max_size" => 10, "max_messages" => nil, "max_rows" => 1)
      expect(definition.options["max_wait"]).to be_a(Float)
      expect { Prosody.batch(String, max_wait: "1s") }.to raise_error(ArgumentError, /Invalid type for duration/)
      expect(definition).to be_frozen
      expect(definition.options).to be_frozen
    end

    it "refuses a factory that is not a class and has no call" do
      expect { Prosody.batch(42) }.to raise_error(TypeError, /class or an object that responds to #call/)
    end

    it "classifies batch errors as handler errors" do
      expect(Prosody::PermanentBatchError.ancestors).to include(Prosody::PermanentError)
      expect(Prosody::TransientBatchError.ancestors).to include(Prosody::TransientError)
    end

    it "keeps the native access and the native commit private" do
      expect(Prosody::Context.private_method_defined?(:native_batch)).to be(true)
      expect(Prosody::Context.private_method_defined?(:native_commit)).to be(true)
    end
  end

  describe "Client#subscribe" do
    flush_only = Class.new { def flush = nil }
    private_size = Class.new do
      def flush = nil

      private

      def size = 0
    end
    sized = Class.new do
      def flush = nil
      def size = 0
    end

    # Each row is [label, definitions, expected message], where a nil message
    # means that core accepts the definition.
    [
      ["an unknown option", Prosody.batch(flush_only, max_rows: 1), /does not know the batch option max_rows/],
      ["a zero limit", Prosody.batch(flush_only, max_messages: 0), /limit of a batch is 0/],
      ["a class without flush", Prosody.batch(Class.new), /no flush method/],
      ["max_size with a private size", Prosody.batch(private_size, max_size: 5), /max_size and no size method/],
      ["max_size with a public size", Prosody.batch(sized, max_size: 5), nil],
      ["nine definitions", Array.new(9) { Prosody.batch(flush_only) }, /batch definitions\. Give it at most 8/]
    ].each do |label, definitions, expected|
      it "#{expected ? "rejects" : "accepts"} #{label}" do
        client = mock_client(subscribed_topics: "batch-subscribe")
        if expected
          expect { client.subscribe(CompleteHandler.new, *definitions) }.to raise_error(ArgumentError, expected)
          expect(client.consumer_state).to eq(:configured)
        else
          client.subscribe(CompleteHandler.new, *definitions)
          expect(client.consumer_state).to eq(:running)
        end
      ensure
        client&.shutdown
      end
    end
  end

  describe "a handler" do
    let(:topic) { "batch-#{SecureRandom.hex(4)}" }
    let(:audit_topic) { "batch-audit-#{SecureRandom.hex(4)}" }
    let(:results) { Queue.new }
    let(:audits) { Queue.new }
    let(:flushes) { Queue.new }
    let(:rows) { Prosody.batch(rows_class(flushes)) }
    let(:bare) { Prosody.batch(-> { Object.new }) }
    let(:counts) { Prosody.value("counts") }

    # Pushes the value of the step for each message on `topic`, and pushes
    # the payload of each audit message.
    let(:handler_class) do
      Class.new(Prosody::EventHandler) do
        def initialize(results, audits, audit_topic, &step)
          super()
          @results = results
          @audits = audits
          @audit_topic = audit_topic
          @step = step
        end

        def on_message(context, message)
          return @audits << message.payload if message.topic == @audit_topic

          @results << @step.call(context, message)
        end

        def on_excise(*) = nil
        def on_timer(*) = nil
      end
    end

    after { @client&.shutdown }

    # Subscribes a handler that runs `step` and sends one message to `topic`.
    # It returns the value that `step` gave.
    def handle(&step)
      @client = mock_client(subscribed_topics: [topic, audit_topic], state_collections: [counts])
      @client.subscribe(handler_class.new(results, audits, audit_topic, &step), rows, bare)
      @client.send_message(topic, "key", {"id" => SecureRandom.hex(8)})
      pop(results)
    end

    def pop(queue) = Timeout.timeout(TestConfig::MESSAGE_TIMEOUT) { queue.pop }

    def error_of
      yield
      nil
    rescue => e
      [e.class, e.message]
    end

    it "flushes the rows of the attempt after the handler returns" do
      result = handle do |context, _message|
        context.batch(rows) { |batch| batch.rows << "a" }
        context.batch(rows) { |batch| batch.rows << "b" }
      end

      expect(result).not_to be_nil
      expect(pop(flushes)).to eq(%w[a b])
    end

    it "refuses a second access of the same batch inside its block" do
      result = handle do |context, _message|
        error_of { context.batch(rows) { context.batch(rows) { nil } } }
      end

      expect(result).to match([Prosody::TransientBatchError, /inside an access of the same batch/])
    end

    it "refuses a use of the object after its block" do
      result = handle do |context, _message|
        kept = context.batch(rows) { |batch| batch }
        error_of { kept.rows }
      end

      expect(result).to match([Prosody::TransientBatchError, /block of this batch ended/])
    end

    it "lets a task that outlives a batch block commit" do
      result = handle do |context, _message|
        block_ended = Thread::Queue.new
        task = context.batch(rows) { Async { block_ended.pop && context.commit } }
        block_ended << true
        error_of { task.wait } || :committed
      end

      expect(result).to eq(:committed)
    end

    it "refuses a commit of the context or of a keyed-state handle inside a batch block" do
      result = handle do |context, _message|
        [context, context.state(counts)].map { |owner| error_of { context.batch(rows) { owner.commit } } }
      end

      expect(result).to all(match([Prosody::TransientBatchError, /commit ran inside the block/]))
    end

    it "releases the access when the block raises" do
      result = handle do |context, _message|
        error_of { context.batch(rows) { raise ArgumentError, "boom" } }
        context.batch(rows) { |batch| batch.rows << "after" }
        :released
      end

      expect(result).to eq(:released)
    end

    # A stopped wait must free the lease that arrives for it. With GC off, a
    # lease that only GC frees blocks the last access until the deadline.
    it "releases a lease at once when an access that waits for it stops" do
      result = handle do |context, _message|
        gc_was_off = GC.disable
        go = Queue.new
        waiter = Async do
          go.pop
          context.batch(rows) { |batch| batch.rows << "stopped" }
        end

        context.batch(rows) do |batch|
          batch.rows << "held"
          go << true
          Async::Task.current.yield
          waiter.stop
        end
        error_of { Timeout.timeout(5) { context.batch(rows) { |batch| batch.rows << "after" } } } || :released
      ensure
        GC.enable unless gc_was_off
      end

      expect(result).to eq(:released)
      expect(pop(flushes)).to eq(%w[held after])
    end

    it "finds the methods of each object that a factory makes" do
      result = handle do |context, _message|
        error_of { context.batch(bare) { nil } }
      end

      expect(result).to match([Prosody::TransientBatchError, /no flush method/])
    end

    it "refuses a definition that the subscription did not register" do
      other = Prosody.batch(rows_class(flushes))
      result = handle do |context, _message|
        error_of { context.batch(other) { nil } }
      end

      expect(result&.first).to eq(Prosody::TransientBatchError)
    end

    it "flushes the rows at a commit and sends a held message after the attempt" do
      result = handle do |context, message|
        context.batch(rows) { |batch| batch.rows << "before" }
        context.send_message(audit_topic, message.key, {"held" => true})
        context.commit
        flushes.empty? ? :not_flushed : flushes.pop
      end

      expect(result).to eq(["before"])
      expect(pop(audits)).to eq("held" => true)
    end
  end
end
