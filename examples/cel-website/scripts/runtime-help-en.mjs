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
    soft_purge: 'Tries to retire an old module image after callers release it.', eval: 'Evaluates a synchronous expression or snippet and returns its serialized result.'
  },
  debug: {stacktrace:'Returns the current call stack, including available source locations and asynchronous frames.', print_stacktrace:'Prints the current call stack followed by a newline.'},
  distributed: {ClusterSnapshot:'Describes the local node and its currently connected peers.',
    self_node:'Returns the full name of the local node.',peers:'Lists the names of connected remote nodes.',peer_count:'Counts the currently connected remote nodes.',
    is_connected:'Checks whether the named node is currently connected.',snapshot:'Takes a snapshot of the local node name, peer list and peer count.'},
  erpc: {start:'Registers an RPC endpoint with a list of allowed module, function and arity triples. An existing registration is preserved.',
    call:'Invokes an allowed function on a connected node. The timeout is in milliseconds.',
    multicall:'Dispatches calls in parallel and collects one result per input node in input order, with a shared deadline.',
    call_bytes:'Sends and receives UCT-encoded data so the caller can decode the reply with an explicit atom allowlist.'},
  gen_server: {CallReply:'Reply, delay a reply, or stop after a synchronous call.',CastReply:'Continue with new state or stop after an asynchronous message.',
    CallError:'Classifies timeout, cancellation and actor exit.',CallOptions:'Options for a synchronous server call, including its timeout in milliseconds.',
    default_timeout_ms:'Returns the default synchronous call timeout of 5,000 milliseconds.', options:'Creates call options with the given timeout in milliseconds.',
    reply:'Builds a reply containing a response and the next state.',noreply_call:'Defers the synchronous reply and supplies the next state.',
    stop_call:'Replies and requests termination with a reason and final state.',noreply:'Continues after a cast using the supplied state.',
    stop_cast:'Stops after a cast with the supplied reason and state.',unwrap_call_result:'Converts a receive result to a reply or a typed call error.',
    finish_call:'Finishes a pending call, cancelling its request when the receive times out.'},
  gen_statem: {Machine:'Holds the current state, postponed and ready events, and the timer generation.',
    new:'Initializes a typed state machine in its first phase.',postpone:'Queues an event for replay after the next state change.',
    next_state:'Enters a new state, releasing postponed events and invalidating the previous timer when the state changes.',
    next_event:'Returns the next ready event and the updated machine. An empty queue returns None.',
    arm_timeout:'Records the timer returned by send_after, cancelling the previous timer when replaced.',
    timeout_generation:'Returns the generation to attach to the next timeout before calling arm_timeout.',
    accepts_timeout:'Checks that a timeout belongs to the currently armed generation.'},
  io: {Device:'A standard output, standard error or open file destination.',nl:'Writes a newline to standard output.',
    get_line:'Displays a prompt and reads one line. End of input returns None.',get_chars:'Displays a prompt and reads up to the requested character count.',
    'put_chars/1':'Writes text to standard output.', 'put_chars/2':'Writes text to the given output device.'},
  logger: {level_name:'Returns a readable name for a numeric severity.',should_log:'Checks whether a severity reaches the minimum threshold.',
    format:'Formats a tagged log line as [LEVEL] [tag] message.',format_kv:'Adds structured key=value fields to a tagged log line.',
    log:'Writes a tagged message when its severity reaches the threshold and indicates whether it was written.',
    set_process_metadata:'Replaces this actor’s metadata with a JSON object.',get_process_metadata:'Reads this actor’s log metadata, initially an empty JSON object.',
    add_handler:'Registers a named output device and its minimum severity in this runtime.',remove_handler:'Removes a named output handler.',
    emit:'Sends a prepared log line to outputs whose severity threshold is satisfied.'},
  node_message: {send_term:'Encodes a Term as UCT and sends a length-prefixed frame, returning the payload length.',
    recv_term:'Receives one framed UCT value. A close at a frame boundary returns None.',
    recv_term_with_atoms:'Receives a framed UCT value using the caller’s atom allowlist.',send_binary:'Sends a Binary payload with a four-byte big-endian length prefix.',
    recv_binary:'Receives a length-prefixed Binary, bounded by max_bytes.',send_batch:'Sends a vector of Binary payloads in a batch.',
    recv_batch:'Receives a batch with limits on its payload size and number of messages.',
    send_batch_timeout:'Sends a batch with an explicit write timeout in milliseconds.',recv_batch_timeout:'Receives a bounded batch with a timeout in milliseconds.'},
  observer:{start:'Starts the local Web Observer and returns its access URL. Pass port 0 to request a free port.',
    stop:'Stops the current VM’s Web Observer and disconnects its clients. Returns Ok(true) after releasing the port, or Ok(false) if it was idle.'},
  os:{'getenv/1':'Reads an environment key allowed by the host. An absent key returns None.',
    'getenv/2':'Reads an allowed environment key, using the fallback if it is absent and preserving an explicitly empty value.'},
  pg:{start:'Starts a named group scope. It is safe to start the same scope again.',self_pid:'Returns this actor’s node name, node incarnation and actor ID.',
    join:'Joins a live local actor to a group. Repeated joins count as separate memberships.',leave:'Removes one membership and reports false if it was absent.',
    get_members:'Lists member identities, including repeated memberships. A missing group has no members.',
    which_groups:'Lists nonempty groups in this scope.',member_count:'Counts memberships including repeated joins.',has_member:'Checks whether the local actor has joined the group.',
    monitor:'Takes a membership snapshot and subscribes to subsequent changes.',monitor_scope:'Takes a snapshot of the scope and subscribes to further group changes.',
    poll:'Reads the next membership change or returns None. Resubscribe if the subscription falls behind the event log.',
    demonitor:'Cancels this actor’s subscription.',get_local_members:'Lists local actor IDs in the group.',which_local_groups:'Lists groups that have at least one member on this node.'},
  persistent_term:{'get/1':'Reads a runtime-wide Binary value. A missing key returns None.',
    'get/2':'Reads a runtime-wide value, returning the supplied fallback for a missing key.',
    put:'Inserts or replaces a value. A rejected allocation leaves the previous value intact.',erase:'Atomically removes a key and reports whether it existed.'},
  process_dict:{'get/0':'Returns a snapshot of this actor’s dictionary in unspecified order.','get/1':'Reads a key from this actor’s dictionary. An absent key returns None.',
    put:'Inserts or replaces a value and returns the previous value, if any.','erase/0':'Clears this actor’s dictionary and returns its former entries.',
    'erase/1':'Removes a key and returns its previous value, if any.',size:'Counts the keys in this actor’s dictionary.'},
  supervisor:{Strategy:'Selects one-for-one, one-for-all or rest-for-one supervision.', Restart:'Specifies which exits trigger a child restart.',
    SupFlags:'A restart strategy and a maximum number of restarts within a window in seconds.',ChildSpec:'A child identifier, restart policy and restart limit.',
    strategy_name:'Returns the runtime name for a restart strategy.',restart_name:'Returns the runtime name for a child restart policy.',
    flags:'Builds supervision flags with a strategy, restart limit and window in seconds.',default_flags:'Returns one-for-one supervision allowing three restarts in five seconds.',
    window_ms:'Converts the restart window to milliseconds.',child_spec:'Creates a named child specification with a chosen restart policy.',
    configure:'Configures the current supervisor actor with a restart strategy and intensity window before starting children.',
    start_child:'Starts a single supervised child actor from a ChildSpec and returns its typed ChildRef.',
    start:'Configures the supervisor and starts a sequence of homogeneous child actors in declaration order.',
    stop:'Places the supervisor into draining mode and stops all managed children in reverse creation order.',
    info:'Returns a SupervisionInfo snapshot of strategy, restart budget, child phases and failure counters.',
    with_shutdown:'Returns a ChildSpec with an updated graceful shutdown timeout in milliseconds (0 for immediate kill).',
    brutal_kill:'Returns the 0-millisecond shutdown constant for immediate child termination.',
    with_intensity:'Returns a ChildSpec with an updated per-child restart limit and window in milliseconds.',
    worker_pool:'Builds a vector of numbered ChildSpec entries sharing the same restart and shutdown policy.',
    permanent_child:'Creates a child specification that restarts after any exit.',transient_child:'Creates a child specification that restarts after an abnormal exit.',
    temporary_child:'Creates a child specification that stays stopped after exit.',which_children:'Lists child IDs, current actor IDs and phases. A child awaiting restart has actor ID zero.',
    count_children:'Returns the total registered children and the number that are ready.'},
  sys:{self_id:'Returns the numeric ID of the current actor.', get_status:'Queries an actor’s scheduling state. A retired actor or busy directory can return an error.'},
  utTc:{Stats:'Nanosecond latency statistics and optional throughput for a batch of measurements.',Memory:'Byte counts sampled before and after the job, with retained and released deltas.',
    Timed:'A callback result and its elapsed time in nanoseconds.',Measured:'A callback result with its memory measurements.',TimedMemory:'A callback result with elapsed nanoseconds and memory measurements.',
    'tc/1':'Times a callback and returns its result and elapsed nanoseconds.', 'tc/2':'Times a one-argument callback and returns its result.',
    'tc/3':'Warms up the callback, then records timing samples. Warm-up and aggregation are outside the sampling window.',
    tc_parallel:'Samples callbacks concurrently and measures wall time from the first submission to the last reply.',
    summarize:'Summarizes nanosecond samples using nearest-rank percentiles. Throughput is absent for a zero wall time.',
    tm:'Samples a user-defined byte counter before and after a callback and returns the change with the result.',
    tmc:'Measures elapsed time and memory change. Byte sampling happens outside the timed callback.',
    table_bytes:'Returns the logical payload bytes held by shared tables in this runtime.',
    compare:'Reports candidate wall time as an integer percentage of baseline time for equal sample counts. An invalid comparison returns None.',
    to_file:'Appends a report to a file and returns the byte count.',to_shell:'Prints the report to standard output.'}
};

