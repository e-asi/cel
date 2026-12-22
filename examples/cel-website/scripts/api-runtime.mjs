// Programs for the application, Actor and runtime modules. Only the caller's public API is used.
function program(resultType, body, options = {}) {
  const source = (options.prelude ? options.prelude + '\n\n' : '') +
    'main(): ' + resultType + ' ->\n    ' + body.join(',\n    ') + '.';
  return { source, execution: options.note ? 'local' : 'online', ...(options.note && { note: options.note }) };
}

const runtimeModules = new Set('application code debug distributed erpc gen_server gen_statem io io_lib logger node_message observer os pg persistent_term process_dict supervisor sys test utTc'.split(' '));
const localTerminal = { zh: '将程序保存为 main.cer，用 cel run main.cer 运行后在终端输入一行文字。', en: 'Save as main.cer, run cel run main.cer, and type a line in the terminal.' };
const localSocket = { zh: '在本机运行 cel run main.cer。示例使用系统分配端口，连接本进程的回环监听器。', en: 'Run cel run main.cer locally. Both ends of this loopback connection use an OS-assigned port.' };
const localDir = { zh: '在一个新的空目录中以 cel run main.cer 运行。', en: 'Save as main.cer and run cel run main.cer in a fresh directory.' };
const localNode = {
  zh: '在本机打开三个终端。① 启动 cel-noded。② 新建 peer.cer，内容为 actor Peer { Ping(): i64 -> 7. }，运行 cel serve peer.cer --actor Peer --node peer@localhost --accept demo@localhost --local-dev 并保持运行。③ 将本示例保存为 main.cer，运行 cel run main.cer --node demo@localhost --connect peer@localhost --local-dev。',
  en: 'Use three terminals on the same machine. (1) Start cel-noded. (2) Save actor Peer { Ping(): i64 -> 7. } as peer.cer and leave cel serve peer.cer --actor Peer --node peer@localhost --accept demo@localhost --local-dev running. (3) Save this example as main.cer and run cel run main.cer --node demo@localhost --connect peer@localhost --local-dev.'
};
const localOutput = { zh: '这个重载使用宿主的输出设备。保存为 main.cer 后运行 cel run main.cer。', en: 'This overload writes to a host device. Save as main.cer and run cel run main.cer in your terminal.' };
const littleModule = '"module colors. export [double/1]. double(n: i64): i64 -> n * 2."';
const loadModule = '_ = code:load_source("colors", ' + littleModule + ')?';

