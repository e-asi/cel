// The API index supplies the public signature. Resource examples own the
// setup and teardown so the selected call always receives a live handle.
const LOCAL_NETWORK = {
  zh: '在本机运行 cel run main.cer。示例在回环地址使用临时端口。',
  en: 'Run cel run main.cer locally. The example uses an ephemeral loopback port.'
};
const LOCAL_FILES = {
  zh: '新建空目录 demo-data，然后运行 cel run main.cer --io-root demo-data。示例在此目录中创建临时数据。',
  en: 'Create an empty directory named demo-data, then run cel run main.cer --io-root demo-data. The example creates temporary data in that directory.'
};

function networkExample({ moduleName, name, returnType, call }) {
  const local = { note: LOCAL_NETWORK };
  if (moduleName === 'dns') return render(returnType, [], call({ host: '"localhost"', port: '8080', timeout_ms: '1000' }), { note: { zh: '运行 cel run main.cer，解析本机名字 localhost。', en: 'Run cel run main.cer locally to resolve localhost.' } });
  if (moduleName === 'udp') {
    const steps = ['socket = udp:open(0, "127.0.0.1")?;'];
    if (name !== 'close') steps.push('defer { _ = udp:close(socket) }');
    if (name === 'open' || name === 'sockname') return render('Result<{String,u64},String>', steps, 'udp:sockname(socket)', local);
    if (name === 'send' || name === 'recv') steps.push('{ip, port} = udp:sockname(socket)?;');
    if (name === 'recv') steps.push('_ = udp:send(socket, ip, port, <<"hello">>)?;');
    if (name === 'controlling_process') steps.push('me = process:self();');
    return render(returnType, steps, call({ socket: 'socket', ip: 'ip', port: 'port', data: '<<"hello">>', limit: '64', timeout_ms: '1000', new_owner: 'me' }), local);
  }
  const listener = name === 'listen_timeout' ? 'tcp:listen_timeout("127.0.0.1:0", 1000)' : 'tcp:listen("127.0.0.1:0")';
  const steps = [`listener = ${listener}?;`];
  if (moduleName === 'tcp' && (name.startsWith('close') || name === 'linger_close')) return render(returnType, steps, call({ socket: 'listener', timeout_ms: '1000' }), local);
  steps.push('defer { _ = tcp:close(listener) }');
  if (moduleName === 'tcp' && /^(listen|sockname)/.test(name)) return render('Result<String,String>', steps, name.startsWith('sockname') ? call({ socket: 'listener', timeout_ms: '1000' }) : 'tcp:sockname(listener)', local);
  steps.push('address = tcp:sockname(listener)?;');
  if (moduleName === 'tcp' && name === 'exchange') {
    const prefix = `actor EchoServer {
    Serve(listener: u64): Result<u64, String> ->
        peer = tcp:accept_timeout(listener, 2000)?,
        defer { _ = tcp:close(peer) },
        _ = tcp:recv_timeout(peer, 64, 2000)?,
        tcp:write_timeout(peer, <<"pong">>, 2000).
}`;
    steps.push('server = spawn(EchoServer);', 'defer { stop(server, EchoServer) }', 'send(server, EchoServer::Serve(listener));');
    return render(returnType, steps, call({ address: 'address', request: '<<"ping">>', max_bytes: '64' }), { ...local, prefix });
  }
  if (moduleName === 'http_client') {
    const prefix = `actor LocalServer {
    Serve(listener: u64): Result<u64, String> ->
        peer = tcp:accept_timeout(listener, 2000)?,
        defer { _ = tcp:close(peer) },
        _ = http1:recv_request(peer, 4096, 2000)?,
        http1:send_response(peer, 200, json:object(#{}), <<"Hello Cel">>, 2000).
}`;
    steps.push(
      'server = spawn(LocalServer);',
      'defer { stop(server, LocalServer) }',
      'send(server, LocalServer::Serve(listener));',
      'url = "http://\${address}/hello";'
    );
    steps.push(`response = ${call({ url: 'url', method: '"POST"', headers: 'json:object(#{})', data: '<<"Hello">>' })}?;`);
    return render('Result<String, String>', steps, 'binary:to_utf8(response.body)', { ...local, prefix });
  }
  if (moduleName === 'tcp' && name.startsWith('active')) {
    const prefix = `actor Reader {
    state { count: u64 = 0 }
    Open(address: String): Result<bool, String> ->
        socket = tcp:connect_timeout(address, 1000)?,
        ${call({ socket: 'socket', count: '1', packet: 'tcp::ActivePacket::Line', max_bytes: '64' })}.
    TcpEvent(socket: u64, kind: u64, data: Binary) ->
        state.count += if kind == 0 -> 1; _ -> 0 end.
    Count(): u64 -> state.count.
}`;
    steps.push(
      'reader = spawn(Reader);',
      'defer { stop(reader, Reader) }',
      'enabled = call(reader, Reader::Open(address))?;',

      'peer = tcp:accept_timeout(listener, 1000)?;',
      'defer { _ = tcp:close(peer) }',
      '_ = tcp:write(peer, <<"hello", 10>>)?;',

      'deadline = timer:deadline_ms(1000);',

      'while call(reader, Reader::Count()) == 0 andalso not timer:is_expired(deadline) { timer:sleep(1) }'
    );
    return render(returnType, steps, 'Ok(enabled andalso call(reader, Reader::Count()) == 1)', { ...local, prefix });
  }
  steps.push(
    `client = ${name === 'connect' ? 'tcp:connect(clone(address))' : 'tcp:connect_timeout(clone(address), 1000)'}?;`,
    'defer { _ = tcp:close(client) }'
  );
  const accept = moduleName === 'tcp' && name.startsWith('accept') ? call({ listener: 'listener', timeout_ms: '1000' }) : 'tcp:accept_timeout(listener, 1000)';
  steps.push(`peer = ${accept}?;`, 'defer { _ = tcp:close(peer) }');
  if (moduleName === 'tcp' && /^(connect|accept)/.test(name)) return render('Result<String,String>', steps, 'tcp:peername(peer)', local);
  if (moduleName === 'http1') {
    const isResponse = name.includes('response'), isRead = name.startsWith('recv');
    const body = '<<"hello">>', headers = 'json:object(#{})';
    if (isRead) steps.push(isResponse ? `_ = http1:send_response(peer, 200, ${headers}, ${body}, 1000)?;` : `_ = http1:send_request(client, "POST", "/hello", address, ${headers}, ${body}, 1000)?;`);
    return render(returnType, steps, call({
      // A request travels client -> peer. A response travels peer -> client.
      socket: (name.startsWith('send_request') || name.startsWith('recv_response')) ? 'client' : 'peer',
      method: '"POST"',
      target: '"/hello"',
      host: 'address',
      headers,
      body,
      timeout_ms: '1000',
      status: '200',
      max_bytes: '4096',
      max_body: '4096'
    }), local);
  }
  const packet = 'tcp::Packet::Line', frames = 'lists:duplicate(1, <<"hello">>)';
  if (name.startsWith('recv')) {
    const write = name.includes('frames') ? `tcp:send_frames(client, ${frames})`
      : name.includes('packet') ? `tcp:send_packet(client, ${packet}, <<"hello">>)` : 'tcp:write(client, <<"hello", 10>>)';
    steps.push(`_ = ${write}?;`);
  }
  if (name === 'controlling_process') steps.push('me = process:self();');
  return render(returnType, steps, call({
    socket: 'peer',
    timeout_ms: '1000',
    bytes: name.startsWith('recv_exact') ? '6' : '<<"hello">>',
    max_bytes: '64',
    max_messages: '1',
    count: '1',
    delimiter: '<<10>>',
    enabled: 'true',
    packet: name.startsWith('active') ? 'tcp::ActivePacket::Line' : packet,
    chunks: frames,
    messages: frames,
    new_owner: 'me'
  }), local);
}

