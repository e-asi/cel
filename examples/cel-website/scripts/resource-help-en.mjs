// English reference text for the public resource APIs. Shared operation names
// use shared text only where the modules have the same contract.
const sharedTable = {
  'new/0': 'Create an actor-owned table that grows on demand within available memory.',
  'new/2': 'Create an actor-owned table with limits on the number of entries and total key and value bytes.',
  close: 'Close the table and invalidate its handles. Closing a table already closed returns false.',
  size: 'Return the current number of entries.',
  used_bytes: 'Return the number of logical bytes occupied by the stored keys and values.',
  clear: 'Remove all entries and return the number removed.',
  set_access: 'Set access to public, protected or private. Only the owner can change the mode.',
  register_name: 'Register a domain-local name of 1 to 128 bytes. Return false if that name is taken.',
  lookup_name: 'Look up a registered table of this kind in the current runtime domain.',
  self_id: 'Return the current actor’s domain-local ID and register it as eligible to receive table ownership.',
  owner_id: 'Return the domain-local ID of the actor that currently owns the table.',
  set_heir: 'Name the actor that will inherit the table when the owner exits. Pass 0 to clear the heir.',
  give_away: 'Transfer ownership immediately to another live actor in this runtime domain.'
};

const network = {
  http: {
    parse_head: 'Parse an HTTP request line and its headers.',
    parse_request: 'Parse the complete HTTP request bytes, including its body.',
    parse_response_head: 'Parse an HTTP response status line and its headers.',
    parse_response: 'Parse the complete HTTP response bytes.',
    build_response: 'Build HTTP response bytes from a status code, headers and body.',
    build_request: 'Build an HTTP/1.1 request. The host may include a port and the target normally contains the path and query.',
    header: 'Look up a header by name in a parsed HTTP message.',
    chunk_size: 'Parse the hexadecimal byte count from a chunk-size line.',
    decode_chunked: 'Decode a chunked body, enforcing max_bytes on the decoded bytes.',
    encode_chunked: 'Encode up to 64 KiB of body bytes as a complete chunked body, including the terminating chunk.'
  },
  http1: {
    'struct Message': 'A complete HTTP/1 message containing parsed head metadata and the raw body bytes.',
    send_request: 'Write the HTTP/1.1 request and body and return the byte count. The write timeout is in milliseconds.',
    send_response: 'Write the HTTP/1.1 response and body and return the byte count. The write timeout is in milliseconds.',
    recv_request_head: 'Read and parse the request head under the configured header limit (256 KiB by default). A clean EOF returns Ok(None).',
    recv_response_head: 'Read and parse the response head under the configured header limit (256 KiB by default). A clean EOF returns Ok(None).',
    recv_request_head_limited: 'Read and parse a request head with the same max_bytes limit at both stages. A clean EOF returns Ok(None).',
    recv_response_head_limited: 'Read and parse a response head with the same max_bytes limit at both stages. A clean EOF returns Ok(None).',
    recv_request: 'Read one request with the given body limit in bytes and timeout in milliseconds. An unframed request has an empty body, leaving the next message on the connection.',
    recv_response: 'Read one response within the body limit and timeout. The original method determines HEAD and CONNECT handling. Informational responses can be read individually.'
  },
  http_client: {
    'request/1': 'Fetch a complete response with GET. The default body limit is 512 KiB and the end-to-end timeout is 5000 ms.',
    'request/4': 'Send one HTTP/1.1 request and return the final parsed response head and raw body. A 3xx response is returned to the caller to handle redirection.'
  },
  tls: {
    listen: 'Open a TLS listener using a PEM certificate chain and private key. Accept connections with tcp:accept.',
    connect: 'Establish TLS using the built-in public trust roots and verify the certificate against server_name.',
    connect_with_ca: 'Verify the server against the supplied PEM CA and server name when opening a TLS connection.'
  },
  tcp: {
    'enum Packet': 'Framing for passive reads and writes. Packet2 and Packet4 use network-order lengths. Line uses an LF delimiter.',
    'enum ActivePacket': 'Packet boundaries for active delivery. Choose raw bytes, LF-delimited lines, or two- or four-byte length prefixes.',
    listen: 'Bind and listen on the local address. With port 0 the operating system chooses the port.',
    connect: 'Connect to a numeric IP address and port. Resolve a hostname with dns:resolve first.',
    accept: 'Wait for a connection. Multiple actors can accept on the same listener.',
    accept_or_shutdown: 'Wait for a connection and finish waiting when service shutdown starts.',
    recv: 'Read up to the byte limit. An empty Binary marks the peer’s end of stream.',
    recv_exact: 'Read exactly the requested number of bytes. An early EOF returns Err.',
    recv_exact_or_shutdown: 'Read exactly the requested number of bytes. An early EOF or service shutdown returns Err.',
    write: 'Send the raw bytes and return the payload length.',
    recv_until: 'Read through the delimiter and include it in the returned bytes.',
    recv_until_or_shutdown: 'Read through the delimiter. A clean EOF or service shutdown returns Ok(None).',
    close: 'Close the connection or listener. An already invalid handle returns false.',
    sockname: 'Read the local address and port.',
    peername: 'Read the remote endpoint address and port.',
    recv_packet: 'Read a single framed packet. Clean EOF returns Ok(None), while a zero-length frame returns Ok(Some(<<>>)).',
    recv_packet_or_shutdown: 'Read one frame. A clean EOF or service shutdown returns Ok(None).',
    send_packet: 'Send a framed packet and return its payload length. Packet2 permits up to 65535 payload bytes. A Line payload must be free of LF.',
    nodelay: 'Read the TCP_NODELAY setting of the connected TCP or TLS socket.',
    set_nodelay: 'Set TCP_NODELAY on a connected TCP or TLS socket. Success returns Ok(true).',
    recv_or_shutdown: 'Read raw bytes. A clean EOF yields an empty Binary and service shutdown yields Err.',
    active: 'Deliver packets continuously to the controlling actor’s TcpEvent handler.',
    active_once: 'Deliver one data message and return to passive mode.',
    active_n: 'Set a delivery quota from 1 to 32767 packets. TcpEvent receives a notification when the quota is exhausted.',
    passive: 'Stop active reads and retain an in-progress partial packet. Completed events are delivered before passive reads or transfer of control can resume.',
    write_vectored: 'Write all segments in order and return their combined byte count.',
    recv_frames: 'Read a batch of frames with four-byte big-endian lengths. A clean EOF returns None.',
    send_frames: 'Send a batch of frames, each prefixed by a four-byte big-endian length.'
  },
  ws: {
    listen: 'Listen on the supplied address for WebSocket connections.',
    local_addr: 'Return the listener’s bound address and actual port.',
    connect: 'Connect and complete the ws or wss upgrade handshake.',
    accept: 'Accept a connection and complete the server-side WebSocket handshake.',
    recv: 'Receive a message as a single-byte opcode and its payload.',
    send_message: 'Send a text, binary, close, Ping or Pong message using the specified opcode.',
    close: 'Release the listener or session as its controlling actor.',
    connect_protocols: 'Connect and negotiate a subprotocol from the offered list.',
    accept_protocols: 'Accept the connection and negotiate a subprotocol in server preference order.',
    handshake_info: 'Read the request target, selected subprotocol and peer handshake headers.'
  },
  udp: {
    open: 'Bind the local address and port and return a socket handle in this runtime domain.',
    sockname: 'Return the socket’s actual local address and port.',
    send: 'Send one datagram and return the byte count. An empty Binary sends a zero-byte datagram.',
    recv: 'Read one datagram and return its sender address, port and payload. A zero limit uses the runtime bound. Oversized datagrams are discarded with Err and the timeout is in milliseconds.',
    close: 'Close the socket as its owner. Closing it again returns Ok(false).'
  },
  dns: {
    resolve: 'Resolve a hostname and port to candidate endpoint addresses suitable for tcp:connect.'
  }
};

