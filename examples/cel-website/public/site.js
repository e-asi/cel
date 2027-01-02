"use strict";
(function () {
    "use strict";
    const collections = {
        guides: {
            title: ["开发指南", "Development guides"], icon: ">_",
            intro: ["从工程与命令行开始，查阅构建、运行和维护 Cel 应用的操作手册。", "Follow the practical guides to create a project, use the CLI, and run and maintain a Cel application."]
        },
        design: {
            title: ["语言设计与原理", "Language design"], icon: "⇄",
            intro: ["了解类型、所有权和消息的语义，跟踪程序从源码到 Actor 回合的执行过程。", "Explore the semantics of types, ownership, and messages. Trace a program from source to a running actor turn."]
        },
        performance: {
            title: ["性能与测量", "Performance and measurement"], icon: "∿",
            intro: ["按工作负载阅读基准、运行条件与优化取舍，查找复测方法和原始数据。", "Read benchmarks alongside their workloads, execution conditions, and trade-offs, with methods and data for reproducing the measurements."]
        }
    };
    const groups = ["guides", "design", "performance"];
    const documents = new Map();
    const articleIndexes = new Map();
    const apiHelpRequests = new Map();
    let navigationVersion = 0;
    const repo = "https://github.com/e-asi/cel";
    const shell = document.getElementById("site-shell");
    const page = document.getElementById("page");
    const header = document.getElementById("site-header");
    const footer = document.getElementById("site-footer");
    const nav = [
        ["start", "快速开始", "Get started"],
        ["learn", "趣学指南", "Learn"],
        ["docs", "文档中心", "Docs"],
        ["stdlib", "标准库", "Library"],
        ["examples", "示例", "Examples"]
    ];
    const topics = [
        ["syntax", "函数与类型", "Functions and types"],
        ["matching", "模式匹配", "Pattern matching"],
        ["actors", "Actor 与消息", "Actors and messages"],
        ["modules", "模块与标准库", "Modules and the library"],
        ["tools", "编译与交付", "Build and distribution"]
    ];
    const headPatterns = {
        map: {
            title: ["Map · 按键匹配库存", "Map · Match stock by key"],
            file: "stock.cer", pattern: '#{"stock" := n}',
            summary: ["用 => 构造 Map，用 := 在函数头匹配已存在的键。第一条子句只接受库存为 0 的记录，第二条把库存绑定到 n。记录可以带有额外的键。", "Build a map with => and match an existing key with :=. The first clause requires zero stock. The second binds the stock count to n. Extra keys are allowed."],
            exercise: ['默认返回 “in stock: 3”。把库存从 3 改成 0 得到 “sold out”。只保留 "aisle" 键则进入兜底子句，得到 “unknown”。', 'The result is “in stock: 3”. Change the stock to 0 for “sold out”. Keep only the "aisle" key to reach the fallback and get “unknown”.'],
            expected: "\"in stock: 3\"",
            source: `stock(#{"stock" := 0}: Map<String, i64>): String ->
    "sold out";
stock(#{"stock" := n}: Map<String, i64>): String ->
    io_lib:format("in stock: ~B", [n]);
stock(_: Map<String, i64>): String -> "unknown".

main(): String -> stock(#{"stock" => 3, "aisle" => 2}).`
        },
        list: {
            title: ["List · 拆出表头与表尾", "List · Split the head and tail"],
            file: "list_sum.cer", pattern: "[head | tail]",
            summary: ["[] 匹配空链表。[head | tail] 匹配非空链表，把第一个数绑定到 head，剩余的链表绑定到 tail。每次递归都少处理一个元素，直到遇到 []。", "[] matches an empty list. [head | tail] matches a nonempty list, binding the first number to head and the remaining list to tail. Each recursive call consumes one element until [] supplies the base case."],
            exercise: ["[4, 5, 6] 返回 15。把输入改为 [8]，观察最后一步是 8 + 0。再试 []，函数直接返回 0。", "[4, 5, 6] returns 15. Try [8] and trace the last step, 8 + 0. With [], the function returns 0 immediately."],
            expected: "15",
            source: `import std.list.

list_sum([]: List<i64>): i64 -> 0;
list_sum([head | tail]: List<i64>): i64 ->
    head + list_sum(tail).

main(): i64 -> list_sum([4, 5, 6]).`
        },
        struct: {
            title: ["结构体 · 按字段识别坐标", "Struct · Match coordinates by field"],
            file: "point.cer", pattern: "Point { x: 0 }",
            summary: ["结构体按字段名匹配。原点同时满足 x 为 0 和 y 为 0，所以先检查两个字段。后面的子句各检查一个字段，省略的字段可以取任意值。", "Struct patterns select fields by name. The origin has both x and y equal to zero, so match both fields first. The following clauses each test one field and accept any value for the omitted field."],
            exercise: ["点 (0, 7) 得到 “y-axis”。把 y 改为 0，第一条子句返回 “origin”。两个坐标都改成非零值，结果为 “off-axis”。", "The point (0, 7) gives “y-axis”. Set y to 0 and the first clause returns “origin”. Set both coordinates to nonzero values for “off-axis”."],
            expected: "\"y-axis\"",
            source: `struct Point { x: i64, y: i64 }

axis(Point { x: 0, y: 0 }: Point): String -> "origin";
axis(Point { x: 0 }: Point): String -> "y-axis";
axis(Point { y: 0 }: Point): String -> "x-axis";
axis(_: Point): String -> "off-axis".

main(): String -> axis(Point { x: 0, y: 7 }).`
        },
        tuple: {
            title: ["元组 · 按消息标签分派", "Tuple · Dispatch on a message tag"],
            file: "retry_delay.cer", pattern: "{'retry', n}",
            summary: ["元组按位置匹配。第一项的原子标签决定消息种类，第二项可以绑定为 n，也可以用 _ 忽略。when 守卫检查已绑定的 n，条件不成立就尝试下一条子句。", "Tuple patterns match by position. An atom in the first slot identifies the message. Bind the second slot to n or ignore it with _. The when guard tests the bound n. If the guard fails, matching continues with the next clause."],
            exercise: ["{'retry', 3} 返回 300 毫秒。改用 {'done', 3} 得到 0。试试 {'retry', 0}，标签虽然匹配，但守卫未通过，最终返回表示输入无效的 -1。", "{'retry', 3} returns a delay of 300 ms. Try {'done', 3} to get 0. With {'retry', 0}, the tag matches but the guard fails, so the fallback returns -1 for invalid input."],
            expected: "300",
            source: `delay({'retry', n}: {atom, i64}): i64 when n > 0 -> n * 100;
delay({'done', _}: {atom, i64}): i64 -> 0;
delay(_: {atom, i64}): i64 -> -1.

main(): i64 -> delay({'retry', 3}).`
        }
    };
    const exampleTopics = [
        {
            id: "expressions", title: ["表达式与管道", "Expressions and pipelines"],
            entries: {
                pipeline: {
                    title: ["管道 · 把标题转成网址片段", "Pipelines · Turn a title into a URL slug"], file: "title_slug.cer",
                    summary: ["每个 |> 都把左边的结果传给右边函数的第一个参数。标题依次去掉首尾空白、转成小写，再用连字符替换空格。把连字符换成下划线再运行。",
                        "Each |> passes its result as the first argument of the next call. Trim the title, lowercase it, then replace spaces with hyphens. Try underscores instead."],
                    source: `main(): String ->
    "  Cel Release Notes  "
    |> string:trim()
    |> string:lower_ascii()
    |> string:replace(" ", "-", 'all').`,
                    expected: '"cel-release-notes"'
                },
                interpolation: {
                    title: ["字符串插值 · 拼出服务标签", "String interpolation · Build a service label"],
                    file: "service_label.cer",
                    summary: ["region 和 service 绑定到两个字符串。插值把它们嵌进同一个标签。把 eu 改成 ap，结果是 ap/orders。",
                        "Bind region and service to strings, then interpolate them into one label. Change eu to ap to get ap/orders."],
                    source: `main(): String ->
    region = "eu",
    service = "orders",
    "\${region}/\${service}".`,
                    expected: "\"eu/orders\""
                },
                expressionBlock: {
                    title: ["用表达式块算出折后小计", "Calculate a discounted subtotal in an expression block"],
                    file: "invoice_block.cer",
                    summary: ["括号内先算三件商品的小计，再减去折扣。最后一个表达式的值与运费相加。将折扣从 4 改为 0，总额变为 41。",
                        "The block computes the subtotal for three items and subtracts the discount. Its last expression supplies the amount to add to shipping. Change the discount from 4 to 0 to get 41."],
                    source: `main(): i64 ->
    shipping = 5,
    shipping + (
        subtotal = 3 * 12,
        discount = 4,
        subtotal - discount
    ).`,
                    expected: "37"
                },
                loopValues: {
                    title: ["用 while 装满整箱", "Pack full boxes with a while loop"],
                    file: "pack_boxes.cer",
                    summary: ["每箱装 5 件。每装满一箱，就减去 5 件并增加箱数，最后返回箱数和余量。把起始数量从 17 改成 20，结果是 {4, 0}。",
                        "Each full box holds five items. Subtract five and count a box on every iteration, then return the box count and the leftovers. Start with 20 instead of 17 to get {4, 0}."],
                    source: `main(): {i64, i64} ->
    remaining = 17,
    boxes = 0,
    while remaining >= 5 {
        remaining -= 5,
        boxes += 1
    },
    {boxes, remaining}.`,
                    expected: "{3, 2}"
                }
            }
        },
        {
            id: "comprehensions", title: ["集合与推导式", "Collections and comprehensions"],
            entries: {
                listComprehension: {
                    title: ["列表推导 · 算出迟到多久", "List comprehension · Find late arrivals"], file: "late_arrivals.cer",
                    summary: ["t <- arrivals 逐个取出到达时刻。只保留晚于截止时间的记录，把迟到的分钟数收进一个 Vec。把 > 换成 >=，准点的记录也会出现在结果里，延迟为 0。",
                        "Take each arrival time with t <- arrivals, keep the late ones and collect their delays in minutes into a Vec. Change > to >= to include the on-time arrival."],
                    source: `main(): Vec<i64> ->
    deadline = 100,
    arrivals = [94, 100, 104, 112],
    [t - deadline || t <- arrivals, t > deadline].`,
                    expected: "[4, 12]"
                },
                mapComprehension: {
                    title: ["Map 推导 · 生成补货清单", "Map comprehension · Build a restock list"], file: "restock.cer",
                    summary: ["用 := 读出商品与库存，用 => 把商品和缺货数量写入新 Map。把目标库存从 5 改成 2，看看还要补哪种商品。",
                        "Read each item and its stock level with :=. Use => to put the item and its shortfall in a new map. Lower the target from 5 to 2 and see which item still needs restocking."],
                    source: `main(): Map<atom, i64> ->
    target = 5,
    stock = #{'tea' => 2, 'coffee' => 8, 'milk' => 0},
    #{item => target - n
      || item := n <- stock, n < target}.`,
                    expected: "#{'tea' => 3, 'milk' => 5}"
                },
                binaryComprehension: {
                    title: ["二进制推导 · 取出标签上的数字", "Binary comprehensions · Extract digits from a label"], file: "label_digits.cer",
                    summary: ["<<b>> 逐字节读取标签，48 到 57 是 ASCII 数字的范围。把 rack-17B 改成 A03-B5，观察前导零如何保留下来。",
                        "<<b>> reads the label byte by byte. ASCII digits range from 48 to 57. Change rack-17B to A03-B5 and see how the zero is preserved."],
                    source: `main(): Result<String, String> ->
    raw = string:to_binary("rack-17B"),
    digits = <<b || <<b>> <= raw, b >= 48, b <= 57>>,
    string:from_binary(digits).`,
                    expected: "Ok(\"17\")"
                },
                sums: {
                    title: ["序列求和", "Summing a sequence"], file: "sequence.cer",
                    summary: ["用 lists 模块生成一段连续整数，再求和。把上界从 5 改成 10。", "Build a sequence of consecutive integers with the lists module, then add them up. Change the upper bound from 5 to 10."],
                    expected: "15",
                    source: "main(): i64 ->\n    numbers = lists:seq(1, 5),\n    lists:sum(numbers)."
                }
            }
        },
        {
            id: "patterns", title: ["元组与模式匹配", "Tuples and pattern matching"],
            entries: {
                tupleValues: {
                    title: ["元组 · 拆出小时和分钟", "Tuples · Split minutes into hours and minutes"], file: "tuple_minutes.cer",
                    summary: ["split_minutes 返回一对数值，{hours, minutes} 按位置取出它们。把 135 改成 59，观察不足一小时的结果。",
                        "split_minutes returns a pair. The pattern {hours, minutes} binds both values by position. Change 135 to 59 to see a duration under one hour."],
                    source: `split_minutes(total: u64): {u64, u64} ->
    {total / 60, total % 60}.

main(): String ->
    {hours, minutes} = split_minutes(135),
    io_lib:format("~Bh ~Bm", [hours, minutes]).`,
                    expected: "\"2h 15m\""
                },
                matching: {
                    title: ["匹配任务状态", "Matching task states"], file: "status.cer",
                    summary: ["用 case 为不同输入选择结果。修改传入的布尔值，观察状态文字。", "Choose a result with case. Change the boolean argument to see how the status changes."],
                    expected: "\"pending\"",
                    source: 'status(done: bool): String ->\n    case done of\n        true -> "complete";\n        false -> "pending"\n    end.\n\nmain(): String -> status(false).'
                },
                tuple: headPatterns.tuple,
                map: headPatterns.map,
                list: headPatterns.list,
                struct: headPatterns.struct,
                rangeMatch: {
                    title: ["用整数区间判断电量", "Classify battery levels with range patterns"],
                    file: "battery_band.cer",
                    summary: ["0..=15 包含 15，16..80 到 79 为止，80..=100 包含 100。把输入从 79 改成 80，结果从 normal 变为 high。",
                        "0..=15 includes 15, 16..80 ends at 79, and 80..=100 includes 100. Change the input from 79 to 80 to move from normal to high."],
                    source: `level(percent: i64): String ->
    case percent of
        0..=15 -> "low";
        16..80 -> "normal";
        80..=100 -> "high";
        _ -> "out of range"
    end.

main(): String -> level(79).`,
                    expected: "\"normal\""
                }
            }
        },
        {
            id: "functions", title: ["函数与类型", "Functions and types"],
            entries: {
                deadline: {
                    title: ["到期时间", "Deadlines"], file: "deadline.cer",
                    summary: ["声明两个带类型的参数，让函数的最后一个表达式成为返回值。把延迟改成 500，比较结果。", "Declare two typed parameters. The last expression is the return value. Change the delay to 500 and compare the result."],
                    expected: "1250",
                    source: "deadline(now: u64, delay: u64): u64 ->\n    now + delay.\n\nmain(): u64 ->\n    deadline(1000, 250)."
                },
                deadlineBlock: {
                    title: ["用多子句匹配零延迟", "Match zero delay with multiple clauses"], file: "deadline_block.cer",
                    summary: ["多条同名子句用分号分隔、句点收尾：第一条直接匹配 0 延迟，第二条计算到期时间。把延迟改成 500，再运行一次。", "Separate clauses with a semicolon and end the function with a period: the first clause matches zero delay and the second adds the offset. Change the delay to 500 and run it again."],
                    expected: "1250",
                    source: "deadline(now: u64, 0: u64): u64 -> now;\ndeadline(now: u64, delay: u64): u64 ->\n    due = now + delay,\n    due.\n\nmain(): u64 ->\n    deadline(1000, 250)."
                },
                namedDefaults: {
                    title: ["命名参数与默认值 · 比较两份报价", "Named and default arguments · Compare two quotes"], file: "seat_quote.cer",
                    summary: ["第一份报价使用默认单价和手续费，第二份用命名参数免去手续费。把默认单价从 12 改成 10，比较两份报价。",
                        "The first quote uses the default price and fee. The second passes a named argument to waive the fee. Change the default price from 12 to 10 and compare the quotes."],
                    source: `quote(seats: u64, price: u64 = 12, fee: u64 = 3): u64 ->
    seats * price + fee.

main(): {u64, u64} ->
    {quote(2), quote(fee => 0, seats => 2)}.`,
                    expected: "{27, 24}"
                },
                genericFunction: {
                    title: ["泛型函数 · 给空列表选个默认值", "Generic functions · Pick a default for an empty list"], file: "first_or.cer",
                    summary: ["first_or<T> 要求列表元素、备用值和返回值使用同一类型 T。两次调用分别选出地区名和重试次数。把空列表改成 [1, 2]，重试次数就取首项 1。",
                        "In first_or<T>, the list elements, fallback, and return value all have type T. Use it for both a region name and a retry count. Replace the empty list with [1, 2] to take the first count, 1."],
                    source: `import std.list.

first_or<T>(items: List<T>, fallback: T): T ->
    case items of
        [first | _] -> first;
        [] -> fallback
    end.

main(): {String, i64} ->
    region = first_or(["east", "west"], "local"),
    retries = first_or([], 3),
    {region, retries}.`,
                    expected: "{\"east\", 3}"
                },
                partialApplication: {
                    title: ["部分应用 · 固定每箱的件数", "Partial application · Fix the number of pieces per box"], file: "pieces_per_box.cer",
                    summary: ["fn_ref 绑定第一个参数 12，把剩下的单参数函数交给 lists:map，计算一到三箱的件数。把每箱 12 件改成 6 件，再运行一次。",
                        "fn_ref binds 12 as the first argument. lists:map uses the remaining one-argument function to count pieces in one, two, and three boxes. Change 12 pieces per box to 6 and run again."],
                    source: `pieces(per_box: i64, boxes: i64): i64 ->
    per_box * boxes.

main(): Vec<i64> ->
    count_pieces: Fn<i64, i64> = fn_ref(pieces, 12),
    lists:map(lists:seq(1, 3), count_pieces).`,
                    expected: "[12, 24, 36]"
                },
                structUpdate: {
                    title: ["结构体更新 · 给包裹加上包装重量", "Struct updates · Add packaging weight"], file: "parcel_update.cer",
                    summary: ["..parcel 沿用原包裹的目的地，weight_g 单独加上包装重量。把 20 克改成 50 克，再看返回的两个字段。",
                        "..parcel carries over the destination while weight_g adds the packaging. Change the extra 20 grams to 50 and inspect the two returned fields."],
                    source: `struct Parcel {
    destination: String,
    weight_g: u64,
}

main(): {String, u64} ->
    parcel = Parcel { destination: "Oslo", weight_g: 300 },
    packed = Parcel { weight_g: parcel.weight_g + 20, ..parcel },
    {packed.destination, packed.weight_g}.`,
                    expected: "{\"Oslo\", 320}"
                }
            }
        },
        {
            id: "errors", title: ["条件匹配与错误处理", "Conditional matching and error handling"],
            entries: {
                maybeChain: {
                    title: ["用 maybe 连续检查地址字段", "Check two address fields with maybe"],
                    file: "address_chain.cer",
                    summary: ["两次 ?= 依次取出城市和街道。任何一个是 None，就走同一个 else 分支。把 Some(\"Queen St\") 改为 None，返回 \"Missing address\"。",
                        "Each ?= unwraps one address field. If either is None, the chain takes the same else branch. Replace Some(\"Queen St\") with None to get \"Missing address\"."],
                    source: `address(city: Option<String>, street: Option<String>): String ->
    maybe
        Some(city_name) ?= city,
        Some(street_name) ?= street,
        "\${street_name}, \${city_name}"
    else
        None -> "Missing address"
    end.

main(): String ->
    address(Some("Bath"), Some("Queen St")).`,
                    expected: "\"Queen St, Bath\""
                },
                matchResult: {
                    title: ["匹配查询结果", "Match a query result"], file: "queue_status.cer",
                    summary: ["用三个模式处理空队列、待处理任务数和查询失败。把 Ok(3) 换成 Ok(0) 或 Err(\"offline\")，观察选中了哪一行。", "Use three patterns for an empty queue, a pending task count, and a failed lookup. Replace Ok(3) with Ok(0) or Err(\"offline\") and see which branch runs."],
                    expected: "\"pending: 3\"",
                    source: 'status(result: Result<u64, String>): String ->\n    case result of\n        Ok(0) -> "empty";\n        Ok(count) -> io_lib:format("pending: ~B", [count]);\n        Err(reason) -> reason\n    end.\n\nmain(): String -> status(Ok(3)).'
                },
                resultFallback: {
                    title: ["错误传播与默认值 · 统计 JSON 元素", "Error propagation and defaults · Count JSON items"], file: "count_items.cer",
                    summary: ["? 会把解析错误传给调用方。输入 \"42\" 时，数字没有元素个数，?? 给出默认值 0，函数返回 Ok(0)。再试试不完整的数组 \"[\"，观察返回的 Err。",
                        'The ? passes a parsing error back to the caller. Try "42": a number has no item count, so ?? supplies 0 and the function returns Ok(0). Then try the incomplete array "[" to see Err.'],
                    source: `count_items(text: String): Result<u64, String> ->
    data = json:parse(text)?,
    Ok(json:size(data) ?? 0).

main(): Result<u64, String> ->
    count_items("[7, 8, 9]").`,
                    expected: "Ok(3)"
                }
            }
        },
        {
            id: "actors", title: ["Actor 与消息", "Actors and messages"],
            entries: {
                actors: {
                    title: ["有状态的计数器", "A stateful counter"], file: "counter.cer",
                    summary: ["用两次消息调用同一个 Actor，然后读取累计值。将第二条消息的参数改成 10。", "Send two messages to the same actor and read the accumulated value. Change the second message argument to 10."],
                    expected: "5",
                    source: "actor Counter {\n    state { total: i64 = 0 }\n    Add(n: i64): i64 ->\n        state.total += n,\n        state.total.\n}\n\nmain(): i64 ->\n    counter = spawn(Counter),\n    call(counter, Counter::Add(2)),\n    total = call(counter, Counter::Add(3)),\n    stop(counter, Counter),\n    total."
                },
                actorMailbox: {
                    title: ["Actor 邮箱 · 读回最新温度设定", "Actor mailboxes · Read the latest setpoint"], file: "thermostat.cer",
                    summary: ["同一个发送者用 send 连续发出两次调温指令，再用 call 等待温控器读回设定值。它按入箱顺序处理这三条消息。交换两行 send，看看哪一次设定生效。",
                        "The same sender queues two temperature settings with send, then waits for a reading with call. The thermostat handles the three messages in arrival order. Swap the two send lines and see which setting wins."],
                    source: `actor Thermostat {
    state { target: i64 = 18 }
    Set(value: i64) -> state.target = value.
    Read(): i64 -> state.target.
}

main(): i64 ->
    room = spawn(Thermostat),
    send(room, Thermostat::Set(20)),
    send(room, Thermostat::Set(23)),
    target = call(room, Thermostat::Read()),
    stop(room, Thermostat),
    target.`,
                    expected: "23"
                }
            }
        }
    ];
    const samples = Object.fromEntries(exampleTopics.flatMap(topic => Object.entries(topic.entries)));
    let lang = "zh";
    let path = "";
    let disposeMap = null;
    let mounted = false;
    const copyTimers = new WeakMap();
    function t(zh, en) { return lang === "zh" ? zh : en; }
    function pair(values) { return t(values[0], values[1]); }
    function esc(value) {
        return String(value).replace(/[&<>"']/g, char => ({
            "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;"
        })[char] ?? char);
    }
    function href(route = "", locale = lang) { return `#/${locale}/${route}`; }
    const arrow = '<span class="arrow" aria-hidden="true">→</span>';
    function brand() {
        return `<a class="site-brand" href="${href()}" aria-label="${t("Cel 首页", "Cel home")}"><cel-signal aria-hidden="true"></cel-signal><span class="brand-word" aria-hidden="true">Cel</span></a>`;
    }
    function code(source) {
        const tokens = /("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\\n])*'|\/\/[^\n]*|\|\||\|>|<-|:=|=>|\?=|\?{1,2}|\.\.=?|<<|>>|<=|>=|\b(?:actor|try|catch|case|of|end|state|module|export|import|struct|enum|if|else|when|while|for|in|maybe|fn_ref|return|defer|receive|after|andalso|orelse|true|false|main|[iu](?:8|16|32|64)|f(?:32|64)|String|bool|atom|void|Map|List|Vec|Result|Option|Binary|Term|Ref|Fn|[0-9]+)\b)/g;
        return source.split(tokens).map((part, index) => {
            if (!(index % 2))
                return esc(part);
            const type = part.startsWith("//") ? "comment" : /^(?:[iu](?:8|16|32|64)|f(?:32|64)|String|bool|atom|void|Map|List|Vec|Result|Option|Binary|Term|Ref|Fn)$/.test(part) ? "type" : /^(?:[0-9"']|true$|false$)/.test(part) ? "value" : "key";
            return `<span class="syntax-${type}">${esc(part)}</span>`;
        }).join("");
    }
    window.CelCode = code;
    function codeCard(id, label) {
        const sample = samples[id];
        const caption = label ?? sample.file;
        const result = page.dataset.section !== "examples" ? "" :
            `<div class="example-result"><span>${t("默认结果（Cel 写法）", "Default result (Cel notation)")}</span><code>${esc(sample.expected)}</code></div>`;
        return `<div class="code-card"><div class="code-top"><span>${esc(caption)}</span><button class="code-edit" type="button" data-sample="${id}" aria-label="${esc(t("在编辑器中打开", "Open in editor") + " · " + caption)}">${t("在编辑器中打开", "Open in editor")} <span aria-hidden="true">↗</span></button></div><pre class="site-code"><code>${code(sample.source)}</code></pre>${result}</div>`;
    }
    function cmd(value) {
        return `<div class="command-card"><div class="command-head"><span>${t("终端", "Terminal")}</span>
      <button class="code-copy" type="button" data-copy-command>${t("复制命令", "Copy commands")}</button>
      <span class="sr-only" role="status"></span></div><pre class="command"><code>${esc(value)}</code></pre></div>`;
    }
    async function copyCommand(button) {
        const card = button.closest(".command-card");
        const code = card.querySelector("code");
        const status = card.querySelector('[role="status"]');
        clearTimeout(copyTimers.get(button));
        status.textContent = "";
        try {
            await navigator.clipboard.writeText(code.textContent || "");
            button.textContent = status.textContent = t("已复制", "Copied");
        }
        catch {
            const range = document.createRange();
            range.selectNodeContents(code);
            const selection = window.getSelection();
            selection?.removeAllRanges();
            selection?.addRange(range);
            button.textContent = t("已选中", "Selected");
            status.textContent = t("已选中命令，可手动复制。", "Commands selected. Copy them with your keyboard.");
        }
        copyTimers.set(button, window.setTimeout(() => {
            button.textContent = t("复制命令", "Copy commands");
            status.textContent = "";
        }, 2500));
    }
    function routeButton(route, label, primary = false) {
        return `<a class="site-btn${primary ? " primary" : ""}" href="${href(route)}">${esc(label)} ${arrow}</a>`;
    }
    function crumbs(title, parent) {
        return `<nav class="crumbs" aria-label="${t("面包屑", "Breadcrumb")}"><a href="${href()}">Cel</a><span aria-hidden="true">/</span>${parent ? `<a href="${href(parent[0])}">${esc(parent[1])}</a><span aria-hidden="true">/</span>` : ""}<span>${esc(title)}</span></nav>`;
    }
    function pageHead(title, intro) {
        return `<div class="page-head"><h1>${esc(title)}</h1>${intro ? `<p>${esc(intro)}</p>` : ""}</div>`;
    }
    function article(title, body, id) {
        return `<section class="doc-block"${id ? ` id="${esc(id)}" tabindex="-1"` : ""}><h2>${esc(title)}</h2>${body}</section>`;
    }
    function para(zh, en) { return `<p>${esc(t(zh, en))}</p>`; }
    function portal(route, icon, title, summary, action) {
        const detail = action ? `<span class="portal-action">${esc(action)} ${arrow}</span>` : '<span class="portal-arrow" aria-hidden="true">↗</span>';
        return `<a class="portal" href="${href(route)}"><span class="portal-icon" aria-hidden="true">${esc(icon)}</span><h3>${esc(title)}</h3><p>${esc(summary)}</p>${detail}</a>`;
    }
    function featureWithLinks(icon, title, summary, links) {
        return `<article class="portal"><span class="portal-icon" aria-hidden="true">${esc(icon)}</span>
      <h3>${esc(title)}</h3><p>${esc(summary)}</p><div class="portal-links">${links.map(([route, label]) => `<a class="portal-action" href="${href(route)}">${esc(label)} ${arrow}</a>`).join("")}</div></article>`;
    }
    function chrome() {
        const section = path.split(/[/?]/, 1)[0];
        const other = lang === "zh" ? "en" : "zh";
        header.innerHTML = `<div class="site-bar">${brand()}<nav class="main-nav" id="primary-nav" aria-label="${t("主导航", "Main navigation")}">${nav.map(([route, zh, en]) => `<a href="${href(route)}"${section === route ? ' aria-current="page"' : ""}>${t(zh, en)}</a>`).join("")}</nav><div class="site-actions"><a class="source-link" href="${repo}">GitHub ↗</a><a class="lang-switch" hreflang="${other}" lang="${other}" href="${esc(href(path, other))}">${other === "en" ? "English" : "中文"}</a><button type="button" class="nav-toggle" aria-label="${t("主菜单", "Main menu")}" aria-expanded="false" aria-controls="primary-nav">☰</button></div></div>`;
        footer.innerHTML = `<div class="foot-inner">${brand()}<nav class="foot-links" aria-label="${t("页脚", "Footer")}"><a href="${href("start")}">${t("快速开始", "Get started")}</a><a href="${href("docs")}">${t("文档中心", "Documentation")}</a><a href="${repo}">${t("项目源码", "Source repository")} ↗</a></nav></div>`;
        document.getElementById("skip").textContent = t("跳到正文", "Skip to content");
        const menu = header.querySelector(".nav-toggle");
        menu.addEventListener("click", () => {
            const open = menu.getAttribute("aria-expanded") === "false";
            setMenu(open);
            if (open)
                header.querySelector(".main-nav a")?.focus();
        });
    }
    function setMenu(open) {
        header.firstElementChild?.classList.toggle("menu-open", open);
        const menu = header.querySelector(".nav-toggle");
        menu?.setAttribute("aria-expanded", String(open));
    }
    function home() {
        page.innerHTML = `<div class="site-wrap site-home">
      <section class="hero"><div class="hero-copy"><span class="version">Cel 1.0.0-rc.1</span>
      <h1>${t('用 <em>Cel</em> 构建<br>高并发服务。', 'Build concurrent<br> services with <em>Cel.</em>')}</h1>
      ${para("Cel 是一门静态类型的 Actor 编程语言。用简洁的语法写业务逻辑，用所有权管理数据，靠消息和监督组织并发服务。", "Cel is a statically typed actor language. Write business logic with concise syntax, manage data through ownership, and coordinate concurrent services with messages and supervision.")}
      <div class="hero-actions">${routeButton("start", t("快速开始", "Get started"), true)}${routeButton("docs/read/why-cel", t("为什么设计 Cel", "Why Cel"))}<button class="site-btn" type="button" data-sample="actors"><span aria-hidden="true">▷</span> ${t("在线试用", "Try online")}</button></div></div>
      <figure class="actor-figure"><div class="actor-stage"><span class="map-name">${t("Actor 消息演示", "Actor message demo")}</span><canvas role="img" aria-label="${t("客户端把消息发给调度 Actor，再由调度 Actor 转发给两个 Worker。", "A client sends a message to a scheduler actor, which forwards it to two workers.")}"></canvas></div><figcaption><span class="map-legend" role="status">${t("客户端 → 调度 → Worker", "Client → Scheduler → Workers")}</span><button class="map-pulse" type="button">${t("发送消息", "Send message")} <span aria-hidden="true">▷</span></button></figcaption></figure></section>
      <section class="home-section" aria-labelledby="cel-features"><div class="section-title">
      <h2 id="cel-features">${t("Cel 的语言特点", "Cel language features")}</h2><a class="section-link" href="${href("docs/read/language-overview")}">${t("阅读《认识 Cel 语言》全景导览", "Read the Language Tour")} ${arrow}</a></div>
      <div class="portal-grid feature-grid">
      ${portal("docs/read/semantics", "✓", t("内存安全与无裸指针", "Memory safety without raw pointers"), t("普通 .cer 代码使用类型化值与受管句柄。编译器检查移动与借用，集合访问受边界检查，防止越界读取和继续使用已移走的值。", "Ordinary .cer code uses typed values and managed handles. The compiler checks moves and borrows, and bounds checks protect collection access."), t("查看语言安全规则", "Read the language rules"))}
      ${portal("docs/read/ownership", "{…}", t("按所有权回收内存", "Ownership-based memory reclamation"), t("普通 Actor 按所有权释放值，无需全局或 Actor 级的追踪式 GC。二进制切片可以共用一块缓冲区，最后一个引用释放时才回收这块内存。", "Ordinary actors release values through ownership, without a global or per-actor tracing garbage collector. Binary slices can share a buffer until its last reference is released."), t("了解数据如何回收", "See how memory is reclaimed"))}
      ${featureWithLinks("⇄", t("高并发 Actor，协作式公平调度", "Concurrent actors and fair scheduling"), t("长时间计算的 Actor 用完时间片后，会在安全点让出工作线程，让其他就绪的 Actor 有机会运行，随后再从原处继续。等待异步 I/O 也会释放线程。子 Actor 异常退出时，监督者可按策略重启它。", "A long-running actor yields its worker at a safe point when its time slice runs out. Other ready actors get a chance to run before it resumes. Waiting for asynchronous I/O also frees the worker. A supervisor can restart a failed child according to its policy."), [["docs/read/scheduler?section=" + encodeURIComponent(t("worker-与时间片", "workers-and-time-slices")), t("了解公平调度", "How scheduling works")],
            ["docs/read/actor-guide", t("看 Actor 与监督", "Actor supervision")]])}
      ${featureWithLinks("ƒ", t("简洁语法与模式匹配", "Concise syntax and pattern matching"), t("函数体统一采用 Erlang 风格的箭头与 , / ; / . 层级标点，末尾表达式就是返回值。模式匹配让你按输入选择函数子句，也能在 case 里用 Ok(value) 取出结果、用 Err(reason) 取出错误原因。", "Write functions with Erlang-style arrows and , / ; / . punctuation, where the final expression is the return value. Patterns select a function clause by its input. In a case expression, Ok(value) binds the result and Err(reason) binds the error."), [["docs/syntax", t("函数写法对照", "Function styles")],
            ["docs/matching", t("模式匹配", "Patterns")],
            ["docs/read/language-reference", t("完整语法参考", "Full reference")]])}
      ${portal("docs/read/backends", "∿", t("原生执行与 CPU 效率", "Native execution and CPU efficiency"), t("受管运行默认使用内嵌 Cranelift JIT。运行时可复用消息帧、批量投递适用的消息，以减少调度与分配开销。受支持的同步程序可用 LLVM AOT 独立构建。", "Managed runs use an embedded Cranelift JIT. The runtime can reuse message frames and batch eligible sends to reduce scheduling and allocation overhead. LLVM AOT builds supported synchronous programs."), t("了解执行路径", "See the execution paths"))}
      ${featureWithLinks(">_", t("编译方便，支持热更新", "Simple builds and live updates"), t("用 cel.config 管理工程和依赖，用 cel 测试、编译和打包。发布兼容的 Actor 新版本时，Cel 会验证签名，在安全切换点迁移状态，让服务进程继续运行。", "Manage projects and dependencies with cel.config, then test, build and package with cel. To update a running actor, Cel verifies the signed release and migrates compatible state at a safe point. The service process keeps running."), [["docs/read/hot-update", t("查看热更新指南", "Live update guide")],
            ["docs/read/project-guide", t("查看工程工作流", "Project workflow")]])}</div></section>
      <section class="home-section efficiency" aria-labelledby="cel-efficiency">
        <div class="section-title"><h2 id="cel-efficiency">${t("高并发下的内存、性能与服务器成本", "Memory, performance, and server cost")}</h2><a class="section-link" href="${href("docs/read/why-cel")}">${t("阅读《为什么设计 Cel》", "Read Why Cel")} ${arrow}</a></div>
        <div class="efficiency-grid">
          <a class="efficiency-metric" href="${href("docs/read/benchmarks?section=" + encodeURIComponent("historical-windows-x86-64-baseline"))}">
            <strong>1,110.1 <span>B</span></strong>
            <span>${t("每个 Actor 的平均 RSS 增量", "Average RSS increase per actor")}</span>
            <small>${t("Windows x86-64 历史基准，单 VM 创建 100 万个 Actor。按整个进程的 RSS 增量计算。", "Historical Windows x86-64 benchmark. One VM created one million actors and divided the process RSS increase by the actor count.")}</small>
          </a>
          <a class="efficiency-metric" href="${href("docs/read/jit-report")}">
            <strong>213.53 → 164.15 <span>µs</span></strong>
            <span>${t("预热后的完整 Actor 请求中位延迟", "Median full actor request latency after warm-up")}</span>
            <small>${t("同机历史 A/B，单个在途请求、每片 256 步。首次机器码编译耗时同期增加。", "Historical same-host A/B with one request in flight and 256-step slices. First compilation took longer in the same test.")}</small>
          </a>
        </div>
        <div class="efficiency-evaluate">
          ${para("估算能省多少服务器成本时，用同一业务负载和 P99 延迟目标，比较 CPU 时间、进程峰值内存和所需实例数。", "To estimate server savings, compare CPU time, peak process memory, and the number of instances needed at the same workload and P99 latency target.")}
          ${routeButton("docs/read/validation", t("按自己的负载复测", "Evaluate your workload"))}
        </div>
      </section>
      <section class="home-section demo"><div><h2>${t("从一个函数开始", "Start with a function")}</h2>${para("给定当前时刻与延迟，你能算出任务何时到期吗？打开示例改一行代码，或跟随趣学指南，把它写成一个任务调度服务。", "Given a start time and a delay, when is a task due? Change one line in the editor, or follow the guide to build the function into a task scheduler.")}<div class="hero-actions">${routeButton("learn", t("进入趣学指南", "Explore the guide"))}</div></div>${codeCard("deadline")}</section>
    </div>`;
        disposeMap = mountMap(page.querySelector(".actor-figure"));
    }
    function mountMap(figure) {
        const canvas = figure.querySelector("canvas");
        const legend = figure.querySelector(".map-legend");
        const pulse = figure.querySelector(".map-pulse");
        let disposed = false;
        let bootFrame = 0;
        let bootIdle = 0;
        let pendingSend = false;
        let worker = null;
        let workerId = 0;
        let offDelivered = null;
        let resizeObserver = null;
        let visObserver = null;
        let onVisChange = null;
        let fallbackCancel = null;
        let fallbackSend = null;
        const measureCanvas = () => {
            const box = canvas.getBoundingClientRect();
            if (!box.width || !box.height)
                return [0, 0];
            const dpr = Math.min(window.devicePixelRatio || 1, 2);
            return [Math.round(box.width * dpr), Math.round(box.height * dpr)];
        };
        function mountMainThreadFallback() {
            const context = canvas.getContext("2d");
            if (!context)
                return;
            const ct = context;
            let frame = 0;
            let started = 0;
            const nodes = [
                { x: -1.85, y: 1.35, h: 21, w: .71, name: "client", label: [-37, 23] },
                { x: -.25, y: -.60, h: 53, w: .94, name: "scheduler", label: [-41, -8] },
                { x: 1.70, y: -1.80, h: 22, w: .70, name: "worker_a", label: [-25, -9] },
                { x: 2.03, y: 1.00, h: 28, w: .72, name: "worker_b", label: [11, 19] }
            ];
            const project = (x, y, z = 0) => [266 + 51 * (x - y), 188 + 25 * (x + y) - z];
            function line(points, color, width = 1) {
                ct.beginPath();
                points.forEach(([x, y], i) => i ? ct.lineTo(x, y) : ct.moveTo(x, y));
                ct.strokeStyle = color;
                ct.lineWidth = width;
                ct.stroke();
            }
            function face(points, fill, stroke) {
                ct.beginPath();
                points.forEach(([x, y], i) => i ? ct.lineTo(x, y) : ct.moveTo(x, y));
                ct.closePath();
                ct.fillStyle = fill;
                ct.fill();
                if (stroke) {
                    ct.strokeStyle = stroke;
                    ct.lineWidth = 1;
                    ct.stroke();
                }
            }
            function square(x, y, w, z) {
                return [[-1, -1], [1, -1], [1, 1], [-1, 1]].map(([dx, dy]) => project(x + dx * w / 2, y + dy * w / 2, z));
            }
            function block(x, y, w, h, base, palette) {
                const upper = square(x, y, w, base + h), lower = square(x, y, w, base);
                face([upper[1], upper[2], lower[2], lower[1]], palette[1], palette[3]);
                face([upper[2], upper[3], lower[3], lower[2]], palette[2], palette[3]);
                face(upper, palette[0], palette[3]);
            }
            function draw(time = 0) {
                const [width, height] = measureCanvas();
                if (!width || !height)
                    return;
                if (canvas.width !== width || canvas.height !== height) {
                    canvas.width = width;
                    canvas.height = height;
                }
                ct.setTransform(width / 545, 0, 0, height / 337, 0, 0);
                ct.clearRect(0, 0, 545, 337);
                for (let i = -12; i <= 12; i += .5) {
                    const color = Number.isInteger(i) ? "#7499e02a" : "#7499e010";
                    line([project(i, -12), project(i, 12)], color, .8);
                    line([project(-12, i), project(12, i)], color, .8);
                }
                const paths = [
                    [[-1.85, 1.35], [-1.85, -.60], [-.25, -.60]],
                    [[-.25, -.60], [-.25, -1.80], [1.70, -1.80]],
                    [[-.25, -.60], [2.03, -.60], [2.03, 1.00]]
                ];
                const inMotion = started > 0 && time >= started;
                const progress = inMotion ? Math.min((time - started) / 1450, 1) : -.1;
                paths.forEach((pItem, i) => {
                    const pts = pItem.map(p => project(p[0], p[1], 2));
                    line(pts, "#285877", 3.8);
                    ct.setLineDash([4, 4]);
                    line(pts, "#7fe8ff", 1.5);
                    ct.setLineDash([]);
                    const position = i === 0 ? progress * 2 : (progress - .5) * 2;
                    const p = Math.min(1, Math.max(0, position));
                    if (position > 0 && position < 1) {
                        const segment = p < .5 ? 0 : 1;
                        const f = (p * 2) % 1;
                        const a = pts[segment], b = pts[segment + 1];
                        const px = a[0] + (b[0] - a[0]) * f, py = a[1] + (b[1] - a[1]) * f;
                        ct.shadowBlur = 15;
                        ct.shadowColor = "#70dfff";
                        face([[px, py - 4], [px + 7, py], [px, py + 4], [px - 7, py]], "#d8fbff");
                        ct.shadowBlur = 0;
                    }
                });
                for (const n of [...nodes].sort((a, b) => a.x + a.y - b.x - b.y)) {
                    const isHot = n.name === "scheduler";
                    const palette = isHot ? ["#a189ff", "#3c2d70", "#5949a0", "#a28aff"] : ["#5cbedc", "#153e60", "#245e83", "#74d5ff"];
                    const depth = isHot ? 4 : 3;
                    block(n.x, n.y, n.w * 1.27, 4, 0, ["#254468", "#162b4a", "#1c385d", "#577ba3"]);
                    for (let j = 0; j < depth; j++)
                        block(n.x, n.y, n.w, n.h / depth - 2, 6 + j * n.h / depth, palette);
                    const z = 6 + n.h, top = square(n.x, n.y, n.w * .71, z);
                    face(top, isHot ? "#c4b5fd" : "#9beeff", isHot ? "#e2d7ff" : "#c6f9ff");
                    for (let i = 0; i < 4; i++) {
                        const x = n.x - n.w * .20 + i * n.w * .13;
                        line([project(x, n.y - n.w * .19, z + 1), project(x, n.y + n.w * .13, z + 1)], isHot ? "#6250a2" : "#2586a6", 1.35);
                    }
                    const [lx, ly] = project(n.x, n.y, isHot ? n.h + 28 : n.h + 19);
                    const tx = lx + n.label[0], ty = ly + n.label[1];
                    ct.font = "11px Consolas, monospace";
                    const labelWidth = ct.measureText(n.name).width;
                    const labelY = (n.name === "client" || n.name === "worker_b") ? project(n.x, n.y)[1] + n.label[1] + 6 : ty;
                    ct.fillStyle = "#0b1427ed";
                    ct.fillRect(tx - 5, labelY - 11, labelWidth + 10, 16);
                    ct.fillStyle = isHot ? "#d8caff" : "#d7f4ff";
                    ct.fillText(n.name, tx, labelY + 1);
                }
                if (inMotion && progress < 1)
                    frame = requestAnimationFrame(draw);
                else {
                    if (inMotion)
                        legend.textContent = t("已转发给两个 Worker", "Delivered to two workers");
                    frame = 0;
                    started = 0;
                }
            }
            resizeObserver = new ResizeObserver(() => { if (!frame)
                draw(); });
            resizeObserver.observe(canvas);
            fallbackSend = () => {
                if (frame)
                    cancelAnimationFrame(frame);
                if (window.matchMedia("(prefers-reduced-motion: reduce)").matches) {
                    started = 0;
                    draw();
                    legend.textContent = t("已转发给两个 Worker", "Delivered to two workers");
                    return;
                }
                legend.textContent = t("正在转发…", "Routing…");
                started = performance.now();
                frame = requestAnimationFrame(draw);
            };
            fallbackCancel = () => { cancelAnimationFrame(frame); };
            if (pendingSend) {
                pendingSend = false;
                fallbackSend();
            }
            else {
                draw();
            }
        }
        function bootCanvas() {
            if (disposed || !canvas.isConnected)
                return;
            canvas.classList.add("is-ready");
            const hub = window.CelFx;
            if (hub && typeof canvas.transferControlToOffscreen === "function") {
                const w = hub.acquire();
                if (w) {
                    try {
                        const [width, height] = measureCanvas();
                        const offscreen = canvas.transferControlToOffscreen();
                        worker = w;
                        workerId = hub.nextId();
                        const reducedMotion = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
                        const sendNow = pendingSend;
                        pendingSend = false;
                        offDelivered = hub.onDelivered(workerId, () => {
                            if (!disposed)
                                legend.textContent = t("已转发给两个 Worker", "Delivered to two workers");
                        });
                        w.postMessage({ type: "init-map", id: workerId, canvas: offscreen, width, height, sendNow, reducedMotion }, [offscreen]);
                        resizeObserver = new ResizeObserver(() => {
                            if (!worker || !workerId)
                                return;
                            const [nw, nh] = measureCanvas();
                            if (nw > 0 && nh > 0)
                                worker.postMessage({ type: "map-resize", id: workerId, width: nw, height: nh });
                        });
                        resizeObserver.observe(canvas);
                        let isVisible = true;
                        const syncState = () => {
                            worker?.postMessage({ type: "map-state", id: workerId, visible: isVisible, hidden: document.hidden });
                        };
                        if ("IntersectionObserver" in window) {
                            visObserver = new IntersectionObserver(entries => {
                                isVisible = entries.some(e => e.isIntersecting);
                                syncState();
                            }, { threshold: 0.05 });
                            visObserver.observe(canvas);
                        }
                        onVisChange = syncState;
                        document.addEventListener("visibilitychange", onVisChange);
                        return;
                    }
                    catch {
                        worker = null;
                        workerId = 0;
                    }
                }
            }
            mountMainThreadFallback();
        }
        function send() {
            const reducedMotion = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
            if (worker && workerId) {
                if (!reducedMotion)
                    legend.textContent = t("正在转发…", "Routing…");
                worker.postMessage({ type: "map-send", id: workerId, reducedMotion });
                return;
            }
            if (fallbackSend) {
                fallbackSend();
                return;
            }
            pendingSend = true;
            if (!reducedMotion)
                legend.textContent = t("正在转发…", "Routing…");
        }
        pulse.addEventListener("click", send);
        bootFrame = requestAnimationFrame(() => {
            bootFrame = 0;
            bootIdle = scheduleIdle(bootCanvas, 120);
        });
        return () => {
            disposed = true;
            if (bootFrame)
                cancelAnimationFrame(bootFrame);
            if (bootIdle)
                cancelIdle(bootIdle);
            offDelivered?.();
            resizeObserver?.disconnect();
            visObserver?.disconnect();
            if (onVisChange)
                document.removeEventListener("visibilitychange", onVisChange);
            if (worker && workerId)
                worker.postMessage({ type: "dispose", id: workerId });
            fallbackCancel?.();
        };
    }
    function start(step) {
        const title = t("快速开始", "Get started");
        const steps = [
            ["run", t("运行第一个函数", "Run your first function"), para("打开示例并运行。把延迟从 250 改成 300，返回值会从 1250 变成 1300。", "Open the example and run it. Change the delay from 250 to 300 to change the result from 1250 to 1300.") + codeCard("deadline")],
            ["build", t("在本机构建工具链", "Build the local toolchain"), para("先准备 Rust 和系统链接器。Windows 使用 MSVC 工具链。执行下列命令后，可在 target/debug 找到 cel 可执行文件。", "Install Rust and a system linker. On Windows, use the MSVC toolchain. These commands build the cel executable in target/debug.") + cmd("git clone https://github.com/e-asi/cel.git\ncd cel\ncargo build --locked -p cel -p cel-noded")],
            ["project", t("创建一个工程", "Create a project"), para("把 target/debug 加入 PATH，或使用 cel 的完整路径。执行以下命令会创建工程、检查源码并运行入口模块。", "Add target/debug to PATH or use the full path to cel. These commands create a project, check its source, and run its entry module.") + cmd("cel --version\ncel new my_app\ncel check my_app\ncel run-project my_app main --json")]
        ];
        page.innerHTML = `<div class="site-wrap sub-wrap">${crumbs(title)}${pageHead(title, t("从浏览器里的第一个函数，到可以在本机检查和运行的 Cel 项目。", "Go from your first function in the browser to a Cel project you can check and run locally."))}
      <nav class="start-steps" aria-label="${t("快速开始步骤", "Getting started steps")}">${steps.map(([id, heading]) => `<a href="${href("start?step=" + id)}" data-jump="start-${id}"${step === id ? ' aria-current="location"' : ""}>${esc(heading)}</a>`).join("")}</nav>
      <div class="doc-content">${steps.map(([id, heading, body]) => article(heading, body, "start-" + id)).join("")}
      ${article(t("继续学习", "Keep learning"), para("跟着趣学指南完成一个能登记、执行和恢复任务的调度服务，也可以按需选学所有权、错误处理或消息通信。", "Build a scheduler that registers, executes and restores tasks, or pick a lesson on ownership, error handling or messaging.") + `<div class="hero-actions">${routeButton("learn", t("打开趣学指南", "Open the guide"), true)}${routeButton("docs", t("浏览文档中心", "Browse the docs"))}</div>`)}</div></div>`;
    }
    function scrollToSection(id) {
        const target = document.getElementById(id);
        target?.focus({ preventScroll: true });
        target?.scrollIntoView({ block: "start" });
    }
    function docsHub() {
        const title = t("文档中心", "Documentation");
        const intro = t("学习 Cel 的写法，查阅工具的使用步骤，或深入阅读语言和运行时的设计。", "Learn the syntax, find a workflow, or explore how the language and runtime work.");
        page.innerHTML = `<div class="site-wrap sub-wrap">${crumbs(title)}${pageHead(title, intro)}
      <div class="docs-finder"><label for="docs-query">${t("查找文档", "Find a document")}</label>
      <input id="docs-query" type="search" placeholder="${t("搜索标题、章节或主题", "Search titles, sections and topics")}" autocomplete="off" aria-controls="docs-matches">
      <output aria-live="polite"></output></div><div id="docs-matches" hidden></div>
      <div class="docs-browse"><div class="portal-grid docs-leads"><a class="portal docs-lead" href="${href("docs/read/why-cel")}"><span class="portal-icon" aria-hidden="true">★</span><span class="docs-lead-kicker">${t("导读一 · 设计初衷", "Part I · Why Cel exists")}</span><h3>${t("为什么设计 Cel：打破高并发服务端开发的“不可能三角”", "Why Cel: Breaking the Stateful Backend Trilemma")}</h3><p>${t("对比 Erlang、Go 与 Rust 的工程取舍，解析 Cel 如何同时降低长期研发维护成本与物理服务器租用账单。", "Compare Erlang, Go, and Rust, and see how Cel cuts both long-term engineering maintenance and physical server bills.")}</p><span class="portal-action">${t("阅读设计初衷", "Read essay")} ${arrow}</span></a><a class="portal docs-lead" href="${href("docs/read/language-overview")}"><span class="portal-icon" aria-hidden="true">◈</span><span class="docs-lead-kicker">${t("导读二 · 语言全景", "Part II · Language tour")}</span><h3>${t("认识 Cel 语言：核心特性与编程模型导览", "What Is Cel: Language Tour and Programming Model")}</h3><p>${t("十分钟串起扁平模块语法、O(1) 模式匹配、位域拆包、免生命周期所有权、四段式异常与 C1M 轻量并发模型。", "A ten-minute tour through flat modules, O(1) pattern dispatch, register bitfields, lifetime-free ownership, and C1M actors.")}</p><span class="portal-action">${t("阅读语言导览", "Read tour")} ${arrow}</span></a><a class="portal docs-lead" href="${href("docs/read/ecosystem-overview")}"><span class="portal-icon" aria-hidden="true">❖</span><span class="docs-lead-kicker">${t("导读三 · 库与生态", "Part III · Library & ecosystem")}</span><h3>${t("Cel 标准库与官方生态全景：三层服务端组件矩阵", "Cel Standard Library and Ecosystem: The Three-Tier Stack")}</h3><p>${t("全景梳理 90 个内置标准库模块、eWSrv/eWCli/eNet/eLog/gTimer/eSync 六大零回退生产库与 e-asi 10 大官方纯 .cer 组件。", "Explore 90 built-in modules, six zero-fallback Tier-2 production frameworks, and 10 official pure-.cer e-asi packages.")}</p><span class="portal-action">${t("浏览生态矩阵", "Explore stack")} ${arrow}</span></a></div><div class="portal-grid docs-portals">${groups.map(group => {
            const item = collections[group];
            return portal(`docs/${group}`, item.icon, pair(item.title), pair(item.intro));
        }).join("")}</div>
      <section class="hub-reference"><div class="section-title"><h2>${t("动手实践", "Hands-on walkthroughs")}</h2></div>
      <div class="topic-grid"><a class="topic-link" href="${href("docs/read/project-test-drive")}">${t("从失败的边界测试到可运行的包", "From a failing boundary test to a runnable package")} ${arrow}</a>
      <a class="topic-link" href="${href("docs/read/observer-incident")}">${t("用 Observer 分清邮箱积压与 Worker 重启", "Diagnose a mailbox backlog or a worker restart")} ${arrow}</a></div></section>
      <section class="hub-reference"><div class="section-title"><h2>${t("语言速查", "Language reference")}</h2></div>
      <nav class="topic-grid" aria-label="${t("语言速查", "Language reference")}">${topics.map(([id, zh, en]) => `<a class="topic-link" href="${href(`docs/${id}`)}">${t(zh, en)} ${arrow}</a>`).join("")}</nav></section></div></div>`;
        const input = page.querySelector("#docs-query");
        const results = page.querySelector("#docs-matches");
        const browse = page.querySelector(".docs-browse");
        const status = page.querySelector(".docs-finder output");
        let catalogCache = null;
        function catalog() {
            if (catalogCache)
                return catalogCache;
            const sources = (window.CelReading ?? []).flatMap(entry => entry.sources.map(source => ({
                key: source.key, label: source.label[lang], route: `docs/read/${source.key}`, section: pair(collections[entry.group].title),
                keywords: entry.title[lang] + " " + entry.summary[lang]
            })));
            catalogCache = sources.concat(topics.map(([id, zh, en]) => ({
                key: "", label: t(zh, en), route: `docs/${id}`, section: t("语言速查", "Language reference"), keywords: ""
            })));
            return catalogCache;
        }
        let readingRequested = false;
        let indexPending = false;
        function ensureArticleIndex() {
            if (articleIndexes.has(lang) || indexPending)
                return;
            indexPending = true;
            const language = lang;
            fetch(`/articles/${language}/index.json`).then(async (response) => {
                if (!response.ok)
                    return;
                articleIndexes.set(language, await response.json());
                if (input.isConnected)
                    filter();
            }).catch(() => { })
                .finally(() => { indexPending = false; });
        }
        function filter() {
            const value = input.value.trim();
            browse.hidden = Boolean(value);
            results.hidden = !value;
            if (!value) {
                status.textContent = "";
                results.replaceChildren();
                return;
            }
            if (!window.CelReading) {
                status.textContent = t("正在加载文档索引…", "Loading document index…");
                results.replaceChildren();
                if (!readingRequested) {
                    readingRequested = true;
                    void ensureReading().then(() => { if (input.isConnected)
                        filter(); }).catch(() => {
                        if (input.isConnected)
                            status.textContent = t("文档索引加载失败，请刷新重试。", "Failed to load the document index. Please refresh.");
                    });
                }
                return;
            }
            ensureArticleIndex();
            const words = value.toLowerCase().split(/\s+/);
            const contains = (text) => words.every(word => text.toLowerCase().includes(word));
            const index = articleIndexes.get(lang);
            const matches = catalog().flatMap(item => {
                const meta = index?.[item.key];
                if (contains(item.label) || (meta && contains(meta.title)))
                    return [{ ...item, rank: 0 }];
                const section = meta?.headings.find(({ heading }) => contains(heading));
                if (section)
                    return [{ ...item, label: section.heading, section: meta.title,
                            route: item.route + "?section=" + encodeURIComponent(section.id), rank: 1 }];
                return contains([item.label, item.section, item.keywords, meta?.title].join(" ")) ? [{ ...item, rank: 2 }] : [];
            }).sort((a, b) => a.rank - b.rank);
            status.textContent = t(`${matches.length} 个结果`, `${matches.length} results`);
            results.innerHTML = matches.length ? matches.map(item => `<a class="docs-hit" href="${href(item.route)}"><strong>${esc(item.label)}</strong><small>${esc(item.section)}</small>${arrow}</a>`).join("") :
                `<p>${t("没有找到相关文档，试试其他关键词。", "No documents match. Try another search term.")}</p>`;
        }
        input.value = new URLSearchParams(path.split("?")[1]).get("find") || "";
        filter();
        if (!window.CelReading) {
            setTimeout(() => { if (!window.CelReading)
                void ensureReading().catch(() => { }); }, 0);
        }
        input.addEventListener("input", () => {
            const value = input.value.trim();
            path = value ? `docs?find=${encodeURIComponent(value)}` : "docs";
            history.replaceState(null, "", href(path));
            header.querySelector(".lang-switch")?.setAttribute("href", href(path, lang === "en" ? "zh" : "en"));
            filter();
        });
    }
    function curated(group) {
        const collection = collections[group];
        const title = pair(collection.title);
        const entries = window.CelReading.filter(entry => entry.group === group);
        page.innerHTML = `<div class="site-wrap sub-wrap">${crumbs(title, ["docs", t("文档中心", "Documentation")])}${pageHead(title, pair(collection.intro))}
      <div class="doc-layout curated-layout"><nav class="doc-nav" aria-label="${t("专题", "Collections")}">${groups.map(id => `<a href="${href(`docs/${id}`)}"${group === id ? ' aria-current="page"' : ""}>${pair(collections[id].title)}</a>`).join("")}</nav>
      <div class="reading-list">${entries.map(entry => `<article class="reading-card"><h2>${esc(entry.title[lang])}</h2><p>${esc(entry.summary[lang])}</p>
        <ul class="reading-sources">${entry.sources.map(source => `<li><a href="${href(`docs/read/${encodeURIComponent(source.key)}`)}">${esc(source.label[lang])} ${arrow}</a></li>`).join("")}</ul></article>`).join("")}</div></div></div>`;
    }
    function loadDocument(language, key) {
        const url = `/articles/${language}/${encodeURIComponent(key)}.json`;
        let request = documents.get(url);
        if (!request) {
            request = fetch(url).then(async (response) => {
                if (!response.ok)
                    throw new Error(String(response.status));
                return await response.json();
            }).catch(error => {
                documents.delete(url);
                throw error;
            });
            documents.set(url, request);
        }
        return request;
    }
    async function reader(key, section, previousSection, version) {
        const entry = window.CelReading.find(item => item.sources.some(source => source.key === key));
        const source = entry?.sources.find(item => item.key === key);
        if (!source) {
            missing();
            document.title = `${t("找不到此页", "Page not found")} · Cel`;
            return;
        }
        const parent = entry ? [`docs/${entry.group}`, pair(collections[entry.group].title)] : ["docs", t("文档中心", "Documentation")];
        const label = source?.label[lang] || t("文档", "Article");
        page.innerHTML = `<div class="site-wrap sub-wrap reader-wrap">${crumbs(label, parent)}${pageHead(label, "")}<p class="reader-state" role="status">${t("正在加载正文…", "Loading article…")}</p></div>`;
        try {
            const record = await loadDocument(lang, key);
            if (version !== navigationVersion)
                return;
            const { title, html } = record;
            page.innerHTML = `<div class="site-wrap sub-wrap reader-wrap">${crumbs(title, parent)}
        <div class="reader-head"><div class="page-head"><h1>${esc(title)}</h1></div>
        <div class="reader-meta"><a class="text-link" href="${esc(record.url)}" hreflang="zh-CN">${t("查看中文原文", "View Chinese source")} ↗</a></div></div>
        <div class="reader-layout"><nav class="reader-outline" aria-label="${t("本页目录", "On this page")}" hidden></nav>
        <article lang="${lang === "zh" ? "zh-CN" : "en"}" class="original-body"></article></div>
        <a class="site-btn reader-back" href="${href(parent[0])}">← ${esc(parent[1])}</a></div>`;
            const body = page.querySelector(".original-body");
            body.innerHTML = html;
            body.querySelectorAll('a[href^="#/__LANG__/"]').forEach(link => {
                link.setAttribute("href", link.getAttribute("href").replace("#/__LANG__/", `#/${lang}/`));
            });
            const headings = Array.from(body.querySelectorAll("h2[id],h3[id]"));
            if (headings.length) {
                const outline = page.querySelector(".reader-outline");
                const major = headings.filter(heading => heading.tagName === "H2");
                const primary = major.length ? major : headings;
                const label = t("本页目录", "On this page");
                const jump = (id) => href(`docs/read/${key}?section=${encodeURIComponent(id)}`);
                outline.innerHTML = `<a class="outline-back" href="${href(parent[0])}" aria-label="${esc(parent[1])}">← <span class="outline-full">${esc(parent[1])}</span><span class="outline-short">${t("专题", "Collection")}</span></a>
          <h2>${label}</h2><ul class="outline-list">${primary.map(item => `<li><a data-section-id="${esc(item.id)}" href="${jump(item.id)}">${esc(item.textContent || "")}</a></li>`).join("")}</ul>
          <label class="outline-picker"><span>${label}</span><select aria-label="${label}">${headings.map(item => `<option value="${esc(item.id)}">${item.tagName === "H3" && major.length ? "　" : ""}${esc(item.textContent || "")}</option>`).join("")}</select></label>`;
                outline.hidden = false;
                outline.parentElement.classList.add("has-outline");
                const picker = outline.querySelector("select");
                picker.addEventListener("change", () => {
                    const targetHash = jump(picker.value);
                    if (location.hash === targetHash)
                        document.getElementById(picker.value)?.scrollIntoView();
                    else
                        location.hash = targetHash;
                });
                const links = new Map([...outline.querySelectorAll("[data-section-id]")].map(link => [link.dataset.sectionId, link]));
                outline.addEventListener("click", event => {
                    if (!(event.target instanceof Element))
                        return;
                    const link = event.target.closest("[data-section-id]");
                    if (link?.hash === location.hash && link.dataset.sectionId) {
                        event.preventDefault();
                        document.getElementById(link.dataset.sectionId)?.scrollIntoView({ block: "start" });
                    }
                });
                let frame = 0, selected = "";
                function highlight() {
                    frame = 0;
                    const boundary = parseFloat(getComputedStyle(headings[0]).scrollMarginTop) + 6;
                    let current = headings[0], ancestor = primary[0];
                    for (const item of headings) {
                        if (item.getBoundingClientRect().top > boundary)
                            break;
                        current = item;
                        if (links.has(item.id))
                            ancestor = item;
                    }
                    picker.value = current.id;
                    if (selected !== ancestor.id) {
                        links.get(selected)?.removeAttribute("aria-current");
                        links.get(ancestor.id)?.setAttribute("aria-current", "location");
                        selected = ancestor.id;
                    }
                }
                const onScroll = () => { if (!frame)
                    frame = requestAnimationFrame(highlight); };
                window.addEventListener("scroll", onScroll, { passive: true });
                window.addEventListener("hashchange", () => { window.removeEventListener("scroll", onScroll); cancelAnimationFrame(frame); }, { once: true });
                onScroll();
            }
            document.title = `${title} · Cel`;
            const target = previousSection || section;
            if (target) {
                const alternate = lang === "zh" ? "en" : "zh";
                const translated = record.sections.find(ids => ids[lang] === target) || record.sections.find(ids => ids[alternate] === target);
                const anchor = document.getElementById(translated?.[lang] || target);
                if (anchor && body.contains(anchor)) {
                    anchor.setAttribute("tabindex", "-1");
                    anchor.focus({ preventScroll: true });
                    anchor.scrollIntoView({ block: "start" });
                }
            }
        }
        catch {
            if (version !== navigationVersion)
                return;
            page.innerHTML = `<div class="site-wrap sub-wrap">${crumbs(label, parent)}${pageHead(label, "")}
        <p role="alert">${t("正文未能加载，请重试。", "The article could not be loaded. Please try again.")}</p>
        <button class="site-btn reader-retry" type="button">${t("重试", "Retry")}</button></div>`;
            page.querySelector(".reader-retry").addEventListener("click", render);
        }
    }
    function functionHeadExamples(active) {
        const patterns = Object.entries(headPatterns);
        const index = `<nav class="pattern-index" aria-label="${t("函数头匹配示例", "Function-head examples")}">${patterns.map(([id, sample]) => `<a href="${href("docs/matching?example=" + id)}" data-jump="pattern-${id}"${active === id ? ' aria-current="location"' : ""}><span>${esc(pair(sample.title))}</span><code>${esc(sample.pattern)}</code></a>`).join("")}</nav>`;
        return index + patterns.map(([id, sample]) => article(pair(sample.title), para(...sample.summary) + codeCard(id) + para(...sample.exercise), "pattern-" + id)).join("");
    }
    function docs(topic, query) {
        const selected = topics.find(([id]) => id === topic);
        if (!selected)
            return missing();
        const title = t("语言速查", "Language reference");
        const label = t(selected[1], selected[2]);
        const nextReading = {
            syntax: ["language-reference", "函数泛型和-trait", "functions-generics-and-traits"],
            matching: ["language-reference", "组合模式与重复绑定", "composite-patterns-and-repeated-bindings"],
            actors: ["language-reference", "actor消息与回复", "actors-messages-and-replies"],
            modules: ["language-reference", "源码模块与入口", "source-files-modules-and-entry-points"],
            tools: ["compiler", "缓存及制品", "caches-and-artifacts"]
        };
        const [documentKey, zhSection, enSection] = nextReading[topic];
        const furtherLink = href(`docs/read/${documentKey}?section=${encodeURIComponent(t(zhSection, enSection))}`);
        const bodies = {
            syntax: () => article(t("单子句与多子句箭头函数", "Single-clause and multi-clause functions"), para("两个程序都计算任务的到期时间。函数统一用 : u64 声明返回类型，用 -> 开始函数体，顺序语句用逗号串联，多条并列子句用分号分隔，整条定义以句点收尾，末尾表达式就是函数的结果。", "Both programs calculate a task’s deadline. Declare the return type with : u64, start the body with ->, chain sequential steps with commas, separate clauses with semicolons, and end the definition with a period.") +
                `<div class="syntax-comparison">${codeCard("deadline", t("单子句 · 箭头体", "Single-clause arrow"))}${codeCard("deadlineBlock", t("多子句 · 逗号与分号", "Multi-clause & comma steps"))}</div>` +
                para("任选一例在编辑器中运行，1000 加上 250 都会得到 1250。把延迟改成 500，再运行一次，结果应为 1500。", "Run either example in the editor. Both add 250 to 1000 and return 1250. Change the delay to 500 and run it again to get 1500.")) +
                article(t("值的类型", "Value types"), para("u64 是无符号 64 位整数，i64 是有符号 64 位整数。bool 有 true 和 false 两个值，String 保存文本，Vec<T> 保存元素类型相同的序列。", "Use u64 for unsigned 64-bit integers and i64 for signed 64-bit integers. The values of bool are true and false. String holds text, and Vec<T> holds a sequence with one element type.")),
            matching: () => functionHeadExamples(query.get("example")) +
                article(t("用 case 在函数体里匹配", "Match inside a function with case"), para("同样的匹配规则也可以写在函数体中。case 对输入依次尝试各分支，每个箭头后给出该分支的结果。_ 匹配任意剩余值。", "The same matching rules also work inside a function. A case expression tries its branches in order. Each arrow introduces a result, and _ matches any remaining value.") + codeCard("matching")) +
                article(t("匹配携带数据的结果", "Match a result carrying data"), para("查询队列时，Ok(0) 匹配空队列，Ok(count) 把其他成功结果中的任务数绑定到 count，Err(reason) 直接取出错误原因。匹配按书写顺序进行，把 Ok(0) 放在 Ok(count) 之前才能单独处理零。Option<T> 也能用 Some(value) 和 None 这样匹配。", "When querying a queue, Ok(0) matches an empty queue, Ok(count) binds the task count for other successes, and Err(reason) extracts the error. Patterns are tried in order, so put Ok(0) before Ok(count) to handle zero separately. Use Some(value) and None in the same way for Option<T>.") + codeCard("matchResult") +
                    para('示例返回 “pending: 3”。把入口中的 Ok(3) 改为 Ok(0) 或 Err("offline")，再运行一次，分别会得到 “empty” 和 “offline”。', 'The example returns “pending: 3”. Replace Ok(3) in main with Ok(0) or Err("offline") and run it again to get “empty” or “offline”.')),
            actors: () => article(t("通过消息更新状态", "Update state through messages"), para("Actor 声明自己的状态和消息处理函数。spawn 创建实例并返回引用，call 等待处理函数的回复。下面的两条消息由同一个 Counter 实例处理，最终返回 5。", "An actor declares its state and message handlers. spawn creates an instance and returns a reference. call waits for a handler’s reply. The same Counter handles both messages below and returns 5.") + codeCard("actors")) +
                article(t("监督与恢复", "Supervision and recovery"), para("当 Worker 异常退出时，监督者可以依据重启策略恢复服务。趣学指南第七课用监视与替换 Worker 演示整个过程。", "When a worker exits unexpectedly, a supervisor can recover the service according to its restart policy. Lesson seven walks through monitoring and replacing a worker.") + routeButton("learn/07", t("学习监督", "Study supervision"))),
            modules: () => article(t("调用公开接口", "Call a public function"), para("用 module:function(args) 调用一个模块的导出函数。lists:seq/2 表示有两个参数的 seq 函数。下面的程序创建从 1 到 5 的序列，并返回总和 15。", "Call an exported function with module:function(args). The name lists:seq/2 denotes seq with two arguments. This program builds the sequence from 1 through 5 and returns its sum, 15.") + codeCard("sums")) +
                article(t("查找接口签名", "Look up a signature"), para("标准库参考按模块列出导出类型和函数。搜索模块名或函数名，再进入模块查看参数与返回类型。", "The library reference lists exported types and functions by module. Search for a module or function name, then open a module to inspect parameters and return types.") + routeButton("stdlib", t("浏览标准库", "Browse the library"))),
            tools: () => article(t("运行与检查", "Run and check"), para("cel run 直接运行 .cer 文件。工程使用 run-project 指定入口模块；加上 --json 可以读取返回值、标准输出和诊断。", "cel run executes a .cer file. Use run-project with an entry module for a project. Add --json to inspect the return value, standard output, and diagnostics.") + cmd("cel run src/main.cer --json\ncel check my_app\ncel run-project my_app main --json")) +
                article(t("测试与交付", "Test and distribute"), para("cel test 运行语言测试。compile 生成可增量构建的 .ccm 模块，pack 生成可交付给 Cel 运行时的 .cpl 包。build 使用 LLVM 生成原生可执行文件，需要 clang 和平台链接器。", "cel test runs language tests. compile emits .ccm modules for incremental builds. pack creates a .cpl bundle for the Cel runtime. build uses LLVM to produce a native executable and requires clang and a platform linker.") + cmd("cel test my_app/tests\ncel compile my_app\ncel pack my_app\ncel build my_app"))
        };
        const intro = topic === "matching" ? t("把模式直接写进函数头。Cel 从上往下尝试同名子句，选中第一条模式和守卫都匹配的子句，并把取出的数据交给函数体。", "Put patterns directly in a function head. Cel tries clauses in order, selects the first whose patterns and guard match, and makes the bound values available in its body.") : t("按主题查阅语法、消息模型和工程工具。", "Explore the syntax, message model, and project tools by topic.");
        page.innerHTML = `<div class="site-wrap sub-wrap">${crumbs(label, ["docs", t("文档中心", "Documentation")])}${pageHead(label, intro)}<div class="doc-layout">
      <nav class="doc-nav" aria-label="${esc(title)}">${topics.map(([id, zh, en]) => `<a href="${href(`docs/${id}`)}"${id === topic ? ' aria-current="page"' : ""}>${t(zh, en)}</a>`).join("")}</nav>
      <div class="doc-content" aria-label="${esc(label)}">${bodies[topic]()}<a class="text-link" href="${furtherLink}">${t("深入阅读本主题", "Read more about this topic")} →</a></div></div></div>`;
    }
    function library(moduleName, queryString) {
        const all = window.CelStdlib;
        const version = navigationVersion;
        let helpBySymbol = {};
        const title = t("标准库参考", "Standard library");
        if (moduleName && !Object.prototype.hasOwnProperty.call(all, moduleName))
            return missing();
        const params = new URLSearchParams(queryString);
        const route = moduleName ? `stdlib/${encodeURIComponent(moduleName)}` : "stdlib";
        const entries = moduleName ? Object.entries(all[moduleName]) : [];
        const modules = Object.entries(all);
        const requested = params.get("symbol");
        const selected = moduleName && requested && Object.prototype.hasOwnProperty.call(all[moduleName], requested) ? requested : null;
        const origin = params.get("from") || "";
        const moduleQuery = params.get("q") || "";
        const indexRoute = "stdlib" + (origin ? `?q=${encodeURIComponent(origin)}` : "");
        const moduleParams = new URLSearchParams();
        if (moduleQuery)
            moduleParams.set("q", moduleQuery);
        if (origin)
            moduleParams.set("from", origin);
        const moduleRoute = route + (moduleParams.size ? `?${moduleParams}` : "");
        const caption = moduleName ? t(`在 ${moduleName} 中搜索`, `Search ${moduleName}`) : t("搜索标准库", "Search the library");
        const querySize = 24;
        const byName = new Intl.Collator("en", { numeric: true });
        let visible = querySize;
        function symbolRoute(name, key) {
            const query = new URLSearchParams({ symbol: key });
            const indexQuery = moduleName ? origin : search.value.trim();
            if (indexQuery)
                query.set("from", indexQuery);
            const localQuery = selected ? moduleQuery : search.value.trim();
            if (moduleName && localQuery)
                query.set("q", localQuery);
            return href(`stdlib/${encodeURIComponent(name)}?${query}`);
        }
        const indexLabel = origin ? t(`“${origin}”的搜索结果`, `Results for “${origin}”`) : title;
        const trail = selected && moduleName
            ? `<nav class="crumbs" aria-label="${t("面包屑", "Breadcrumb")}"><a href="${href()}">Cel</a><span>/</span><a href="${esc(href(indexRoute))}">${esc(indexLabel)}</a><span>/</span><a href="${esc(href(moduleRoute))}">${esc(moduleName)}</a></nav>`
            : moduleName ? crumbs(moduleName, [indexRoute, indexLabel]) : crumbs(title);
        page.innerHTML = `<div class="site-wrap sub-wrap stdlib-page">${trail}
      ${selected ? `<header class="api-detail-head"><h1>${esc(selected)}</h1></header>` : pageHead(moduleName || title, moduleName ? t("按名称或说明查找接口。函数名后面的数字表示参数个数。", "Find a symbol by name or description. The number after a function name is its parameter count.") : t("按模块浏览，或输入函数、类型的名称查找签名和示例。", "Browse by module, or find signatures and examples by function or type name."))}${!moduleName && !selected ? `<p class="stdlib-ecosystem-note"><a class="text-link" href="${href("docs/read/ecosystem-overview")}">${t("阅读《Cel 标准库与官方生态全景》：了解 90 个内置模块分层、六大 Tier-2 生产库与 e-asi 10 大官方工程库选型", "Read the Standard Library & Ecosystem Overview: 90 built-in modules by domain, six Tier-2 production libraries, and 10 official e-asi packages")} ${arrow}</a></p>` : ""}
      <div class="stdlib-search"${selected ? " hidden" : ""}><label for="stdlib-query">${esc(caption)}</label><div class="api-search-row"><div class="api-search-field"><input id="stdlib-query" type="search" autocomplete="off" placeholder="${moduleName ? t("函数名、类型或关键词", "Function, type, or keyword") : t("例如 lists:map 或 fs::FileInfo", "e.g. lists:map or fs::FileInfo")}"><button type="button" class="api-clear" aria-label="${t("清除搜索", "Clear search")}" hidden>×</button></div><output for="stdlib-query" aria-live="polite"></output></div></div>
      <div class="api-help-status" role="status"></div>
      <div class="api-results"></div><button type="button" class="site-btn api-more" hidden></button></div>`;
        const search = page.querySelector("input");
        const clear = page.querySelector(".api-clear");
        const output = page.querySelector("output");
        const results = page.querySelector(".api-results");
        const more = page.querySelector(".api-more");
        search.value = selected ? "" : requested || moduleQuery;
        function symbolCount(count) { return t(`${count} 项接口`, `${count} ${count === 1 ? "symbol" : "symbols"}`); }
        function moduleCount(count) { return t(`${count} 个模块`, `${count} ${count === 1 ? "module" : "modules"}`); }
        function moduleGrid(items) {
            const query = search.value.trim();
            return `<div class="module-grid">${items.map(([name, symbols]) => {
                const route = `stdlib/${encodeURIComponent(name)}` + (query ? `?from=${encodeURIComponent(query)}` : "");
                const count = Object.keys(symbols).length;
                return `<a class="module-link" href="${esc(href(route))}"><b>${esc(name)}</b><small>${t(`${count} 项`, `${count} ${count === 1 ? "API" : "APIs"}`)}</small></a>`;
            }).join("")}</div>`;
        }
        function apiProse(text) {
            return text.split(/(`[^`\n]+`)/g).map((part, index) => index % 2 ? `<code>${esc(part.slice(1, -1))}</code>` : esc(part)).join("");
        }
        function overloads(key) {
            if (!moduleName || !/\/\d+$/.test(key))
                return "";
            const prefix = key.slice(0, key.lastIndexOf("/") + 1);
            const related = entries.map(([name]) => name).filter(name => name.startsWith(prefix))
                .sort((left, right) => Number(left.slice(prefix.length)) - Number(right.slice(prefix.length)));
            if (related.length < 2)
                return "";
            const label = t("同名重载", "Overloads");
            return `<nav class="api-overloads" aria-label="${label}"><span>${label}</span>${related.map(name => `<a href="${esc(symbolRoute(moduleName, name))}"${name === key ? ' aria-current="page"' : ""}>${esc(name.slice(name.indexOf(":") + 1))}</a>`).join("")}</nav>`;
        }
        function card(key, signature) {
            const help = helpBySymbol[key];
            const example = /\/\d+$/.test(key) ? help?.example : undefined;
            const local = example?.execution === "local";
            const title = selected || !moduleName ? "" : `<h2><a href="${esc(symbolRoute(moduleName, key))}">${esc(key)}</a></h2>`;
            const signatureBlock = `<pre class="api-declaration"><code>${esc(signature)}</code></pre>`;
            const description = help?.description[lang] ? `<p>${apiProse(help.description[lang])}</p>` : "";
            if (!example)
                return `<article class="signature">${title}${signatureBlock}${description}</article>`;
            const badge = local ? t("需本机环境", "Local environment required") : t("可在线运行", "Runs online");
            const note = example.note?.[lang] || (local ? t("可在编辑器中修改源码。运行此例需要在本机准备它所使用的系统资源。", "You can edit this example in the site editor. To run it, prepare its required system resources locally.") : "");
            return `<article class="signature api-function" data-api-key="${esc(key)}" tabindex="0" aria-keyshortcuts="Alt+Enter" aria-label="${esc(key)}">
        <div class="api-title">${title}<span class="api-capability${local ? " local" : ""}">${badge}</span></div>
        ${signatureBlock}${description}${note ? `<p class="api-note${local ? " local" : ""}">${apiProse(note)}</p>` : ""}
        <div class="api-actions"><button class="site-btn api-open" type="button" aria-label="${esc(t("在编辑器中打开 " + key, "Open " + key + " in the editor"))}" title="${esc(t("在编辑器中打开（Alt + Enter）", "Open in editor (Alt + Enter)"))}">${local ? t("编辑本机示例", "Edit local example") : t("打开在线示例", "Open online example")} <span aria-hidden="true">→</span></button>
        <details><summary>${t("查看源码", "View source")}</summary><pre class="api-example" tabindex="0"><code>${code(example.source)}</code></pre></details></div></article>`;
        }
        function openExample(element) {
            const key = element.closest("[data-api-key]")?.getAttribute("data-api-key");
            if (!key || !moduleName)
                return;
            const example = helpBySymbol[key]?.example;
            if (!example)
                return;
            const local = example.execution === "local";
            const titles = { zh: key + (local ? " · 本机运行" : ""), en: key + (local ? " · Local run" : "") };
            const options = {
                id: `api-${moduleName}-${key}`, title: titles[lang], titles,
                filename: `${key.replace(/[^a-z0-9_]+/gi, "_")}.cer`, mode: "program", environment: example.execution,
                note: example.note, previousDefault: example.previousDefault
            };
            const open = () => window.CelEditor?.open(example.source, options);
            if (window.CelEditor)
                open();
            else
                void ensureEditor().then(open).catch(() => { });
        }
        results.addEventListener("click", event => {
            if (event.target instanceof Element && event.target.closest(".api-open"))
                openExample(event.target);
        });
        results.addEventListener("keydown", event => {
            if (event.altKey && event.key === "Enter" && !event.ctrlKey && !event.metaKey && !event.shiftKey
                && event.target instanceof Element && event.target.closest("[data-api-key]")) {
                event.preventDefault();
                if (!event.repeat)
                    openExample(event.target);
            }
        });
        function show() {
            if (selected && moduleName) {
                results.innerHTML = overloads(selected) + card(selected, all[moduleName][selected]);
                return;
            }
            const query = search.value.trim().toLowerCase();
            clear.hidden = !search.value;
            const normalized = query.replace(/::|\./g, ":");
            const words = normalized.split(/\s+/);
            function matchRank(name, key) {
                const short = (key.includes(":") ? key.split(":").pop() : key.replace(/^\w+\s+/, "")).toLowerCase();
                const full = name.toLowerCase() + ":" + short;
                if (normalized === full || normalized === short || normalized === short.replace(/\/\d+$/, "") || normalized === full.replace(/\/\d+$/, ""))
                    return 0;
                if (short.startsWith(normalized) || full.startsWith(normalized))
                    return 1;
                const haystack = full + " " + key.toLowerCase();
                return words.every(word => haystack.includes(word)) ? 2 : 3;
            }
            let total = 0;
            if (moduleName) {
                const matching = query ? entries.map(([key, signature]) => ({ key, signature, rank: matchRank(moduleName, key) }))
                    .filter(({ key, rank }) => rank < 3 || helpBySymbol[key]?.description[lang].toLowerCase().includes(query))
                    .sort((a, b) => a.rank - b.rank).map(({ key, signature }) => [key, signature]) : entries;
                total = matching.length;
                results.innerHTML = matching.slice(0, visible).map(([key, signature]) => card(key, signature)).join("");
                output.textContent = symbolCount(total);
            }
            else if (!query) {
                results.innerHTML = moduleGrid(modules);
                output.textContent = moduleCount(modules.length);
                more.hidden = true;
                return;
            }
            else {
                const foundModules = modules.filter(([name]) => name.toLowerCase().includes(query));
                const foundSymbols = modules.flatMap(([name, symbols]) => Object.entries(symbols)
                    .map(([key, signature]) => ({ name, key, signature, rank: matchRank(name, key) }))
                    .filter(hit => hit.rank < 3)).sort((a, b) => a.rank - b.rank || byName.compare(a.name, b.name) || byName.compare(a.key, b.key));
                total = foundSymbols.length;
                const moduleList = foundModules.length ? `<h2 class="api-result-title">${t("匹配模块", "Matching modules")}</h2>${moduleGrid(foundModules)}` : "";
                const symbolList = total ? `<h2 class="api-result-title">${t("匹配接口", "Matching symbols")}</h2><div class="api-hit-list">${foundSymbols.slice(0, visible).map(({ name, key, signature }) => {
                    const label = key.includes(":") ? key : name + "::" + key.replace(/^\w+\s+/, "");
                    return `<a href="${esc(symbolRoute(name, key))}" class="api-hit"><span><b>${esc(label)}</b><small>${esc(signature)}</small></span><span aria-hidden="true">→</span></a>`;
                }).join("")}</div>` : "";
                results.innerHTML = moduleList + symbolList;
                output.textContent = moduleCount(foundModules.length) + " · " + symbolCount(total);
            }
            if (!results.childElementCount) {
                const wider = moduleName ? ` <a href="${esc(href(`stdlib?q=${encodeURIComponent(search.value.trim())}`))}">${t("搜索全部模块", "Search all modules")} →</a>` : "";
                results.innerHTML = `<p class="api-empty">${t("没有匹配结果。请尝试其他名称或缩短关键词。", "No matches. Try a different name or a shorter search term.")}${wider}</p>`;
            }
            more.hidden = total <= visible;
            more.textContent = t(`显示更多（剩余 ${Math.max(0, total - visible)} 项）`, `Show more (${Math.max(0, total - visible)} remaining)`);
        }
        function updateSearch() {
            visible = querySize;
            const query = search.value.trim();
            const updated = new URLSearchParams();
            if (query)
                updated.set("q", query);
            if (origin && moduleName)
                updated.set("from", origin);
            path = route + (updated.size ? `?${updated}` : "");
            history.replaceState(null, "", href(path));
            const switcher = header.querySelector(".lang-switch");
            switcher.setAttribute("href", href(path, lang === "zh" ? "en" : "zh"));
            show();
        }
        search.addEventListener("input", updateSearch);
        clear.addEventListener("click", () => {
            search.value = "";
            updateSearch();
            search.focus();
        });
        more.addEventListener("click", () => {
            const before = visible;
            visible += querySize;
            show();
            const next = results.querySelectorAll(moduleName ? ".signature" : ".api-hit")[before];
            if (next) {
                next.tabIndex = 0;
                next.focus({ preventScroll: true });
                next.scrollIntoView({ block: "nearest" });
            }
        });
        async function loadHelp(name) {
            const status = page.querySelector(".api-help-status");
            status.textContent = t("正在加载接口说明…", "Loading API help…");
            let request = apiHelpRequests.get(name);
            if (!request) {
                request = fetch(`/api-help/${encodeURIComponent(name)}.json`).then(async (response) => {
                    if (!response.ok)
                        throw new Error(String(response.status));
                    return await response.json();
                }).catch(error => { apiHelpRequests.delete(name); throw error; });
                apiHelpRequests.set(name, request);
            }
            try {
                const loaded = await request;
                if (version !== navigationVersion)
                    return;
                helpBySymbol = loaded;
                status.textContent = "";
                show();
            }
            catch {
                if (version !== navigationVersion)
                    return;
                status.innerHTML = `${t("接口说明未能加载。", "API help could not be loaded.")} <button type="button">${t("重试", "Retry")}</button>`;
                status.querySelector("button").addEventListener("click", () => { void loadHelp(name); });
            }
        }
        show();
        if (moduleName)
            void loadHelp(moduleName);
    }
    function examples(topic) {
        const title = t("代码示例", "Code examples");
        const links = exampleTopics.map(({ id, title }) => `<a href="${href("examples?topic=" + id)}" data-jump="examples-${id}"${topic === id ? ' aria-current="location"' : ""}>${esc(pair(title))}</a>`).join("");
        const sections = exampleTopics.map(({ id, title, entries }) => {
            const cards = Object.entries(entries).map(([sampleId, sample]) => `<article class="example-card"><h3>${esc(pair(sample.title))}</h3><p>${esc(pair(sample.summary))}</p>${codeCard(sampleId)}</article>`).join("");
            return `<section class="example-section" aria-labelledby="examples-${id}"><div class="section-title">
        <h2 id="examples-${id}" tabindex="-1">${esc(pair(title))}</h2>
        <a class="section-link" href="${href("examples")}" data-jump="example-topics">${t("返回目录", "Back to topics")} <span aria-hidden="true">↑</span></a></div>
        <div class="example-grid">${cards}</div></section>`;
        }).join("");
        page.innerHTML = `<div class="site-wrap sub-wrap">${crumbs(title)}
      <div class="examples-intro">${pageHead(title, t("每个示例都是一段完整的 Cel 程序。在右侧编辑器里改一行，看看结果怎么变。", "Each example is a complete Cel program. Open one in the editor, change a line, and see how the result changes."))}
        <a class="section-link" href="${href("docs/read/language-reference")}">${t("完整语法参考", "Full language reference")} ${arrow}</a></div>
      <nav class="start-steps" id="example-topics" tabindex="-1" aria-label="${t("示例目录", "Example topics")}">${links}</nav>
      ${sections}</div>`;
    }
    function missing() {
        const title = t("找不到此页", "Page not found");
        page.innerHTML = `<div class="site-wrap sub-wrap">${crumbs(title)}${pageHead(title, "")}${routeButton("", t("回到首页", "Back to home"), true)}</div>`;
    }
    function scheduleIdle(task, timeout = 800, delay = 0) {
        const win = window;
        if (delay > 0) {
            return window.setTimeout(() => {
                if (typeof win.requestIdleCallback === "function")
                    win.requestIdleCallback(task, { timeout });
                else
                    task();
            }, delay);
        }
        if (typeof win.requestIdleCallback === "function")
            return win.requestIdleCallback(task, { timeout });
        return window.setTimeout(task, 16);
    }
    function cancelIdle(handle) {
        const win = window;
        if (typeof win.cancelIdleCallback === "function")
            win.cancelIdleCallback(handle);
        clearTimeout(handle);
    }
    let fxWorker = null;
    let fxWorkerFailed = false;
    let fxNextSurfaceId = 1;
    const fxDeliveredCallbacks = new Map();
    window.CelFx = {
        acquire() {
            if (fxWorkerFailed || typeof Worker === "undefined")
                return null;
            if (!fxWorker) {
                try {
                    fxWorker = new Worker("/fx-worker.js");
                    fxWorker.addEventListener("message", (ev) => {
                        if (ev.data?.type === "map-delivered" && typeof ev.data.id === "number") {
                            fxDeliveredCallbacks.get(ev.data.id)?.();
                        }
                    });
                    fxWorker.addEventListener("error", () => {
                        fxWorkerFailed = true;
                        fxWorker = null;
                    });
                }
                catch {
                    fxWorkerFailed = true;
                    fxWorker = null;
                }
            }
            return fxWorker;
        },
        nextId() {
            return fxNextSurfaceId++;
        },
        onDelivered(id, callback) {
            fxDeliveredCallbacks.set(id, callback);
            return () => { fxDeliveredCallbacks.delete(id); };
        }
    };
    // Off-thread decorative hero background WebP pre-decoder
    const decodedBackdrops = new Set();
    const pendingBackdrops = new Set();
    function warmSectionBackdrop(sectionName) {
        const key = sectionName || "home";
        const asset = key === "home" ? "/actor-lightpaths.webp" : key === "start" ? "/start-lightpaths.webp" : "";
        if (!asset)
            return;
        if (decodedBackdrops.has(key)) {
            page.dataset.bgReady = key;
            return;
        }
        delete page.dataset.bgReady;
        if (pendingBackdrops.has(key))
            return;
        pendingBackdrops.add(key);
        scheduleIdle(() => {
            const img = new Image();
            img.decoding = "async";
            img.fetchPriority = "low";
            img.src = asset;
            const done = () => {
                pendingBackdrops.delete(key);
                decodedBackdrops.add(key);
                if ((page.dataset.section || "home") === key)
                    page.dataset.bgReady = key;
            };
            if (typeof img.decode === "function")
                img.decode().then(done, done);
            else {
                img.onload = done;
                img.onerror = done;
            }
        }, 600, 60);
    }
    const scriptLoads = new Map();
    function loadScript(src) {
        let pending = scriptLoads.get(src);
        if (!pending) {
            pending = new Promise((resolve, reject) => {
                const script = document.createElement("script");
                script.src = src;
                script.async = true;
                script.onload = () => resolve();
                script.onerror = () => {
                    scriptLoads.delete(src);
                    reject(new Error(`Failed to load ${src}`));
                };
                document.head.appendChild(script);
            });
            scriptLoads.set(src, pending);
        }
        return pending;
    }
    const stylePromises = new Map();
    function loadStyle(href, markerAttr) {
        let pending = stylePromises.get(href);
        if (!pending) {
            pending = new Promise(resolve => {
                const link = document.createElement("link");
                link.rel = "stylesheet";
                link.href = href;
                if (markerAttr)
                    link.dataset[markerAttr] = "true";
                let settled = false;
                const finish = () => { if (!settled) {
                    settled = true;
                    resolve();
                } };
                link.onload = finish;
                link.onerror = finish;
                window.setTimeout(finish, 180);
                document.head.appendChild(link);
            });
            stylePromises.set(href, pending);
        }
        return pending;
    }
    async function ensureStdlib() {
        if (!window.CelStdlib)
            await loadScript("stdlib-data.js");
    }
    async function ensureGuide() {
        void loadStyle("guide.css");
        if (!window.CelGuide) {
            await Promise.all([loadScript("guide-data.js"), loadScript("guide-workshop.js")]);
            await loadScript("guide.js");
        }
    }
    async function ensureReading() {
        if (!window.CelReading) {
            await Promise.all([loadScript("performance-reading.js"), loadScript("reading.js?v=2")]);
        }
    }
    const isEditorHydrated = () => Boolean(window.CelEditor && !window.CelEditor.__stub);
    let editorLoading = null;
    let brandLoading = null;
    let enhancementsScheduled = false;
    // Lightweight 0 ms right-edge editor handle stub so editor.js (26 KB) + editor.css (7 KB)
    // stay completely off the critical path and hydrate smoothly in background idle time or on demand.
    const editorRoot = document.getElementById("cel-editor");
    let stubEdge = null;
    function syncEditorStubLanguage() {
        if (!stubEdge || isEditorHydrated())
            return;
        const label = stubEdge.querySelector("[data-stub-title]");
        if (label)
            label.textContent = lang === "en" ? "Code editor" : "代码编辑器";
        stubEdge.setAttribute("aria-label", lang === "en" ? "Open code editor" : "展开代码编辑器");
    }
    function mountEditorStub() {
        if (isEditorHydrated() || stubEdge)
            return;
        editorRoot.innerHTML = `<button class="ce-edge" type="button" aria-expanded="false"><span aria-hidden="true">‹/›</span><span data-stub-title></span></button>`;
        stubEdge = editorRoot.querySelector(".ce-edge");
        syncEditorStubLanguage();
        stubEdge?.addEventListener("pointerenter", () => { void ensureEditor().catch(() => { }); }, { passive: true });
        stubEdge?.addEventListener("focus", () => { void ensureEditor().catch(() => { }); });
        stubEdge?.addEventListener("click", () => { window.CelEditor.open(); });
    }
    window.CelEditor = {
        __stub: true,
        open(source, options) {
            stubEdge?.setAttribute("aria-busy", "true");
            void ensureEditor()
                .then(() => {
                if (isEditorHydrated())
                    window.CelEditor.open(source, options);
            })
                .catch(() => { })
                .finally(() => { stubEdge?.removeAttribute("aria-busy"); });
        },
        setLanguage(nextLang) {
            lang = nextLang === "en" ? "en" : "zh";
            syncEditorStubLanguage();
        }
    };
    mountEditorStub();
    function wasEditorPreviouslyOpen() {
        try {
            const raw = localStorage.getItem("cel.website.editor.v1");
            if (!raw || !raw.includes('"open":true'))
                return false;
            return JSON.parse(raw)?.open === true;
        }
        catch {
            return false;
        }
    }
    function ensureEditor() {
        if (isEditorHydrated())
            return Promise.resolve();
        if (!editorLoading) {
            editorLoading = Promise.all([loadStyle("/editor.css", "ceStyle"), loadScript("editor.js?v=2")]).then(() => {
                stubEdge = null;
                if (isEditorHydrated())
                    window.CelEditor.setLanguage(lang);
            }).catch(error => {
                editorLoading = null;
                throw error;
            });
        }
        return editorLoading;
    }
    function ensureBrand() {
        if (customElements.get("cel-signal"))
            return Promise.resolve();
        if (!brandLoading) {
            brandLoading = loadScript("brand.js").catch(error => {
                brandLoading = null;
                throw error;
            });
        }
        return brandLoading;
    }
    function scheduleEnhancements() {
        const startQueue = () => {
            const restoreOpenEditor = wasEditorPreviouslyOpen();
            if (restoreOpenEditor) {
                scheduleIdle(() => { void ensureEditor().catch(() => { }); }, 250, 0);
            }
            scheduleIdle(() => {
                void ensureBrand().catch(() => { });
            }, 900, 260);
            const saveData = Boolean(navigator.connection?.saveData);
            if (!restoreOpenEditor && !saveData) {
                scheduleIdle(() => {
                    void ensureEditor().catch(() => { });
                }, 2400, 1100);
            }
        };
        if (document.readyState === "complete")
            startQueue();
        else
            window.addEventListener("load", startQueue, { once: true });
    }
    function updateTitle(section) {
        const title = page.querySelector("h1")?.textContent?.trim();
        document.title = section && title ? `${title} · Cel` : t("Cel 编程语言", "The Cel Programming Language");
    }
    function runLazy(version, section, loader, onReady) {
        page.innerHTML = `<div class="site-wrap sub-wrap"><p class="api-empty">${t("正在加载页面内容…", "Loading page…")}</p></div>`;
        void loader().then(() => {
            if (version !== navigationVersion)
                return;
            onReady();
            updateTitle(section);
        }).catch(() => {
            if (version !== navigationVersion)
                return;
            page.innerHTML = `<div class="site-wrap sub-wrap"><p class="api-empty">${t("页面脚本加载失败，请刷新重试。", "Failed to load page script. Please refresh.")}</p></div>`;
        });
    }
    function render() {
        const version = ++navigationVersion;
        const oldPath = path;
        const oldLanguage = lang;
        const match = /^#\/(zh|en)(?:\/(.*))?$/.exec(location.hash);
        if (!match) {
            let preferred = "zh";
            try {
                if (localStorage.getItem("cel-site-language") === "en")
                    preferred = "en";
            }
            catch { }
            history.replaceState(null, "", href("", preferred));
        }
        const segments = location.hash.slice(2).split("/");
        lang = segments.shift() === "en" ? "en" : "zh";
        path = segments.join("/").replace(/\/+$/, "");
        const previousSection = oldLanguage !== lang && oldPath === path && window.scrollY > 0
            ? Array.from(page.querySelectorAll(".original-body :is(h2,h3,h4,h5,h6)[id]")).reverse()
                .find(heading => heading.getBoundingClientRect().top <= 100)?.id
            : undefined;
        try {
            localStorage.setItem("cel-site-language", lang);
        }
        catch { }
        document.documentElement.lang = lang === "zh" ? "zh-CN" : "en";
        if (disposeMap) {
            disposeMap();
            disposeMap = null;
        }
        chrome();
        const [route, query = ""] = path.split("?");
        const [section, part, ...rest] = route.split("/");
        const activeSection = section || "home";
        page.dataset.section = activeSection;
        warmSectionBackdrop(activeSection);
        shell.classList.toggle("reading-view", section === "docs" && part === "read");
        if (!section)
            home();
        else if (section === "learn") {
            if (window.CelGuide)
                window.CelGuide.render({ lang, path, root: page });
            else
                runLazy(version, section, ensureGuide, () => window.CelGuide?.render({ lang, path, root: page }));
        }
        else if (section === "docs" && part === "read" && rest.length === 1 && rest[0]) {
            if (window.CelReading)
                void reader(rest[0], new URLSearchParams(query).get("section"), previousSection, version);
            else
                runLazy(version, section, ensureReading, () => void reader(rest[0], new URLSearchParams(query).get("section"), previousSection, version));
        }
        else if (rest.length)
            missing();
        else if (section === "start" && !part)
            start(new URLSearchParams(query).get("step"));
        else if (section === "docs" && !part)
            docsHub();
        else if (section === "docs" && (part === "guides" || part === "design" || part === "performance")) {
            if (window.CelReading)
                curated(part);
            else
                runLazy(version, section, ensureReading, () => curated(part));
        }
        else if (section === "docs")
            docs(part, new URLSearchParams(query));
        else if (section === "stdlib") {
            if (window.CelStdlib)
                library(part, query);
            else
                runLazy(version, section, ensureStdlib, () => library(part, query));
        }
        else if (section === "examples" && !part)
            examples(new URLSearchParams(query).get("topic"));
        else
            missing();
        updateTitle(section);
        document.querySelector('meta[name="description"]').content = t("Cel 编程语言的学习指南、语言参考、标准库与在线代码编辑器。", "The Cel language guide, documentation, standard library, and online code editor.");
        window.CelEditor.setLanguage(lang);
        if (!enhancementsScheduled) {
            enhancementsScheduled = true;
            scheduleEnhancements();
        }
        if (mounted) {
            page.focus({ preventScroll: true });
            window.scrollTo(0, 0);
        }
        if (section === "start" && !part) {
            const step = new URLSearchParams(query).get("step");
            if (step)
                scrollToSection("start-" + step);
        }
        else if (route === "docs/matching") {
            const example = new URLSearchParams(query).get("example");
            if (example)
                scrollToSection("pattern-" + example);
        }
        else if (route === "examples") {
            const topic = new URLSearchParams(query).get("topic");
            if (topic)
                scrollToSection("examples-" + topic);
        }
        mounted = true;
    }
    shell.addEventListener("click", event => {
        if (!(event.target instanceof Element))
            return;
        const trigger = event.target.closest("[data-sample]");
        if (trigger) {
            const id = trigger.dataset.sample || "", sample = samples[id];
            if (sample) {
                window.CelEditor.open(sample.source, {
                    id: `site-${id}`,
                    title: pair(sample.title),
                    titles: { zh: sample.title[0], en: sample.title[1] },
                    filename: sample.file,
                    mode: "program"
                });
            }
        }
        const copy = event.target.closest("[data-copy-command]");
        if (copy)
            void copyCommand(copy);
        const jump = event.target.closest("a[data-jump]");
        if (jump?.hash === location.hash && !event.ctrlKey && !event.metaKey && !event.shiftKey && !event.altKey) {
            event.preventDefault();
            scrollToSection(jump.dataset.jump);
        }
        if (event.target.closest("#skip")) {
            event.preventDefault();
            page.focus();
            page.scrollIntoView();
        }
    });
    const warmEditor = (event) => {
        if (!(event.target instanceof Element) || isEditorHydrated())
            return;
        if (event.target.closest("[data-sample], .api-open, .code-edit"))
            void ensureEditor().catch(() => { });
    };
    shell.addEventListener("pointerover", warmEditor, { passive: true });
    shell.addEventListener("focusin", warmEditor);
    document.addEventListener("click", event => {
        if (!(event.target instanceof Element) || !header.firstElementChild?.classList.contains("menu-open"))
            return;
        const link = event.target.closest(".main-nav a");
        if (link || !event.target.closest(".nav-toggle, .main-nav"))
            setMenu(false);
        if (link?.hash === location.hash)
            header.querySelector(".nav-toggle")?.focus();
    });
    header.addEventListener("keydown", event => {
        const menu = header.querySelector('.nav-toggle[aria-expanded="true"]');
        if (event.key === "Escape" && menu) {
            event.preventDefault();
            setMenu(false);
            menu.focus();
        }
    });
    window.addEventListener("hashchange", render);
    render();
})();