function wireExample({ name, call, returnType }) {
  const request = 'binary:from_utf8("GET /guide HTTP/1.1\\r\\nHost: localhost\\r\\n\\r\\n")';
  const response = 'binary:from_utf8("HTTP/1.1 200 OK\\r\\nContent-Length: 2\\r\\n\\r\\nOK")';
  const data = name === 'parse_response_head' ? 'binary:from_utf8("HTTP/1.1 200 OK\\r\\nContent-Length: 0\\r\\n\\r\\n")'
    : name.includes('response') ? response : name === 'decode_chunked' ? 'http:encode_chunked(<<"hello">>)?' : request;
  if (name === 'header') return render('Result<Option<String>,String>', [`head = http:parse_head(${request})?;`], 'Ok(http:header(head, "Host"))');
  return render(returnType, [], call({
    data,
    body: '<<"hello">>',
    max_bytes: '64',
    method: '"GET"',
    target: '"/guide"',
    host: '"localhost"',
    status: '200',
    headers: 'json:object(#{})',
    line: '<<"A",13,10>>'
  }));
}

function clockExample({ name, call, returnType }) {
  if (['send_after', 'cancel', 'read_timer', 'tref_to_u64', 'u64_to_tref'].includes(name)) {
    if (name === 'send_after') return render('TimerRef', ["tref = timer:send_after(500, process:self(), 'tick');", '_ = timer:cancel(tref);'], 'tref');
    if (name === 'cancel') return render(returnType, ["tref = timer:send_after(500, process:self(), 'tick');"], 'timer:cancel(tref)');
    if (name === 'u64_to_tref') return render(returnType, ["tref = timer:send_after(500, process:self(), 'tick');", 'raw = timer:tref_to_u64(tref);', '_ = timer:cancel(tref);'], 'timer:u64_to_tref(raw)');
    return render(returnType, ["tref = timer:send_after(500, process:self(), 'tick');", `out = ${call({ tref: 'tref' })};`, '_ = timer:cancel(tref);'], 'out');
  }
  if (name === 'sleep' || name === 'sleep_ms') return render('u64', ['started = time:monotonic_ms();', `${call({ ms: '5' })};`], 'timer:elapsed_ms(started)');
  return render(returnType, [], call({
    n: '2',
    h: '1',
    m: '2',
    s: '3',
    start_ms: 'time:monotonic_ms()',
    start_us: 'time:monotonic_us()',
    timeout_ms: '100',
    deadline: 'timer:deadline_ms(100)',
    ticks: '3',
    from: "'second'",
    to: "'millisecond'"
  }));
}