const cryptoHelp = {
  'struct HashState': 'Fixed-size incremental digest state. Clone it to calculate different digests from a shared prefix.',
  hash: 'Compute a SHA-1, SHA-256, SHA-384 or SHA-512 digest of the bytes.',
  mac: 'Compute an HMAC with SHA-1, SHA-256, SHA-384 or SHA-512. The algorithm name can also use the hmac_ prefix.',
  hmac: 'Compute the HMAC of the input with the supplied key. This is an alias of mac/3.',
  hash_equals: 'Compare the two byte strings using a constant-time comparison.',
  sha256: 'Compute the SHA-256 digest of the input bytes.',
  sha384: 'Compute the SHA-384 digest of the input bytes.',
  sha512: 'Compute the SHA-512 digest of the input bytes.',
  hmac_sha256: 'Compute the HMAC-SHA256 tag with the supplied key.',
  crypto_one_time_aead_encrypt: 'Encrypt the bytes and authenticate the associated data. Return ciphertext and tag. Supported algorithms are AES-128-GCM, AES-256-GCM and ChaCha20-Poly1305.',
  crypto_one_time_aead_decrypt: 'Authenticate the ciphertext and associated data and return plaintext. A failed tag check returns Err.',
  pbkdf2_hmac: 'Derive a key with PBKDF2-HMAC. The iteration count and requested output length in bytes must both be positive.',
  strong_rand_bytes: 'Read count bytes from the operating system’s cryptographic random source, subject to the host’s per-operation byte limit.',
  hash_init: 'Initialize a digest state for an algorithm supported by hash/2. The state does not retain the input stream.',
  hash_update: 'Absorb the next segment into a new digest state. An empty segment preserves the digest.',
  hash_final: 'Finish the incremental digest. The result equals hash/2 applied to the concatenated segments.'
};
for (const [prefix, algorithm, keySize] of [
  ['aes_128_gcm', 'AES-128-GCM', 16], ['aes_256_gcm', 'AES-256-GCM', 32],
  ['chacha20_poly1305', 'ChaCha20-Poly1305', 32]
]) {
  cryptoHelp[prefix + '_encrypt'] = 'Encrypt with ' + algorithm + ' using a ' + keySize + '-byte key and 12-byte nonce. Return ciphertext and its authentication tag.';
  cryptoHelp[prefix + '_decrypt'] = 'Decrypt with ' + algorithm + ' using a ' + keySize + '-byte key and 12-byte nonce. A failed authentication-tag check returns Err.';
}
const keyedTable = {
  get: 'Read an independent snapshot of the value bytes. A missing key returns None.',
  get_versioned: 'Read the entry version and its value bytes together in one snapshot.',
  put: 'Insert a new key or replace its value. A successful write returns true.',
  put_if_absent: 'Insert only when the key is missing. An existing key returns false.',
  compare_exchange: 'Replace the value only if its version matches. A missing key or a changed version returns false.',
  remove: 'Remove the key and return whether an entry was removed.',
  remove_if_version: 'Remove the entry only if it still has the supplied version.',
  init_counter: 'Create an i64 counter if the key is missing. An existing entry keeps its value.',
  get_counter: 'Read the signed counter. A missing key returns None.',
  update_counter: 'Atomically add delta to an existing eight-byte big-endian i64 and return the new value. A missing key, wrong width or overflow returns Err.'
};
const bag = {
  ...sharedTable,
  insert: 'Insert a key and value pair. Return false when an identical pair already exists.',
  lookup: 'Read snapshots of all values stored under this key.',
  contains: 'Test whether the exact key and value pair exists.',
  count: 'Count the values stored under this key.',
  delete_key: 'Remove the key and all of its values. Return the number of entries removed.',
  delete_object: 'Remove the matching key and value pair and return the number of entries removed.'
};
const fileOperations = {
  list_dir: 'List the UTF-8 names in a directory in sorted order.',
  read_file_info: 'Read the entry kind and byte size inside the configured I/O root.',
  make_dir: 'Create one directory. Its parent must already exist.',
  del_dir: 'Remove an empty directory.',
  delete: 'Delete a regular file in the configured I/O root.',
  rename: 'Move or rename an entry within the configured I/O root.'
};
const filePredicates = {
  ensure_dir: 'Create all missing parent directories for the given filename. Existing parents are accepted.',
  is_regular: 'Check whether the path names a regular file. A missing path returns false.',
  is_dir: 'Check whether the path names a directory. A missing path returns false.'
};
const clocks = {
  monotonic_ms: 'Read the monotonic clock in milliseconds for elapsed time and deadlines.',
  monotonic_us: 'Read the process-context monotonic clock in microseconds for interval measurements.',
  unix_ms: 'Read signed milliseconds since the Unix epoch. A wall-clock adjustment can move this value backward.'
};
const httpSession = {
  local_addr: 'Return the listener’s bound address and actual port.',
  connect: 'Establish a client session and return its handle.',
  accept: 'Accept a connection and return its server-side session handle.',
  send_request: 'Send a request and read its response. The returned binaries contain the ASCII status code, body, then header name and value pairs.',
  accept_request: 'Get a handle for the next incoming request. The accepting actor reads, answers or closes it.',
  read_request: 'Read the request method, URI, body and header name and value pairs from the request handle.',
  respond: 'Send the status, headers and body, then release the request handle.',
  close: 'Release the listener, session or request handle.'
};

