//! Private call targets used only by managed Actor table, Packet4, and C1M Process lowering.
use std::collections::{BTreeSet, HashMap, HashSet};
use celc_parser::{self as ast, Expr, Function, Item, Program, Statement};

pub const PROC_INLINE_STUB_PREFIX: &str = "__cel_owned_async_p_";

const STD_PROC_STUBS: &[(&str, &str)] = &[
    ("std::time::unix_ms", "__cel_owned_async_p_std__time__unix_ms"),
    ("std::process::args", "__cel_owned_async_p_std__process__args"),
    ("std::process::shutdown_requested", "__cel_owned_async_p_std__process__shutdown_requested"),
    ("std::process::request_shutdown", "__cel_owned_async_p_std__process__request_shutdown"),
    ("std::pg::self_pid", "__cel_owned_async_p_std__pg__self_pid"),
    ("std::pg::start", "__cel_owned_async_p_std__pg__start"),
    ("std::pg::join", "__cel_owned_async_p_std__pg__join"),
    ("std::pg::leave", "__cel_owned_async_p_std__pg__leave"),
    ("std::pg::members", "__cel_owned_async_p_std__pg__members"),
    ("std::pg::local_members", "__cel_owned_async_p_std__pg__local_members"),
    ("std::pg::groups", "__cel_owned_async_p_std__pg__groups"),
    ("std::pg::local_groups", "__cel_owned_async_p_std__pg__local_groups"),
    ("std::crypto::strong_rand_bytes", "__cel_owned_async_p_std__crypto__strong_rand_bytes"),
    ("std::crypto::strong_rand_bytes_timeout", "__cel_owned_async_p_std__crypto__strong_rand_bytes_timeout"),
    ("std::os::getenv", "__cel_owned_async_p_std__os__getenv"),
    ("std::os::getenv_timeout", "__cel_owned_async_p_std__os__getenv_timeout"),
    ("std::fs::size", "__cel_owned_async_p_std__fs__size"),
    ("std::fs::size_timeout", "__cel_owned_async_p_std__fs__size_timeout"),
    ("std::fs::is_regular", "__cel_owned_async_p_std__fs__is_regular"),
    ("std::fs::is_regular_timeout", "__cel_owned_async_p_std__fs__is_regular_timeout"),
    ("std::fs::is_dir", "__cel_owned_async_p_std__fs__is_dir"),
    ("std::fs::is_dir_timeout", "__cel_owned_async_p_std__fs__is_dir_timeout"),
    ("std::fs::read", "__cel_owned_async_p_std__fs__read"),
    ("std::fs::read_timeout", "__cel_owned_async_p_std__fs__read_timeout"),
    ("std::fs::read_text", "__cel_owned_async_p_std__fs__read_text"),
    ("std::fs::read_text_timeout", "__cel_owned_async_p_std__fs__read_text_timeout"),
    ("std::fs::read_range", "__cel_owned_async_p_std__fs__read_range"),
    ("std::fs::read_range_timeout", "__cel_owned_async_p_std__fs__read_range_timeout"),
    ("std::fs::write", "__cel_owned_async_p_std__fs__write"),
    ("std::fs::write_timeout", "__cel_owned_async_p_std__fs__write_timeout"),
    ("std::fs::write_text", "__cel_owned_async_p_std__fs__write_text"),
    ("std::fs::write_text_timeout", "__cel_owned_async_p_std__fs__write_text_timeout"),
    ("std::fs::append", "__cel_owned_async_p_std__fs__append"),
    ("std::fs::append_timeout", "__cel_owned_async_p_std__fs__append_timeout"),
    ("std::fs::append_text", "__cel_owned_async_p_std__fs__append_text"),
    ("std::fs::append_text_timeout", "__cel_owned_async_p_std__fs__append_text_timeout"),
    ("std::fs::delete", "__cel_owned_async_p_std__fs__delete"),
    ("std::fs::delete_timeout", "__cel_owned_async_p_std__fs__delete_timeout"),
    ("std::fs::make_dir", "__cel_owned_async_p_std__fs__make_dir"),
    ("std::fs::make_dir_timeout", "__cel_owned_async_p_std__fs__make_dir_timeout"),
    ("std::fs::ensure_dir", "__cel_owned_async_p_std__fs__ensure_dir"),
    ("std::fs::ensure_dir_timeout", "__cel_owned_async_p_std__fs__ensure_dir_timeout"),
    ("std::fs::read_file_info", "__cel_owned_async_p_std__fs__read_file_info"),
    ("std::fs::read_file_info_timeout", "__cel_owned_async_p_std__fs__read_file_info_timeout"),
    ("std::fs::list_dir", "__cel_owned_async_p_std__fs__list_dir"),
    ("std::fs::list_dir_timeout", "__cel_owned_async_p_std__fs__list_dir_timeout"),
    ("std::fs::del_dir", "__cel_owned_async_p_std__fs__del_dir"),
    ("std::fs::del_dir_timeout", "__cel_owned_async_p_std__fs__del_dir_timeout"),
    ("std::fs::rename", "__cel_owned_async_p_std__fs__rename"),
    ("std::fs::rename_timeout", "__cel_owned_async_p_std__fs__rename_timeout"),
    ("std::io::write_stderr", "__cel_owned_async_p_std__io__write_stderr"),
    ("std::io::write_stderr_timeout", "__cel_owned_async_p_std__io__write_stderr_timeout"),
    ("std::file::open", "__cel_owned_async_p_std__file__open"),
    ("std::file::open_timeout", "__cel_owned_async_p_std__file__open_timeout"),
    ("std::file::read", "__cel_owned_async_p_std__file__read"),
    ("std::file::read_timeout", "__cel_owned_async_p_std__file__read_timeout"),
    ("std::file::read_line", "__cel_owned_async_p_std__file__read_line"),
    ("std::file::read_line_timeout", "__cel_owned_async_p_std__file__read_line_timeout"),
    ("std::file::write", "__cel_owned_async_p_std__file__write"),
    ("std::file::write_timeout", "__cel_owned_async_p_std__file__write_timeout"),
    ("std::file::position", "__cel_owned_async_p_std__file__position"),
    ("std::file::position_timeout", "__cel_owned_async_p_std__file__position_timeout"),
    ("std::file::sync", "__cel_owned_async_p_std__file__sync"),
    ("std::file::sync_timeout", "__cel_owned_async_p_std__file__sync_timeout"),
    ("std::file::close", "__cel_owned_async_p_std__file__close"),
    ("std::file::close_timeout", "__cel_owned_async_p_std__file__close_timeout"),
];

fn proc_inline_stub_name(callee: &str) -> String {
    static TO_STUB: std::sync::OnceLock<HashMap<&'static str, &'static str>> =
        std::sync::OnceLock::new();
    if let Some(&stub) = TO_STUB
        .get_or_init(|| STD_PROC_STUBS.iter().copied().collect())
        .get(callee)
    {
        return stub.to_owned();
    }
    format!("{PROC_INLINE_STUB_PREFIX}{callee}")
}

pub fn inline_proc_callee(name: &str) -> Option<&str> {
    static BY_STUB: std::sync::OnceLock<HashMap<&'static str, &'static str>> =
        std::sync::OnceLock::new();
    if let Some(&callee) = BY_STUB
        .get_or_init(|| STD_PROC_STUBS.iter().map(|&(c, st)| (st, c)).collect())
        .get(name)
    {
        return Some(callee);
    }
    name.strip_prefix(PROC_INLINE_STUB_PREFIX)
}

pub fn is_suspending_proc_callee(callee: &str) -> bool {
    matches!(
        callee,
        ast::proc_syntax::PROC_RECV_WAIT
            | ast::proc_syntax::PROC_GS_WAIT_EVENT
            | ast::proc_syntax::PROC_GS_START
            | ast::proc_syntax::PROC_GS_START_MONITOR
            | ast::proc_syntax::PROC_EXIT_SELF
            | ast::proc_syntax::PROC_EXIT_SIGNAL
            | ast::proc_syntax::PROC_TCP_CONNECT
            | ast::proc_syntax::PROC_TCP_ACCEPT
            | ast::proc_syntax::PROC_TCP_READ
            | ast::proc_syntax::PROC_TCP_READ_EXACT
            | ast::proc_syntax::PROC_TCP_READ_PACKET
            | ast::proc_syntax::PROC_TCP_WRITE
            | ast::proc_syntax::PROC_TCP_WRITE_PACKET
            | ast::proc_syntax::PROC_TCP_WRITE_VECTORED
            | ast::proc_syntax::PROC_TLS_CONNECT
            | ast::proc_syntax::PROC_TLS_UPGRADE_CLIENT
            | ast::proc_syntax::PROC_TLS_HANDSHAKE
            | ast::proc_syntax::PROC_DNS_RESOLVE
            | ast::proc_syntax::PROC_H3_CONNECT
            | ast::proc_syntax::PROC_H3_ACCEPT
            | ast::proc_syntax::PROC_H3_ACCEPT_REQUEST
            | ast::proc_syntax::PROC_H3_READ_REQUEST
            | ast::proc_syntax::PROC_H3_RESPOND
            | ast::proc_syntax::PROC_H3_REQUEST
            | ast::proc_syntax::PROC_UDP_SEND
            | ast::proc_syntax::PROC_UDP_RECV
            | ast::proc_syntax::PROC_FS_WATCH_RECV
    ) || callee.starts_with("__cel_proc_gs_call__")
        || callee.starts_with("__cel_proc_recv_wait_take__")
        || callee.starts_with("__cel_proc_recv_wait_take_opt__")
}

pub struct TablePoint {
    name: &'static str,
    stub: &'static str,
    pub module: &'static str,
    pub operation: &'static str,
    pub arguments: usize,
    pub output: &'static str,
}