function cryptoExample({ name, returnType, call }) {
  const data = '<<"hello">>';
  if (name === 'strong_rand_bytes') return render('Result<u64,String>', ['sample = crypto:strong_rand_bytes(16)?;'], 'Ok(binary:length(sample))', { note: { zh: '本机运行，使用操作系统随机源。', en: 'Run locally to use the operating system random source.' } });
  const args = {
    data,
    algo: '"sha256"',
    algorithm: '"sha256"',
    key: '<<"sample-key">>',
    a: data,
    b: data,
    password: '<<"sample-passphrase">>',
    salt: '<<"sample-salt-for-demo">>',
    iterations: '10000',
    key_len: '32'
  };
  if (name.includes('encrypt') || name.includes('decrypt')) {
    const cipher = name.startsWith('aes_128') ? 'aes_128_gcm' : name.startsWith('chacha') ? 'chacha20_poly1305' : 'aes_256_gcm';
    const steps = [`key = crypto:strong_rand_bytes(${cipher === 'aes_128_gcm' ? 16 : 32})?;`, 'nonce = crypto:strong_rand_bytes(12)?;'];
    Object.assign(args, {
      cipher: `"${cipher}"`,
      key: 'clone(key)',
      iv: 'clone(nonce)',
      plaintext: data,
      aad: '<<"sample">>',
      ciphertext: 'ciphertext',
      tag: 'tag'
    });
    if (name.includes('decrypt')) {
      const encrypt = name.replace('decrypt', 'encrypt');
      steps.push(`{ciphertext, tag} = crypto:${encrypt}(${name.startsWith('crypto_one') ? args.cipher + ', ' : ''}clone(key), clone(nonce), ${data}, <<"sample">>)?;`);
    }
    return render(returnType, steps, call(args), { note: { zh: '本机运行。每次从操作系统为此示例生成一次性密钥和 nonce。', en: 'Run locally. Each run creates a fresh example key and nonce using the operating system random source.' } });
  }
  if (/^hash_(?:init|update|final)$/.test(name)) {
    const steps = ['state = crypto:hash_init("sha256")?;', 'updated = crypto:hash_update(state, <<"hello">>)?;'];
    return render('Result<Binary, String>', steps, 'crypto:hash_final(updated)');
  }
  return render(returnType, [], call(args));
}

function diskExample({ moduleName, name, call, returnType }) {
  const options = { note: LOCAL_FILES }, steps = [
    'suffix = binary:to_hex(crypto:strong_rand_bytes(8)?);', 'folder = "cel-example-${suffix}";', '_ = fs:make_dir(clone(folder))?;',
    'defer { _ = fs:del_dir(clone(folder)) }', 'path = filename:join(clone(folder), "notes.txt");'
  ];
  const args = {
    path: 'clone(path)',
    destination: 'filename:join(clone(folder), "renamed.txt")',
    pattern: 'filename:join(clone(folder), "*.txt")',
    timeout_ms: '1000',
    max_bytes: '128',

    offset: '0',
    bytes: '<<"hello">>',
    data: '<<"hello">>',
    text: '"hello"',
    mode: "'read'",
    count: '64',
    f: 'clone(handle)'
  };
  if (moduleName === 'dets' || moduleName === 'disk_log') {
    steps.push('defer { _ = fs:delete(clone(path)) }');
    const open = moduleName === 'dets' ? 'dets:open_file(clone(path), 1)' : 'disk_log:open(clone(path))';
    steps.push(`handle = ${open}?;`);
    if (name !== 'close') steps.push(`defer { _ = ${moduleName}:close(clone(handle)) }`);
    args.table = 'clone(handle)'; args.logfile = 'clone(handle)'; args.value = 'term:str("hello")'; args.index = '0'; args.key = 'term:uint(1)'; args.allowed = "lists:duplicate(1, 'score')";
    if (moduleName === 'dets') {
      args.row = 'term:tuple_push(term:empty_tuple(), term:uint(1))?';
      if (['lookup', 'delete'].includes(name)) steps.push(`_ = dets:insert(clone(handle), ${args.row})?;`);
    } else if (name === 'read') steps.push('_ = disk_log:log(clone(handle), term:str("hello"))?;');
    if (name === 'open' || name === 'open_file') return render('Result<bool,String>', steps, `${moduleName}:sync(handle)`, options);
    return render(returnType, steps, call(args), options);
  }
  if (['make_dir', 'del_dir', 'remove_dir_all', 'is_dir', 'ensure_dir'].includes(name)) {
    if (['del_dir', 'remove_dir_all', 'is_dir'].includes(name)) steps.push('_ = fs:make_dir(clone(path))?;');
    if (!['del_dir', 'remove_dir_all'].includes(name)) steps.push('defer { _ = fs:del_dir(clone(path)) }');
    if (name === 'ensure_dir' && moduleName === 'filelib') args.path = 'filename:join(clone(path), "notes.txt")';
    return render(returnType, steps, call(args), options);
  }
  if (name === 'rename') steps.push('defer { _ = fs:delete(filename:join(clone(folder), "renamed.txt")) }');
  steps.push('defer { _ = fs:delete(clone(path)) }');
  if (!/^(write|append)/.test(name) || moduleName === 'file') steps.push('_ = fs:write_text(clone(path), "hello\\n")?;');
  if (name === 'list_dir') args.path = 'clone(folder)';
  if (moduleName === 'file' && ['open', 'read', 'read_line', 'write', 'position', 'sync', 'close'].includes(name)) {
    steps.push(`handle = file:open(clone(path), ${['sync', 'write'].includes(name) ? "'read_write'" : "'read'"})?;`);
    if (name !== 'close') steps.push('defer { _ = file:close(clone(handle)) }');
    if (name === 'open') return render('Result<Option<Binary>,String>', steps, 'file:read_line(handle)', options);
  }
  return render(returnType, steps, call(args), options);
}
function render(returnType, steps, result, options = {}) {
  const prefix = options.prefix ? options.prefix.trim() + '\n\n' : '';
  const body = [...steps.map(line => line.replace(/;$/, '') + ','), result + '.']
    .map(line => '    ' + line).join('\n');
  // Match the old generated draft before upgrading it. User edits stay as saved.
  const oldPrefix = options.oldPrefix ? options.oldPrefix + '\n\n' : prefix;
  const oldBody = [...steps, `return ${result};`].map(line => '    ' + line).join('\n');
  const oldSource = `${oldPrefix}fn main() -> ${returnType} {\n${oldBody}\n}\n`;
  let hash = 2166136261;
  for (let i = 0; i < oldSource.length; i++) hash = Math.imul(hash ^ oldSource.charCodeAt(i), 16777619);
  return {
    source: `${prefix}main(): ${returnType} ->\n${body}\n`,
    previousDefault: (hash >>> 0).toString(36),
    execution: options.note ? 'local' : 'online',
    ...(options.note ? { note: options.note } : {})
  };
}

