// Input recipes for the public Cel standard library. Overloads use name/arity.
// The API reference supplies the return type, so the editor displays typed values.
const recipes = new Map();

function add(moduleName, names, args, setup = '', returnType) {
  for (const name of names.split(' ')) {
    recipes.set(moduleName + ':' + name, { args, setup, returnType });
  }
}

function cases(moduleName, rows) {
  for (const row of rows) add(moduleName, ...row);
}

function vector(name, type, items) {
  return name + ': Vec<' + type + '> = vec_from([' + items.join(', ') + ']);';
}

cases('math', [
  ['abs sign', '-18'], ['abs_f32', '-3.5'], ['abs_f64', '-3.5'],
  ['min max', '8, 13'], ['clamp', '108, 0, 100'], ['is_even is_odd', '17'],
  ['pow', '2, 10'], ['gcd lcm', '18, 24'], ['sin', '0.5'], ['sqrt', '81.0'], ['log', '2.0']
]);
cases('string', [
  ['length grapheme_length next_grapheme to_graphemes', '"e\\u{301}!"'],
  ['is_empty', '""'], ['eq', '"Cel", "cel"'], ['concat', '"Hello, ", "Cel!"'],
  ['contains find', '"build-report.cer", "report"'], ['starts_with', '"build-report.cer", "build"'],
  ['ends_with', '"build-report.cer", ".cer"'], ['slice', '"chapter-08", 8, 10'], ['repeat', '"ha", 3'],
  ['byte_at', '"Cel", 0'],
  ['join', 'parts, "/"', vector('parts', 'String', ['"docs"', '"guide"', '"intro"'])], ['to_bytes to_binary', '"café"'],
  ['from_bytes from_binary', '<<67, 101, 108>>'], ['trim', '"  hello  "'],
  ['lower_ascii upper_ascii', '"Cel Guide"'], ['casefold lowercase uppercase', '"Straße"'],
  ['split/2', '"red,green,blue", ","'], ['split/3', '"red,green,blue", ",", \'all\''],
  ['replace/3', '"task:open", "open", "done"'], ['replace/4', '"x,x", "x", "ok", \'all\''],
  ['lexemes', '"red, green;blue", separators', vector('separators', 'String', ['","', '" "', '";"'])],
  ['to_integer', '"42ms"'], ['to_float', '"3.25kg"']
]);
cases('unicode', [
  ['characters_to_nfc_binary', '"e\\u{301}"'], ['characters_to_nfd_binary', '"é"']
]);