const POINTS: &[TablePoint] = &[
    // std::table point operations
    TablePoint { name: "std::table::new", stub: "__cel_owned_async_table_new", module: "table", operation: "new", arguments: 2, output: "u64" },
    TablePoint { name: "std::table::new_unbounded", stub: "__cel_owned_async_table_new_unbounded", module: "table", operation: "new_unbounded", arguments: 0, output: "u64" },
    TablePoint { name: "std::table::whereis", stub: "__cel_owned_async_table_whereis", module: "table", operation: "whereis", arguments: 1, output: "Option<u64>" },
    TablePoint { name: "std::ordered_set_table::whereis", stub: "__cel_owned_async_ord_whereis", module: "ordered_set_table", operation: "whereis", arguments: 1, output: "Option<u64>" },
    TablePoint { name: "std::cache_table::whereis", stub: "__cel_owned_async_cache_whereis", module: "cache_table", operation: "whereis", arguments: 1, output: "Option<u64>" },
    TablePoint { name: "std::bag_table::whereis", stub: "__cel_owned_async_bag_whereis", module: "bag_table", operation: "whereis", arguments: 1, output: "Option<u64>" },
    TablePoint { name: "std::duplicate_bag_table::whereis", stub: "__cel_owned_async_dbag_whereis", module: "duplicate_bag_table", operation: "whereis", arguments: 1, output: "Option<u64>" },
    TablePoint { name: "std::zset_table::whereis", stub: "__cel_owned_async_zset_whereis", module: "zset_table", operation: "whereis", arguments: 1, output: "Option<u64>" },
    TablePoint { name: "std::ets::whereis", stub: "__cel_owned_async_ets_whereis", module: "ets", operation: "whereis", arguments: 1, output: "Option<u64>" },
    TablePoint { name: "std::ets::register_name", stub: "__cel_owned_async_ets_register_name", module: "ets", operation: "register_name", arguments: 2, output: "bool" },
    TablePoint { name: "std::ets::set_access", stub: "__cel_owned_async_ets_set_access", module: "ets", operation: "set_access", arguments: 2, output: "bool" },
    TablePoint { name: "std::ets::self_id", stub: "__cel_owned_async_ets_self_id", module: "ets", operation: "self_id", arguments: 0, output: "u64" },
    TablePoint { name: "std::ets::owner_id", stub: "__cel_owned_async_ets_owner_id", module: "ets", operation: "owner_id", arguments: 1, output: "u64" },
    TablePoint { name: "std::ets::set_heir", stub: "__cel_owned_async_ets_set_heir", module: "ets", operation: "set_heir", arguments: 2, output: "bool" },
    TablePoint { name: "std::ets::give_away", stub: "__cel_owned_async_ets_give_away", module: "ets", operation: "give_away", arguments: 2, output: "bool" },
    TablePoint { name: "std::table::close", stub: "__cel_owned_async_table_close", module: "table", operation: "close", arguments: 1, output: "bool" },
    TablePoint { name: "std::table::scan", stub: "__cel_owned_async_table_scan", module: "table", operation: "scan", arguments: 3, output: "{u64, Vec<{Binary, Binary}>}" },
    TablePoint { name: "std::table::get", stub: "__cel_owned_async_table_get", module: "table", operation: "get", arguments: 2, output: "Option<Binary>" },
    TablePoint { name: "std::table::put", stub: "__cel_owned_async_table_put", module: "table", operation: "put", arguments: 3, output: "bool" },
    TablePoint { name: "std::table::put_if_absent", stub: "__cel_owned_async_table_put_if_absent", module: "table", operation: "put_if_absent", arguments: 3, output: "bool" },
    TablePoint { name: "std::table::remove", stub: "__cel_owned_async_table_remove", module: "table", operation: "remove", arguments: 2, output: "bool" },
    TablePoint { name: "std::table::len", stub: "__cel_owned_async_table_len", module: "table", operation: "len", arguments: 1, output: "u64" },
    TablePoint { name: "std::table::used_bytes", stub: "__cel_owned_async_table_used_bytes", module: "table", operation: "used_bytes", arguments: 1, output: "u64" },
    TablePoint { name: "std::table::clear", stub: "__cel_owned_async_table_clear", module: "table", operation: "clear", arguments: 1, output: "u64" },
    TablePoint { name: "std::table::get_versioned", stub: "__cel_owned_async_table_get_versioned", module: "table", operation: "get_versioned", arguments: 2, output: "Option<{u64, Binary}>" },
    TablePoint { name: "std::table::compare_exchange", stub: "__cel_owned_async_table_compare_exchange", module: "table", operation: "compare_exchange", arguments: 4, output: "bool" },
    TablePoint { name: "std::table::remove_if_version", stub: "__cel_owned_async_table_remove_if_version", module: "table", operation: "remove_if_version", arguments: 3, output: "bool" },
    TablePoint { name: "std::table::init_counter", stub: "__cel_owned_async_table_init_counter", module: "table", operation: "init_counter", arguments: 3, output: "bool" },
    TablePoint { name: "std::table::get_counter", stub: "__cel_owned_async_table_get_counter", module: "table", operation: "get_counter", arguments: 2, output: "Option<i64>" },
    TablePoint { name: "std::table::update_counter", stub: "__cel_owned_async_table_update_counter", module: "table", operation: "update_counter", arguments: 3, output: "i64" },
    // std::ordered_set_table point operations
    TablePoint { name: "std::ordered_set_table::new", stub: "__cel_owned_async_ord_new", module: "ordered_set_table", operation: "new", arguments: 2, output: "u64" },
    TablePoint { name: "std::ordered_set_table::new_unbounded", stub: "__cel_owned_async_ord_new_unbounded", module: "ordered_set_table", operation: "new_unbounded", arguments: 0, output: "u64" },
    TablePoint { name: "std::ordered_set_table::close", stub: "__cel_owned_async_ord_close", module: "ordered_set_table", operation: "close", arguments: 1, output: "bool" },
    TablePoint { name: "std::ordered_set_table::get", stub: "__cel_owned_async_ord_get", module: "ordered_set_table", operation: "get", arguments: 2, output: "Option<Binary>" },
    TablePoint { name: "std::ordered_set_table::put", stub: "__cel_owned_async_ord_put", module: "ordered_set_table", operation: "put", arguments: 3, output: "bool" },
    TablePoint { name: "std::ordered_set_table::put_if_absent", stub: "__cel_owned_async_ord_put_if_absent", module: "ordered_set_table", operation: "put_if_absent", arguments: 3, output: "bool" },
    TablePoint { name: "std::ordered_set_table::remove", stub: "__cel_owned_async_ord_remove", module: "ordered_set_table", operation: "remove", arguments: 2, output: "bool" },
    TablePoint { name: "std::ordered_set_table::len", stub: "__cel_owned_async_ord_len", module: "ordered_set_table", operation: "len", arguments: 1, output: "u64" },
    TablePoint { name: "std::ordered_set_table::used_bytes", stub: "__cel_owned_async_ord_used_bytes", module: "ordered_set_table", operation: "used_bytes", arguments: 1, output: "u64" },
    TablePoint { name: "std::ordered_set_table::clear", stub: "__cel_owned_async_ord_clear", module: "ordered_set_table", operation: "clear", arguments: 1, output: "u64" },
    TablePoint { name: "std::ordered_set_table::get_versioned", stub: "__cel_owned_async_ord_get_versioned", module: "ordered_set_table", operation: "get_versioned", arguments: 2, output: "Option<{u64, Binary}>" },
    TablePoint { name: "std::ordered_set_table::compare_exchange", stub: "__cel_owned_async_ord_compare_exchange", module: "ordered_set_table", operation: "compare_exchange", arguments: 4, output: "bool" },
    TablePoint { name: "std::ordered_set_table::remove_if_version", stub: "__cel_owned_async_ord_remove_if_version", module: "ordered_set_table", operation: "remove_if_version", arguments: 3, output: "bool" },
    TablePoint { name: "std::ordered_set_table::remove_range", stub: "__cel_owned_async_ord_remove_range", module: "ordered_set_table", operation: "remove_range", arguments: 3, output: "u64" },
    TablePoint { name: "std::ordered_set_table::first", stub: "__cel_owned_async_ord_first", module: "ordered_set_table", operation: "first", arguments: 1, output: "Option<{Binary, Binary}>" },
    TablePoint { name: "std::ordered_set_table::last", stub: "__cel_owned_async_ord_last", module: "ordered_set_table", operation: "last", arguments: 1, output: "Option<{Binary, Binary}>" },
    TablePoint { name: "std::ordered_set_table::next", stub: "__cel_owned_async_ord_next", module: "ordered_set_table", operation: "next", arguments: 2, output: "Option<{Binary, Binary}>" },
    TablePoint { name: "std::ordered_set_table::prev", stub: "__cel_owned_async_ord_prev", module: "ordered_set_table", operation: "prev", arguments: 2, output: "Option<{Binary, Binary}>" },
    TablePoint { name: "std::ordered_set_table::range", stub: "__cel_owned_async_ord_range", module: "ordered_set_table", operation: "range", arguments: 4, output: "Vec<{Binary, Binary}>" },
    TablePoint { name: "std::ordered_set_table::prefix", stub: "__cel_owned_async_ord_prefix", module: "ordered_set_table", operation: "prefix", arguments: 3, output: "Vec<{Binary, Binary}>" },
    TablePoint { name: "std::ordered_set_table::init_counter", stub: "__cel_owned_async_ord_init_counter", module: "ordered_set_table", operation: "init_counter", arguments: 3, output: "bool" },
    TablePoint { name: "std::ordered_set_table::get_counter", stub: "__cel_owned_async_ord_get_counter", module: "ordered_set_table", operation: "get_counter", arguments: 2, output: "Option<i64>" },
    TablePoint { name: "std::ordered_set_table::update_counter", stub: "__cel_owned_async_ord_update_counter", module: "ordered_set_table", operation: "update_counter", arguments: 3, output: "i64" },
    // std::bag_table & std::duplicate_bag_table point operations
    TablePoint { name: "std::bag_table::new_unbounded", stub: "__cel_owned_async_bag_new_unbounded", module: "bag_table", operation: "new_unbounded", arguments: 0, output: "u64" },
    TablePoint { name: "std::bag_table::new", stub: "__cel_owned_async_bag_new", module: "bag_table", operation: "new", arguments: 2, output: "u64" },
    TablePoint { name: "std::bag_table::close", stub: "__cel_owned_async_bag_close", module: "bag_table", operation: "close", arguments: 1, output: "bool" },
    TablePoint { name: "std::bag_table::used_bytes", stub: "__cel_owned_async_bag_used_bytes", module: "bag_table", operation: "used_bytes", arguments: 1, output: "u64" },
    TablePoint { name: "std::bag_table::clear", stub: "__cel_owned_async_bag_clear", module: "bag_table", operation: "clear", arguments: 1, output: "u64" },
    TablePoint { name: "std::duplicate_bag_table::new_unbounded", stub: "__cel_owned_async_dbag_new_unbounded", module: "duplicate_bag_table", operation: "new_unbounded", arguments: 0, output: "u64" },
    TablePoint { name: "std::duplicate_bag_table::new", stub: "__cel_owned_async_dbag_new", module: "duplicate_bag_table", operation: "new", arguments: 2, output: "u64" },
    TablePoint { name: "std::duplicate_bag_table::close", stub: "__cel_owned_async_dbag_close", module: "duplicate_bag_table", operation: "close", arguments: 1, output: "bool" },
    TablePoint { name: "std::duplicate_bag_table::used_bytes", stub: "__cel_owned_async_dbag_used_bytes", module: "duplicate_bag_table", operation: "used_bytes", arguments: 1, output: "u64" },
    TablePoint { name: "std::duplicate_bag_table::clear", stub: "__cel_owned_async_dbag_clear", module: "duplicate_bag_table", operation: "clear", arguments: 1, output: "u64" },
    TablePoint { name: "std::bag_table::insert", stub: "__cel_owned_async_bag_insert", module: "bag_table", operation: "insert", arguments: 3, output: "bool" },
    TablePoint { name: "std::bag_table::contains", stub: "__cel_owned_async_bag_contains", module: "bag_table", operation: "contains", arguments: 3, output: "bool" },
    TablePoint { name: "std::bag_table::count", stub: "__cel_owned_async_bag_count", module: "bag_table", operation: "count", arguments: 2, output: "u64" },
    TablePoint { name: "std::bag_table::delete_key", stub: "__cel_owned_async_bag_delete_key", module: "bag_table", operation: "delete_key", arguments: 2, output: "u64" },
    TablePoint { name: "std::bag_table::delete_object", stub: "__cel_owned_async_bag_delete_object", module: "bag_table", operation: "delete_object", arguments: 3, output: "u64" },
    TablePoint { name: "std::bag_table::len", stub: "__cel_owned_async_bag_len", module: "bag_table", operation: "len", arguments: 1, output: "u64" },
    TablePoint { name: "std::bag_table::lookup", stub: "__cel_owned_async_bag_lookup", module: "bag_table", operation: "lookup", arguments: 2, output: "Vec<Binary>" },
    TablePoint { name: "std::duplicate_bag_table::insert", stub: "__cel_owned_async_dbag_insert", module: "duplicate_bag_table", operation: "insert", arguments: 3, output: "bool" },
    TablePoint { name: "std::duplicate_bag_table::contains", stub: "__cel_owned_async_dbag_contains", module: "duplicate_bag_table", operation: "contains", arguments: 3, output: "bool" },
    TablePoint { name: "std::duplicate_bag_table::count", stub: "__cel_owned_async_dbag_count", module: "duplicate_bag_table", operation: "count", arguments: 2, output: "u64" },
    TablePoint { name: "std::duplicate_bag_table::delete_key", stub: "__cel_owned_async_dbag_delete_key", module: "duplicate_bag_table", operation: "delete_key", arguments: 2, output: "u64" },
    TablePoint { name: "std::duplicate_bag_table::delete_object", stub: "__cel_owned_async_dbag_delete_object", module: "duplicate_bag_table", operation: "delete_object", arguments: 3, output: "u64" },
    TablePoint { name: "std::duplicate_bag_table::len", stub: "__cel_owned_async_dbag_len", module: "duplicate_bag_table", operation: "len", arguments: 1, output: "u64" },
    TablePoint { name: "std::duplicate_bag_table::lookup", stub: "__cel_owned_async_dbag_lookup", module: "duplicate_bag_table", operation: "lookup", arguments: 2, output: "Vec<Binary>" },
    // std::cache_table point operations
    TablePoint { name: "std::cache_table::new", stub: "__cel_owned_async_cache_new", module: "cache_table", operation: "new", arguments: 2, output: "u64" },
    TablePoint { name: "std::cache_table::close", stub: "__cel_owned_async_cache_close", module: "cache_table", operation: "close", arguments: 1, output: "bool" },
    TablePoint { name: "std::cache_table::get", stub: "__cel_owned_async_cache_get", module: "cache_table", operation: "get", arguments: 2, output: "Option<Binary>" },
    TablePoint { name: "std::cache_table::put", stub: "__cel_owned_async_cache_put", module: "cache_table", operation: "put", arguments: 3, output: "bool" },
    TablePoint { name: "std::cache_table::remove", stub: "__cel_owned_async_cache_remove", module: "cache_table", operation: "remove", arguments: 2, output: "bool" },
    TablePoint { name: "std::cache_table::len", stub: "__cel_owned_async_cache_len", module: "cache_table", operation: "len", arguments: 1, output: "u64" },
    TablePoint { name: "std::cache_table::put_ex", stub: "__cel_owned_async_cache_put_ex", module: "cache_table", operation: "put_ex", arguments: 4, output: "bool" },
    TablePoint { name: "std::cache_table::ttl", stub: "__cel_owned_async_cache_ttl", module: "cache_table", operation: "ttl", arguments: 2, output: "Option<u64>" },
    TablePoint { name: "std::cache_table::touch", stub: "__cel_owned_async_cache_touch", module: "cache_table", operation: "touch", arguments: 2, output: "bool" },
    TablePoint { name: "std::cache_table::used_bytes", stub: "__cel_owned_async_cache_used_bytes", module: "cache_table", operation: "used_bytes", arguments: 1, output: "u64" },
    TablePoint { name: "std::cache_table::clear", stub: "__cel_owned_async_cache_clear", module: "cache_table", operation: "clear", arguments: 1, output: "u64" },
    TablePoint { name: "std::cache_table::persist", stub: "__cel_owned_async_cache_persist", module: "cache_table", operation: "persist", arguments: 2, output: "bool" },
    TablePoint { name: "std::cache_table::evict_expired", stub: "__cel_owned_async_cache_evict_expired", module: "cache_table", operation: "evict_expired", arguments: 2, output: "u64" },
    TablePoint { name: "std::cache_table::stats", stub: "__cel_owned_async_cache_stats", module: "cache_table", operation: "stats", arguments: 1, output: "{u64,u64,u64,u64}" },
    // std::zset_table point operations
    TablePoint { name: "std::zset_table::new", stub: "__cel_owned_async_zset_new", module: "zset_table", operation: "new", arguments: 2, output: "u64" },
    TablePoint { name: "std::zset_table::close", stub: "__cel_owned_async_zset_close", module: "zset_table", operation: "close", arguments: 1, output: "bool" },
    TablePoint { name: "std::zset_table::zadd", stub: "__cel_owned_async_zset_zadd", module: "zset_table", operation: "zadd", arguments: 3, output: "bool" },
    TablePoint { name: "std::zset_table::zincrby", stub: "__cel_owned_async_zset_zincrby", module: "zset_table", operation: "zincrby", arguments: 3, output: "f64" },
    TablePoint { name: "std::zset_table::zscore", stub: "__cel_owned_async_zset_zscore", module: "zset_table", operation: "zscore", arguments: 2, output: "Option<f64>" },
    TablePoint { name: "std::zset_table::zrem", stub: "__cel_owned_async_zset_zrem", module: "zset_table", operation: "zrem", arguments: 2, output: "bool" },
    TablePoint { name: "std::zset_table::len", stub: "__cel_owned_async_zset_len", module: "zset_table", operation: "len", arguments: 1, output: "u64" },
    TablePoint { name: "std::zset_table::used_bytes", stub: "__cel_owned_async_zset_used_bytes", module: "zset_table", operation: "used_bytes", arguments: 1, output: "u64" },
    TablePoint { name: "std::zset_table::clear", stub: "__cel_owned_async_zset_clear", module: "zset_table", operation: "clear", arguments: 1, output: "u64" },
    TablePoint { name: "std::zset_table::zrank", stub: "__cel_owned_async_zset_zrank", module: "zset_table", operation: "zrank", arguments: 2, output: "Option<u64>" },
    TablePoint { name: "std::zset_table::zrevrank", stub: "__cel_owned_async_zset_zrevrank", module: "zset_table", operation: "zrevrank", arguments: 2, output: "Option<u64>" },
    TablePoint { name: "std::zset_table::zrange", stub: "__cel_owned_async_zset_zrange", module: "zset_table", operation: "zrange", arguments: 3, output: "Vec<{Binary, f64}>" },
    TablePoint { name: "std::zset_table::zrevrange", stub: "__cel_owned_async_zset_zrevrange", module: "zset_table", operation: "zrevrange", arguments: 3, output: "Vec<{Binary, f64}>" },
    TablePoint { name: "std::zset_table::zrange_by_score", stub: "__cel_owned_async_zset_zrange_by_score", module: "zset_table", operation: "zrange_by_score", arguments: 4, output: "Vec<{Binary, f64}>" },
    // std::atomic point operations
    TablePoint { name: "std::atomic::new_u64", stub: "__cel_owned_async_atomic_new_u64", module: "atomic", operation: "new_u64", arguments: 1, output: "u64" },
    TablePoint { name: "std::atomic::new_i64", stub: "__cel_owned_async_atomic_new_i64", module: "atomic", operation: "new_i64", arguments: 1, output: "u64" },
    TablePoint { name: "std::atomic::new_bool", stub: "__cel_owned_async_atomic_new_bool", module: "atomic", operation: "new_bool", arguments: 1, output: "u64" },
    TablePoint { name: "std::atomic::close", stub: "__cel_owned_async_atomic_close", module: "atomic", operation: "close", arguments: 1, output: "bool" },
    TablePoint { name: "std::atomic::load_u64", stub: "__cel_owned_async_atomic_load_u64", module: "atomic", operation: "load_u64", arguments: 1, output: "u64" },
    TablePoint { name: "std::atomic::store_u64", stub: "__cel_owned_async_atomic_store_u64", module: "atomic", operation: "store_u64", arguments: 2, output: "bool" },
    TablePoint { name: "std::atomic::exchange_u64", stub: "__cel_owned_async_atomic_exchange_u64", module: "atomic", operation: "exchange_u64", arguments: 2, output: "u64" },
    TablePoint { name: "std::atomic::compare_exchange_u64", stub: "__cel_owned_async_atomic_cas_u64", module: "atomic", operation: "compare_exchange_u64", arguments: 3, output: "bool" },
    TablePoint { name: "std::atomic::fetch_add_u64", stub: "__cel_owned_async_atomic_add_u64", module: "atomic", operation: "fetch_add_u64", arguments: 2, output: "u64" },
    TablePoint { name: "std::atomic::fetch_sub_u64", stub: "__cel_owned_async_atomic_sub_u64", module: "atomic", operation: "fetch_sub_u64", arguments: 2, output: "u64" },
    TablePoint { name: "std::atomic::load_i64", stub: "__cel_owned_async_atomic_load_i64", module: "atomic", operation: "load_i64", arguments: 1, output: "i64" },
    TablePoint { name: "std::atomic::store_i64", stub: "__cel_owned_async_atomic_store_i64", module: "atomic", operation: "store_i64", arguments: 2, output: "bool" },
    TablePoint { name: "std::atomic::exchange_i64", stub: "__cel_owned_async_atomic_exchange_i64", module: "atomic", operation: "exchange_i64", arguments: 2, output: "i64" },
    TablePoint { name: "std::atomic::compare_exchange_i64", stub: "__cel_owned_async_atomic_cas_i64", module: "atomic", operation: "compare_exchange_i64", arguments: 3, output: "bool" },
    TablePoint { name: "std::atomic::fetch_add_i64", stub: "__cel_owned_async_atomic_add_i64", module: "atomic", operation: "fetch_add_i64", arguments: 2, output: "i64" },
    TablePoint { name: "std::atomic::fetch_sub_i64", stub: "__cel_owned_async_atomic_sub_i64", module: "atomic", operation: "fetch_sub_i64", arguments: 2, output: "i64" },
    TablePoint { name: "std::atomic::load_bool", stub: "__cel_owned_async_atomic_load_bool", module: "atomic", operation: "load_bool", arguments: 1, output: "bool" },
    TablePoint { name: "std::atomic::store_bool", stub: "__cel_owned_async_atomic_store_bool", module: "atomic", operation: "store_bool", arguments: 2, output: "bool" },
    TablePoint { name: "std::atomic::exchange_bool", stub: "__cel_owned_async_atomic_exchange_bool", module: "atomic", operation: "exchange_bool", arguments: 2, output: "bool" },
    TablePoint { name: "std::atomic::compare_exchange_bool", stub: "__cel_owned_async_atomic_cas_bool", module: "atomic", operation: "compare_exchange_bool", arguments: 3, output: "bool" },
    TablePoint { name: "std::atomic::new_u64_array", stub: "__cel_owned_async_atomic_new_u64_array", module: "atomic", operation: "new_u64_array", arguments: 1, output: "u64" },
    TablePoint { name: "std::atomic::new_i64_array", stub: "__cel_owned_async_atomic_new_i64_array", module: "atomic", operation: "new_i64_array", arguments: 1, output: "u64" },
    TablePoint { name: "std::atomic::array_len", stub: "__cel_owned_async_atomic_array_len", module: "atomic", operation: "array_len", arguments: 1, output: "u64" },
    TablePoint { name: "std::atomic::array_load_u64", stub: "__cel_owned_async_atomic_array_load_u64", module: "atomic", operation: "array_load_u64", arguments: 2, output: "u64" },
    TablePoint { name: "std::atomic::array_store_u64", stub: "__cel_owned_async_atomic_array_store_u64", module: "atomic", operation: "array_store_u64", arguments: 3, output: "bool" },
    TablePoint { name: "std::atomic::array_exchange_u64", stub: "__cel_owned_async_atomic_array_exchange_u64", module: "atomic", operation: "array_exchange_u64", arguments: 3, output: "u64" },
    TablePoint { name: "std::atomic::array_compare_exchange_u64", stub: "__cel_owned_async_atomic_array_cas_u64", module: "atomic", operation: "array_compare_exchange_u64", arguments: 4, output: "bool" },
    TablePoint { name: "std::atomic::array_fetch_add_u64", stub: "__cel_owned_async_atomic_array_add_u64", module: "atomic", operation: "array_fetch_add_u64", arguments: 3, output: "u64" },
    TablePoint { name: "std::atomic::array_fetch_sub_u64", stub: "__cel_owned_async_atomic_array_sub_u64", module: "atomic", operation: "array_fetch_sub_u64", arguments: 3, output: "u64" },
    TablePoint { name: "std::atomic::array_load_i64", stub: "__cel_owned_async_atomic_array_load_i64", module: "atomic", operation: "array_load_i64", arguments: 2, output: "i64" },
    TablePoint { name: "std::atomic::array_store_i64", stub: "__cel_owned_async_atomic_array_store_i64", module: "atomic", operation: "array_store_i64", arguments: 3, output: "bool" },
    TablePoint { name: "std::atomic::array_exchange_i64", stub: "__cel_owned_async_atomic_array_exchange_i64", module: "atomic", operation: "array_exchange_i64", arguments: 3, output: "i64" },
    TablePoint { name: "std::atomic::array_compare_exchange_i64", stub: "__cel_owned_async_atomic_array_cas_i64", module: "atomic", operation: "array_compare_exchange_i64", arguments: 4, output: "bool" },
    TablePoint { name: "std::atomic::array_fetch_add_i64", stub: "__cel_owned_async_atomic_array_add_i64", module: "atomic", operation: "array_fetch_add_i64", arguments: 3, output: "i64" },
    TablePoint { name: "std::atomic::array_fetch_sub_i64", stub: "__cel_owned_async_atomic_array_sub_i64", module: "atomic", operation: "array_fetch_sub_i64", arguments: 3, output: "i64" },
    // std::persistent_term point operations
    TablePoint { name: "std::persistent_term::get", stub: "__cel_owned_async_pterm_get", module: "persistent_term", operation: "get", arguments: 1, output: "Option<Binary>" },
    TablePoint { name: "std::persistent_term::put", stub: "__cel_owned_async_pterm_put", module: "persistent_term", operation: "put", arguments: 2, output: "bool" },
    TablePoint { name: "std::persistent_term::erase", stub: "__cel_owned_async_pterm_erase", module: "persistent_term", operation: "erase", arguments: 1, output: "bool" },
    TablePoint { name: "std::persistent_term::entries", stub: "__cel_owned_async_pterm_entries", module: "persistent_term", operation: "entries", arguments: 0, output: "Vec<{Binary, Binary}>" },
    TablePoint { name: "std::persistent_term::info", stub: "__cel_owned_async_pterm_info", module: "persistent_term", operation: "info", arguments: 0, output: "{u64,u64}" },
    // std::process_dict & std::time point operations
    TablePoint { name: "std::process_dict::get", stub: "__cel_owned_async_process_dict_get", module: "process_dict", operation: "get", arguments: 1, output: "Option<Binary>" },
    TablePoint { name: "std::process_dict::put", stub: "__cel_owned_async_process_dict_put", module: "process_dict", operation: "put", arguments: 2, output: "Option<Binary>" },
    TablePoint { name: "std::process_dict::erase", stub: "__cel_owned_async_process_dict_erase", module: "process_dict", operation: "erase", arguments: 1, output: "Option<Binary>" },
    TablePoint { name: "std::process_dict::entries", stub: "__cel_owned_async_process_dict_entries", module: "process_dict", operation: "entries", arguments: 0, output: "Vec<{Binary, Binary}>" },
    TablePoint { name: "std::process_dict::erase_all", stub: "__cel_owned_async_process_dict_erase_all", module: "process_dict", operation: "erase_all", arguments: 0, output: "Vec<{Binary, Binary}>" },
    TablePoint { name: "std::process_dict::size", stub: "__cel_owned_async_process_dict_size", module: "process_dict", operation: "size", arguments: 0, output: "u64" },
    TablePoint { name: "std::time::monotonic_ns", stub: "__cel_owned_async_monotonic_ns", module: "process_clock", operation: "monotonic_ns", arguments: 0, output: "u64" },
    TablePoint { name: "std::time::monotonic_us", stub: "__cel_owned_async_monotonic_us", module: "process_clock", operation: "monotonic_us", arguments: 0, output: "u64" },
    TablePoint { name: "std::time::monotonic_ms", stub: "__cel_owned_async_monotonic_ms", module: "process_clock", operation: "monotonic_ms", arguments: 0, output: "u64" },
    // std::ets row-oriented table point operations (non-suspending)
    TablePoint { name: "std::ets::new", stub: "__cel_owned_async_ets_new", module: "ets", operation: "new", arguments: 3, output: "u64" },
    TablePoint { name: "std::ets::new_set", stub: "__cel_owned_async_ets_new_set", module: "ets", operation: "new_set", arguments: 2, output: "u64" },
    TablePoint { name: "std::ets::new_ordered_set", stub: "__cel_owned_async_ets_new_ordered_set", module: "ets", operation: "new_ordered_set", arguments: 2, output: "u64" },
    TablePoint { name: "std::ets::new_bag", stub: "__cel_owned_async_ets_new_bag", module: "ets", operation: "new_bag", arguments: 2, output: "u64" },
    TablePoint { name: "std::ets::new_duplicate_bag", stub: "__cel_owned_async_ets_new_duplicate_bag", module: "ets", operation: "new_duplicate_bag", arguments: 2, output: "u64" },
    TablePoint { name: "std::ets::new_tuple_key", stub: "__cel_owned_async_ets_new_tuple_key", module: "ets", operation: "new_tuple_key", arguments: 3, output: "u64" },
    TablePoint { name: "std::ets::close", stub: "__cel_owned_async_ets_close", module: "ets", operation: "close", arguments: 1, output: "bool" },
    TablePoint { name: "std::ets::len", stub: "__cel_owned_async_ets_len", module: "ets", operation: "len", arguments: 1, output: "u64" },
    TablePoint { name: "std::ets::used_bytes", stub: "__cel_owned_async_ets_used_bytes", module: "ets", operation: "used_bytes", arguments: 1, output: "u64" },
    TablePoint { name: "std::ets::clear", stub: "__cel_owned_async_ets_clear", module: "ets", operation: "clear", arguments: 1, output: "u64" },
    TablePoint { name: "std::ets::delete_all_objects", stub: "__cel_owned_async_ets_delete_all_objects", module: "ets", operation: "delete_all_objects", arguments: 1, output: "u64" },
    TablePoint { name: "std::ets::safe_fixtable", stub: "__cel_owned_async_ets_safe_fixtable", module: "ets", operation: "safe_fixtable", arguments: 2, output: "bool" },
    TablePoint { name: "std::ets::insert", stub: "__cel_owned_async_ets_insert", module: "ets", operation: "insert", arguments: 2, output: "bool" },
    TablePoint { name: "std::ets::insert_new", stub: "__cel_owned_async_ets_insert_new", module: "ets", operation: "insert_new", arguments: 2, output: "bool" },
    TablePoint { name: "std::ets::insert_many", stub: "__cel_owned_async_ets_insert_many", module: "ets", operation: "insert_many", arguments: 2, output: "u64" },
    TablePoint { name: "std::ets::lookup", stub: "__cel_owned_async_ets_lookup", module: "ets", operation: "lookup", arguments: 2, output: "Option<Term>" },
    TablePoint { name: "std::ets::lookup_versioned", stub: "__cel_owned_async_ets_lookup_versioned", module: "ets", operation: "lookup_versioned", arguments: 2, output: "Option<Term>" },
    TablePoint { name: "std::ets::lookup_versioned_typed", stub: "__cel_owned_async_ets_lookup_versioned_typed", module: "ets", operation: "lookup_versioned_typed", arguments: 2, output: "Option<{u64, Term}>" },
    TablePoint { name: "std::ets::lookup_element", stub: "__cel_owned_async_ets_lookup_element", module: "ets", operation: "lookup_element", arguments: 3, output: "Option<Term>" },
    TablePoint { name: "std::ets::member", stub: "__cel_owned_async_ets_member", module: "ets", operation: "member", arguments: 2, output: "bool" },
    TablePoint { name: "std::ets::count", stub: "__cel_owned_async_ets_count", module: "ets", operation: "count", arguments: 2, output: "u64" },
    TablePoint { name: "std::ets::update_element", stub: "__cel_owned_async_ets_update_element", module: "ets", operation: "update_element", arguments: 4, output: "bool" },
    TablePoint { name: "std::ets::update_counter", stub: "__cel_owned_async_ets_update_counter", module: "ets", operation: "update_counter", arguments: 4, output: "i64" },
    TablePoint { name: "std::ets::update_counter_capped", stub: "__cel_owned_async_ets_update_counter_capped", module: "ets", operation: "update_counter_capped", arguments: 6, output: "i64" },
    TablePoint { name: "std::ets::update_counter_default", stub: "__cel_owned_async_ets_update_counter_default", module: "ets", operation: "update_counter_default", arguments: 5, output: "i64" },
    TablePoint { name: "std::ets::compare_exchange", stub: "__cel_owned_async_ets_compare_exchange", module: "ets", operation: "compare_exchange", arguments: 3, output: "bool" },
    TablePoint { name: "std::ets::take", stub: "__cel_owned_async_ets_take", module: "ets", operation: "take", arguments: 2, output: "Option<Term>" },
    TablePoint { name: "std::ets::delete", stub: "__cel_owned_async_ets_delete", module: "ets", operation: "delete", arguments: 2, output: "bool" },
    TablePoint { name: "std::ets::delete_object", stub: "__cel_owned_async_ets_delete_object", module: "ets", operation: "delete_object", arguments: 2, output: "bool" },
    TablePoint { name: "std::ets::first", stub: "__cel_owned_async_ets_first", module: "ets", operation: "first", arguments: 1, output: "Option<Term>" },
    TablePoint { name: "std::ets::last", stub: "__cel_owned_async_ets_last", module: "ets", operation: "last", arguments: 1, output: "Option<Term>" },
    TablePoint { name: "std::ets::next", stub: "__cel_owned_async_ets_next", module: "ets", operation: "next", arguments: 2, output: "Option<Term>" },
    TablePoint { name: "std::ets::prev", stub: "__cel_owned_async_ets_prev", module: "ets", operation: "prev", arguments: 2, output: "Option<Term>" },
    TablePoint { name: "std::ets::range", stub: "__cel_owned_async_ets_range", module: "ets", operation: "range", arguments: 4, output: "Vec<Term>" },
    TablePoint { name: "std::ets::remove_range", stub: "__cel_owned_async_ets_remove_range", module: "ets", operation: "remove_range", arguments: 3, output: "u64" },
    TablePoint { name: "std::ets::tab2list", stub: "__cel_owned_async_ets_tab2list", module: "ets", operation: "tab2list", arguments: 1, output: "Vec<Term>" },
    TablePoint { name: "std::ets::insert_u64_4", stub: "__cel_owned_async_ets_insert_u64_4", module: "ets", operation: "insert_u64_4", arguments: 5, output: "bool" },
    TablePoint { name: "std::ets::lookup_element_u64", stub: "__cel_owned_async_ets_lookup_element_u64", module: "ets", operation: "lookup_element_u64", arguments: 3, output: "Option<u64>" },
    TablePoint { name: "std::ets::update_counter_u64", stub: "__cel_owned_async_ets_update_counter_u64", module: "ets", operation: "update_counter_u64", arguments: 4, output: "i64" },
    TablePoint { name: "std::ets::update_element_u64", stub: "__cel_owned_async_ets_update_element_u64", module: "ets", operation: "update_element_u64", arguments: 4, output: "bool" },
    TablePoint { name: "std::ets::member_u64", stub: "__cel_owned_async_ets_member_u64", module: "ets", operation: "member_u64", arguments: 2, output: "bool" },
    TablePoint { name: "std::ets::delete_u64", stub: "__cel_owned_async_ets_delete_u64", module: "ets", operation: "delete_u64", arguments: 2, output: "bool" },
    TablePoint { name: "std::ets::select_filter", stub: "__cel_owned_async_ets_select_filter", module: "ets", operation: "select_filter", arguments: 3, output: "Vec<Term>" },
    TablePoint { name: "std::ets::select_filter_page", stub: "__cel_owned_async_ets_select_filter_page", module: "ets", operation: "select_filter_page", arguments: 4, output: "{Vec<Term>, Option<u64>}" },
    TablePoint { name: "std::ets::select_count_filter", stub: "__cel_owned_async_ets_select_count_filter", module: "ets", operation: "select_count_filter", arguments: 2, output: "u64" },
    TablePoint { name: "std::ets::select_delete_filter", stub: "__cel_owned_async_ets_select_delete_filter", module: "ets", operation: "select_delete_filter", arguments: 2, output: "u64" },
    // std::mutex non-blocking point operations (lock_timeout may suspend and stays on async effect path)
    TablePoint { name: "std::mutex::try_lock", stub: "__cel_owned_async_mutex_try_lock", module: "mutex", operation: "try_lock", arguments: 1, output: "bool" },
    TablePoint { name: "std::mutex::unlock", stub: "__cel_owned_async_mutex_unlock", module: "mutex", operation: "unlock", arguments: 1, output: "bool" },
    TablePoint { name: "std::mutex::holder", stub: "__cel_owned_async_mutex_holder", module: "mutex", operation: "holder", arguments: 1, output: "Option<u64>" },
];