function callExample(moduleName, key, signature) {
  const match = /^([^:]+):(\w+)\/(\d+)$/.exec(key);
  if (!match || match[1] !== moduleName) return;
  const name = match[2], arity = Number(match[3]);
  const params = Array.from(signature.slice(0, signature.lastIndexOf('):')).matchAll(/(\w+): /g), moduleName => moduleName[1]);
  const returnType = signature.slice(signature.lastIndexOf('):') + 2).trim()
    .replace(/(?<!::)\bTerm\b/g, 'term::Term')
    .replace(/(?<!::)\b(VersionedRow|SelectPage|Page|Info|Message|FileInfo|LockKey|HashState|RunResult|FilterOpts|WatchOpts|WatchEvent)\b/g, type => `${type === 'FileInfo' ? 'fs' : moduleName}::${type}`);
  function call(values) {
    const args = params.map(param => values[param]);
    if (args.some(value => value === undefined)) throw new Error(`${key} needs an example argument for ${params.find(param => values[param] === undefined)}`);
    return `${moduleName}:${name}(${args.join(', ')})`;
  }
  return { moduleName, name, arity, params, returnType, call };
}

function tableExample({ moduleName, name, arity, params, call, returnType }) {
  const key = '<<"score">>', value = '<<"gold">>';
  const initialized = `t = ${moduleName}:new(32, 4096)?;`, cleanup = `defer { _ = ${moduleName}:close(t) }`;
  if (name === 'new') return render('Result<u64, String>', [`t = ${moduleName}:new(${arity ? '32, 4096' : ''})?;`, cleanup], `${moduleName}:size(t)`);
  if (name === 'self_id' || name === 'memory_stats') return render(returnType, [], `${moduleName}:${name}()`);
  if (name === 'key') return render(returnType, [], 'table:key(term:str("score"))');
  const steps = [initialized];
  if (name !== 'close' && name !== 'give_away') steps.push(cleanup);
  const binaryKey = !name.endsWith('_by_u64') && !/^(?:get|put)_(?:str|i64|u64|bool)$|^remove_(?:str|u64)$/.test(name);
  let args = {
    table: 't',
    key: binaryKey ? key : name.endsWith('_by_u64') || name === 'remove_u64' ? '7' : '"score"',

    mode: '"private"',
    name: '"scoreboard"',
    value,
    ttl_ms: '1000',
    initial: '0',
    delta: '1',
    member: key,
    score: '12.0',
    min_score: '0.0',

    max_score: '20.0',
    budget: '4',
    start: moduleName === 'zset_table' ? '0' : '<<0>>',
    stop: moduleName === 'zset_table' ? '1' : '<<255>>',

    cursor: '0',
    limit: '8',
    prefix: '<<"s">>',
    keys: `lists:duplicate(1, ${key})`,
    values: `lists:duplicate(1, ${value})`,

    allowed: "lists:duplicate(1, 'gold')"
  };
  if (name === 'close') return render(returnType, steps, call(args));
  if (['set_heir', 'give_away'].includes(name)) {
    const prefix = `actor Recipient {\n    Id(): Result<u64, String> -> ${moduleName}:self_id().\n    Close(t: u64): Result<bool, String> -> ${moduleName}:close(t).\n}`;
    steps.push(
      'peer = spawn(Recipient);',
      'defer { stop(peer, Recipient) }',
      'peer_id = call(peer, Recipient::Id())?;'
    );
    if (name === 'give_away') steps.push(`_ = ${moduleName}:give_away(t, peer_id)?;`);
    return render(returnType, steps, name === 'give_away' ? 'call(peer, Recipient::Close(t))' : `${moduleName}:set_heir(t, peer_id)`, { prefix });
  }
  if (name === 'lookup_name') steps.push(`_ = ${moduleName}:register_name(t, "scoreboard")?;`);
  const bag = moduleName === 'bag_table' || moduleName === 'duplicate_bag_table';
  const isScore = moduleName === 'zset_table';
  let seed = `${moduleName}:put(t, ${key}, ${value})`;
  if (bag) seed = `${moduleName}:insert(t, ${key}, ${value})`;
  if (isScore) seed = `${moduleName}:zadd(t, ${key}, 10.0)`;
  if (isScore) args.delta = '1.0';
  if (moduleName === 'cache_table') seed = `${moduleName}:put_ex(t, ${key}, ${value}, 1000)`;
  if (/counter/.test(name)) seed = `${moduleName}:init_counter(t, ${key}, 3)`;
  if (/term/.test(name)) { seed = `table:put_term(t, ${key}, term:str("gold"))`; args.value = 'term:str("gold")'; }
  const typed = /^(get|put)_(str|i64|u64|bool)(?:_by_u64)?$/.exec(name);
  if (typed) {
    args.value = typed[2] === 'str' ? '"gold"' : typed[2] === 'bool' ? 'true' : '42';
    seed = `table:${name.replace(/^get_/, 'put_')}(t, ${args.key}, ${args.value})`;
  }
  if (name === 'remove_str') seed = 'table:put_str(t, "score", "gold")';
  if (name === 'remove_u64') seed = 'table:put_u64_by_u64(t, 7, 42)';
  if (!/^(?:put|insert|init_counter|register_name|lookup_name|owner_id|set_access|zadd)/.test(name)) steps.push(`_ = ${seed}?;`);
  if (params.includes('version')) {
    steps.push(`{version, _} = ${moduleName}:get_versioned(t, ${key})? ?? {0, <<>>};`);
    args.version = 'version';
  }
  return render(returnType, steps, call(args));
}