const bytes = 'binary:from_utf8("Cel")';
const tags = 'binary:from_utf8("red,red,blue")';
const byteParts = vector('parts', 'Binary', ['<<67>>', '<<101>>', '<<108>>']);
const cpSetup = 'cp = binary:compile_pattern(binary:from_utf8("red"))?;';
cases('binary', [
  ['length first last to_utf8 hpack_huffman_encode', bytes], ['is_empty', '<<>>'], ['at', bytes + ', 1'],
  ['slice', bytes + ', 0, 2'], ['concat', '<<67>>, <<101, 108>>'],
  ['concat_parts', 'parts', byteParts], ['to_hex', bytes],
  ['from_hex', '"43656c"'], ['from_utf8', '"café"'],
  ['base64_encode base64url_encode', bytes], ['base64_decode base64url_decode', '"Q2Vs"'],
  ['find match matches', tags + ', binary:from_utf8("red")'],
  ['find_from', tags + ', binary:from_utf8("red"), 1'],
  ['read_i64', '<<255, 250>>, 0, 16, false'],
  ['compile_pattern', 'binary:from_utf8("red")'],
  ['compile_patterns', 'vec_from([binary:from_utf8("red"), binary:from_utf8("blue")])'],
  ['match_cp/2 find_cp matches_cp/2 split_cp split_all_cp', tags + ', cp', cpSetup],
  ['match_cp/4 matches_cp/4', tags + ', cp, 0, 7', cpSetup],
  ['replace_cp replace_all_cp', tags + ', cp, binary:from_utf8("green")', cpSetup],
  ['xor_mask4', bytes + ', 305419896'],
  ['hpack_huffman_decode', 'encoded', 'encoded = binary:hpack_huffman_encode(' + bytes + ')?;'],
  ['starts_with', bytes + ', <<67>>'], ['ends_with', bytes + ', <<108>>'],
  ['split split_all', tags + ', <<44>>'],
  ['replace replace_all', tags + ', binary:from_utf8("red"), binary:from_utf8("green")'],
  ['copy', '<<1, 2>>, 3'], ['part', bytes + ', 1, 2'],
  ['longest_common_prefix', 'binary:from_utf8("app.cer"), binary:from_utf8("apple.cer")'],
  ['longest_common_suffix', 'binary:from_utf8("app.cer"), binary:from_utf8("math.cer")'],
  ['integer_to_binary/1', '255'], ['integer_to_binary/2', '255, 16'],
  ['binary_to_integer/1', 'binary:from_utf8("255")'], ['binary_to_integer/2', 'binary:from_utf8("ff"), 16'],
  ['encode_unsigned/1', '258'], ['encode_unsigned/2', "258, 'little'"],
  ['decode_unsigned/1', '<<1, 2>>'], ['decode_unsigned/2', "<<2, 1>>, 'little'"]
]);
cases('base64', [
  ['encode encode_to_string encode_url', bytes], ['decode', 'binary:from_utf8("Q2Vs")'],
  ['decode_to_string decode_url', '"Q2Vs"']
]);
cases('hex', [
  ['encode', bytes], ['decode', '"43656c"'], ['concat', '<<67>>, <<101, 108>>'],
  ['concat_parts', 'parts', byteParts]
]);
const pattern = '"[0-9]+"';
cases('re', [
  ['compile', pattern], ['run/2 is_match find_all', '"task-12-retry-3", ' + pattern],
  ['run/3', '"task-12-retry-3", compiled, 0', 'compiled = re:compile("task-([0-9]+)")?;'],
  ['replace replace_all', '"task-12-retry-3", "[0-9]+", "#"'], ['split', '"red, green; blue", "[,;] *"']
]);
cases('filename', [
  ['is_sep', '47'], ['is_drive_root_prefix', 'binary:from_utf8("C:/"), 3'],
  ['is_drive_root_str', '"C:/docs", 7'], ['is_abs_str', '"/docs/guide"'],
  ['trim_trailing_seps', '"docs/guide/"'], ['join', '"docs", "guide/intro.cer"'],
  ['join_list', 'parts', vector('parts', 'String', ['"docs"', '"guide"', '"intro.cer"'])],
  ['basename dirname extension rootname split pathtype', '"docs/guide/intro.cer"'],
  ['absname', '"intro.cer"']
]);
cases('calendar', [
  ['is_leap_year', '2024'], ['last_day_of_the_month', '2024, 2'],
  ['valid_date date_to_gregorian_days day_of_the_week', '2024, 2, 29'],
  ['gregorian_days_to_date', 'calendar:date_to_gregorian_days(2024, 2, 29)'],
  ['time_to_seconds', '1, 2, 3'], ['seconds_to_time', '3723'],
  ['datetime_to_gregorian_seconds datetime_to_unix_seconds rfc3339_format', '2024, 2, 29, 12, 30, 0'],
  ['gregorian_seconds_to_datetime', 'calendar:datetime_to_gregorian_seconds(2024, 2, 29, 12, 30, 0)'],
  ['unix_seconds_to_datetime unix_seconds_to_rfc3339', '1709209800'],
  ['digit_str pad2', '7'], ['pad4', '42'], ['rfc3339_to_system_time/1', '"2024-02-29T12:30:00Z"'],
  ['rfc3339_to_system_time/2', '"2024-02-29T12:30:00Z", \'millisecond\''],
  ['system_time_to_rfc3339', "1709209800000, 'millisecond'"]
]);
cases('uri_string', [
  ['is_unreserved', '65'], ['hex_byte', '15'], ['from_hex_byte', '70'],
  ['percent_encode', '"learn Cel"'], ['percent_decode', '"learn%20Cel"'],
  ['parse', '"https://example.org/guide?lang=en#start"'],
  ['recompose', 'uri_string:parse("https://example.org/guide?lang=en#start")'],
  ['compose_query', 'params', vector('params', '{String, String}', ['{"lang", "en"}', '{"q", "hello world"}'])],
  ['dissect_query', '"lang=en&q=hello%20world"'], ['normalize', '"HTTPS://Example.org/guide/../learn"'],
  ['resolve', '"../learn", "https://example.org/docs/guide/"']
]);

