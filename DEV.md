# DevKit · 开发速览

> Rust workspace（edition 2024 / rustc 1.100+）· Slint GUI + 独立 Agent · SQLite · 本机 IPC。
> 管理 SDK/服务多版本：发现→注册→激活/切换→启停→环境变量。**本文自包含，不依赖其它文档。**

## 架构（3 层 / 5 crate）

```
GUI (dev-kit-gui, Slint)  ──NDJSON IPC──▶  Agent (dev-kit-agent)  ──▶  dev-kit-core
展示、托盘、订阅刷新          Pipe/Socket      唯一 DB 写入方            domain/manifest/db/ipc/error/log
                            10MiB·8并发·30s   进程监督·健康检查·环境写入
```

| crate | 要点 |
|---|---|
| `dev-kit-core` | 领域模型、Manifest 校验、SQLite（7 表）、IPC 信封、197 错误码、日志脱敏 |
| `dev-kit-agent` | ipc_server / router(32 方法) / runtime / scan / supervisor / state_machine / single_instance |
| `dev-kit-gui` | main.slint + view_model + ipc 客户端 + tray + notify |
| `apps/dev-kit`、`apps/dev-kit-agent` | 薄入口 |

**硬规则**：GUI 不直读 DB/文件系统；Agent 不信任客户端（路由层全量重校验）；命令不经 shell（参数数组）。

## 核心逻辑速记

- **仓库布局**：`<repo>/sdk/<id>/<version>/`、`<repo>/services/<id>/<version>/`；目录名=package.id；Manifest = `DevKit.toml`（回退 `dev-kit.toml`，缺失自动生成且不覆盖已有）。
- **版本语义**：单激活——同包至多一个 `installed`，其余 `available`；SDK 切换走 `package.activate_version`，服务切换走 `service.switch_version`（须 Stopped）。
- **服务状态机**：7 态（Stopped/Starting/Running/Reloading/Stopping/Failed/Unknown），非法迁移拒绝；停止=一次优雅信号+30s 宽限，超时保持 Stopping **不自动强杀**（强杀须 force_exit）；状态+事件同事务。
- **身份核验**：启动时持久化进程身份（创建时间+映像路径+进程组/Job），信号/终止前核验，身份不明拒绝操作（防 PID 复用误杀）——**当前未实现，P0**。
- **IPC**：NDJSON，`request_id` 关联；32 方法（system/repository/package/service/environment/project）；事件订阅用 `sequence` 游标。
- **环境**：全局批量写入仅 SDK 条目（服务 bin 须逐条确认）；PATH 去重、只删托管条目、写前备份。项目环境（`config/projects.json`）**可含 SDK+Service**，切换只保留目标项目条目。
- **GUI 列表**：每 `package_id` 一行 + 行内版本选择器（不按版本拆行）。

## 数据库 7 表

`packages` · `package_versions`(UNIQUE pkg+ver+platform+arch) · `repositories` · `services`(→package_version_id) · `service_events`(sequence 游标) · `environment_entries` · `operation_records`

## 进度与坑（2026-12-03）

**已通**：扫描/自动注册、生命周期主链路、健康检查、事件/输出落盘、环境与项目切换、单实例、托盘、订阅刷新。

**P0 必修（发布门槛）**：
1. 进程身份核验缺失（`process_identity` 恒 NULL，仅凭 PID 信号/kill）
2. `get_events` limit 无上限 + 出站响应无 10 MiB 限额 → DoS
3. 同步扫描/reload 持全局 DB 锁 → 30s 超时失效
4. 日志脱敏漏 `*_TOKEN/*_SECRET/*_PASSWORD` 下划线复合键名
5. 状态更新与事件写入非同事务

**P1**：GUI 列表收敛（现按版本摊行）、GUI 接批量/get_output/get_events/reload/退出三选项、未知方法应 `METHOD_UNKNOWN` 不断连、switch_version 仅收 installed、扫描不改写用户仓库、环境越权删改收紧、项目 apply 竞态。

**范围外**：归档导入、远程仓库、Diagnostics 页、System 环境变量、自启动、macOS（P2）、国产 OS（openEuler→统信→麒麟）。

## 开发

```bash
cargo build --workspace && cargo test --workspace
cargo run -p dev-kit-agent   # 先起 Agent
cargo run -p dev-kit         # GUI（会自动拉起 Agent）
```

测试：`tests/{unit,integration,e2e,security}`；打包 `packaging/{windows,linux,macos}`；CI `ci/`。
错误码只增不改（`<DOMAIN>.<REASON>`）；方法/枚举变更须同步 router 校验与契约。