function atomicExample({ name, returnType, call }) {
  if (name.includes('array')) {
    const type = name.includes('i64') ? 'i64' : 'u64';
    const steps = [`arr = atomic:new_${type}_array(4)?;`, 'defer { _ = atomic:close(arr) }'];
    if (name.startsWith('new_')) return render('Result<u64, String>', steps, 'atomic:array_len(arr)');
    return render(returnType, steps, call({ handle: 'arr', index: '0', expected: '0', value: '12', delta: '2' }));
  }
  const type = name.endsWith('_bool') ? 'bool' : name.endsWith('_i64') ? 'i64' : 'u64';
  const initial = type === 'bool' ? 'false' : '10', value = type === 'bool' ? 'true' : '12';
  const steps = [`cell = atomic:new_${type}(${initial})?;`];
  if (name !== 'close') steps.push('defer { _ = atomic:close(cell) }');
  if (name.startsWith('new_')) return render(`Result<${type}, String>`, steps, `atomic:load_${type}(cell)`);
  return render(returnType, steps, call({ handle: 'cell', expected: initial, value, delta: '2' }));
}

function etsExample({ name, arity, returnType, call }) {
  const row = 'term:tuple_push(term:tuple_push(term:empty_tuple(), term:uint(1))?, term:uint(10))?';
  const setup = ['t = ets:new_ordered_set("u64,u64", 0)?;'];
  const args = {
    table: 't',
    key: 'term:uint(1)',
    object: 'row',
    objects: 'lists:duplicate(1, row)',
    from: 'term:uint(1)',
    to: 'term:uint(3)',

    filter: '"col1 >= 10"',
    limit: '2',
    cursor: '0',
    item: "'size'",
    keypos: '0',
    schema: '"u64,u64"',
    kind: '"ordered_set"',

    key_cols: 'lists:duplicate(1, column)',
    col: '1',
    delta: '2',
    value: 'term:uint(20)',
    default_row: 'row',
    threshold: '100',
    set_value: '0',

    name: '"scoreboard"',
    mode: '"private"',
    fix: 'true',
    c0: '1',
    c1: '10',
    c2: '20',
    c3: '30',
    pattern: 'row',
    bindings: '#{}'
  };
  if (name === 'self_id') return render(returnType, [], 'ets:self_id()');
  if (name === 'is_match_variable') return render(returnType, [], `ets:is_match_variable('$1')`);
  if (name === 'set_heir' || name === 'give_away') {
    const prefix = 'actor Recipient {\n    Id(): Result<u64, String> -> ets:self_id().\n    Close(t: u64): Result<bool, String> -> ets:close(t).\n}';
    setup.push('peer = spawn(Recipient);', 'defer { stop(peer, Recipient) }', 'id = call(peer, Recipient::Id())?;');
    if (name === 'give_away') { setup.push('_ = ets:give_away(t, id)?;'); return render(returnType, setup, 'call(peer, Recipient::Close(t))', { prefix }); }
    setup.push('defer { _ = ets:close(t) }');
    return render(returnType, setup, 'ets:set_heir(t, id)', { prefix });
  }
  if (name.startsWith('new')) return render('Result<u64, String>', [...(name === 'new_tuple_key' ? ['column: u64 = 0;'] : []), `t = ${call(args)}?;`, 'defer { _ = ets:close(t) }'], 'ets:len(t)');
  if (name === 'close') return render(returnType, setup, 'ets:close(t)');
  if (name === 'bind_sequence') {
    const prefix = `items(): Result<Vec<Heap<term::Term>>, String> ->\n    Ok(lists:duplicate(1, term:box_term(term:uint(1))?)).`;
    const oldPrefix = `fn items() -> Result<Vec<Heap<term::Term>>, String> {\n    return Ok(lists:duplicate(1, term:box_term(term:uint(1))?));\n}`;
    return render(returnType, ['row = term:tuple_push(term:empty_tuple(), term:uint(1))?;'], 'ets:bind_sequence(items()?, row, #{})', { prefix, oldPrefix });
  }
  if (name === 'matches_object' || name === 'bind_object') {
    return render(returnType, [`row = ${row};`], call({ ...args, value: 'clone(row)', pattern: 'clone(row)' }));
  }
  setup.push('defer { _ = ets:close(t) }');
  if (name === 'count') setup[0] = 't = ets:new_bag("u64,u64", 0)?;';
  if (name === 'whereis') setup.push('_ = ets:register_name(t, "scoreboard")?;');
  if (/^(insert_u64_4|.*_u64)$/.test(name)) {
    setup[0] = 't = ets:new_set("u64,u64,u64,u64", 0)?;';
    args.key = '1'; args.value = '20';
    if (name !== 'insert_u64_4') setup.push('_ = ets:insert_u64_4(t, 1, 10, 20, 30)?;');
  } else if (!/^(register_name|whereis|owner_id|set_access|safe_fixtable)$/.test(name)) {
    setup.push(`row = ${row};`);
    if (!/^(insert|update_counter_default)/.test(name)) setup.push('_ = ets:insert(t, clone(row))?;');
  }
  if (name === 'compare_exchange') {
    setup.push('current = case ets:lookup_versioned_row(t, term:uint(1))? of Some(found) -> found; None -> return Err("missing row") end;');
    args.version = 'current.version';
  }
  if (name === 'foldl' || name === 'foldr') {
    const prefix = 'count_row(total: u64, row: term::Term): u64 -> total + 1.';
    const oldPrefix = 'fn count_row(row: term::Term, total: u64) -> u64 { return total + 1; }';
    setup.push('initial: u64 = 0;');
    return render('Result<u64, String>', setup, call({ ...args, f: 'fn_ref(count_row)', initial: 'initial' }), { prefix, oldPrefix });
  }
  if (name === 'select_rows' && arity === 1) {
    setup.push(`next_row = term:tuple_push(term:tuple_push(term:empty_tuple(), term:uint(2))?, term:uint(20))?;`,
      '_ = ets:insert(t, next_row)?;', 'first = ets:select_rows(t, "col1 >= 10", 1)?;',
      'cursor = case first.next of Some(next) -> next; None -> return Err("missing next page") end;');
    args.cursor = 'cursor';
  }
  return render(returnType, setup, call(args));
}