const modules = {
  table: {
    ...sharedTable, ...keyedTable,
    close: 'Close the table and invalidate its handles. Repeated close returns false. Large tables return their quota after background reclamation.',
    get_many: 'Read an independent value snapshot for each key, preserving input order and missing entries.',
    put_many: 'Write in input order and return the length of the committed prefix. Reaching a table quota stops the batch.',
    scan: 'Scan a bounded page of entries using a shard cursor. Start with cursor 0. A returned cursor of 0 means the scan finished.',
    key: 'Encode a Term as a binary key. Key equality compares UCT bytes, including type tags and map insertion order.',
    put_term: 'Encode a complete Term and replace the target entry in one write.',
    get_term: 'Decode the stored Term using the decoder’s default set of allowed atoms.',
    get_term_with_atoms: 'Decode the stored Term with the supplied additional application atoms allowed.',
    memory_stats: 'Return table count, live entry count, live bytes and reserved bytes for shared tables in this runtime domain.'
  },
  ordered_set_table: {
    ...sharedTable, ...keyedTable,
    first: 'Return the key and value pair with the lexicographically smallest key.',
    last: 'Return the key and value pair with the lexicographically largest key.',
    next: 'Return the pair with the smallest key strictly greater than the supplied key.',
    prev: 'Return the pair with the largest key strictly less than the supplied key.',
    range: 'Read pairs in the inclusive key range, up to the requested limit. A response is bounded to 256 entries and 512 KiB.',
    prefix: 'Read up to limit pairs whose keys start with the prefix. A response is bounded to 256 entries and 512 KiB.',
    remove_range: 'Delete every entry in the inclusive key range and return the number removed.'
  },
  bag_table: bag,
  duplicate_bag_table: {
    ...bag, insert: 'Append a key and value pair. Identical pairs may occur more than once.',
    lookup: 'Read snapshots of all values under the key, including duplicates.',
    count: 'Count every value under the key, including duplicates.',
    delete_object: 'Remove every occurrence of the matching key and value pair and return the number removed.'
  },
  cache_table: {
    ...sharedTable,
    put: 'Store the value without an expiry. At capacity the cache can evict entries using sampled recency.',
    put_ex: 'Store the value with a time to live in milliseconds.',
    get: 'Read a live cached value. Missing and expired entries return None.',
    ttl: 'Read remaining lifetime in milliseconds. Some(0) denotes a persistent entry. Missing and expired entries return None.',
    persist: 'Clear the expiry on a live entry and return whether the key was live.',
    touch: 'Refresh the recency of a live entry for eviction purposes.',
    remove: 'Remove the cached key and report whether it was removed.',
    evict_expired: 'Evict expired entries within the supplied work budget and return the number removed.',
    stats: 'Return the cumulative counts of hits, misses, evictions and expirations, in that order.'
  },
  zset_table: {
    ...sharedTable,
    zcard: 'Return the number of members in the sorted set.',
    zadd: 'Insert a member with its score or update an existing score. True means a new member was added.',
    zincrby: 'Add delta to the member’s score and return the updated score.',
    zscore: 'Read a member’s score. A missing member returns None.',
    zrem: 'Remove the member and report whether it was present.',
    zrank: 'Read the member’s zero-based rank in ascending score order.',
    zrevrank: 'Read the member’s zero-based rank in descending score order.',
    zrange: 'Read members and scores between the inclusive zero-based start and stop ranks, in ascending order.',
    zrevrange: 'Read members and scores between the inclusive zero-based start and stop ranks, in descending order.',
    zrange_by_score: 'Read up to limit members and scores in the inclusive score range.'
  },
  ets: {
    ...sharedTable,
    'struct VersionedRow': 'A complete Term row paired with its monotonically increasing version.',
    'struct SelectPage': 'Rows in the current page and an optional continuation position. None marks the end of the scan.',
    'struct Info': 'Row count, logical payload bytes and owner ID. Concurrent writes can make the three readings reflect different instants.',
    'struct Continuation': 'The table, filter, page limit and next position for resuming the same query on the original table.',
    'struct Page': 'Matching rows and an optional continuation for the next page.',
    'new/3': 'Create a set, ordered_set, bag or duplicate_bag with the specified row schema and zero-based key column.',
    new_set: 'Create a sharded set table without an explicit capacity limit. The primary key column is zero-based.',
    new_ordered_set: 'Create a partitioned ordered set with one row per key. The primary key column is zero-based.',
    new_bag: 'Create a bag that can hold multiple distinct rows for one key and deduplicates identical rows.',
    new_duplicate_bag: 'Create a bag in which identical rows can appear more than once under the same key.',
    new_tuple_key: 'Create a row table whose composite primary key is a tuple of the specified columns.',
    len: 'Return the current number of rows.', used_bytes: 'Return the current logical payload size in bytes.',
    delete_all_objects: 'Remove every row, keep the table handle and return the number removed.',
    whereis: 'Find a named ETS table in the current runtime domain. Return None when the name is unregistered.',
    safe_fixtable: 'Set or release a table fixation for safe iteration using the fix flag.',
    insert: 'Insert the complete row according to the table kind. In a set an existing key is replaced.',
    insert_new: 'Insert a complete row only when its primary key is absent.',
    insert_many: 'Insert the supplied complete rows and return the number inserted.',
    lookup: 'Look up the complete row or bag of rows by primary key. A missing key returns None.',
    lookup_versioned: 'Read the version and complete row together as a Term. A missing key returns None.',
    lookup_versioned_row: 'Read the version and complete row together in a typed VersionedRow.',
    lookup_element: 'Read a single column by primary key and zero-based column index.',
    member: 'Check whether the primary key exists without copying a row.',
    count: 'Count all rows with this primary key.',
    update_element: 'Update a non-key column of the row identified by the primary key.',
    update_counter: 'Atomically add a signed delta to an integer counter column and return its updated value.',
    update_counter_capped: 'Add delta to an integer column, resetting it to set_value if the threshold is crossed in the direction of the update.',
    update_counter_default: 'Update an integer counter, creating the missing row from default_row before applying the delta.',
    compare_exchange: 'Replace the complete row only if its stored version still matches the supplied version.',
    take: 'Atomically read and remove the record or records for the primary key.',
    delete: 'Delete records with this primary key and report whether a record was removed.',
    delete_object: 'Delete records matching the complete row object.',
    first: 'Read the first record. An ordered_set visits keys in ascending order.',
    last: 'Read the last record. An ordered_set visits keys in ascending order.',
    next: 'Read the next record after the supplied key.',
    prev: 'Read the previous record before the supplied key.',
    range: 'Read up to limit ordered records in the inclusive key range.',
    remove_range: 'Remove all records in the inclusive key range and return the number removed.',
    tab2list: 'Collect the complete rows of the table in a vector.',
    insert_u64_4: 'Insert a four-column scalar row with a u64 key directly, without constructing a Term row.',
    lookup_element_u64: 'Look up a scalar column by u64 key and zero-based column index without boxing a Term.',
    update_counter_u64: 'Atomically add delta to a counter column addressed by a u64 key and return the updated count.',
    update_element_u64: 'Update the scalar column directly using a u64 key and value.',
    member_u64: 'Check for a u64 primary key directly, without constructing a Term key.',
    delete_u64: 'Delete records by u64 primary key directly and report whether a record was removed.',
    select_filter: 'Evaluate the filter under shard read locks and return at most limit matching rows.',
    select_page: 'Read one page of matching rows from the cursor. None in the continuation field means the scan finished.',
    select_count_filter: 'Count matching rows in the shards without copying rows out.',
    select_delete_filter: 'Delete rows matching the filter and return the number removed.',
    foldl: 'Accumulate complete rows from first to last in tab2list order. A closed or unreadable table returns Err.',
    foldr: 'Accumulate complete rows in reverse tab2list order. An empty table returns the initial value.',
    'info/1': 'Read current size, logical payload bytes and owner ID using the table’s ordinary access permissions.',
    'info/2': 'Read size, used_bytes or owner individually. An unknown item returns Err.',
    'select_rows/2': 'Return every row matching the filter expression. A single asterisk matches any row.',
    'select_rows/3': 'Read the first page of matching rows. A zero page size returns Err.',
    'select_rows/1': 'Resume the same query from its continuation. Concurrent updates remain visible according to select_page semantics.',
    match_object: 'Collect rows whose nested tuple, list or map matches the pattern. The _ atom matches any value, and repeated variable atoms require equal values.',
    matches_object: 'Test one dynamic value against the object pattern, with a fresh set of variable bindings.',
    is_match_variable: 'Recognize an atom beginning with $ followed by a canonical unsigned decimal index. $0 is a variable and $01 is an ordinary atom.',
    bind_object: 'Match one value using the supplied variable bindings. Return the updated bindings on success or None on a mismatch.',
    bind_sequence: 'Match the fields in order, carrying bindings from each field to the next and stopping at the first mismatch.'
  },
  glock: {
    'struct LockPool': 'The mutex handles that form the stripes of a shared key-lock pool.',
    'struct LockKey': 'The key bytes and optional table handle identifying the protected resource.',
    'struct LockRead': 'A lock target and the optional fallback returned when its table entry is missing.',
    'struct LockWrite': 'A locked target and an optional replacement byte value. None removes the table entry.',
    'enum Txn<T>': 'Keep returns the result directly. Write carries the result and a batch of updates to locked targets.',
    new: 'Allocate a positive number of mutex stripes from a long-lived actor. Pass the same pool to all cooperating actors.',
    close: 'Close the mutexes in the pool and report whether any were newly closed.',
    slot: 'Return the mutex handle for the key’s stripe. Equal bytes always select the same stripe and distinct keys can collide.',
    key: 'Construct a lock key from raw bytes.',
    table_key: 'Combine a table handle and key bytes into a table-specific lock target.',
    try_lock: 'Try once to acquire the key’s stripe for the current turn.',
    lock: 'Wait up to 5000 ms to acquire the key’s stripe.',
    lock_timeout: 'Wait up to timeout_ms milliseconds to acquire the key’s stripe. Return false if it times out.',
    release: 'Release the key’s stripe held by the current turn.',
    holder: 'Return the ID of the actor holding this key’s stripe, or None when it is free.',
    holders: 'Return the optional holder ID for every input key, preserving input order.',
    try_lock_many: 'Try to acquire all distinct stripes for the keys. Release any partial acquisition if a stripe is busy.',
    'lock_many/2': 'Try to acquire all distinct stripes within 5000 ms. Partial acquisitions are released before waiting.',
    'lock_many/3': 'Acquire all distinct stripes within one timeout budget in milliseconds. Release partial acquisitions before retrying.',
    release_many: 'Release the distinct stripes corresponding to the supplied keys in reverse acquisition order.',
    'lock_apply/3': 'Wait up to 5000 ms for the stripe, run the callback and release the stripe on exit.',
    'lock_apply/4': 'Wait up to timeout_ms milliseconds for the stripe, run the callback and release the stripe on exit.',
    'lock_apply_many/3': 'Acquire the distinct stripes within 5000 ms, run the callback and release them on exit.',
    'lock_apply_many/4': 'Acquire the distinct stripes within timeout_ms milliseconds and run the callback while holding them.',
    'lock_get/2': 'Wait up to 5000 ms for the keys and read the optional byte values together, using each supplied fallback when needed.',
    'lock_get/3': 'Wait up to timeout_ms milliseconds for the keys, then read their optional byte values and fallbacks.',
    'txn/3': 'Wait up to 5000 ms for the read keys, pass their snapshots to the callback and apply its writes to locked targets in order.',
    'txn/4': 'Wait up to timeout_ms milliseconds for the read keys, then apply the callback’s writes in order. A failed write can follow earlier completed writes.'
  },
  mutex: {
    new: 'Create an unlocked mutex owned by the calling actor. Its exit closes the mutex.',
    try_lock: 'Try once. Return true when acquired or false when another turn holds the mutex or waiters are queued.',
    lock_timeout: 'Wait up to timeout_ms milliseconds. Return false on timeout. A zero timeout makes one immediate attempt.',
    unlock: 'Release the mutex held by the current handler turn and wake the first waiter. Other turns receive Err.',
    holder: 'Return the holder actor’s domain-local ID. An idle mutex or a departed holder returns None.',
    close: 'Close the mutex as its creator, waking waiters and invalidating all handles.'
  },
  atomic: {
    close: 'Close the atomic value as its creator, invalidating every handle to it.'
  },
  dets: {
    'struct Table': 'A disk-set handle and its one-based primary key position within each tuple. Paths are relative to the I/O root.',
    open_file: 'Create or reopen a disk-backed set. The key position for an existing file must match the position used at creation.',
    insert: 'Insert or replace a tuple in one transaction. The tuple must include the configured primary key position.',
    'lookup/2': 'Read the object for a primary key. A miss returns None. Use lookup/3 for custom atoms.',
    'lookup/3': 'Read the object for a primary key and allow the supplied extra atoms when decoding the stored value.',
    delete: 'Delete the row for this key and return whether a row was removed.',
    sync: 'Wait for previous commits to reach durable storage. Storage errors return Err.',
    close: 'Close the file. Repeated close returns false.'
  },
  disk_log: {
    'struct Log': 'The runtime-domain handle for an opened append-only log.',
    open: 'Create or reopen the log inside the I/O root, recovering previously committed records.',
    log: 'Append one Term and return its zero-based record number.',
    'read/2': 'Read the record by its zero-based number. A missing record returns None.',
    'read/3': 'Read the record and allow additional atoms during decoding, as in term:binary_to_term_with_atoms.',
    sync: 'Wait for committed records to reach durable storage.',
    close: 'Close the log and release its handle.'
  },
  fs: {
    ...fileOperations, ...filePredicates,
    'struct FileInfo': 'The entry kind (file, directory or other) and its host-reported byte size.',
    read: 'Read binary data with a 512 KiB limit. Use read_limited when the host limit is lower.',
    read_text: 'Read UTF-8 text with a 512 KiB limit. Use read_text_limited when the host limit is lower.',
    write: 'Write the binary contents and return the number of bytes written.',
    write_text: 'Write UTF-8 text and return its byte count.',
    read_timeout: 'Read up to max_bytes of binary data with a timeout in milliseconds.',
    read_text_timeout: 'Read UTF-8 text with max_bytes as the byte limit and timeout_ms as the timeout in milliseconds.',
    append: 'Append bytes, creating the file if needed, and return the number of bytes appended.',
    append_text: 'Append UTF-8 text, creating the file if needed, and return the number of bytes appended.',
    size: 'Read the current size of a regular file in bytes.',
    read_range: 'Read up to max_bytes from the given byte offset. EOF returns an empty Binary.',
    read_limited: 'Read the file as binary data, enforcing the caller’s byte limit.',
    read_text_limited: 'Read the file as UTF-8 text, enforcing the caller’s byte limit.'
  },
  file: {
    ...fileOperations,
    'struct File': 'The runtime handle for an opened file and its stream position.',
    open: 'Open a regular file in the I/O root in read, write, append or read_write mode.',
    read: 'Read up to count bytes. EOF returns None and a zero-length request returns an empty Binary.',
    read_line: 'Read one line of bytes, including its trailing LF when present.',
    write: 'Write all bytes from the current position and return the number written.',
    position: 'Set the stream position to an absolute byte offset from the start and return the new position.',
    sync: 'Synchronize file data and metadata to the storage device.',
    close: 'Close the file handle. Repeated close returns Ok(false).'
  },
  filelib: {
    ...filePredicates,
    wildcard: 'List matching paths in sorted order. Use / between components, *, ? and character classes within components, and ** across directories.'
  },
  time: {
    ...clocks,
    sleep_ms: 'Suspend the current task for the requested milliseconds, leaving its scheduler thread available.',
    monotonic_ns: 'Read the process-context monotonic counter in nanoseconds. The host clock determines the actual resolution.',
    convert_time_unit: 'Convert seconds, milliseconds, microseconds or nanoseconds. Reducing precision rounds toward negative infinity.'
  },
  timer: {
    ...clocks,
    sleep: 'Suspend the current task or actor for at least ms milliseconds. Other ready work can use the scheduler thread.',
    seconds: 'Convert seconds to milliseconds.',
    minutes: 'Convert minutes to milliseconds.',
    hours: 'Convert hours to milliseconds.',
    hms: 'Convert hours, minutes and seconds to a total in milliseconds.',
    elapsed_ms: 'Return the milliseconds elapsed since the supplied monotonic start time.',
    elapsed_us: 'Return the microseconds elapsed since the supplied monotonic start time.',
    deadline_ms: 'Return a monotonic deadline timeout_ms milliseconds from now.',
    remaining_ms: 'Return milliseconds left before the monotonic deadline, or zero once expired.',
    is_expired: 'Test whether the supplied monotonic deadline in milliseconds has been reached.'
  }
};