export function runtimeExample(mod, key, signature) {
  if (!runtimeModules.has(mod) || !key.startsWith(mod + ':')) return;
  const [name, arityText] = key.slice(mod.length + 1).split('/');
  const arity = Number(arityText);
  const call = args => mod + ':' + name + '(' + args + ')';
  const declared = signature.slice(signature.lastIndexOf('): ') + 3);
  const hostLogging = mod === 'logger' && /^(log|debug|info|notice|warning|error|add_handler|remove_handler|emit)$/.test(name);
  const hostDevice = mod === 'io' && (name === 'format' && arity === 3 || name === 'put_chars' && arity === 2);
  const defaults = hostLogging || hostDevice ? { note: localOutput } : mod === 'distributed' ? { note: localNode } : {};
  const simple = (args, type = declared) => program(type, [call(args)], defaults);
  const prefix = (lines, args, type = declared, options = defaults) => program(type, [...lines, call(args)], options);

  if (mod === 'test') {
    const args = { assert_true: '3 < 5, "expected ascending order"', assert_false: '3 > 5, "expected ascending order"',
      assert_eq_str: 'string:upper_ascii("cel"), "CEL", "uppercase"', assert_eq_bool: 'math:is_even(4), true, "even number"' };
    return simple(args[name] ?? (name === 'assert_eq_u64' ? 'string:length("hello"), 5, "byte count"' : '2 + 3, 5, "sum"'));
  }
  if (mod === 'debug') return simple('');
  if (mod === 'os') return prefix([], arity === 1 ? '"CEL_DEMO_THEME"' : '"CEL_DEMO_THEME", "light"', declared, {note:{
    zh:'在终端设置 CEL_DEMO_THEME 后，运行 cel run main.cer --allow-env CEL_DEMO_THEME。',
    en:'Set CEL_DEMO_THEME in your terminal and run cel run main.cer --allow-env CEL_DEMO_THEME.'
  }});
  if (mod === 'distributed') {
    if (name === 'snapshot') return simple('', 'distributed::ClusterSnapshot');
    return simple(name === 'is_connected' ? '"peer@localhost"' : '');
  }
  if (mod === 'sys') return simple(name === 'self_id' ? '' : 'sys:self_id()?');
  if (mod === 'observer') {
    if (name === 'stop') return program('Result<bool, String>', ['_ = observer:start(0)?', call('')], {note: {
      zh: '运行 cel run main.cer。示例先开一个本机临时端口，再关闭 Observer，返回 Ok(true)。也可以在同一个 cel shell 里先运行 observer:start(0). 再运行 observer:stop().',
      en: 'Run cel run main.cer. This example starts Observer on a local ephemeral port, stops it, and returns Ok(true). You can also submit observer:start(0). and observer:stop(). in the same cel shell.'
    }});
    return program('Result<String, String>', [call('0')], {note: {
      zh: '在 cel shell 中运行 observer:start(0).，从输出的本机地址打开 Observer。用 observer:stop(). 停止监听，Shell 可继续使用。',
      en: 'Run observer:start(0). in cel shell and open the local URL. Run observer:stop(). to stop the listener and continue using the Shell.'
    }});
  }
  if (mod === 'io' || mod === 'io_lib') {
    if (name === 'get_line' || name === 'get_chars') return prefix([], arity === 1 ? '"Name? "' : '"Initials? ", 2', declared, {note: localTerminal});
    if (name === 'format') return simple(['', '"Welcome~n"', '"Total: ~B~n", [6 * 7]', 'io::Device::Stdout, "Total: ~B~n", [6 * 7]'][arity]);
    if (name === 'put_chars' && arity === 2) return simple('io::Device::Stdout, "Hello, Cel!"');
    if (name === 'nl') return program('void', ['io:write("first line")', 'io:nl()', 'io:write("second line")']);
    return simple(name.endsWith('_bool') ? '3 < 5' : name.endsWith('_u64') ? 'string:length("hello")' : name.endsWith('_i64') ? '6 * 7' : '"Hello, Cel!"');
  }
  if (mod === 'process_dict' || mod === 'persistent_term') {
    const put = '_ = ' + mod + ':put(<<"theme">>, <<"dark">>)?';
    if (name === 'put') return program('Result<Option<Binary>, String>', [put, mod + ':get(<<"theme">>)']);
    return prefix([put], arity === 0 ? '' : arity === 2 ? '<<"missing">>, <<"light">>' : '<<"theme">>');
  }
  if (mod === 'logger') {
    if (name.startsWith('level_')) return simple(name === 'level_name' ? 'logger:level_notice()' : '');
    if (name === 'should_log') return simple('logger:level_info(), logger:level_warning()');
    if (name === 'format' || name === 'format_kv') return simple('logger:level_info(), "demo", "ready"' + (arity === 4 ? ', lists:duplicate(1, {"port", "8080"})' : ''));
    if (name === 'log') return simple('logger:level_info(), logger:level_notice(), "demo", "started"');
    const meta = 'json:object(#{"topic" => json:str("cel")})';
    if (name === 'set_process_metadata' || name === 'get_process_metadata') return program('Result<Json, String>', ['_ = logger:set_process_metadata(' + meta + ')?','logger:get_process_metadata()']);
    if (name === 'add_handler' || name === 'remove_handler' || name === 'emit') {
      return program('Result<bool, String>', ['_ = logger:add_handler("demo", logger:level_info(), io::Device::Stdout)?','_ = logger:emit(logger:level_info(), "demo started")?', 'logger:remove_handler("demo")'], defaults);
    }
    return simple(['', '"Worker ready"', '"Worker ~B ready", [3]', 'logger:level_info(), "demo", "worker ready"'][arity]);
  }
  if (mod === 'application') {
    const spec = 'app = application:spec("demo", "1.0")';
    const env = 'configured = application:with_env(app, "theme", "dark")';
    const setup = 'app = application::Definition { app: application:spec("demo", "1.0"), dependencies: lists:duplicate(0, ""), launch: fn (): Result<bool, String> -> Ok(true) end, shutdown: fn (): Result<bool, String> -> Ok(true) end }';
    if (['spec','with_env','get_env'].includes(name)) return program('Result<String, String>', ['_ = sys:self_id()?', spec, ...(name === 'spec' ? ['Ok(app.name)'] : [env,'Ok(application:get_env(configured, "theme", "light"))'])]);
    if (['load','ensure_all_started','which_applications','stop_application'].includes(name)) {
      const loaded = [setup, '_ = application:load(app)?'];
      if (name === 'load') return program(declared,[setup, 'application:load(app)']);
      if (name === 'ensure_all_started') return prefix(loaded, '"demo"');
      return prefix([...loaded,'_ = application:ensure_all_started("demo")?'], arity ? '"demo"' : '');
    }
    if (name === 'request_shutdown' || name === 'wait_shutdown') {
      return program('bool', ['application:request_shutdown()', ...(name === 'wait_shutdown' ? ['application:wait_shutdown()'] : []), 'application:is_shutdown_requested()']);
    }
    return program('Result<' + declared + ', String>', ['_ = sys:self_id()?', 'Ok(' + call('') + ')']);
  }
  if (mod === 'code') {
    if (['add_patha','add_pathz','del_path'].includes(name)) {
      const lines = name === 'del_path' ? ['_ = code:add_pathz(".")?'] : [];
      return prefix(lines, '"."', declared, {note:localDir});
    }
    if (name === 'get_path') return program('Result<u64, String>', ['paths = code:get_path()?', 'Ok(len(paths))']);
    if (name === 'all_loaded') return program('Result<bool,String>', [loadModule,'names = code:all_loaded()?', 'Ok(lists:member("colors", names))']);
    if (name === 'eval') return simple('"lists:sum(lists:seq(1, 5))"');
    if (name === 'load_file') return prefix([], '"colors"', declared, {note:{
      zh:'将 module colors. export [double/1]. double(n: i64): i64 -> n * 2. 保存为同目录的 colors.cer，再运行 main.cer。', en:'Save module colors. export [double/1]. double(n: i64): i64 -> n * 2. as colors.cer beside main.cer before running.'
    }});
    if (name === 'load_source') return simple('"colors", ' + littleModule);
    if (name === 'apply') return prefix([loadModule], "'colors', 'double', lists:duplicate(1, term:int(21))");
    return prefix([loadModule], name === 'function_exported' ? '"colors", "double", 1' : '"colors"');
  }
  if (mod === 'pg') {
    const group = '"readers"', scope = "'demo'";
    const named = signature.includes('scope:');
    const setup = named ? ["_ = pg:start('demo')?"] : [];
    if (name === 'start' || name === 'self_pid') return simple(arity ? scope : '');
    const id = 'id = sys:self_id()?';
    const groupArgs = (named ? scope + ', ' : '') + group;
    const join = '_ = pg:join(' + groupArgs + ', id)?';
    if (name === 'join' || name === 'leave') return prefix([...setup,id,...(name === 'leave' ? [join] : [])],groupArgs + ', id');
    if (name === 'monitor_scope' || name === 'which_groups' || name === 'which_local_groups') return prefix([...setup,id,join],named ? scope : '');
    if (name === 'poll' || name === 'demonitor') return prefix(['{watch, _} = pg:monitor("readers")?',id,join], 'watch');
    return prefix([...setup,id,join], groupArgs + (name === 'has_member' ? ', id' : ''));
  }
  if (mod === 'supervisor') {
    if (name === 'which_children' || name === 'count_children') return simple('sys:self_id()?');
    if (name === 'window_ms') return simple('supervisor:default_flags()');
    if (name === 'configure') return program('bool', ['sup = spawn(Sup)', 'configured = call(sup, Sup::Run())', 'stop(sup, Sup)', 'configured'], {
      prelude: 'actor Sup {\n    Run(): bool ->\n        supervisor:configure(Sup, supervisor:default_flags()),\n        supervisor:info(Sup).configured.\n}'
    });
    if (name === 'start_child') return program('u64', ['sup = spawn(Sup)', 'answer = call(sup, Sup::Run())', 'stop(sup, Sup)', 'answer'], {
      prelude: 'actor Worker { Ping(): u64 -> 7. }\n\nactor Sup {\n    Run(): u64 ->\n        supervisor:configure(Sup, supervisor:default_flags()),\n        slot = supervisor:start_child(Worker, supervisor:permanent_child("w0")),\n        answer = call(child(slot, Worker), Worker::Ping()),\n        _ = supervisor:stop(Sup),\n        answer.\n}'
    });
    if (name === 'start') return program('u64', ['sup = spawn(Sup)', 'count = call(sup, Sup::Run())', 'stop(sup, Sup)', 'count'], {
      prelude: 'actor Worker { Ping(): u64 -> 1. }\n\nactor Sup {\n    Run(): u64 ->\n        slots = supervisor:start(Sup, supervisor:default_flags(), Worker, [supervisor:permanent_child("w0"), supervisor:permanent_child("w1")]),\n        count = len(slots),\n        _ = supervisor:stop(Sup),\n        count.\n}'
    });
    if (name === 'stop') return program('u64', ['sup = spawn(Sup)', 'stopped = call(sup, Sup::Run())', 'stop(sup, Sup)', 'stopped'], {
      prelude: 'actor Worker { Ping(): u64 -> 1. }\n\nactor Sup {\n    Run(): u64 ->\n        _ = supervisor:start(Sup, supervisor:default_flags(), Worker, [supervisor:permanent_child("w0")]),\n        supervisor:stop(Sup).\n}'
    });
    if (name === 'info') return program('u64', ['sup = spawn(Sup)', 'running = call(sup, Sup::Run())', 'stop(sup, Sup)', 'running'], {
      prelude: 'actor Worker { Ping(): u64 -> 1. }\n\nactor Sup {\n    Run(): u64 ->\n        _ = supervisor:start(Sup, supervisor:default_flags(), Worker, [supervisor:permanent_child("w0")]),\n        snapshot = supervisor:info(Sup),\n        _ = supervisor:stop(Sup),\n        snapshot.running.\n}'
    });
    if (name === 'worker_pool') return simple('"w-", 2, supervisor::Restart::Permanent, 3, 5000, 1000', 'Vec<supervisor::ChildSpec>');
    const args = { strategy_name:'supervisor::Strategy::OneForOne',restart_name:'supervisor::Restart::Transient',
      flags:'supervisor::Strategy::OneForOne, 3, 5', default_flags:'', brutal_kill:'',
      child_spec:'"worker", supervisor::Restart::Permanent',
      with_shutdown:'supervisor:permanent_child("worker"), 1000',
      with_intensity:'supervisor:transient_child("worker"), 2, 5000' };
    return simple(args[name] ?? '"worker"', ['ChildSpec','SupFlags'].includes(declared) ? 'supervisor::'+declared : declared);
  }
  if (mod === 'gen_server') {
    if (name === 'default_timeout_ms') return simple('');
    if (name === 'options') return simple('250', 'gen_server::CallOptions');
    if (name === 'unwrap_call_result') return program('Result<i64,gen_server::CallError>', ['raw: Result<Option<i64>, String> = Ok(Some(42))',call('raw')]);
    if (name === 'finish_call') return program('Result<i64,gen_server::CallError>', ['worker = spawn(Worker)','pending = request(worker, Worker::Answer())','raw = receive(pending, Worker::Answer, 500)',call('pending, raw')],{prelude:'actor Worker { Answer(): i64 -> 42. }'});
    const args = { reply:'42, 1', noreply_call:'1', stop_call:"'normal', 42, 1", noreply:'1', stop_cast:"'normal', 1" };
    return simple(args[name], name === 'noreply' || name === 'stop_cast' ? 'gen_server::CastReply<i64>' : 'gen_server::CallReply<i64,i64>');
  }
  if (mod === 'gen_statem') {
    const machine = 'machine: gen_statem::Machine<u64,u64> = gen_statem:new(0)';
    const postpone = 'queued = gen_statem:postpone(42, machine)';
    if (name === 'new') return program('u64',[machine,'machine.phase']);
    if (name === 'postpone') return program('u64',[machine,postpone,'len(queued.deferred)']);
    if (name === 'next_state' || name === 'next_event') return program('Option<u64>',[machine,postpone,'ready = gen_statem:next_state(1, queued)','{event, _} = gen_statem:next_event(ready)','event']);
    if (name === 'arm_timeout') return program('u64',[machine,'worker = spawn(Clock)','timer: u64 = send_after(1000, worker, Clock::Tick())','machine = gen_statem:arm_timeout(timer, machine)','stop(worker, Clock)','gen_statem:timeout_generation(machine)'],{prelude:'actor Clock { Tick(): u64 -> 1. }'});
    return prefix([machine], name === 'timeout_generation' ? 'machine' : '0, machine');
  }
  if (mod === 'erpc') {
    const exports = "exports: Vec<{atom,atom,u64}> = lists:duplicate(1, {'colors','double',1})";
    const setup = [exports, "server = erpc:start(exports, lists:duplicate(0, 'colors'))?",loadModule,'here = distributed:self_node()'];
    const args = "here, 'colors', 'double', lists:duplicate(1, term:int(21)), 500";
    if (name === 'multicall') return program('Result<u64,String>',[...setup, 'answers = ' + call("lists:duplicate(1, here), 'colors', 'double', lists:duplicate(1, term:int(21)), 500") + '?','stop(server, erpc::Endpoint)','Ok(len(answers))'],{note:localNode});
    if (name === 'call_bytes') return program('Result<Term,String>',[...setup,'encoded = term:term_to_binary(term:int(21))?', 'reply = ' + call("here, 'colors', 'double', lists:duplicate(1, encoded), 500") + '?','stop(server, erpc::Endpoint)','term:binary_to_term(reply)'],{note:localNode});
    return program('Result<Term,String>',[...setup, 'reply = erpc:call(' + args + ')?','stop(server, erpc::Endpoint)','Ok(reply)'],{note:localNode});
  }
  if (mod === 'node_message') {
    const setup = ['listener = tcp:listen("127.0.0.1:0")?', 'defer { _ = tcp:close(listener) }',
      'sender = tcp:connect(tcp:sockname(listener)?)?', 'defer { _ = tcp:close(sender) }',
      'receiver = tcp:accept(listener)?', 'defer { _ = tcp:close(receiver) }'];
    const sending = name.startsWith('send');
    const batch = name.includes('batch'), term = name.includes('term'), bounded = name.endsWith('timeout');
    const send = batch ? 'send_batch' : term ? 'send_term' : 'send_binary';
    const body = batch ? 'lists:duplicate(2, <<"cel">>)' : term ? 'term:int(42)' : '<<"cel">>';
    const sendLine = 'sent = node_message:' + (sending ? name : send) + '(sender, ' + body + (sending && bounded ? ', 500' : '') + ')?';
    return program(declared.replace('term::Term','Term'),[...setup,sendLine,sending ? 'Ok(sent)' : call('receiver, 4096' + (batch ? ', 8' : '') + (bounded ? ', 500' : '') + (name.endsWith('atoms') ? ", lists:duplicate(0, 'demo')" : ''))],{note:localSocket});
  }
  if (mod === 'utTc') {
    const job = 'fn (): Result<u64,String> -> Ok(6 * 7) end';
    const stats = 'stats = utTc:summarize(lists:duplicate(3, 100), 300)?';
    const options = {note:localDir};
    if (name === 'to_file') return prefix([], '"demo-report.txt", "measured 3 calls\\n"', declared, options);
    if (name === 'to_shell') return simple('"measured 3 calls\\n"');
    if (name === 'table_bytes') return simple('');
    if (name === 'compare') return program('Result<Option<u64>,String>',[stats,'faster = utTc:summarize(lists:duplicate(3, 75), 225)?','Ok(utTc:compare(stats, faster))']);
    const args = name === 'summarize' ? 'lists:duplicate(3, 100), 300' : name === 'tc_parallel' ? '2, 3, 500, '+job :
      name === 'tm' || name === 'tmc' ? job + ', fn (): Result<u64,String> -> Ok(100) end, fn (): Result<u64,String> -> Ok(124) end' :
      arity === 2 ? 'fn (n: u64): Result<u64,String> -> Ok(n * 2) end, 21' : arity === 3 ? '3, 1, '+job : job;
    const field = name === 'tm' || name === 'tmc' ? 'measured.memory.retained_bytes' : name === 'tc' && arity < 3 ? 'measured.value' : 'measured.count';
    return program('Result<u64,String>', ['measured = '+call(args)+'?', 'Ok('+field+')']);
  }
}