function mutexExample({ name, returnType, call }) {
  const steps = ['lock = mutex:new()?;'];
  if (name !== 'close') steps.push('defer { _ = mutex:close(lock) }');
  if (name === 'new') return render('Result<bool, String>', steps, 'mutex:try_lock(lock)');
  if (name === 'unlock') steps.push('_ = mutex:try_lock(lock)?;');
  return render(returnType, steps, call({ handle: 'lock', timeout_ms: '50' }));
}
function protocolExample({ moduleName, name }) {
  const tls = moduleName === 'tls', h3 = moduleName === 'http3', ws = moduleName === 'ws';
  const note = (tls || h3) ? { zh: '将 main.cer 保存在仓库根目录，运行 cel run main.cer --io-root examples/http-service/tls。示例使用仓库的 localhost 测试证书，只监听回环临时端口。', en: 'Save main.cer at the repository root and run cel run main.cer --io-root examples/http-service/tls. The example uses the localhost test certificate and an ephemeral loopback port.' } : LOCAL_NETWORK;
  const prefixSteps = [], network = tls ? 'tcp' : moduleName;
  if (tls || h3) prefixSteps.push('cert = fs:read_text("cert.pem")?;', 'key = fs:read_text("key.pem")?;');
  // Keep the selected overload visible. Companion operations have short deadlines.
  function method(base, args, module = moduleName) {
    const useTimeout = name !== base;
    return `${module}:${base}${useTimeout ? '_timeout' : ''}(${args}${useTimeout ? ', 2000' : ''})`;
  }
  const listener = tls && (name === 'listen_alpn' || name === 'alpn_protocol' || name.startsWith('connect_opts') || name.startsWith('upgrade_client') || name.startsWith('handshake'))
    ? 'tls:listen_alpn("127.0.0.1:0", cert, key, "http/1.1")'
    : method('listen', `"127.0.0.1:0", ${tls || h3 ? 'cert, key' : '"", ""'}`);
  const steps = [...prefixSteps, `listener = ${listener}?;`];
  if (name === 'close' || name === 'close_timeout') return render('Result<bool, String>', steps, method('close', 'listener'), { note });
  steps.push(`defer { _ = ${network}:close(listener) }`);
  const addr = tls ? 'tcp:sockname(listener)' : method('local_addr', 'listener');
  if (/^(listen|local_addr)/.test(name)) return render('Result<String, String>', steps, addr, { note });
  steps.push(
    `address = ${addr}?;`,
    'server = spawn(Server);',
    'defer { stop(server, Server) }',
    'send(server, Server::Serve(listener));'
  );
  if (tls) {
    const prefix = `actor Server {
    Serve(listener: u64): Result<u64, String> ->
        socket = tcp:accept_timeout(listener, 2000)?,
        defer { _ = tcp:close(socket) },
        tcp:write_timeout(socket, <<"hi">>, 2000).
}`;
    if (name.includes('with_ca')) {
      steps.push(
        'ca = fs:read_text("ca.pem")?;',
        `socket = ${method('connect_with_ca', 'address, "localhost", ca')}?;`,

        'defer { _ = tcp:close(socket) }',
        'bytes = tcp:recv_exact_timeout(socket, 2, 2000)?;'
      );
      return render('Result<String, String>', steps, 'binary:to_utf8(bytes)', { prefix, note });
    }
    if (name.startsWith('connect_opts') || name === 'alpn_protocol' || name.startsWith('handshake')) {
      steps.push(
        'ca = fs:read_text("ca.pem")?;',
        `socket = ${name === 'connect_opts' ? 'tls:connect_opts(address, "localhost", ca, false, "http/1.1")' : 'tls:connect_opts_timeout(address, "localhost", ca, false, "http/1.1", 2000)'}?;`,
        'defer { _ = tcp:close(socket) }'
      );
      if (name === 'alpn_protocol') return render('Result<String, String>', steps, 'tls:alpn_protocol(socket)', { prefix, note });
      if (name.startsWith('handshake')) return render('Result<Binary, String>', steps, name === 'handshake' ? 'tls:handshake(socket)' : 'tls:handshake_timeout(socket, 2000)', { prefix, note });
      steps.push('bytes = tcp:recv_exact_timeout(socket, 2, 2000)?;');
      return render('Result<String, String>', steps, 'binary:to_utf8(bytes)', { prefix, note });
    }
    if (name.startsWith('upgrade_client')) {
      steps.push(
        'ca = fs:read_text("ca.pem")?;',
        'raw = tcp:connect_timeout(address, 2000)?;',
        'defer { _ = tcp:close(raw) }'
      );
      return render('Result<Binary, String>', steps, name === 'upgrade_client'
        ? 'tls:upgrade_client(raw, "localhost", ca, false, "http/1.1")'
        : 'tls:upgrade_client_timeout(raw, "localhost", ca, false, "http/1.1", 2000)', { prefix, note });
    }
    const untrusted = { zh: note.zh + ' 本例演示公共信任根拒绝这张私有测试证书，返回校验原因。', en: note.en + ' The public root store rejects this private test certificate. The program returns the verification error.' };
    return render('Result<String,String>', steps, `case ${method('connect', 'address, "localhost"')} of Err(reason) -> Ok(reason); Ok(socket) -> { _ = tcp:close(socket), return Err("unexpected trusted certificate") } end`, { prefix, note: untrusted });
  }
  const protocols = 'lists:duplicate(1, "demo.v1")', empty = 'lists:duplicate(0, <<0>>)';
  const negotiated = name.includes('protocols');
  const prefix = ws
    ? `actor Server {
    Serve(listener: u64): Result<bool, String> ->
        session = ${negotiated ? method('accept_protocols', `listener, ${protocols}`) : method('accept', 'listener')}?,
        message = ${method('recv', 'session')}?,
        ${method('send_message', 'session, 2, message[1]')}.
}`
    : `actor Server {
    Serve(listener: u64): Result<bool, String> ->
        session = ${method('accept', 'listener')}?,
        stream = ${method('accept_request', 'session')}?,
        request_data = ${method('read_request', 'stream')}?,
        ${method('respond', `stream, 200, ${empty}, request_data[2]`)}.
}`;
  if (ws) {
    steps.push(
      'uri = "ws://${address}/echo";',
      `session = ${negotiated ? method('connect_protocols', `address, uri, "", ${protocols}`) : method('connect', 'address, uri, ""')}?;`,

      'defer { _ = ws:close(session) }'
    );
    if (name.startsWith('handshake_info')) return render('Result<Vec<Binary>, String>', steps, method('handshake_info', 'session'), { note, prefix });
    steps.push(`_ = ${method('send_message', 'session, 2, <<"hi">>')}?;`, `message = ${method('recv', 'session')}?;`);
    return render('Result<String, String>', steps, 'binary:to_utf8(message[1])', { note, prefix });
  }
  if (h3) steps.push('ca = fs:read_text("ca.pem")?;');
  const h3Connect = h3 && name.startsWith('connect_opts')
    ? (name === 'connect_opts' ? 'http3:connect_opts(address, "localhost", ca, false)' : 'http3:connect_opts_timeout(address, "localhost", ca, false, 2000)')
    : method('connect', h3 ? 'address, "localhost", ca' : 'address, "", ""');
  steps.push(
    `session = ${h3Connect}?;`,
    `defer { _ = ${moduleName}:close(session) }`
  );
  if (h3 && name === 'peer_addr') return render('Result<String, String>', steps, 'http3:peer_addr(session)', { note, prefix });
  if (h3 && name === 'controlling_process') { steps.push('me = process:self();'); return render('Result<bool, String>', steps, 'http3:controlling_process(session, me)', { note, prefix }); }
  steps.push(
    `reply = ${method('send_request', `session, "POST", "${h3 ? 'https' : 'http'}://localhost/echo", ${empty}, <<"hi">>`)}?;`
  );
  return render('Result<String, String>', steps, 'binary:to_utf8(reply[1])', { note, prefix });
}