Object.assign(modules, network, {
  crypto: cryptoHelp,
  http2: { ...httpSession, listen: 'Listen on the given address for HTTP/2 sessions over plain TCP or TLS.' },
  http3: { ...httpSession, listen: 'Listen on the given address for HTTP/3 sessions over QUIC and TLS.' }
});

for (const scalar of ['bool', 'i64', 'u64']) {
  const atomic = modules.atomic;
  atomic['new_' + scalar] = 'Create a sequentially consistent ' + scalar + ' atomic with the supplied initial value and return its domain-local handle.';
  atomic['load_' + scalar] = 'Read the current ' + scalar + ' value atomically.';
  atomic['store_' + scalar] = 'Store the new ' + scalar + ' value atomically and return true on success.';
  atomic['exchange_' + scalar] = 'Store the new ' + scalar + ' value atomically and return the previous value.';
  atomic['compare_exchange_' + scalar] = 'Store the new ' + scalar + ' value only if the current value equals expected. Return whether the exchange succeeded.';
  if (scalar !== 'bool') {
    atomic['fetch_add_' + scalar] = 'Atomically add delta and return the previous ' + scalar + ' value. Overflow returns Err and preserves the value.';
    atomic['fetch_sub_' + scalar] = 'Atomically subtract delta and return the previous ' + scalar + ' value. Overflow returns Err and preserves the value.';
  }
}