const PACKET4_POINTS: [(&str, &str); 34] = [
    ("std::net::tcp_read_frames", "__cel_owned_async_tcp_read_frames"),
    ("std::net::tcp_write_frames", "__cel_owned_async_tcp_write_frames"),
    ("std::net::tcp_read", "__cel_owned_async_tcp_read"),
    ("std::net::tcp_write", "__cel_owned_async_tcp_write"),
    ("std::net::tcp_close", "__cel_owned_async_tcp_close"),
    ("std::net::tcp_set_nodelay", "__cel_owned_async_tcp_set_nodelay"),
    ("std::net::tcp_connect", "__cel_owned_async_tcp_connect"),
    ("std::net::resolve", "__cel_owned_async_dns_resolve"),
    ("std::store::get", "__cel_owned_async_store_get"),
    ("std::store::read", "__cel_owned_async_store_read"),
    ("std::store::put", "__cel_owned_async_store_put"),
    ("std::store::append", "__cel_owned_async_store_append"),
    ("std::store::remove", "__cel_owned_async_store_remove"),
    ("std::udp::send", "__cel_owned_async_udp_send"),
    ("std::udp::recv", "__cel_owned_async_udp_recv"),
    ("std::ws::send", "__cel_owned_async_ws_send"),
    ("std::ws::recv", "__cel_owned_async_ws_recv"),
    ("std::http2::request", "__cel_owned_async_http2_request"),
    ("std::http2::request_timeout", "__cel_owned_async_http2_request_timeout"),
    ("std::http2::accept_request", "__cel_owned_async_http2_accept_request"),
    ("std::http2::accept_request_timeout", "__cel_owned_async_http2_accept_request_timeout"),
    ("std::http2::read_request", "__cel_owned_async_http2_read_request"),
    ("std::http2::read_request_timeout", "__cel_owned_async_http2_read_request_timeout"),
    ("std::http2::respond", "__cel_owned_async_http2_respond"),
    ("std::http2::respond_timeout", "__cel_owned_async_http2_respond_timeout"),
    ("std::http3::request", "__cel_owned_async_http3_request"),
    ("std::http3::request_timeout", "__cel_owned_async_http3_request_timeout"),
    ("std::http3::accept_request", "__cel_owned_async_http3_accept_request"),
    ("std::http3::accept_request_timeout", "__cel_owned_async_http3_accept_request_timeout"),
    ("std::http3::read_request", "__cel_owned_async_http3_read_request"),
    ("std::http3::read_request_timeout", "__cel_owned_async_http3_read_request_timeout"),
    ("std::http3::respond", "__cel_owned_async_http3_respond"),
    ("std::http3::respond_timeout", "__cel_owned_async_http3_respond_timeout"),
    ("std::time::sleep_ms", "__cel_owned_async_sleep_ms"),
];

