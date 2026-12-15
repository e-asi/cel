# distributed-cluster-starter

单进程集群拓扑与故障转移演示（Single-process cluster topology & failover demo）。

本 starter 在单节点进程内通过 `std/node`、`std/cluster` 和 `std/crypto` 演示节点拓扑、HMAC 校验与 leader 故障切换流程（`self=nonode@nohost`），不启动真实多进程集群。