for (const [suffix, representation] of [
  ['str', 'a UTF-8 string'], ['u64', 'an eight-byte big-endian u64'], ['i64', 'an eight-byte big-endian i64'],
  ['bool', 'a one-byte boolean']
]) {
  modules.table['put_' + suffix] = 'Store ' + representation + ' under a UTF-8 string key.';
  modules.table['get_' + suffix] = 'Read ' + representation + ' by UTF-8 string key. A missing key returns None.';
}
Object.assign(modules.table, {
  remove_str: 'Remove the entry identified by a UTF-8 string key.',
  remove_u64: 'Remove the entry identified by an eight-byte big-endian u64 key.',
  put_u64_by_u64: 'Store a u64 value with an eight-byte big-endian u64 key. The JIT can fuse this operation.',
  get_u64_by_u64: 'Read a u64 value by its eight-byte big-endian u64 key. The JIT can fuse this operation.',
  put_str_by_u64: 'Store a UTF-8 string under an eight-byte big-endian u64 key.',
  get_str_by_u64: 'Read a UTF-8 string by its eight-byte big-endian u64 key.'
});


Object.assign(modules.fs, {
  exists: 'Test whether a file or directory exists inside the I/O root.',
  remove_dir_all: 'Recursively delete a directory and all of its contents inside the I/O root.'
});
Object.assign(modules.timer, {
  send_after: 'Schedule msg to be delivered to target Pid after ms milliseconds using the per-worker timing wheel.',
  cancel: 'Cancel a pending TimerRef in O(1) time and report whether it was cancelled before firing.',
  read_timer: 'Return the remaining milliseconds before tref fires, or None if already fired or cancelled.',
  tref_to_u64: 'Extract the packed 64-bit integer representation of a TimerRef.',
  u64_to_tref: 'Restore a TimerRef handle from its packed 64-bit integer encoding.'
});
Object.assign(modules.tcp, {
  exchange: 'Connect to address, send request bytes, read up to max_bytes of response, and close the socket.',
  controlling_process: 'Transfer active event delivery ownership of a TCP socket to new_owner.',
  linger_close: 'Perform an immediate RST close (SO_LINGER = 0) on the socket and release its handle.'
});
Object.assign(modules.udp, {
  controlling_process: 'Transfer active UDP packet delivery ownership to new_owner.'
});
Object.assign(modules.tls, {
  listen_alpn: 'Listen for TLS connections with a comma-separated ALPN protocol preference list (such as h2,http/1.1).',
  connect_opts: 'Open a TLS client connection with custom CA PEM, optional verify_none, and ALPN negotiation.',
  upgrade_client: 'Upgrade an existing connected TCP socket to TLS in place and return any buffered cleartext prefix.',
  handshake: 'Complete a deferred server-side TLS handshake and return any initial buffered payload.',
  alpn_protocol: 'Return the ALPN protocol negotiated on a TLS socket, or an empty string if none was selected.'
});
Object.assign(modules.http3, {
  peer_addr: 'Return the remote UDP socket address of an active HTTP/3 QUIC session.',
  controlling_process: 'Transfer ownership of an HTTP/3 QUIC session handle to new_owner.',
  connect_opts: 'Connect an HTTP/3 QUIC client session with custom CA PEM and optional verify_none.'
});
modules.atomic.array_len = 'Return the element count of an atomic integer array.';
for (const scalar of ['i64', 'u64']) {
  modules.atomic['new_' + scalar + '_array'] = 'Allocate a zero-initialized sequentially consistent ' + scalar + ' atomic array of length size.';
  modules.atomic['array_load_' + scalar] = 'Atomically load the ' + scalar + ' element at zero-based index.';
  modules.atomic['array_store_' + scalar] = 'Atomically store value into the ' + scalar + ' array at zero-based index.';
  modules.atomic['array_exchange_' + scalar] = 'Atomically replace the ' + scalar + ' element at index and return its previous value.';
  modules.atomic['array_compare_exchange_' + scalar] = 'Atomically store value at index if the current element equals expected, returning whether it succeeded.';
  modules.atomic['array_fetch_add_' + scalar] = 'Atomically add delta to the ' + scalar + ' element at index and return its previous value.';
  modules.atomic['array_fetch_sub_' + scalar] = 'Atomically subtract delta from the ' + scalar + ' element at index and return its previous value.';
}
modules.port = {
  'struct RunResult': 'Captures the exit code, standard output, and standard error of a completed external command.',
  open: 'Spawn an isolated external program allowed by --allow-port using line, packet1/2/4, or raw framing.',
  open_line: 'Spawn an allowed external program using newline-delimited (line) framing.',
  open_packet4: 'Spawn an allowed external program using 4-byte big-endian length-prefixed (packet4) framing.',
  send: 'Write one framed binary payload to the port standard input with bounded queue backpressure.',
  close_stdin: 'Close the port standard input pipe (sending EOF) while keeping standard output readable.',
  recv: 'Read the next framed binary payload from the port standard output.',
  exit_status: 'Query the external process state as running, exit:<code>, or signal.',
  os_pid: 'Return the operating-system PID of the child process attached to the port.',
  close: 'Close the port handle and terminate its external child process tree.',
  run: 'Execute an allowed external command once and capture its exit code, stdout, and stderr.',
  run_input: 'Execute an allowed external command, feed stdin_text, close stdin, and await completion within timeout_ms.'
};