function keyedLockExample({ name, returnType, call }) {
  const key = '<<"score">>', pool = 'clone(pool)', args = {
    pool,
    bytes: key,
    keys: `lists:duplicate(1, ${key})`,
    timeout_ms: '100',
    action: 'fn_ref(compute)',
    reads: 'reads',
    table: 't'
  };
  const steps = ['pool = glock:new(4)?;'];
  if (name === 'close') return render(returnType, steps, 'glock:close(pool)');
  if (name === 'key') return render(returnType, [], call(args));
  if (name === 'table_key') return render('Result<glock::LockKey, String>', ['t = table:new()?;', 'defer { _ = table:close(t) }'], `Ok(${call(args)})`);
  steps.push('defer { _ = glock:close(clone(pool)) }');
  if (name === 'new') return render('Result<u64,String>', steps, `glock:slot(clone(pool), ${key})`);
  if (['holder', 'holders', 'release', 'release_many'].includes(name)) steps.push(`_ = glock:lock(clone(pool), ${key})?;`);
  if (name.startsWith('lock_apply')) return render('Result<u64, String>', steps, call(args), {
    prefix: 'compute(): Result<u64, String> -> Ok(42).',
    oldPrefix: 'fn compute() -> Result<u64, String> { return Ok(42); }'
  });
  if (name === 'txn' || name === 'lock_get') {
    steps.push(
      't = table:new()?;',
      'defer { _ = table:close(t) }',
      `_ = table:put(t, ${key}, <<"gold">>)?;`,

      `row = glock::LockRead { target: glock:table_key(t, ${key}), fallback: None };`,
      'reads = lists:duplicate(1, row);'
    );
    if (name === 'txn') return render('Result<bool, String>', steps, call(args), {
      prefix: 'compute(values: Vec<Option<Binary>>): Result<glock::Txn<bool>, String> ->\n    Ok(glock::Txn::Keep(option:is_some(values[0]))).',
      oldPrefix: 'fn compute(values: Vec<Option<Binary>>) -> Result<glock::Txn<bool>, String> {\n    return Ok(glock::Txn::Keep(option:is_some(values[0])));\n}'
    });
  }
  return render(returnType, steps, call(args));
}