pub fn table_point(name: &str) -> Option<&'static TablePoint> {
    static BY_NAME: std::sync::OnceLock<HashMap<&'static str, &'static TablePoint>> =
        std::sync::OnceLock::new();
    BY_NAME
        .get_or_init(|| POINTS.iter().map(|p| (p.name, p)).collect())
        .get(name)
        .copied()
}

pub(super) fn is_table_point(name: &str) -> bool {
    table_point(name).is_some()
}

pub fn table_point_callee(name: &str) -> Option<&'static str> {
    static BY_STUB: std::sync::OnceLock<HashMap<&'static str, &'static str>> =
        std::sync::OnceLock::new();
    BY_STUB
        .get_or_init(|| POINTS.iter().map(|p| (p.stub, p.name)).collect())
        .get(name)
        .copied()
}

pub fn inline_packet4_callee(name: &str) -> Option<&'static str> {
    PACKET4_POINTS.iter().find(|(_, stub)| *stub == name).map(|(callee, _)| *callee)
}

fn packet4_index(name: &str) -> Option<usize> {
    PACKET4_POINTS.iter().position(|(callee, _)| *callee == name)
}

fn table_point_index(name: &str) -> Option<usize> {
    POINTS.iter().position(|point| point.name == name)
}

fn forwarder_callee(function: &Function) -> Option<&str> {
    if !function.is_async || !function.type_params.is_empty() || function.body.len() != 1 {
        return None;
    }
    let mut expr = match &function.body[0] {
        Statement::Return(Some(expr)) | Statement::Expr(expr) => expr,
        _ => return None,
    };
    while let Expr::Group(inner) = expr { expr = inner; }
    if let Expr::Unary { operator, operand } = expr {
        if operator == "await" {
            expr = operand;
            while let Expr::Group(inner) = expr { expr = inner; }
        }
    }
    let Expr::Call { callee, arguments } = expr else { return None };
    let target = ast::runtime_primitives::direct_callee(callee)?;
    if arguments.len() != function.params.len() { return None; }
    for (arg, param) in arguments.iter().zip(&function.params) {
        let mut a = arg;
        while let Expr::Group(inner) = a { a = inner; }
        let Expr::Variable(name) = a else { return None };
        if name != &param.name { return None; }
    }
    Some(target)
}