modules.fs_watch = {
  'struct FilterOpts': 'Kernel-level directory pruning and file event filtering rules, including hidden/temp toggles, excluded directory names or relative subtrees, extension lists, and path globs.',
  'struct WatchOpts': 'Watcher startup configuration specifying backend mode (auto, native, or poll), sliding debounce window in milliseconds, poll interval, and kernel pruning FilterOpts.',
  'struct WatchEvent': 'A normalized filesystem change event pairing kind (create, modify, remove, rename, or overflow) with a forward-slash path relative to the I/O root.',
  default_exclude_dirs: 'Return the default VCS, IDE, and build-cache directory names (.git, .svn, .hg, .idea, .vscode, node_modules, etc.) pruned before OS watch registration.',
  default_filter: 'Return the recommended default FilterOpts that prunes VCS/IDE/hidden directories and ignores editor swap, lock, and backup files.',
  raw_filter: 'Return an unfiltered pass-through FilterOpts that watches hidden directories, VCS metadata, and temporary files.',
  ext_filter: 'Build a FilterOpts with default directory pruning that only emits events for files matching the supplied extensions.',
  default_opts: 'Return the default WatchOpts (auto mode, 100 ms debounce, 500 ms fallback poll interval, and default kernel pruning filter).',
  poll_opts: 'Return WatchOpts configured for explicit PollWatcher mode, suitable for cross-kernel Docker bind mounts, NFS, SMB, or FUSE volumes.',
  platform_info: 'Report the host OS, architecture, compiled native filesystem event backend, and PollWatcher support summary.',
  is_native_supported: 'Test whether the current platform compiles and supports an OS-native filesystem event backend.',
  open: 'Open a filesystem watcher with default auto mode, 100 ms sliding debounce, and default kernel directory pruning.',
  open_debounce: 'Open a filesystem watcher in auto mode with a custom sliding debounce window in milliseconds and default kernel pruning.',
  open_with: 'Open a filesystem watcher with custom WatchOpts (backend mode, debounce window, poll interval, and FilterOpts).',
  set_filter: 'Update the active FilterOpts on a live watcher, automatically detaching OS watches from newly excluded directories.',
  watch: 'Register a directory or file under the I/O root; when recursive is true, excluded directories are pruned at the OS watch layer.',
  watch_recursive: 'Recursively watch a directory tree while pruning excluded VCS, IDE, and hidden subtrees from OS watch registration.',
  watch_non_recursive: 'Watch only direct child entries of a single directory without descending into subdirectories.',
  unwatch: 'Remove an active watch registration for the given path.',
  recv: 'Suspend the calling coroutine without blocking C1M scheduler workers until the next debounced batch of WatchEvent items is ready.',
  backend: 'Return the active backend identifier (inotify, fsevents, windows, kqueue, poll, or poll(fallback:<reason>)).',
  is_fallback_poll: 'Report whether an auto-mode watcher degraded to PollWatcher due to CEL_FS_WATCH_POLL_MS or container/OS resource limits.',
  watched_count: 'Return the exact number of OS or poller directory/file watch descriptors currently attached by this handle.',
  inject_overflow: 'Inject a synthetic overflow event into the watcher queue to test incremental rescan recovery.',
  close: 'Close the watcher handle immediately, release all OS watch descriptors, and wake any pending recv.'
};

export function resourceEnglish(mod, key) {
  const entries = modules[mod];
  if (!entries) return undefined;
  const short = key.startsWith(mod + ':') ? key.slice(mod.length + 1) : key;
  if (Object.hasOwn(entries, short)) return entries[short];
  const name = short.replace(/\/\d+$/, '');
  if (Object.hasOwn(entries, name)) return entries[name];
  if (name.endsWith('_timeout')) {
    const base = name.slice(0, -'_timeout'.length);
    if (Object.hasOwn(entries, base)) return entries[base] + ' The timeout is in milliseconds.';
  }
  return undefined;
}