const jsonObject = 'json:object(#{"name" => json:str("Cel"), "lessons" => json:uint(11)})';
const jsonItems = vector('items', 'Json', ['json:str("learn")', 'json:str("build")']);
cases('json', [
  ['parse', '"{\\"lessons\\":11}"'], ['stringify keys', jsonObject], ['null', ''],
  ['bool', 'true'], ['int', '-5'], ['uint', '11'], ['str', '"Cel"'],
  ['array', 'items', jsonItems], ['object', '#{"name" => json:str("Cel")}'],
  ['get', jsonObject + ', "lessons"'], ['at', 'json:array(items), 1', jsonItems], ['as_str', 'json:str("ready")'],
  ['as_i64', 'json:int(-5)'], ['as_u64', 'json:uint(42)'], ['as_bool', 'json:bool(true)'],
  ['is_null', 'json:null()'], ['size', 'json:array(items)', jsonItems], ['float64', '2.5'], ['as_f64', 'json:float64(2.5)?']
]);
const config = 'config:parse("port=8080\\nenabled=true\\nname=guide")?';
cases('config', [
  ['parse', '"port=8080\\nenabled=true"'], ['merge', config + ', config:parse("port=8081")?'],
  ['get required', config + ', "name"'], ['string', config + ', "name", "unknown"'],
  ['integer', config + ', "port", 3000'], ['boolean', config + ', "enabled", false'],
  ['keys', config], ['set', config + ', "name", "course"']
]);
cases('bigint', [
  ['from_u64', '12345'], ['parse', '"1234567890123456789012345"'],
  ['parse_bytes', 'binary:from_utf8("12345678901234567890")'],
  ['format', 'bigint:parse("1234567890123456789012345")?'],
  ['format_scaled', 'bigint:from_u64(1995), 2'],
  ['compare add subtract multiply divmod', 'bigint:from_u64(125), bigint:from_u64(7)'],
  ['shift_decimal', 'bigint:from_u64(125), 3']
]);
const price = 'decimal:parse("19.95")?';
cases('decimal', [
  ['parse', '"19.95"'], ['format', price], ['add subtract compare', price + ', decimal:parse("4.50")?'],
  ['multiply', price + ', decimal:parse("3")?'], ['divide', price + ', decimal:parse("2")?, 2'],
  ['round', 'decimal:parse("2.345")?, 2']
]);
const data = 'binary:from_utf8("Cel Cel Cel")';
cases('zlib', [
  ['compress gzip zip crc32 adler32', data], ['uncompress', 'zlib:compress(' + data + ')?'],
  ['gunzip', 'zlib:gzip(' + data + ')?'], ['unzip', 'zlib:zip(' + data + ')?']
]);
const files = vector('files', '{String, Binary}', ['{"intro.txt", binary:from_utf8("Hello, Cel!")}', '{"empty.bin", <<>>}']);
const archiveSetup = files + '\narchive = zip:create(files)?;';
cases('zip', [
  ['create zip', 'files', files], ['extract unzip list_dir table entry_names', 'archive', archiveSetup],
  ['contains extract_file extract_text', 'archive, "intro.txt"', archiveSetup]
]);

