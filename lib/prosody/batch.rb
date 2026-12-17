# frozen_string_literal: true

module Prosody
  # An error of a batch object or a batch access that a retry cannot fix.
  # A batch method that raises a {PermanentError} gives this class.
  class PermanentBatchError < PermanentError; end

  # An error of a batch object or a batch access that a retry can fix. Prosody
  # raises it when it refuses an access, for example a second access of a batch
  # inside its own block, or a commit inside a batch block.
  class TransientBatchError < TransientError; end

  # A frozen batch definition. Make one with {Prosody.batch}, give it to
  # {Client#subscribe}, and use it with {Context#batch} in the handler.
  class BatchDefinition
    # @return [Class, #call] the class or the factory that makes each object
    attr_reader :factory

    # @return [String] the name that errors, logs, and spans show
    attr_reader :name

    # @return [Hash{String => Object}] the options, as {Prosody.batch} got them
    attr_reader :options

    # @api private
    def initialize(factory, name, options)
      @factory = factory
      @name = name
      @options = options.freeze
      freeze
    end
  end

  # Defines a batch: an object that collects the writes of a handler to
  # another system, such as rows for one multi-row insert. The factory makes
  # an object at the first access in an attempt, and the calls of a key run
  # share it. Prosody flushes each object once in an attempt that succeeds:
  # after the handler calls, or earlier at a {Context#commit}. A group flush
  # makes a new object from the factory.
  #
  # The object must have +flush+. It can also have +pre_flush+, +post_flush+,
  # +abort+, +size+, and +merge!+. Prosody calls each method in a fiber of the
  # handler's task processor, as it calls handlers. +flush+ and +pre_flush+ get
  # +Async::Stop+ when Prosody cancels them. A method that raises a
  # {PermanentError} fails the attempt permanently. Any other error is
  # transient.
  #
  # - +flush+ makes the work durable. A retry can flush the same work again,
  #   so make it idempotent.
  # - +pre_flush+ makes the work ready for a second phase. +flush+ then runs
  #   only after every first-phase step succeeds: the keyed-state changes,
  #   each other +pre_flush+ and +flush+, and the held records.
  # - +post_flush+ runs after Prosody saves the keyed state and marks the
  #   message done, for each object that flushed.
  # - +abort+ releases the work of a failed attempt, for an object whose flush
  #   did not succeed. A public +abort+ is necessary: Prosody never calls the
  #   private +Kernel#abort+.
  # - +size+ returns the size of the work, as an Integer. +max_size+ needs it.
  # - +merge!(other)+ adds the work of +other+ to the receiver and does not
  #   change +other+, as +Array#concat+ does. +max_wait+ needs it. Without
  #   +max_wait+, Prosody never calls it. A group flushes a new object from
  #   the factory, so +flush+ must get all its work through +merge!+.
  #
  # @param factory [Class, #call] a class whose +new+ takes no arguments, or an
  #   object whose +call+ returns a new batch object. The factory can do I/O.
  #   Prosody finds the methods of a class when you subscribe, and the methods
  #   of each object that a +call+ returns.
  # @param max_wait [Numeric, nil] seconds that an attempt waits for other keys
  #   to join a group flush. A class without +merge!+ makes +subscribe+ raise.
  #   An object without +merge!+ from a +call+ factory fails its event as
  #   transient, and Prosody retries the event until you fix the factory.
  # @param max_size [Integer, nil] the +size+ after which a key run ends. The
  #   object then flushes alone at the end of the attempt.
  # @param max_messages [Integer, nil] the messages in one object after which a
  #   key run ends
  # @return [BatchDefinition] a frozen definition
  # @raise [TypeError] if the factory is not a class and has no +call+
  #
  # @example A bulk insert
  #   class OrderRows
  #     attr_reader :rows
  #     def initialize = @rows = []
  #     def flush = DB[:orders].insert_conflict.multi_insert(rows)
  #     def size = rows.size
  #     def merge!(other) = rows.concat(other.rows)
  #   end
  #
  #   ROWS = Prosody.batch(OrderRows, max_size: 500, max_wait: 0.05)
  def self.batch(factory, **options)
    # The signature types the factory by its interfaces. This method checks it
    # as an Object.
    # @type var subject: untyped
    subject = factory
    name = if subject.is_a?(Class)
      subject.name || subject.inspect
    elsif subject.respond_to?(:call)
      subject.inspect
    else
      raise TypeError, "Prosody.batch needs a class or an object that responds to #call"
    end

    options = options.to_h do |key, value|
      [key.to_s, (key == :max_wait && !value.nil?) ? Configuration.duration_converter(value) : value]
    end
    BatchDefinition.new(factory, name, options)
  end

  # Refuses the batch accesses and commits that would wait for themselves. It
  # records each open block in the fiber storage, which a new fiber copies
  # from its parent. The end of a block clears its record, so a fiber that
  # outlives the block does not see the block as open.
  #
  # @api private
  module BatchScope
    KEY = :prosody_batch_scopes

    # Runs the block with +definition+ open. A definition that is already open
    # raises, because its second access waits for the first one to end.
    def self.enter(definition)
      previous = Fiber[KEY]
      if Array(previous).flatten(1).any? { |held| held.equal?(definition) }
        raise TransientBatchError,
          "a batch access ran inside an access of the same batch #{definition.name}. " \
          "End each access before the next access of the same batch."
      end

      record = [definition]
      Fiber[KEY] = [*previous, record].freeze
      begin
        yield
      ensure
        record.clear
        Fiber[KEY] = previous
      end
    end

    # Raises if a batch block is open. A commit waits for each open block to
    # end, so a commit inside a block never ends.
    def self.refuse_commit!
      held = Array(Fiber[KEY]).flatten(1).last
      return if held.nil?

      raise TransientBatchError,
        "a commit ran inside the block of batch #{held.name}. A commit waits for the block " \
        "to end, so it would never end. Call commit after the block."
    end
  end
  private_constant :BatchScope

  # Stands in for the batch object inside one {Context#batch} block. It sends
  # each call to the object while the block runs. After the block, each call
  # raises {TransientBatchError}, because Prosody flushes no work that is
  # added after the block. The guard covers only calls on the stand-in, not
  # an object that a call returns.
  #
  # @api private
  class BatchObject < BasicObject
    def initialize(lease)
      @lease = lease
    end

    def method_missing(name, ...) = @lease.object.public_send(name, ...)

    def respond_to_missing?(name, include_private) = @lease.object.respond_to?(name, include_private)
  end
  private_constant :BatchObject

  # Reopens the native context class to add batch access and the commit.
  class Context
    # Gives the batch object of this attempt to the block, and returns the
    # value of the block. The first access in an attempt makes the object.
    # Later accesses get the same object, until a {#commit} flushes it. A call
    # on the yielded object after the block raises {TransientBatchError}.
    #
    # @param definition [BatchDefinition] a definition that the subscription
    #   registered
    # @yieldparam object [Object] the batch object of this attempt
    # @return [Object] the value of the block
    # @raise [TransientBatchError, PermanentBatchError] if Prosody refuses the
    #   access, or if the factory fails
    #
    # @example
    #   context.batch(ROWS) { |rows| rows.rows << message.payload }
    def batch(definition)
      raise ArgumentError, "Prosody::Context#batch needs a block" unless block_given?

      BatchScope.enter(definition) do
        lease = native_batch(definition)
        begin
          # The signature types the stand-in as the batch object.
          # @type var object: untyped
          object = BatchObject.new(lease)
          yield object
        ensure
          lease.close
        end
      end
    end

    # Sends the held records, flushes the batch objects, and saves the keyed
    # state of the attempt so far. A later failure does not undo it: a retry
    # runs the handler again from the start on the saved state. In a key run,
    # it also completes the earlier messages, so a later failure does not
    # process them again. The next {#batch} access makes a new object.
    #
    # @return [void]
    # @raise [TransientBatchError] inside a {#batch} block
    # @raise [TransientStateError, PermanentStateError] if the commit fails
    def commit
      BatchScope.refuse_commit!
      native_commit
    end

    private :native_batch, :native_commit
  end
end