fn forwarder_index(function: &Function, matcher: fn(&str) -> Option<usize>) -> Option<usize> {
    forwarder_callee(function).and_then(matcher)
}

#[allow(clippy::too_many_arguments)]
fn collect_helper_awaits(
    expr: &Expr,
    table_forwarders: &HashMap<String, usize>,
    p4_forwarders: &HashMap<String, usize>,
    proc_points: &HashSet<String>,
    proc_forwarders: &HashMap<String, String>,
    inline_helpers: &HashSet<String>,
    ok: &mut bool,
    found_point: &mut bool,
    found_non_close: &mut bool,
) {
    if !*ok { return; }
    if let Expr::Unary { operator, operand } = expr {
        if operator == "await" {
            let mut call = operand.as_ref();
            while let Expr::Group(inner) = call { call = inner; }
            let Expr::Call { callee, arguments } = call else { *ok = false; return; };
            let Some(name) = ast::runtime_primitives::direct_callee(callee) else { *ok = false; return; };
            let table_idx = table_point_index(name).or_else(|| table_forwarders.get(name).copied());
            let p4_ok = packet4_index(name).is_some() || p4_forwarders.contains_key(name);
            let proc_ok = proc_points.contains(name) || proc_forwarders.contains_key(name);
            let helper_ok = inline_helpers.contains(name);
            if table_idx.is_none() && !p4_ok && !proc_ok && !helper_ok {
                *ok = false;
                return;
            }
            *found_point = true;
            if p4_ok || proc_ok || helper_ok || table_idx.is_some_and(|i| POINTS[i].operation != "close") {
                *found_non_close = true;
            }
            for arg in arguments {
                collect_helper_awaits(
                    arg,
                    table_forwarders,
                    p4_forwarders,
                    proc_points,
                    proc_forwarders,
                    inline_helpers,
                    ok,
                    found_point,
                    found_non_close,
                );
            }
            return;
        }
    }
    ast::ast_walk::visit_children(expr, &mut |child| {
        collect_helper_awaits(
            child,
            table_forwarders,
            p4_forwarders,
            proc_points,
            proc_forwarders,
            inline_helpers,
            ok,
            found_point,
            found_non_close,
        );
    });
}

fn body_only_inline_awaits(
    body: &[Statement],
    table_forwarders: &HashMap<String, usize>,
    p4_forwarders: &HashMap<String, usize>,
    proc_points: &HashSet<String>,
    proc_forwarders: &HashMap<String, String>,
    inline_helpers: &HashSet<String>,
) -> (bool, bool) {
    let mut ok = true;
    let mut found_point = false;
    let mut found_non_close = false;
    ast::ast_walk::visit_block(body, &mut |expr| {
        collect_helper_awaits(
            expr,
            table_forwarders,
            p4_forwarders,
            proc_points,
            proc_forwarders,
            inline_helpers,
            &mut ok,
            &mut found_point,
            &mut found_non_close,
        );
    });
    (ok && found_point, found_non_close)
}