const values = 'vec_from([3, 1, 3, 2])';
const range = 'lists:seq(1, 4)';
const first = 'vec_from([1, 2, 3])';
const second = 'vec_from([2, 3, 4])';
const pairs = vector('prices', '{String, i64}', ['{"tea", 2}', '{"pear", 3}', '{"tea", 1}']);
const increment = 'fn (n: i64): i64 -> n + 1 end';
const double = 'fn (n: i64): i64 -> n * 2 end';
const even = 'fn (n: i64): bool -> n % 2 == 0 end';
const sum = 'fn (total: i64, n: i64): i64 -> total + n end';
cases('lists', [
  ['reverse last droplast max min sort/1 usort uniq uniq_hash enumerate sum length', values],
  ['append zip', first + ', ' + second], ['concat', 'groups', vector('groups', 'Vec<i64>', [first, second])],
  ['member delete', values + ', 3'], ['nth nthtail split', values + ', 2'],
  ['sublist', values + ', 2, 2'], ['duplicate', '3, 7'], ['seq', '2, 5'], ['seq_step', '2, 10, 2'],
  ['unzip', 'lists:zip(' + first + ', ' + second + ')'], ['join', values + ', 0'],
  ['prefix', range + ', vec_from([1, 2])'], ['suffix', range + ', vec_from([3, 4])'],
  ['keyfind keymember keydelete', 'prices, "tea"', pairs], ['keyreplace', 'prices, "tea", {"tea", 8}', pairs],
  ['keysort_first keysort_second', 'vec_from([{3, 8}, {1, 4}, {2, 6}])', '', 'Vec<{i64, i64}>'],
  ['keysort_first_result keysort_second_result keysort_invalid_pos', 'vec_from([{3, 8}, {1, 4}, {2, 6}])', '', 'Result<Vec<{i64, i64}>, String>'],
  ['keysort', 'vec_from([{3, 8}, {1, 4}, {2, 6}]), 1', '', 'Result<Vec<{i64, i64}>, String>'],
  ['map', range + ', ' + double],
  ['filter any all partition search', range + ', ' + even],
  ['takewhile dropwhile', range + ', fn (n: i64): bool -> n < 3 end'],
  ['foldl foldr', range + ', 0, ' + sum],
  ['sort/2', values + ', fn (a: i64, b: i64): bool -> a > b end'],
  ['foreach', range + ', fn (n: i64): void -> io:println_i64(n) end'],
  ['flatmap', range + ', fn (n: i64): Vec<i64> -> vec_from([n, -n]) end'],
  ['filtermap', range + ', fn (n: i64): Option<i64> -> if n % 2 == 0 -> Some(n); _ -> None end end']
]);
cases('proplists', [
  ['get_value/3', 'prices, "tea", 0', pairs],
  ['lookup lookup_all get_all_values is_defined delete get_value/2', 'prices, "tea"', pairs],
  ['get_keys get_keys_hash to_map', 'prices', pairs]
]);
const prices = '#{"tea" => 2, "pear" => 3}';
cases('maps', [
  ['new', ''], ['size keys values to_list iterator', prices],
  ['get_or', prices + ', "apple", 0'], ['fetch', prices + ', "tea"'],
  ['from_list', 'prices', pairs], ['merge', prices + ', #{"tea" => 4}'],
  ['with without', prices + ', keys', vector('keys', 'String', ['"tea"'])],
  ['update', prices + ', "tea", 4'],
  ['update_with/3', prices + ', "tea", ' + increment], ['update_with/4', prices + ', "apple", ' + increment + ', 1'],
  ['map', prices + ', fn (key: String, price: i64): i64 -> price * 2 end'],
  ['filter', prices + ', fn (key: String, price: i64): bool -> price > 2 end'],
  ['fold', prices + ', 0, fn (total: i64, key: String, price: i64): i64 -> total + price end'],
  ['merge_with', prices + ', #{"tea" => 1}, fn (key: String, left: i64, right: i64): i64 -> left + right end'],
  ['next', 'maps:iterator(' + prices + ')']
]);
const queue = 'queue:from_list(' + first + ')';
cases('queue', [
  ['new', ''], ['size is_empty pop out out_r peek peek_r reverse to_list', queue],
  ['push in_back in_r', queue + ', 4'],
  ['from_list', first], ['join', queue + ', queue:from_list(' + second + ')'],
  ['member split', queue + ', 2'], ['fold', queue + ', 0, ' + sum]
]);
const stackSetup = 'empty: stack::Stack<i64> = stack:new();\nstacked = stack:push(empty, 12);';
cases('stack', [
  ['new', ''], ['size is_empty peek to_list pop', 'stacked', stackSetup], ['push', 'stacked, 24', stackSetup]
]);
const setSetup = 'empty: set::Set<i64> = set:new();\nitems = set:insert(empty, 2);';
cases('set', [
  ['new', ''], ['size', 'items', setSetup], ['contains remove', 'items, 2', setSetup], ['insert', 'items, 4', setSetup]
]);
for (const mod of ['sets', 'ordsets']) {
  const items = mod === 'sets' ? 'sets:from_list(' + first + ')' : first;
  const other = mod === 'sets' ? 'sets:from_list(' + second + ')' : second;
  cases(mod, [
    ['new', ''], ['is_empty size to_list', items], ['from_list', values],
    ['is_element del_element', items + ', 2'], ['add_element', items + ', 4'],
    ['union intersection subtract is_subset is_disjoint', items + ', ' + other],
    ['fold', items + ', 0, ' + sum], ['filter', items + ', ' + even]
  ]);
}
const some = 'value: Option<i64> = Some(3);';
const none = 'value: Option<i64> = None;';
cases('option', [
  ['is_some', 'value', some], ['is_none', 'value', none], ['unwrap_or', 'value, 7', none],
  ['or_else', 'value, Some(7)', none], ['map', double + ', value', some],
  ['and_then', 'fn (n: i64): Option<i64> -> Some(n * 2) end, value', some]
]);
const success = 'value: Result<i64, String> = Ok(7);';
const error = 'value: Result<i64, String> = Err("missing price");';
cases('result', [
  ['is_ok ok', 'value', success], ['is_err err', 'value', error], ['unwrap_or', 'value, 0', error],
  ['map', double + ', value', success], ['map_err', 'fn (reason: String): String -> string:concat("cart: ", reason) end, value', error],
  ['and_then', 'fn (n: i64): Result<i64, String> -> Ok(n * 2) end, value', success]
]);
const linked = 'items: list::List<i64> = [1, 2, 3];';
const linkedPairs = 'pair_list: list::List<{String, i64}> = [{"tea", 2}, {"pear", 3}];';
cases('list', [
  ['new', ''], ['cons', '0, items', linked], ['uncons to_vec length', 'items', linked], ['from_vec', first],
  ['keyfind keydelete', 'pair_list, "tea"', linkedPairs],
  ['keyreplace', 'pair_list, "tea", 8', linkedPairs],
  ['foldl foldr', 'items, 0, ' + sum, linked], ['map', 'items, ' + double, linked], ['filter', 'items, ' + even, linked]
]);
const emptyTree = 'leaf: tree::Tree<i64> = tree:new();';
const rootSetup = emptyTree + '\nroot = tree:node(7, clone(leaf), leaf)?;';
cases('tree', [
  ['new', ''], ['node', '7, clone(leaf), leaf', emptyTree], ['split size to_list', 'root', rootSetup],
  ['fold', 'root, 0, ' + sum, rootSetup]
]);
const treeSetup = 'empty: gb_trees::Tree<i64, String> = gb_trees:empty();\nitems = gb_trees:enter(empty, 2, "tea");';
cases('gb_trees', [
  ['empty', ''], ['is_empty size iterator to_list keys values', 'items', treeSetup],
  ['lookup delete delete_any', 'items, 2', treeSetup],
  ['enter', 'items, 3, "pear"', treeSetup],
  ['update', 'items, 2, "green"', treeSetup],
  ['next', 'gb_trees:iterator(items)', treeSetup]
]);