export function runtimeEnglish(mod, key) {
  const short = key.includes(':') ? key.slice(key.indexOf(':') + 1) : key.replace(/^(struct|enum|actor) /,'').split('<')[0];
  const [name,arity] = short.split('/');
  if ((mod === 'io_lib' || mod === 'io') && name === 'format') {
    if (mod === 'io_lib') return arity === '1' ? 'Expands a format string without data arguments (~~ and ~n).' : 'Formats arguments into a String using Erlang-style control sequences such as ~B, ~s and ~n.';
    return arity === '3' ? 'Formats arguments and writes the result to the supplied output device.' : arity === '1' ? 'Writes a format string, expanding ~~ and ~n without data arguments.' : 'Writes formatted arguments to standard output. Use ~n for a newline.';
  }
  if (mod === 'io' && /^(println|write)(_|$)/.test(name)) {
    const type = name.split('_')[1] || 'String';
    return 'Writes a ' + type + ' to standard output' + (name.startsWith('println') ? ' followed by a newline.' : ' without a trailing newline.');
  }
  if (mod === 'test') {
    if (name === 'assert_true' || name === 'assert_false') return 'Checks that the condition is ' + name.slice(7) + ', returning Err(msg) if the assertion fails.';
    return name === 'assert_eq' ? 'Compares two values of the same type and includes both in the failure message.' :
      'Checks two ' + name.slice(10) + ' values for equality and returns Err(msg) on a mismatch.';
  }
  if (mod === 'logger' && name.startsWith('level_') && name !== 'level_name') return 'Returns the numeric severity for ' + name.slice(6).toUpperCase() + ' messages.';
  if (mod === 'logger' && /^(debug|info|notice|warning|error)$/.test(name)) {
    const level=name.toUpperCase();
    return arity === '3' ? 'Writes a tagged '+level+' message if it passes the minimum severity.' :
      arity === '2' ? 'Formats the supplied arguments and logs a '+level+' line.' : 'Logs a '+level+' line, interpreting ~~ and ~n without data arguments.';
  }
  return descriptions[mod]?.[short] ?? descriptions[mod]?.[name];
}