fn hoist_case_assignments_in_block(
    stmts: &mut Vec<Statement>,
    env: &mut HashMap<String, ast::Type>,
    counter: &mut usize,
) {
    let old_stmts = std::mem::take(stmts);
    stmts.reserve(old_stmts.len());
    for stmt in old_stmts {
        match stmt {
            Statement::Let { name, ty, value } => {
                if let Some(ref t) = ty {
                    env.insert(name.clone(), t.clone());
                }
                stmts.push(Statement::Let { name, ty, value });
            }
            Statement::Expr(Expr::Binary {
                operator,
                left,
                right,
            }) if operator == "="
                && matches!(left.as_ref(), Expr::Variable(_))
                && matches!(right.as_ref(), Expr::Case { .. } | Expr::Call { .. } | Expr::Try(_)) =>
            {
                let Expr::Variable(ref lhs_name) = *left else {
                    unreachable!()
                };
                if let Some(lhs_ty) = env.get(lhs_name).cloned() {
                    let tmp = format!("__cel_case_rhs_{}", *counter);
                    *counter += 1;
                    stmts.push(Statement::Let {
                        name: tmp.clone(),
                        ty: Some(lhs_ty),
                        value: *right,
                    });
                    stmts.push(Statement::Expr(Expr::Binary {
                        operator: "=".into(),
                        left,
                        right: Box::new(Expr::Variable(tmp)),
                    }));
                } else {
                    stmts.push(Statement::Expr(Expr::Binary {
                        operator,
                        left,
                        right,
                    }));
                }
            }
            Statement::Block(mut inner) => {
                let mut child_env = env.clone();
                hoist_case_assignments_in_block(&mut inner, &mut child_env, counter);
                stmts.push(Statement::Block(inner));
            }
            Statement::If {
                condition,
                mut then_body,
                mut else_body,
            } => {
                let mut t_env = env.clone();
                hoist_case_assignments_in_block(&mut then_body, &mut t_env, counter);
                let mut e_env = env.clone();
                hoist_case_assignments_in_block(&mut else_body, &mut e_env, counter);
                stmts.push(Statement::If {
                    condition,
                    then_body,
                    else_body,
                });
            }
            Statement::While {
                condition,
                mut body,
            } => {
                let mut w_env = env.clone();
                hoist_case_assignments_in_block(&mut body, &mut w_env, counter);
                stmts.push(Statement::While { condition, body });
            }
            Statement::For {
                name,
                iterable,
                mut body,
            } => {
                let mut f_env = env.clone();
                hoist_case_assignments_in_block(&mut body, &mut f_env, counter);
                stmts.push(Statement::For {
                    name,
                    iterable,
                    body,
                });
            }
            Statement::Match {
                scrutinee,
                mut arms,
            } => {
                for arm in &mut arms {
                    let mut a_env = env.clone();
                    hoist_case_assignments_in_block(&mut arm.body, &mut a_env, counter);
                }
                stmts.push(Statement::Match { scrutinee, arms });
            }
            Statement::Expr(Expr::Try(mut t)) => {
                let mut b_env = env.clone();
                hoist_case_assignments_in_block(&mut t.body, &mut b_env, counter);
                let mut a_env = env.clone();
                hoist_case_assignments_in_block(&mut t.after_body, &mut a_env, counter);
                stmts.push(Statement::Expr(Expr::Try(t)));
            }
            other => stmts.push(other),
        }
    }
}

fn hoist_case_assignments(func: &mut Function, counter: &mut usize) {
    let mut env: HashMap<String, ast::Type> = func
        .params
        .iter()
        .map(|p| (p.name.clone(), p.ty.clone()))
        .collect();
    hoist_case_assignments_in_block(&mut func.body, &mut env, counter);
}

fn reify_inlined_await_trys_in_expr(expr: &mut Expr, counter: &mut usize) {
    match expr {
        Expr::Case { scrutinee, arms } => {
            reify_inlined_await_trys_in_expr(scrutinee, counter);
            for arm in arms {
                reify_inlined_await_trys_in_block(&mut arm.body, counter);
            }
        }
        Expr::Try(t) => {
            reify_inlined_await_trys_in_block(&mut t.body, counter);
            if let Some((_, e)) = &mut t.of_matcher {
                reify_inlined_await_trys_in_expr(e, counter);
            }
            if let Some((_, _, e)) = &mut t.catch_matcher {
                reify_inlined_await_trys_in_expr(e, counter);
            }
            reify_inlined_await_trys_in_block(&mut t.after_body, counter);
        }
        _ => {
            ast::ast_walk::children(expr, &mut |child| {
                reify_inlined_await_trys_in_expr(child, counter);
            });
        }
    }
}

fn reify_inlined_await_trys_in_block(stmts: &mut Vec<Statement>, counter: &mut usize) {
    let old = std::mem::take(stmts);
    stmts.reserve(old.len());
    for st in old {
        match st {
            Statement::If {
                condition: Expr::Boolean(true),
                mut then_body,
                mut else_body,
            } if matches!(
                else_body.first(),
                Some(Statement::Let { name, .. }) if name.starts_with("__cel_async_acls_")
            ) && !then_body.is_empty()
                && !crate::control::statement_await(&then_body[0]) =>
            {
                reify_inlined_await_trys_in_block(&mut then_body, counter);
                reify_inlined_await_trys_in_block(&mut else_body, counter);
                let Some(Statement::Let { name: cls_name, .. }) = else_body.first().cloned() else {
                    unreachable!()
                };
                let Some(Statement::Let { name: rsn_name, .. }) = else_body.get(1).cloned() else {
                    unreachable!()
                };
                let (trace_name, skip) = match else_body.get(2) {
                    Some(Statement::Let { name, .. }) if name.starts_with("__cel_async_atr_") => {
                        (Some(name.clone()), 3usize)
                    }
                    _ => (None, 2usize),
                };
                let has_trace = trace_name.is_some();
                let arity = if has_trace { 3 } else { 2 };
                let tup_var = format!("__cel_tp_ac_{}", *counter);
                *counter += 1;
                let mut catch_stmts = vec![
                    Statement::Let {
                        name: cls_name,
                        ty: Some(ast::Type { name: "atom".into(), arguments: Vec::new() }),
                        value: Expr::Field {
                            base: Box::new(Expr::Variable(tup_var.clone())),
                            name: ast::tuple_field(arity, 0),
                        },
                    },
                    Statement::Let {
                        name: rsn_name,
                        ty: Some(ast::Type { name: "atom".into(), arguments: Vec::new() }),
                        value: Expr::Field {
                            base: Box::new(Expr::Variable(tup_var.clone())),
                            name: ast::tuple_field(arity, 1),
                        },
                    },
                ];
                if let Some(tr_name) = trace_name {
                    catch_stmts.push(Statement::Let {
                        name: tr_name,
                        ty: Some(ast::Type { name: "String".into(), arguments: Vec::new() }),
                        value: Expr::Field {
                            base: Box::new(Expr::Variable(tup_var.clone())),
                            name: ast::tuple_field(3, 2),
                        },
                    });
                }
                catch_stmts.extend_from_slice(&else_body[skip..]);

                let head = then_body.remove(0);
                let rest = then_body;
                match head {
                    Statement::Let { name, ty: Some(var_ty), value }
                        if name != "_" && var_ty.name != ast::VOID_TYPE && !rest.is_empty() =>
                    {
                        let opt_var = format!("__cel_tp_aopt_{}", *counter);
                        *counter += 1;
                        let opt_ty = ast::Type {
                            name: "Option".into(),
                            arguments: vec![var_ty],
                        };
                        catch_stmts.push(Statement::Expr(Expr::Call {
                            callee: Box::new(Expr::Variable("None".into())),
                            arguments: Vec::new(),
                        }));
                        let catch_case = Expr::Case {
                            scrutinee: Box::new(Expr::Boolean(true)),
                            arms: vec![ast::MatchArm {
                                pattern: ast::Pattern::Wildcard,
                                body: catch_stmts,
                            }],
                        };
                        stmts.push(Statement::Let {
                            name: opt_var.clone(),
                            ty: Some(opt_ty),
                            value: Expr::Try(Box::new(ast::TryCatchExpr {
                                body: vec![Statement::Expr(Expr::Call {
                                    callee: Box::new(Expr::Variable("Some".into())),
                                    arguments: vec![value],
                                })],
                                of_matcher: None,
                                catch_matcher: Some((tup_var, has_trace, Box::new(catch_case))),
                                after_body: Vec::new(),
                            })),
                        });
                        stmts.push(Statement::Match {
                            scrutinee: Expr::Variable(opt_var),
                            arms: vec![
                                ast::MatchArm {
                                    pattern: ast::Pattern::Variant {
                                        name: "Some".into(),
                                        binding: Some(name),
                                    },
                                    body: rest,
                                },
                                ast::MatchArm {
                                    pattern: ast::Pattern::Variant {
                                        name: "None".into(),
                                        binding: None,
                                    },
                                    body: Vec::new(),
                                },
                            ],
                        });
                    }
                    other_head => {
                        let ok_var = format!("__cel_tp_aok_{}", *counter);
                        *counter += 1;
                        let first_stmt = match other_head {
                            Statement::Let { value, .. } => Statement::Let {
                                name: "_".into(),
                                ty: None,
                                value,
                            },
                            s => s,
                        };
                        catch_stmts.push(Statement::Expr(Expr::Boolean(false)));
                        let catch_case = Expr::Case {
                            scrutinee: Box::new(Expr::Boolean(true)),
                            arms: vec![ast::MatchArm {
                                pattern: ast::Pattern::Wildcard,
                                body: catch_stmts,
                            }],
                        };
                        stmts.push(Statement::Let {
                            name: ok_var.clone(),
                            ty: Some(ast::Type { name: "bool".into(), arguments: Vec::new() }),
                            value: Expr::Try(Box::new(ast::TryCatchExpr {
                                body: vec![first_stmt, Statement::Expr(Expr::Boolean(true))],
                                of_matcher: None,
                                catch_matcher: Some((tup_var, has_trace, Box::new(catch_case))),
                                after_body: Vec::new(),
                            })),
                        });
                        if !rest.is_empty() {
                            stmts.push(Statement::If {
                                condition: Expr::Variable(ok_var),
                                then_body: rest,
                                else_body: Vec::new(),
                            });
                        }
                    }
                }
            }
            Statement::Let { name, ty, mut value } => {
                reify_inlined_await_trys_in_expr(&mut value, counter);
                stmts.push(Statement::Let { name, ty, value });
            }
            Statement::Expr(mut e) => {
                reify_inlined_await_trys_in_expr(&mut e, counter);
                stmts.push(Statement::Expr(e));
            }
            Statement::Return(Some(mut e)) => {
                reify_inlined_await_trys_in_expr(&mut e, counter);
                stmts.push(Statement::Return(Some(e)));
            }
            Statement::Block(mut b) => {
                reify_inlined_await_trys_in_block(&mut b, counter);
                stmts.push(Statement::Block(b));
            }
            Statement::If {
                mut condition,
                mut then_body,
                mut else_body,
            } => {
                reify_inlined_await_trys_in_expr(&mut condition, counter);
                reify_inlined_await_trys_in_block(&mut then_body, counter);
                reify_inlined_await_trys_in_block(&mut else_body, counter);
                stmts.push(Statement::If {
                    condition,
                    then_body,
                    else_body,
                });
            }
            Statement::While {
                mut condition,
                mut body,
            } => {
                reify_inlined_await_trys_in_expr(&mut condition, counter);
                reify_inlined_await_trys_in_block(&mut body, counter);
                stmts.push(Statement::While { condition, body });
            }
            Statement::For {
                name,
                mut iterable,
                mut body,
            } => {
                reify_inlined_await_trys_in_expr(&mut iterable, counter);
                reify_inlined_await_trys_in_block(&mut body, counter);
                stmts.push(Statement::For {
                    name,
                    iterable,
                    body,
                });
            }
            Statement::Match {
                mut scrutinee,
                mut arms,
            } => {
                reify_inlined_await_trys_in_expr(&mut scrutinee, counter);
                for arm in &mut arms {
                    reify_inlined_await_trys_in_block(&mut arm.body, counter);
                }
                stmts.push(Statement::Match { scrutinee, arms });
            }
            other => stmts.push(other),
        }
    }
}