const packedTerms = 'term:push(term:empty_list(), term:int(42))?';
const tupleTerm = 'term:tuple_push(term:empty_tuple(), term:str("Cel"))?';
const encoded = 'term:term_to_binary(term:str("Cel"))?';
cases('term', [
  ['nil empty_list empty_tuple empty_map', ''], ['bool', 'true'], ['int', '-7'], ['uint', '42'],
  ['float f32', '1.5'], ['atom', "'ready'"], ['str', '"Cel"'], ['bin', bytes], ['char', "c'λ'"],
  ['eq', 'term:int(42), term:int(42)'],
  ['box_term', 'term:str("Cel")'], ['unbox_term', 'term:box_term(term:int(42))?'],
  ['push', 'term:empty_list(), term:int(42)'], ['tuple_push', 'term:empty_tuple(), term:str("Cel")'],
  ['at', packedTerms + ', 0'], ['size', packedTerms], ['put', "term:empty_map(), 'count', term:int(3)"],
  ['get', "term:put(term:empty_map(), 'count', term:int(3))?, 'count'"],
  ['tag', 'term:int(42)'], ['is_nil', 'term:nil()'], ['as_bool', 'term:bool(true)'],
  ['as_int', 'term:int(-7)'], ['as_uint', 'term:uint(42)'], ['as_float', 'term:float(1.5)'],
  ['as_atom', "term:atom('ready')"], ['as_str', 'term:str("Cel")'], ['as_bin', 'term:bin(' + bytes + ')'],
  ['as_f32', 'term:f32(1.5)'], ['as_char', "term:char(c'λ')"],
  ['term_to_binary', 'term:str("Cel")'], ['binary_to_term', encoded],
  ['binary_to_term_with_atoms', "term:term_to_binary(term:atom('ready'))?, vec_from(['ready'])"],
  ['tuple_to_list', tupleTerm], ['list_to_tuple', packedTerms], ['atom_to_binary', "'ready'"],
  ['binary_to_existing_atom', "term:atom_to_binary('ready')"],
  ['iolist_size iolist_to_binary', 'term:push(term:empty_list(), term:bin(' + bytes + '))?']
]);
for (const kind of ['i8', 'u8', 'i16', 'u16', 'i32', 'u32', 'i128', 'u128']) {
  add('term', kind, '42');
  add('term', 'as_' + kind, 'term:' + kind + '(42)');
}
cases('rand', [
  ['seed', '42'], ['next_u64', 'rand:seed(42)'], ['uniform_n', '6, rand:seed(42)'],
  ['uniform_range', '10, 20, rand:seed(42)'], ['chance', '25, rand:seed(42)'],
  ['shuffle pick', first + ', rand:seed(42)']
]);
cases('io_lib', [
  ['format/1', '"Ready~n"'], ['format/2', '"~s has ~B lessons", ["Cel", 11]']
]);
cases('cel', [
  ['atom_to_string', "'ready'"],
  ['string_to_atom string_to_existing_atom', '"ok"'],
  ['atom_count schedulers', ''],
  ['integer_to_string abs', '-42'],
  ['u64_to_string', '42'],
  ['float_to_string', '3.5'],
  ['bool_to_string', 'true'],
  ['string_to_integer', '"42"'],
  ['string_to_float', '"3.5"'],
  ['max min', '8, 13'],
  ['hd tl length reverse', first],
  ['append', first + ', ' + second],
  ['member', first + ', 2']
]);
cases('vec', [
  ['first last dedup dedup_hash enumerate', values],
  ['get take drop', first + ', 2'],
  ['contains index_of', values + ', 3'],
  ['slice', values + ', 1, 3'],
  ['repeat', '7, 3'],
  ['concat zip', first + ', ' + second],
  ['flatten', 'groups', vector('groups', 'Vec<i64>', [first, second])],
  ['map', range + ', ' + double],
  ['filter find any all', range + ', ' + even],
  ['fold', range + ', 0, ' + sum]
]);
cases('csv', [
  ['parse_line', '"cel,\\"fast, typed\\",100"'],
  ['parse', '"name,port\\ngateway,8080\\n"'],
  ['stringify_row', 'vec_from(["cel", "fast, typed", "100"])'],
  ['stringify', 'vec_from([vec_from(["name", "port"]), vec_from(["gateway", "8080"])])']
]);
const flatDoc = '#{"server.host" => "127.0.0.1", "server.port" => "8080"}';
cases('toml', [
  ['parse', '"[server]\\nhost = \\"127.0.0.1\\"\\nport = 8080\\n"'],
  ['get', flatDoc + ', "server.port"'],
  ['stringify', flatDoc]
]);
cases('yaml', [
  ['parse_flat', '"server:\\n  host: 127.0.0.1\\n  port: 8080\\n"'],
  ['stringify_flat', flatDoc]
]);
cases('xml', [
  ['escape', '"<tag attr=\\"a&b\\">"'],
  ['unescape', '"&lt;tag&gt;Cel &amp; OTP&lt;/tag&gt;"'],
  ['element', '"title", "Cel & OTP"'],
  ['element_with_attrs', '"node", vec_from([{"id", "n1"}, {"role", "core"}]), "ready"'],
  ['extract_tag', '"<app><title>Cel &amp; OTP</title></app>", "title"']
]);
const tplVars = '#{"name" => "Cel", "version" => "1.0"}';
cases('template', [
  ['render render_strict', '"Hello {{name}} v{{version}}!", ' + tplVars]
]);

