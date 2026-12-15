# Cel 产物与协议跨版本兼容策略

本文档定义 Cel 二进制产物、分布式通信帧与状态 Schema 的版本演进规则及 CI 黄金样本护栏（对应路线图 S2-#43）。

## 1. 受保护格式与版本矩阵

| 格式 / 协议 | 魔数 / 版本头 | 当前版本 | 黄金样本（`tests/compat/golden/v1/`） | 回归测试 |
| --- | --- | --- | --- | --- |
| 模块编译产物（`.ccm`） | `UCM` header + version | `v1` | `sample.ccm` / `future_version.ccm` | `celc-project::bundle::ucp_security_tests::compat_golden_ccm_and_cpl` |
| VM 库包（`.cpl`） | `UCP` header + version | `v1` | `sample.cpl` / `future_version.cpl` | `celc-project::bundle::ucp_security_tests::compat_golden_ccm_and_cpl` |
| 签名发布包（`.cpr`） | `ARBBNDL1` + Ed25519 | `v1` | `sample.cpr` / `future_version.cpr` | `cel-arb::compat_golden_arb_cpr` |
| 分布式 RPC 帧 | `CELACT06`（默认零开销快路径） / `CELACT07`（按需 Trace TLV + 4B CRC32） | `v1` | `celact06_ping.bin` / `celact06_future_version.bin` | `cel-distributed::rpc::wire::tests::compat_golden_celact06` |
| Actor 状态 / 载荷 Schema | `cel-schema` (`type_id` + `version` + `field_id`) | 单调递增 | 单元测试内嵌 v1/v2 演进矩阵 | `cel-schema::bridge::tests` |

## 2. 兼容性硬规则

1. **旧版本可读或明确报错**：当前版本二进制读取任何历史主版本内的黄金样本，必须**成功解码**或返回**明确版本错误**，严禁 panic、越界或静默乱码。
2. **未来版本必须拒收**：伪造的高版本号样本（`future_version.*`）必须被明确拒绝，防止旧节点误解新字段导致静默数据损坏。
3. **分布式 RPC 零开销快路径不可破坏**：无追踪上下文时默认必须编码为 `CELACT06` 并与 `celact06_ping.bin` 100% 互通；仅当显式携带 `RequestContext` 时升级为 `CELACT07`。
4. **Schema 单调前向演进**：`cel-schema` 的 `Schema::adapt` 仅允许 `target.version >= source.version`；新增字段须提供默认值，类型变更或不合法降级直接返回 `Error::Incompatible`。

## 3. 黄金样本更新与 CI 门禁

- 黄金样本目录：`tests/compat/golden/v1/`，随仓库提交并只增不改（若引入新主版本，新增 `v2/` 目录并保留 `v1/`）。
- CI 门禁（`.github/workflows/runtime-s0.yml`）在每次 push/PR 自动运行：
  1. `cargo test -p cel-arb --test compat_golden --locked`
  2. `cargo test -p cel-distributed --lib --locked -- compat_golden`
  3. `cargo test -p celc-project --lib --locked -- compat_golden`
  4. `python3 tests/integration/starters.py --check-grammar`（校验 starter 矩阵与 TextMate 语法零漂移）