pub(super) fn rewrite(program: &Program, source: &Function, allow_proc_inline: bool) -> Option<Program> {
    let has_c1m_proc = allow_proc_inline
        && (program.types.iter().any(|td| {
            matches!(td, ast::TypeDecl::Struct(s) if s.name == ast::proc_syntax::PROC_PID_TYPE)
        }) || program.items.iter().any(|i| {
            matches!(i, Item::Function(f) if ast::proc_syntax::is_proc_intrinsic(&f.name) && !f.name.starts_with("__cel_proc_void_entry_"))
        }));

    let mut proc_points = HashSet::<String>::new();
    if has_c1m_proc {
        for item in &program.items {
            if let Item::Function(f) = item {
                if f.is_async
                    && !f.name.starts_with("__cel_proc_void_entry_")
                    && (ast::proc_syntax::is_proc_intrinsic(&f.name)
                        || matches!(
                            f.name.as_str(),
                            "__cel_local_op_ref_make_ref_0"
                                | "__cel_local_op_ref_ref_eq_0"
                                | crate::builtins::UNIX_MS
                                | crate::builtins::PROCESS_ARGS
                                | crate::builtins::SHUTDOWN_REQUESTED
                                | crate::builtins::REQUEST_SHUTDOWN
                        )
                        || matches!(
                            ast::runtime_primitives::timeout_base(&f.name).unwrap_or(f.name.as_str()),
                            crate::builtins::STRONG_RAND_BYTES
                                | crate::builtins::OS_GETENV
                                | crate::builtins::FS_SIZE
                                | crate::builtins::FS_IS_REGULAR
                                | crate::builtins::FS_IS_DIR
                                | crate::builtins::FS_READ
                                | crate::builtins::FS_READ_TEXT
                                | crate::builtins::FS_READ_RANGE
                                | crate::builtins::FS_WRITE
                                | crate::builtins::FS_WRITE_TEXT
                                | crate::builtins::FS_APPEND
                                | crate::builtins::FS_APPEND_TEXT
                                | crate::builtins::FS_DELETE
                                | crate::builtins::FS_MAKE_DIR
                                | crate::builtins::FS_ENSURE_DIR
                                | crate::builtins::FS_READ_FILE_INFO
                                | crate::builtins::FS_LIST_DIR
                                | crate::builtins::FS_DEL_DIR
                                | crate::builtins::FS_RENAME
                                | crate::builtins::WRITE_STDERR
                                | crate::builtins::FILE_OPEN
                                | crate::builtins::FILE_READ
                                | crate::builtins::FILE_READ_LINE
                                | crate::builtins::FILE_WRITE
                                | crate::builtins::FILE_POSITION
                                | crate::builtins::FILE_SYNC
                                | crate::builtins::FILE_CLOSE
                        )
                        || crate::builtins::concurrent_operation(&f.name)
                            .is_some_and(|(m, _, _)| m == "pg"))
                {
                    proc_points.insert(f.name.clone());
                }
            }
        }
    }

    let mut table_forwarders = HashMap::<String, usize>::new();
    let mut p4_forwarders = HashMap::<String, usize>::new();
    let mut proc_forwarders = HashMap::<String, String>::new();
    for item in &program.items {
        if let Item::Function(f) = item {
            if proc_points.contains(&f.name) {
                continue;
            }
            if let Some(idx) = forwarder_index(f, table_point_index) {
                table_forwarders.insert(f.name.clone(), idx);
            } else if let Some(idx) = forwarder_index(f, packet4_index) {
                p4_forwarders.insert(f.name.clone(), idx);
            } else if has_c1m_proc {
                if let Some(target) = forwarder_callee(f) {
                    if proc_points.contains(target) {
                        proc_forwarders.insert(f.name.clone(), target.to_owned());
                    }
                }
            }
        }
    }
    // Greatest fixed point of local async helper functions whose awaits are all
    // table/packet4/proc points (or other inlineable helpers).
    let mut inline_helpers = HashSet::<String>::new();
    let mut helper_defs = HashMap::<String, &Function>::new();
    for item in &program.items {
        if let Item::Function(f) = item {
            let allow_name = !f.name.starts_with("__cel_")
                || f.name.starts_with("__cel_mod_")
                || (has_c1m_proc
                    && !proc_points.contains(&f.name)
                    && (f.name.starts_with("__cel_mono_")
                        || f.name.starts_with("__cel_fn_")
                        || f.name.starts_with("__cel_callable_")
                        || f.name.starts_with("__cel_lambda_")
                        || f.name.starts_with("__cel_proc_void_entry_")
                        || f.name.contains("__cel_arity_")
                        || matches!(f.name.as_str(), "__cel_gs_entry" | "__cel_gs_loop" | "__cel_dns_resolve_vec")));
            if f.is_async
                && f.type_params.is_empty()
                && !f.body.is_empty()
                && f.name != source.name
                && allow_name
                && !is_table_point(&f.name)
                && packet4_index(&f.name).is_none()
                && !proc_points.contains(&f.name)
                && !table_forwarders.contains_key(&f.name)
                && !p4_forwarders.contains_key(&f.name)
                && !proc_forwarders.contains_key(&f.name)
            {
                inline_helpers.insert(f.name.clone());
                helper_defs.insert(f.name.clone(), f);
            }
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        let snapshot = inline_helpers.clone();
        for name in snapshot {
            let f = helper_defs[&name];
            if !body_only_inline_awaits(
                &f.body,
                &table_forwarders,
                &p4_forwarders,
                &proc_points,
                &proc_forwarders,
                &inline_helpers,
            )
            .0
            {
                inline_helpers.remove(&name);
                changed = true;
            }
        }
    }
    // Keep void close-only cleanup helpers (e.g., `defer { await close_all(...); }`)
    // as explicit async awaits when called directly from `source`, while still
    // allowing them to be inlined transitively inside larger inlineable helpers.
    let source_inline_helpers: HashSet<String> = inline_helpers
        .iter()
        .filter(|name| {
            let f = helper_defs[name.as_str()];
            let is_void = f.output.is_none();
            let (_, has_non_close) = body_only_inline_awaits(
                &f.body,
                &table_forwarders,
                &p4_forwarders,
                &proc_points,
                &proc_forwarders,
                &inline_helpers,
            );
            has_c1m_proc || !(is_void && !has_non_close && !name.starts_with("__cel_mod_"))
        })
        .cloned()
        .collect();

    let mut used_table = [false; POINTS.len()];
    let mut used_p4 = [false; PACKET4_POINTS.len()];
    let mut used_proc = BTreeSet::<String>::new();
    let mut used_helpers = HashSet::<String>::new();
    let mut hoist_counter = 0usize;
    let mut source = source.clone();
    hoist_case_assignments(&mut source, &mut hoist_counter);
    ast::ast_walk::block(&mut source.body, &mut |expr| {
        expression(
            expr,
            &mut used_table,
            &mut used_p4,
            &mut used_proc,
            &table_forwarders,
            &p4_forwarders,
            &proc_points,
            &proc_forwarders,
            &source_inline_helpers,
            &mut used_helpers,
        )
    });
    reify_inlined_await_trys_in_block(&mut source.body, &mut hoist_counter);

    // Transitively rewrite any referenced inline helpers and convert them to sync.
    let mut rewritten_helpers = HashMap::<String, Function>::new();
    let mut queue: Vec<String> = used_helpers.iter().cloned().collect();
    while let Some(hname) = queue.pop() {
        if rewritten_helpers.contains_key(&hname) { continue; }
        let mut hfunc = celc_hir::infer_async_locals(program, &hname)
            .unwrap_or_else(|_| helper_defs[&hname].clone());
        hfunc.is_async = false;
        hoist_case_assignments(&mut hfunc, &mut hoist_counter);
        let mut child_helpers = HashSet::<String>::new();
        ast::ast_walk::block(&mut hfunc.body, &mut |expr| {
            expression(
                expr,
                &mut used_table,
                &mut used_p4,
                &mut used_proc,
                &table_forwarders,
                &p4_forwarders,
                &proc_points,
                &proc_forwarders,
                &inline_helpers,
                &mut child_helpers,
            )
        });
        reify_inlined_await_trys_in_block(&mut hfunc.body, &mut hoist_counter);
        for ch in child_helpers {
            if used_helpers.insert(ch.clone()) {
                queue.push(ch);
            }
        }
        rewritten_helpers.insert(hname, hfunc);
    }

    if !used_table.iter().any(|u| *u)
        && !used_p4.iter().any(|u| *u)
        && used_proc.is_empty()
        && rewritten_helpers.is_empty()
    {
        return None;
    }

    let mut program = program.clone();
    let source_name = source.name.clone();
    let mut replaced_source = false;
    for item in &mut program.items {
        if let Item::Function(f) = item {
            if f.name == source_name {
                *f = source.clone();
                replaced_source = true;
            } else if let Some(rewritten) = rewritten_helpers.remove(&f.name) {
                *f = rewritten;
            }
        }
    }
    if !replaced_source { return None; }

    let mut span_owners = vec![source_name];
    span_owners.extend(used_helpers.iter().cloned());

    for (point, used) in POINTS.iter().zip(used_table) {
        let (callee, stub) = (point.name, point.stub);
        if !used { continue; }
        let mut signature = program.items.iter().find_map(|item| match item {
            Item::Function(f) if f.name == callee => Some(f.clone()),
            _ => None,
        })?;
        signature.name = stub.into();
        signature.is_async = false;
        for owner in &span_owners {
            if let Some(spans) = program.spans.get_mut(owner) {
                for (name, _) in &mut spans.calls {
                    if name == callee || table_forwarders.get(name.as_str()).is_some_and(|&i| POINTS[i].name == callee) {
                        *name = stub.into();
                    }
                }
            }
        }
        program.items.push(Item::Function(signature));
    }
    for (&(callee, stub), used) in PACKET4_POINTS.iter().zip(used_p4) {
        if !used { continue; }
        let mut signature = program.items.iter().find_map(|item| match item {
            Item::Function(f) if f.name == callee => Some(f.clone()),
            _ => None,
        })?;
        signature.name = stub.into();
        signature.is_async = false;
        for owner in &span_owners {
            if let Some(spans) = program.spans.get_mut(owner) {
                for (name, _) in &mut spans.calls {
                    if name == callee || p4_forwarders.get(name.as_str()).is_some_and(|&i| PACKET4_POINTS[i].0 == callee) {
                        *name = stub.into();
                    }
                }
            }
        }
        program.items.push(Item::Function(signature));
    }
    for callee in used_proc {
        let stub = proc_inline_stub_name(&callee);
        let mut signature = program.items.iter().find_map(|item| match item {
            Item::Function(f) if f.name == callee => Some(f.clone()),
            _ => None,
        })?;
        signature.name = stub.clone();
        signature.is_async = false;
        signature.body = match signature.output.clone() {
            None => Vec::new(),
            Some(out_ty) => {
                let self_call = Expr::Call {
                    callee: Box::new(Expr::Variable(stub.clone())),
                    arguments: signature
                        .params
                        .iter()
                        .map(|p| Expr::Variable(p.name.clone()))
                        .collect(),
                };
                vec![
                    Statement::Let {
                        name: "__cel_proc_stub_ret".into(),
                        ty: Some(out_ty),
                        value: self_call,
                    },
                    Statement::Return(Some(Expr::Variable("__cel_proc_stub_ret".into()))),
                ]
            }
        };
        for owner in &span_owners {
            if let Some(spans) = program.spans.get_mut(owner) {
                for (name, _) in &mut spans.calls {
                    if *name == callee || proc_forwarders.get(name.as_str()).is_some_and(|t| t == &callee) {
                        *name = stub.clone();
                    }
                }
            }
        }
        program.items.push(Item::Function(signature));
    }
    Some(program)
}

#[allow(clippy::too_many_arguments)]
fn expression(
    value: &mut Expr,
    used_table: &mut [bool],
    used_p4: &mut [bool; PACKET4_POINTS.len()],
    used_proc: &mut BTreeSet<String>,
    table_forwarders: &HashMap<String, usize>,
    p4_forwarders: &HashMap<String, usize>,
    proc_points: &HashSet<String>,
    proc_forwarders: &HashMap<String, String>,
    inline_helpers: &HashSet<String>,
    used_helpers: &mut HashSet<String>,
) {
    ast::ast_walk::children(value, &mut |child| {
        expression(
            child,
            used_table,
            used_p4,
            used_proc,
            table_forwarders,
            p4_forwarders,
            proc_points,
            proc_forwarders,
            inline_helpers,
            used_helpers,
        )
    });
    let Expr::Unary { operator, operand } = value else { return };
    if operator != "await" { return; }
    let mut call = operand.as_mut();
    while let Expr::Group(inner) = call { call = inner; }
    let Expr::Call { callee, arguments } = call else { return };
    let Some(name) = ast::runtime_primitives::direct_callee(callee) else { return };
    if let Some(index) = table_point_index(name).or_else(|| table_forwarders.get(name).copied()) {
        used_table[index] = true;
        *value = Expr::Call {
            callee: Box::new(Expr::Variable(POINTS[index].stub.into())),
            arguments: std::mem::take(arguments),
        };
    } else if let Some(index) = packet4_index(name).or_else(|| p4_forwarders.get(name).copied()) {
        used_p4[index] = true;
        *value = Expr::Call {
            callee: Box::new(Expr::Variable(PACKET4_POINTS[index].1.into())),
            arguments: std::mem::take(arguments),
        };
    } else if let Some(proc_callee) = proc_points
        .get(name)
        .map(String::as_str)
        .or_else(|| proc_forwarders.get(name).map(String::as_str))
    {
        used_proc.insert(proc_callee.to_owned());
        *value = Expr::Call {
            callee: Box::new(Expr::Variable(proc_inline_stub_name(proc_callee))),
            arguments: std::mem::take(arguments),
        };
    } else if inline_helpers.contains(name) {
        used_helpers.insert(name.to_owned());
        *value = Expr::Call {
            callee: Box::new(Expr::Variable(name.to_owned())),
            arguments: std::mem::take(arguments),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::owned::{lower_managed_program, lower_program, SegmentExit};
    use celc_mir::nested::Op;

    #[test]
    fn managed_point_loops_preserve_the_original_result_and_control_flow() {
        let source = ast::parse(r#"async entry(t:u64, n:u64):Result<u64,String> ->
            i:u64=0,
            while i<n {
                key=<<i:64/big>>,
                assert((await std::table::put(t,clone(key),clone(key)))?),
                v=(await std::table::get(t,key))?,
                case v of Some(bytes)->begin assert(len(bytes)==8) end;
                    None->begin return Err("missing") end end,
                assert((await std::table::remove(t,<<i:64/big>>))?),
                i+=1
            },
            return Ok(i)
        ."#).unwrap();
        let original = lower_program(&source, "entry").unwrap();
        assert!(original.entry().segments().iter().any(|s| matches!(&s.exit, SegmentExit::Await { callee, .. } if callee == "std::table::get")));
        let managed = lower_managed_program(&source, "entry").unwrap();
        let plan = managed.entry();
        assert_eq!(plan.result(), original.entry().result());
        assert_eq!(plan.segments().len(), 1);
        assert_eq!(plan.segments()[0].exit, SegmentExit::Complete);
        let calls: Vec<_> = plan.segments()[0].function.blocks.iter().flat_map(|b| &b.operations)
            .filter_map(|op| match op { Op::Call { name, .. } => table_point_callee(name), _ => None }).collect();
        assert_eq!(calls, ["std::table::put", "std::table::get", "std::table::remove"]);
        assert_eq!(table_point_callee("__cel_owned_async_table_get_many"), None);
    }

    #[test]
    fn named_table_lookup_preserves_point_loop_after_the_await() {
        let source=ast::parse(r#"async entry(a:u64,b:u64):Result<u64,String> ->
            t=case (await std::table::whereis("bench"))? of Some(h)->h; None->0 end,
            i:u64=a,
            while i<b {
                assert((await std::table::put(t,<<i:64/big>>,<<i:64/big>>))?),
                i+=1
            },
            return Ok(i-a)
        ."#).unwrap();
        let managed=lower_managed_program(&source,"entry").unwrap();
        let segments=managed.entry().segments();
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].exit,SegmentExit::Complete);
        let calls: Vec<_> = segments[0].function.blocks.iter().flat_map(|b|&b.operations).filter_map(
            |op| match op { Op::Call{name,..} => table_point_callee(name), _ => None }).collect();
        assert!(calls.contains(&"std::table::whereis"));
        assert!(calls.contains(&"std::table::put"));
        assert!(segments[0].function.blocks.len()>1);
    }

    #[test]
    fn deferred_async_cleanup_keeps_atomic_loops_inside_segments() {
        let source = ast::parse(r#"
            async close_all(handles:Vec<u64>) ->
                i:u64=0,
                while i<len(handles) { _ = await std::atomic::close(handles[i]), i+=1 }
            .
            async entry(handles:Vec<u64>):Result<u64,String> ->
                defer { await close_all(clone(handles)) },
                i:u64=0,
                while i<len(handles) {
                    (await std::atomic::store_u64(handles[i],i+1))?,
                    i+=1
                },
                sum:u64=0,
                i=0,
                while i<len(handles) { sum += (await std::atomic::load_u64(handles[i]))?, i+=1 },
                return Ok(sum)
            .
        "#).unwrap();
        let typed = crate::builtins::inject(&source).unwrap();
        let mut source = celc_mir::monomorphize::nominal::prepare(&typed).unwrap();
        source.items.retain(|item| !matches!(item, Item::Function(f) if crate::builtins::is_builtin(&f.name)));
        let managed = lower_managed_program(&source, "entry").unwrap();
        let segments = managed.entry().segments();
        assert!(!segments.iter().any(|segment| matches!(segment.exit, SegmentExit::Branch { .. })));
        let points: Vec<_> = segments.iter().flat_map(|segment| &segment.function.blocks)
            .flat_map(|block| &block.operations).filter_map(|op| match op {
                Op::Call { name, .. } => table_point_callee(name),
                _ => None,
            }).collect();
        assert_eq!(points, ["std::atomic::store_u64", "std::atomic::load_u64"]);
        assert!(!segments.iter().flat_map(|segment| &segment.function.blocks)
            .flat_map(|block| &block.operations).any(|op| matches!(op, Op::VecNew { .. })));
        assert_eq!(segments.iter().filter(|segment| matches!(&segment.exit,
            SegmentExit::Await { callee, .. } if callee == "close_all")).count(), 3);
    }

    #[test]
    fn managed_points_keep_unrelated_awaits_and_reject_reserved_source_names() {
        let source = ast::parse("async entry(t:u64,k:Binary):Result<Option<Binary>,String> -> accepted = await std::net::tcp_accept(t), return await std::table::get(t,k).").unwrap();
        let managed = lower_managed_program(&source, "entry").unwrap();
        let waits: Vec<_> = managed.entry().segments().iter().filter_map(|s| match &s.exit {
            SegmentExit::Await { callee, .. } => Some(callee.as_str()), _ => None,
        }).collect();
        assert_eq!(waits, ["std::net::tcp_accept"]);
        let forged = ast::parse("__cel_owned_async_table_get():bool -> true. async entry():bool -> return __cel_owned_async_table_get().").unwrap();
        assert!(lower_managed_program(&forged, "entry").is_err());
    }

    #[test]
    fn helper_only_table_point_entry_inlines_into_single_segment() {
        let source = ast::parse(r#"
            async get_batch(t:u64, a:u64, b:u64):Result<u64,String> ->
                i:u64=a,
                while i<b {
                    v=(await std::table::get(t,<<i:64/big>>))?,
                    case v of Some(_)->begin end; None->begin return Err("missing") end end,
                    i+=1
                },
                return Ok(i-a)
            .
            async entry(t:u64, a:u64, b:u64):u64 ->
                return case await get_batch(t,a,b) of Ok(n)->n; Err(_)->0 end
            .
        "#).unwrap();
        let managed = lower_managed_program(&source, "entry").unwrap();
        let plan = managed.entry();
        assert_eq!(plan.segments().len(), 1);
        assert_eq!(plan.segments()[0].exit, SegmentExit::Complete);
        assert!(plan.helpers().iter().any(|h| h.name == "get_batch"));
        let helper_calls: Vec<_> = plan.helpers().iter()
            .flat_map(|h| &h.blocks)
            .flat_map(|b| &b.operations)
            .filter_map(|op| match op { Op::Call { name, .. } => table_point_callee(name), _ => None })
            .collect();
        assert_eq!(helper_calls, ["std::table::get"]);
    }

    #[test]
    fn defer_close_with_used_bytes_and_point_loops_stays_single_segment_helper() {
        let source = ast::parse(r#"
            async run_table(n:u64):Result<u64,String> ->
                t = (await std::table::new_unbounded())?,
                defer { _ = await std::table::close(t) },
                i:u64 = 0,
                while i < n {
                    _ = (await std::table::put(t, <<i:64/big>>, <<i:64/big>>))?,
                    i += 1
                },
                sz = (await std::table::used_bytes(t))?,
                _ = (await std::table::clear(t))?,
                return Ok(sz)
            .
            async entry(n:u64):Result<u64,String> ->
                return await run_table(n)
            .
        "#).unwrap();
        let managed = lower_managed_program(&source, "entry").unwrap();
        let plan = managed.entry();
        assert_eq!(plan.segments().len(), 1);
        assert_eq!(plan.segments()[0].exit, SegmentExit::Complete);
        assert!(plan.helpers().iter().any(|h| h.name == "run_table"));
    }

    #[test]
    fn managed_actor_lowering_keeps_pg_as_await_even_with_pid_type_present() {
        let mut source = ast::parse(r#"
            async entry(): Result<bool, String> ->
                return await std::pg::start('bench')
            .
        "#).unwrap();
        source.types.push(ast::TypeDecl::Struct(ast::StructDecl {
            type_params: Vec::new(),
            type_bounds: Vec::new(),
            where_clause: Vec::new(),
            name: ast::proc_syntax::PROC_PID_TYPE.to_owned(),
            fields: vec![ast::Parameter {
                name: "raw".to_owned(),
                ty: ast::Type { name: "u64".to_owned(), arguments: Vec::new() },
            }],
            public: false,
        }));
        let actor_managed = lower_managed_program(&source, "entry").unwrap();
        let actor_waits: Vec<_> = actor_managed
            .entry()
            .segments()
            .iter()
            .filter_map(|s| match &s.exit {
                SegmentExit::Await { callee, .. } => Some(callee.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(actor_waits, ["std::pg::start"]);

        let proc_managed = crate::owned::lower_managed_proc_program(&source, "entry").unwrap();
        let proc_plan = proc_managed.entry();
        assert_eq!(proc_plan.segments().len(), 1);
        assert_eq!(proc_plan.segments()[0].exit, SegmentExit::Complete);
        let proc_calls: Vec<_> = proc_plan.segments()[0]
            .function
            .blocks
            .iter()
            .flat_map(|b| &b.operations)
            .filter_map(|op| match op {
                Op::Call { name, .. } => inline_proc_callee(name),
                _ => None,
            })
            .collect();
        assert_eq!(proc_calls, ["std::pg::start"]);
    }
}