function portExample({ name, returnType, call }) {
  const note = {
    zh: '保存为 main.cer，在本机运行 cel run main.cer --allow-port cat（run 示例可使用 --allow-port echo）。',
    en: 'Save as main.cer and run cel run main.cer --allow-port cat (or --allow-port echo for run examples) locally.'
  };
  const emptyArgs = 'vec_from([""])';
  if (name === 'run') return render(returnType, [], 'port:run("echo", vec_from(["hello"]))', { note });
  if (name === 'run_timeout') return render(returnType, [], 'port:run_timeout("echo", vec_from(["hello"]), 2000)', { note });
  if (name === 'run_input') return render(returnType, [], 'port:run_input("cat", lists:duplicate(0, ""), "hello\n", 2000)', { note });
  const openExpr = name === 'open' ? 'port:open("cat", lists:duplicate(0, ""), "line")'
    : name === 'open_packet4' ? 'port:open_packet4("cat", lists:duplicate(0, ""))'
    : 'port:open_line("cat", lists:duplicate(0, ""))';
  const steps = [`p = ${openExpr}?;`];
  if (name === 'close') return render(returnType, steps, 'port:close(p)', { note });
  steps.push('defer { _ = port:close(p) }');
  if (name.startsWith('open') || name === 'os_pid') return render('Result<u64, String>', steps, 'port:os_pid(p)', { note });
  if (name === 'exit_status' || name === 'close_stdin') return render(returnType, steps, call({ handle: 'p' }), { note });
  if (name === 'send') return render(returnType, steps, 'port:send(p, <<"hello">>)', { note });
  steps.push('_ = port:send(p, <<"hello">>)?;');
  return render(returnType, steps, call({ handle: 'p', timeout_ms: '2000' }), { note });
}

function fsWatchExample({ name, returnType, call }) {
  if (name === 'default_exclude_dirs' || name === 'default_filter' || name === 'raw_filter' || name === 'default_opts') {
    return render(returnType, [], `fs_watch:${name}()`);
  }
  if (name === 'ext_filter') {
    return render(returnType, [], 'fs_watch:ext_filter(vec_from([".cer", ".ccm"]))');
  }
  if (name === 'poll_opts') {
    return render(returnType, [], 'fs_watch:poll_opts(100, 500)');
  }
  const options = { note: LOCAL_FILES };
  if (name === 'platform_info' || name === 'is_native_supported') {
    return render(returnType, [], `fs_watch:${name}()`, options);
  }
  const openExpr = name === 'open_debounce' ? 'fs_watch:open_debounce(50)'
    : name === 'open_with' ? 'fs_watch:open_with(fs_watch:poll_opts(50, 200))'
    : 'fs_watch:open_debounce(20)';
  const steps = [`watcher = ${name === 'open' ? 'fs_watch:open()' : openExpr}?;`];
  if (name === 'close') return render(returnType, steps, 'fs_watch:close(watcher)', options);
  steps.push('defer { _ = fs_watch:close(watcher) }');
  if (name === 'open' || name === 'open_debounce' || name === 'open_with' || name === 'backend') {
    return render('Result<String, String>', steps, 'fs_watch:backend(watcher)', options);
  }
  if (name === 'is_fallback_poll' || name === 'inject_overflow') {
    return render(returnType, steps, call({ handle: 'watcher' }), options);
  }
  if (name === 'set_filter') {
    return render(returnType, steps, 'fs_watch:set_filter(watcher, fs_watch:ext_filter(vec_from([".cer", ".ccm"])))', options);
  }
  steps.push(
    'suffix = binary:to_hex(crypto:strong_rand_bytes(6)?);',
    'folder = "watch-demo-${suffix}";',
    '_ = fs:make_dir(clone(folder))?;',
    'defer { _ = fs:remove_dir_all(clone(folder)) }'
  );
  if (name === 'watch' || name === 'watch_recursive' || name === 'watch_non_recursive') {
    return render(returnType, steps, call({ handle: 'watcher', path: 'clone(folder)', recursive: 'true' }), options);
  }
  steps.push('_ = fs_watch:watch_recursive(watcher, clone(folder))?;');
  if (name === 'unwatch' || name === 'watched_count') {
    return render(returnType, steps, call({ handle: 'watcher', path: 'clone(folder)' }), options);
  }
  steps.push('_ = fs:write_text(filename:join(clone(folder), "app.cer"), "module app.\n")?;');
  return render(returnType, steps, call({ handle: 'watcher', timeout_ms: '2000' }), options);
}

export function resourceExample(moduleName, key, signature) {
  const context = callExample(moduleName, key, signature);
  if (!context) return;
  switch (moduleName) {
    case 'table': case 'bag_table': case 'duplicate_bag_table': case 'ordered_set_table': case 'zset_table': case 'cache_table': return tableExample(context);
    case 'ets': return etsExample(context);
    case 'atomic': return atomicExample(context);
    case 'mutex': return mutexExample(context);
    case 'glock': return keyedLockExample(context);
    case 'http2': case 'http3': case 'ws': case 'tls': return protocolExample(context);
    case 'file': case 'fs': case 'filelib': case 'dets': case 'disk_log': return diskExample(context);
    case 'dns': case 'tcp': case 'udp': case 'http1': case 'http_client': return networkExample(context);
    case 'http': return wireExample(context);
    case 'crypto': return cryptoExample(context);
    case 'time': case 'timer': return clockExample(context);
    case 'port': return portExample(context);
    case 'fs_watch': return fsWatchExample(context);
  }
}
