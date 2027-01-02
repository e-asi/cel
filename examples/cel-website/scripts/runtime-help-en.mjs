const descriptions = {
  application: {
    StartType: 'Describes normal startup, takeover or failover.', AppStatus: 'The current phase of an application’s lifecycle.',
    AppSpec: 'An application name, version and configuration map.', Definition: 'Names the application and its dependencies and supplies callbacks to start and stop its supervision tree.',
    spec: 'Creates an application specification from a name and version.', with_env: 'Sets a configuration key in an application specification.',
    get_env: 'Looks up a configuration key, returning the supplied fallback when it is absent.',
    is_shutdown_requested: 'Checks whether this service has received a shutdown request.', request_shutdown: 'Signals the current service to shut down gracefully.',
    wait_shutdown: 'Suspends until the current service receives a shutdown request.', args: 'Returns the startup arguments passed to the program after --.',
    load: 'Registers a definition and its lifecycle callbacks. Registering a name twice returns an error.',
    ensure_all_started: 'Starts dependencies before the named application and lists the applications actually started by this call.',
    which_applications: 'Lists the names and versions of running applications.', stop_application: 'Stops the named application if no running application depends on it.'
  },
  code: {
    add_patha: 'Adds a directory at the front of this VM’s module search path.', add_pathz: 'Adds a directory at the end of the module search path.',
    del_path: 'Removes a directory from the module search path.', get_path: 'Lists module search directories in lookup order.',
    which: 'Reports the source or package location for a module.', is_loaded: 'Checks whether the module is linked or currently loaded.',
    all_loaded: 'Lists module names available in the current VM.', ensure_loaded: 'Loads a module on demand and returns its location.',
    load_file: 'Resolves a module in the search path and loads its current file.', apply: 'Calls an exported function using module and function atoms and a vector of Term arguments.',
    function_exported: 'Checks an exported function name and its arity.', exports: 'Lists the exports of a module.',
    load_source: 'Compiles source text and publishes it as the named module in this VM.',
    load_binary: 'Loads precompiled CCM2 (.ccm) bytecode from memory, verifies its exports, and publishes the module image in this VM.',
    atomic_load: 'Verifies and JIT-compiles a batch of {module_name, filename, ccm_bytes} artifacts and switches all module images atomically, rolling back the whole batch on failure.',
    atomic_load_files: 'Resolves and prepares a list of module names from the code path and switches all module images atomically once every module passes verification.',
    soft_purge: 'Tries to retire an old module image after callers release it.', eval: 'Evaluates a synchronous expression or snippet and returns its serialized result.'
  },
  compile: {
    OptionItem: 'Compilation options controlling binary-only output, output directory, include paths, debug metadata and deterministic builds.',
    Artifact: 'Compiled module artifact containing the module name, CCM2 bytecode bytes and written output path (if any).',
    'file/1': 'Compiles a .cer file in-process and writes the resulting <module>.ccm bytecode file beside the source.',
    'file/2': 'Compiles a .cer file with explicit options such as OptionItem::Binary (in-memory only) or OptionItem::Outdir(dir).',
    file_binary: 'Reads a .cer file and compiles it in memory into {module_name, ccm_bytes} without writing to disk.',
    files: 'Compiles multiple .cer files in topological order under shared options; rolls back without writing partial .ccm files if any module fails.',
    files_batch: 'Compiles {path, opts} entries in topological order with per-module output and include directories, writing artifacts only after the entire batch succeeds.',
    'source/2': 'Compiles in-memory .cer source text into a CCM2 Artifact without writing to disk, verifying the module header when module_hint is non-empty.',
    'source/3': 'Compiles in-memory .cer source text with explicit compilation options.',
    'forms/2': 'Compiles dynamically generated .cer module source in memory and returns its CCM2 Artifact.',
    'forms/3': 'Compiles dynamically generated .cer module source in memory with explicit compilation options.'
  },
  debug: {
    stacktrace: 'Returns the current call stack, including available source locations and asynchronous frames.',
    print_stacktrace: 'Prints the current call stack followed by a newline.',
    trace_actor: 'Enables or disables the runtime trace flag on the specified actor (equivalent to sys:trace/2).',
    actor_state: 'Reads a non-blocking read-only state summary of the specified actor (equivalent to sys:get_state/1).'
  },
  distributed: {
    ClusterSnapshot: 'Describes the local node and its currently connected peers.',
    self_node: 'Returns the full name of the local node.', peers: 'Lists the names of connected remote nodes.', peer_count: 'Counts the currently connected remote nodes.',
    is_connected: 'Checks whether the named node is currently connected.', snapshot: 'Takes a snapshot of the local node name, peer list and peer count.',
    connect: 'Actively connects to the named remote node, returning Ok(true) immediately when already connected.',
    disconnect: 'Disconnects from the named remote node, returning Ok(false) when not currently connected.',
    watch: 'Monitors a remote node for disconnection and returns a NodeMonitorRef handle.',
    await_down: 'Waits up to timeout_ms for a NodeDown event on a monitored node, returning None on timeout.',
    unwatch: 'Cancels a remote node monitor handle and reports whether it was active.'
  },
  erpc: {
    start: 'Registers an RPC endpoint with a list of allowed module, function and arity triples. An existing registration is preserved.',
    call: 'Invokes an allowed function on a connected node. The timeout is in milliseconds.',
    multicall: 'Dispatches calls in parallel and collects one result per input node in input order, with a shared deadline.',
    call_bytes: 'Sends and receives UCT-encoded data so the caller can decode the reply with an explicit atom allowlist.'
  },
  exception: {
    throw: 'Raises a non-local \'throw\':reason control-flow exception, unwinding registered defer and try ... after blocks in LIFO order.',
    raise: 'Raises or re-raises an explicit exception class (\'error\', \'exit\' or \'throw\') with an atom reason.',
    stacktrace: 'Returns formatted stacktrace text for the current synchronous and asynchronous call chain.'
  },
  gen_server: {
    CallReply: 'Reply, delay a reply, or stop after a synchronous legacy actor call.',
    CastReply: 'Continue with new state or stop after an asynchronous legacy actor message.',
    CallError: 'Classifies timeout, cancellation and actor exit.',
    CallOptions: 'Options for a synchronous server call, including its timeout in milliseconds.',
    FromAny: 'Type-erased 16-byte synchronous reply token passed as the second parameter of handle_call.',
    From: 'Statically typed 16-byte reply credential that can be handed off across processes to reply asynchronously via reply_to.',
    Init: 'Standard return enum for behaviour(gen_server) init callbacks (Ok, OkTimeout, Continue, Hibernate, Ignore or Stop).',
    NextAction: 'Next scheduling directive after a callback step (KeepInfinite, Timeout, Continue, Hibernate or Stop).',
    CallResult: 'Monomorphized step outcome carrying the next state, scheduling action and reply status across gen_server callbacks.',
    InfoPayload: 'Typed payload summary carried inside an unstructured Info::User mailbox message.',
    Info: 'Unified handle_info message enum covering Exit signals, Down monitor notifications, idle Timeout and User messages.',
    default_timeout_ms: 'Returns the default synchronous call timeout of 5,000 milliseconds.',
    options: 'Creates call options with the given timeout in milliseconds.',
    init_ok: 'Completes initialization with the initial state and enters infinite zero-timer wait.',
    init_timeout: 'Completes initialization with the initial state and arms an idle timeout in milliseconds.',
    init_continue: 'Completes initialization immediately and schedules handle_continue(tag, state) before consuming mailbox messages.',
    init_hibernate: 'Completes initialization and compacts the process into hibernate mode while waiting for its first message.',
    init_ignore: 'Aborts startup cleanly so the process exits normally without starting the server loop.',
    init_stop: 'Aborts initialization and terminates immediately with the given exit reason.',
    legacy_reply: 'Builds a legacy CallReply::Reply pair for classic actor handlers.',
    reply: 'Replies with a response and commits the next state without arming an idle timer.',
    reply_timeout: 'Replies with a response, commits the next state and arms an idle timeout in milliseconds.',
    reply_continue: 'Replies with a response, commits the next state and schedules handle_continue(tag, state) next.',
    reply_hibernate: 'Replies with a response, commits the next state and compacts the process into hibernate mode.',
    noreply: 'Continues without sending an immediate reply and commits the supplied next state.',
    noreply_timeout: 'Continues without replying, commits the next state and arms an idle timeout in milliseconds.',
    noreply_continue: 'Continues without replying, commits the next state and runs handle_continue(tag, state) before external mail.',
    noreply_hibernate: 'Continues without replying, commits the next state and compacts the process into hibernate mode.',
    stop: 'Runs terminate(reason, next_state) and stops the server gracefully with the given reason.',
    stop_reply: 'Runs terminate(reason, next_state), delivers the final synchronous reply and stops the server.',
    bind_from: 'Binds a type-erased FromAny token to the current Call variant to produce a statically typed From<R>.',
    reply_to: 'Delivers a typed synchronous reply directly through a From<R> slot, returning false if the caller already timed out or exited.',
    noreply_call: 'Defers the synchronous reply and supplies the next state (legacy CallReply helper).',
    stop_call: 'Replies and requests termination with a reason and final state (legacy CallReply helper).',
    stop_cast: 'Stops after a cast with the supplied reason and state (legacy CastReply helper).',
    unwrap_call_result: 'Converts a receive result to a reply or a typed call error.',
    finish_call: 'Finishes a pending call, cancelling its request when the receive times out.'
  },
  gen_statem: {
    Machine: 'Holds the current state, postponed and ready events, and the timer generation.',
    new: 'Initializes a typed state machine in its first phase.', postpone: 'Queues an event for replay after the next state change.',
    next_state: 'Enters a new state, releasing postponed events and invalidating the previous timer when the state changes.',
    next_event: 'Returns the next ready event and the updated machine. An empty queue returns None.',
    arm_timeout: 'Records the timer returned by send_after, cancelling the previous timer when replaced.',
    timeout_generation: 'Returns the generation to attach to the next timeout before calling arm_timeout.',
    accepts_timeout: 'Checks that a timeout belongs to the currently armed generation.'
  },
  io: {
    Device: 'A standard output, standard error or open file destination.', nl: 'Writes a newline to standard output.',
    get_line: 'Displays a prompt and reads one line. End of input returns None.', get_chars: 'Displays a prompt and reads up to the requested character count.',
    'put_chars/1': 'Writes text to standard output.', 'put_chars/2': 'Writes text to the given output device.'
  },
  logger: {
    level_name: 'Returns a readable name for a numeric severity.', should_log: 'Checks whether a severity reaches the minimum threshold.',
    parse_level: 'Parses a level name (debug, info, notice, warn, warning, error or off) into its numeric threshold, defaulting to INFO (20).',
    set_level: 'Sets the runtime-wide minimum log threshold in persistent_term.',
    reset_level: 'Clears an explicit set_level override and restores CEL_LOG_LEVEL or the default INFO (20) threshold.',
    global_level: 'Returns the active runtime-wide minimum log threshold.',
    build_json_obj: 'Builds a structured JSON object map containing level, tag, msg and key-value fields.',
    format_json: 'Formats a single-line structured JSON log record.',
    log_json: 'Emits a single-line JSON log record when severity meets global_level() and reports whether it was written.',
    format: 'Formats a tagged log line as [LEVEL] [tag] message.', format_kv: 'Adds structured key=value fields to a tagged log line.',
    log: 'Writes a tagged message when its severity reaches the threshold and indicates whether it was written.',
    set_process_metadata: 'Replaces this actor’s metadata with a JSON object.', get_process_metadata: 'Reads this actor’s log metadata, initially an empty JSON object.',
    add_handler: 'Registers a named output device and its minimum severity in this runtime.', remove_handler: 'Removes a named output handler.',
    emit_raw: 'Writes a log line to standard output and forwards it to registered handlers whose threshold is met.',
    emit: 'Sends a prepared log line with cached actor JSON metadata to outputs whose severity threshold is satisfied.',
    is_hex_range_nonzero: 'Checks whether a byte slice of a string consists solely of hexadecimal digits and is not all zeros.',
    is_valid_hex_id: 'Checks whether a string has the expected byte length of hexadecimal digits and is not all zeros.',
    traceparent_format: 'Formats a W3C traceparent header (00-<32hex>-<16hex>-<01|00>) after validating trace and span IDs.',
    traceparent_parse: 'Parses and validates a W3C traceparent header into {trace_id, span_id, sampled}.',
    set_trace_context: 'Attaches distributed request correlation and trace IDs to the current actor’s log metadata.'
  },
  node_message: {
    send_term: 'Encodes a Term as UCT and sends a length-prefixed frame, returning the payload length.',
    recv_term: 'Receives one framed UCT value. A close at a frame boundary returns None.',
    recv_term_with_atoms: 'Receives a framed UCT value using the caller’s atom allowlist.', send_binary: 'Sends a Binary payload with a four-byte big-endian length prefix.',
    recv_binary: 'Receives a length-prefixed Binary, bounded by max_bytes.', send_batch: 'Sends a vector of Binary payloads in a batch.',
    recv_batch: 'Receives a batch with limits on its payload size and number of messages.',
    send_batch_timeout: 'Sends a batch with an explicit write timeout in milliseconds.', recv_batch_timeout: 'Receives a bounded batch with a timeout in milliseconds.'
  },
  observer: {
    start: 'Starts the local Web Observer and returns its access URL. Pass port 0 to request a free port.',
    stop: 'Stops the current VM’s Web Observer and disconnects its clients. Returns Ok(true) after releasing the port, or Ok(false) if it was idle.'
  },
  os: {
    'getenv/1': 'Reads an environment key allowed by the host. An absent key returns None.',
    'getenv/2': 'Reads an allowed environment key, using the fallback if it is absent and preserving an explicitly empty value.',
    args: 'Returns the command-line arguments passed to the program after --.'
  },
  pg: {
    start: 'Starts a named group scope. It is safe to start the same scope again.', self_pid: 'Returns this actor’s node name, node incarnation and actor ID.',
    join: 'Joins a live local actor to a group. Repeated joins count as separate memberships.', leave: 'Removes one membership and reports false if it was absent.',
    get_members: 'Lists member identities, including repeated memberships. A missing group has no members.',
    which_groups: 'Lists nonempty groups in this scope.', member_count: 'Counts memberships including repeated joins.', has_member: 'Checks whether the local actor has joined the group.',
    monitor: 'Takes a membership snapshot and subscribes to subsequent changes.', monitor_scope: 'Takes a snapshot of the scope and subscribes to further group changes.',
    poll: 'Reads the next membership change or returns None. Resubscribe if the subscription falls behind the event log.',
    demonitor: 'Cancels this actor’s subscription.', get_local_members: 'Lists local actor IDs in the group.',
    get_local_pids: 'Lists local group members on this node as Pid handles.',
    which_local_groups: 'Lists groups that have at least one member on this node.'
  },
  persistent_term: {
    'get/0': 'Lists all {key, value} entries currently stored in this runtime domain.',
    'get/1': 'Reads a runtime-wide Binary value. A missing key returns None.',
    'get/2': 'Reads a runtime-wide value, returning the supplied fallback for a missing key.',
    put: 'Inserts or replaces a value. A rejected allocation leaves the previous value intact.',
    erase: 'Atomically removes a key and reports whether it existed.',
    info: 'Returns {entry_count, total_bytes} for persistent terms in this runtime domain.'
  },
  process: {
    reason_to_atom: 'Normalizes an ExitReason into its canonical atom representation.',
    self: 'Returns the 64-bit Pid of the currently executing lightweight process.',
    as_any: 'Zero-cost erasure of a typed or generic Pid into a general Pid handle.',
    spawn: 'Spawns an independent lightweight process and immediately returns its Pid.',
    spawn_link: 'Atomically spawns a lightweight process and establishes a bidirectional exit link before scheduling it.',
    spawn_monitor: 'Atomically spawns a lightweight process and attaches a unidirectional monitor before scheduling it.',
    send: 'Asynchronously sends a message to target Pid without blocking (silently dropped if the target has exited).',
    link: 'Creates a bidirectional exit-propagation link with target Pid (delivering \'noproc\' if already dead).',
    unlink: 'Removes a bidirectional exit link with target Pid.',
    trap_exit: 'Enables or disables trapping external non-\'kill\' exit signals as mailbox messages, returning the previous flag.',
    exit: 'Sends an exit signal to target Pid; \'kill\' terminates untrappably and cascades downstream as \'killed\'.',
    exit_self: 'Immediately terminates the calling process with the given exit reason.',
    monitor: 'Establishes a unidirectional liveness monitor on target Pid, delivering Down immediately if already dead.',
    'demonitor/1': 'Cancels a unidirectional process monitor without draining any Down message already in the mailbox.',
    'demonitor/2': 'Cancels a unidirectional process monitor, optionally flushing a queued Down message for that handle when flush is true.',
    register: 'Registers a unique atom name for a live local Pid in the O(1) AtomPidTable.',
    unregister: 'Removes a registered atom name from the global process registry.',
    whereis: 'Looks up a registered atom name in O(1) lock-free time, returning Some(pid) when alive.',
    is_alive: 'Checks whether a local Pid is currently alive.',
    hibernate: 'Compacts the current process’s overflow frames and temporary buffers down to its <= 320 B resident footprint.',
    info: 'Reads a lock-free ProcessInfo snapshot (liveness, mailbox depth, reductions, trap_exit and resident bytes).',
    make_ref: 'Allocates a unique Ref and records a recv_marks mailbox tail bookmark for O(1) selective receive via ^ref.',
    pid_to_u64: 'Extracts the raw 64-bit [node:12 | gen:28 | slot:24] encoding of a Pid.',
    u64_to_pid: 'Reconstructs a Pid handle from its raw 64-bit integer encoding.'
  },
  process_dict: {
    'get/0': 'Returns a snapshot of this actor’s dictionary in unspecified order.', 'get/1': 'Reads a key from this actor’s dictionary. An absent key returns None.',
    put: 'Inserts or replaces a value and returns the previous value, if any.', 'erase/0': 'Clears this actor’s dictionary and returns its former entries.',
    'erase/1': 'Removes a key and returns its previous value, if any.', size: 'Counts the keys in this actor’s dictionary.'
  },
  supervisor: {
    Strategy: 'Selects one-for-one, one-for-all or rest-for-one supervision.', Restart: 'Specifies which exits trigger a child restart.',
    SupFlags: 'A restart strategy and a maximum number of restarts within a window in seconds.', ChildSpec: 'A child identifier, restart policy and restart limit.',
    strategy_name: 'Returns the runtime name for a restart strategy.', restart_name: 'Returns the runtime name for a child restart policy.',
    flags: 'Builds supervision flags with a strategy, restart limit and window in seconds.', default_flags: 'Returns one-for-one supervision allowing three restarts in five seconds.',
    window_ms: 'Converts the restart window to milliseconds.', child_spec: 'Creates a named child specification with a chosen restart policy.',
    configure: 'Configures the current supervisor actor with a restart strategy and intensity window before starting children.',
    start_child: 'Starts a single supervised child actor from a ChildSpec and returns its typed ChildRef.',
    start: 'Configures the supervisor and starts a sequence of homogeneous child actors in declaration order.',
    stop: 'Places the supervisor into draining mode and stops all managed children in reverse creation order.',
    info: 'Returns a SupervisionInfo snapshot of strategy, restart budget, child phases and failure counters.',
    with_shutdown: 'Returns a ChildSpec with an updated graceful shutdown timeout in milliseconds (0 for immediate kill).',
    brutal_kill: 'Returns the 0-millisecond shutdown constant for immediate child termination.',
    with_intensity: 'Returns a ChildSpec with an updated per-child restart limit and window in milliseconds.',
    worker_pool: 'Builds a vector of numbered ChildSpec entries sharing the same restart and shutdown policy.',
    permanent_child: 'Creates a child specification that restarts after any exit.', transient_child: 'Creates a child specification that restarts after an abnormal exit.',
    temporary_child: 'Creates a child specification that stays stopped after exit.', which_children: 'Lists child IDs, current actor IDs and phases. A child awaiting restart has actor ID zero.',
    count_children: 'Returns the total registered children and the number that are ready.'
  },
  sys: {
    schedulers: 'Returns the number of active scheduler worker threads in this VM runtime domain (at least 1).',
    self_id: 'Returns the numeric ID of the current actor.',
    get_status: 'Queries an actor’s scheduling state. A retired actor or busy directory can return an error.',
    suspend: 'Suspends future user-message scheduling on the target actor while keeping system introspection active (self-suspend is rejected).',
    resume: 'Resumes a suspended actor so it continues processing queued mailbox messages.',
    is_suspended: 'Checks whether the specified actor is currently suspended.',
    trace: 'Enables or disables runtime trace observation on the specified actor.',
    get_state: 'Reads a non-blocking read-only summary of the actor’s status, mailbox depth, suspend/trace flags and turn counter.'
  },
  test: {
    format_failure: 'Formats an assertion label, mismatch detail and current stacktrace into a failure report string.',
    assert_true: 'Checks that the condition is true, returning Err(msg) with a stacktrace if it fails.',
    assert_false: 'Checks that the condition is false, returning Err(msg) with a stacktrace if it fails.',
    assert_eq_i64: 'Checks two i64 values for equality without subtraction overflow, returning Err with diff and stacktrace on mismatch.',
    assert_eq_u64: 'Checks two u64 values for equality, returning Err with diff and stacktrace on mismatch.',
    assert_eq_bool: 'Checks two bool values for equality, returning Err with diff and stacktrace on mismatch.',
    assert_eq_str: 'Checks two String values for equality, returning Err with diff and stacktrace on mismatch.',
    assert_eq: 'Compares two values of the same type and includes structured values and stacktrace in any failure message.',
    assert_ne: 'Checks that two values of the same type are distinct, returning Err with stacktrace if they are equal.',
    assert_ok: 'Asserts that a Result value is Ok(_), returning Err(msg) otherwise.',
    assert_err: 'Asserts that a Result value is Err(_), returning Err(msg) otherwise.',
    for_all_i64: 'Runs deterministic LCG property trials over [min_val, max_val] and reports the seed and counterexample on failure.',
    shrink_i64: 'Binary-shrinks a failing i64 counterexample toward 0 or min_val to find a minimal failing input.',
    for_all_i64_shrink: 'Runs deterministic i64 property trials and automatically shrinks any counterexample before reporting failure.',
    assert_snapshot: 'Compares multiline text line-by-line against an expected snapshot and reports the first differing line.'
  },
  utTc: {
    Stats: 'Nanosecond latency statistics and optional throughput for a batch of measurements.', Memory: 'Byte counts sampled before and after the job, with retained and released deltas.',
    Timed: 'A callback result and its elapsed time in nanoseconds.', Measured: 'A callback result with its memory measurements.', TimedMemory: 'A callback result with elapsed nanoseconds and memory measurements.',
    'tc/1': 'Times a callback and returns its result and elapsed nanoseconds.', 'tc/2': 'Times a one-argument callback and returns its result.',
    'tc/3': 'Warms up the callback, then records timing samples. Warm-up and aggregation are outside the sampling window.',
    tc_parallel: 'Samples callbacks concurrently and measures wall time from the first submission to the last reply.',
    summarize: 'Summarizes nanosecond samples using nearest-rank percentiles. Throughput is absent for a zero wall time.',
    tm: 'Samples a user-defined byte counter before and after a callback and returns the change with the result.',
    tmc: 'Measures elapsed time and memory change. Byte sampling happens outside the timed callback.',
    table_bytes: 'Returns the logical payload bytes held by shared tables in this runtime.',
    compare: 'Reports candidate wall time as an integer percentage of baseline time for equal sample counts. An invalid comparison returns None.',
    to_file: 'Appends a report to a file and returns the byte count.', to_shell: 'Prints the report to standard output.'
  }
};

