# 跨版本兼容黄金样本（`tests/compat/golden/`）

本目录存放各产物与线协议格式的**冻结黄金样本**（任务 `#43`），用于在每次 CI（`cargo test --workspace`）中验证：
1. 当前二进制能正确读取历史版本样本，不破坏既有格式兼容；
2. 面对伪造的未来版本号（例如 `999`），解码器必须返回明确的版本/协议错误，**禁止 panic 或静默乱码**。

## 样本清单（`golden/v1/`）

| 文件 | 格式 | 验证测试 |
|---|---|---|
| `sample.ccm` / `future_version.ccm` | `CCM2` 预编译二进制模块产物 | `celc-project::bundle::cpl2_security_tests::compat_golden_ccm_and_cpl` |
| `sample.cpl` / `future_version.cpl` | `CPL2` 预链接二进制项目包 | `celc-project::bundle::cpl2_security_tests::compat_golden_ccm_and_cpl` |
| `sample.cpr` / `future_version.cpr` | `ARBBNDL1`（`cel-bytecode-v2`）签名发布包 | `cel-arb` `tests/compat_golden.rs` |
| `celact06_ping.bin` / `celact06_future_version.bin` | `CELACT06`（v1）Actor RPC 帧 | `cel-distributed::rpc_wire::tests::compat_golden_celact06` |

## 规则

- **禁止随手覆盖既有版本目录**：升级格式版本（如 `CELACT07`）时，应新增 `golden/v2/`，保留 `golden/v1/` 作为旧版本护栏。
- 如需首次生成或重建当前版本的基准样本，可运行：
  `CEL_REGEN_GOLDEN=1 cargo test -p celc-project -p cel-arb -p cel-distributed compat_golden`