// The fixtures above use integer sequence elements and string keys with integer
// values. Specialize the signature's type variables and qualify module types
// so the result displayed to readers keeps the original API's shape.
const typeArguments = {
  T: 'i64', U: 'i64', A: 'i64', B: 'i64', K: 'String', V: 'i64', E: 'String', F: 'String'
};
const namedTypes = {
  bigint: ['BigInt'], binary: ['Cp'], decimal: ['Decimal'], gb_trees: ['Tree', 'Iterator'],
  list: ['List', 'Link'], maps: ['Iterator'], queue: ['Queue'], rand: ['State'],
  re: ['Pattern'], set: ['Set'], sets: ['Set'], stack: ['Stack'], term: ['Term'], tree: ['Tree', 'Branch']
};

function block(type, lines) {
  return 'main(): ' + type + ' ->\n' + lines.map(line => '    ' + line).join(',\n') + '.\n';
}

export function pureExample(moduleName, key, signature) {
  const functionKey = key.startsWith(moduleName + ':') ? key.slice(moduleName.length + 1) : key;
  const match = /^(\w+)\/\d+$/.exec(functionKey);
  if (!match) return undefined;
  const name = match[1];
  const recipe = recipes.get(moduleName + ':' + functionKey) ?? recipes.get(moduleName + ':' + name);
  if (!recipe) return undefined;
  const result = /\)\s*:\s*(.+)$/.exec(signature);
  if (!result) return undefined;
  const variables = moduleName === 'gb_trees' ? { ...typeArguments, K: 'i64', V: 'String' } : typeArguments;
  let type = recipe.returnType ?? result[1].replace(/\b\w+\b/g, word => {
    if (namedTypes[moduleName]?.includes(word)) return moduleName + '::' + word;
    return variables[word] ?? word;
  });
  const call = moduleName + ':' + name + '(' + recipe.args + ')';
  const propagates = /\)\?/.test(recipe.setup + recipe.args);
  let expr = call;
  if (propagates && !type.startsWith('Result<')) {
    type = 'Result<' + type + ', String>';
    expr = 'Ok(' + call + ')';
  }
  if (!recipe.setup) {
    const source = 'main(): ' + type + ' ->\n    ' + expr + '.\n';
    if (key === 'filename:absname/1') {
      return { source, execution: 'local', note: {
          zh: '运行 cel run main.cer，查看本机解析出的绝对路径。', en: 'Run cel run main.cer locally to see the resolved absolute path.'
      } };
    }
    return { source, execution: 'online' };
  }
  const setupSteps = recipe.setup.split('\n').map(line => line.trim().replace(/;$/, '')).filter(Boolean);
  const source = block(type, [...setupSteps, expr]);
  if (moduleName === 'result' && name === 'map_err') {
    return { source, execution: 'online', note: {
      zh: '输入是一个业务错误。运行后，Err 中的消息会带上 cart 前缀。',
      en: 'The input is an error value. After the run its Err message includes the cart prefix.'
    } };
  }
  return { source, execution: 'online' };
}