export function runtimeEnglish(mod, key) {
  const short = key.includes(':') ? key.slice(key.indexOf(':') + 1) : key.replace(/^(struct|enum|actor) /, '').split('<')[0];
  const [name, arity] = short.split('/');
  if ((mod === 'io_lib' || mod === 'io') && name === 'format') {
    if (mod === 'io_lib') return arity === '1' ? 'Expands a format string without data arguments (~~ and ~n).' : 'Formats arguments into a String using Erlang-style control sequences such as ~B, ~s and ~n.';
    return arity === '3' ? 'Formats arguments and writes the result to the supplied output device.' : arity === '1' ? 'Writes a format string, expanding ~~ and ~n without data arguments.' : 'Writes formatted arguments to standard output. Use ~n for a newline.';
  }
  if (mod === 'io' && /^(println|write)(_|$)/.test(name)) {
    const type = name.split('_')[1] || 'String';
    return 'Writes a ' + type + ' to standard output' + (name.startsWith('println') ? ' followed by a newline.' : ' without a trailing newline.');
  }
  if (mod === 'logger' && name.startsWith('level_') && name !== 'level_name') return 'Returns the numeric severity for ' + name.slice(6).toUpperCase() + ' messages.';
  if (mod === 'logger' && /^(debug|info|notice|warning|error)$/.test(name)) {
    const level = name.toUpperCase();
    return arity === '3' ? 'Writes a tagged ' + level + ' message if it passes the minimum severity.' :
      arity === '2' ? 'Formats the supplied arguments and logs a ' + level + ' line.' : 'Logs a ' + level + ' line, interpreting ~~ and ~n without data arguments.';
  }
  return descriptions[mod]?.[short] ?? descriptions[mod]?.[name];
}
