# DevKit

跨平台桌面工具：统一管理本机 **SDK 与服务的多版本共存、切换、启停与环境变量**。

- 产品形态：Windows / Linux 桌面应用（Rust + Slint GUI + 独立 Agent 进程）
- 版本：0.1.0（首个可用基线，发布前需清零 P0 必修项，见文末进度）
- 运行方式：单机、单用户；不依赖云端账号，不绑定任何官方软件仓库

---

## 1. 初衷

开发者机器上常见两类痛点：

1. **SDK 多版本冲突**：JDK / Node / PHP 等多个版本并存，靠手工改 `PATH`、`JAVA_HOME` 切换，容易污染全局环境、版本串台。
2. **本机服务状态分散**：Redis / Nginx / MySQL 等靠脚本或命令行启停，运行状态、错误输出、版本切换没有统一入口，重启机器后一片混乱。

DevKit 的目标：

- 把「装了哪些版本、当前激活哪个」收敛为一张可视化清单，**切换即生效**。
- 把服务的启动 / 停止 / 重启 / reload / 健康检查 / stdout-stderr 收敛为统一生命周期管理。
- **UI 退出不等于服务退出**：关闭窗口后服务继续跑，托盘可单独控制。
- 环境变量按「项目」维度切换：不同项目一键换整套 SDK + 服务路径，互不残留。

明确不做：容器编排（Docker/K8s）、远程仓库/下载安装、配置文件编辑器、云端同步、团队协作。

---

## 2. 项目架构

三层分离，进程边界即信任边界：

```
┌─────────────────────────────┐
│  dev-kit (GUI, Slint)       │  展示层：页面、托盘、通知
│  crates/dev-kit-gui         │  只读展示 + 发起 IPC 请求
└──────────────┬──────────────┘
               │ 本机 IPC（NDJSON over Named Pipe / Unix Socket）
               │ 单条消息 10 MiB 限额 · 并发 8 · 30s 超时
┌──────────────▼──────────────┐
│  dev-kit-agent (后台进程)    │  权威层：唯一数据库写入方
│  crates/dev-kit-agent       │  服务进程监督、健康检查、环境写入
└──────────────┬──────────────┘
               │
┌──────────────▼──────────────┐
│  dev-kit-core (核心库)       │  领域模型 / Manifest 校验 / SQLite
│  crates/dev-kit-core        │  IPC 协议 / 错误码 / 日志脱敏
└─────────────────────────────┘
```

### Workspace 布局

| 路径 | 职责 |
|---|---|
| `crates/dev-kit-core` | 领域模型、Manifest 解析与校验、SQLite 访问、IPC 信封与错误码、日志 |
| `crates/dev-kit-agent` | IPC 服务端、方法路由、服务运行时、仓库扫描、进程监督、状态机、单实例 |
| `crates/dev-kit-gui` | Slint 界面、ViewModel、IPC 客户端、托盘、系统通知、Markdown 预览 |
| `apps/dev-kit` | GUI 可执行入口（薄壳） |
| `apps/dev-kit-agent` | Agent 可执行入口 |
| `migrations/` | SQLite schema（7 张表：packages / package_versions / repositories / services / service_events / environment_entries / operation_records） |
| `tests/` | unit / integration / e2e / security 测试 |
| `ci/`、`packaging/` | CI 矩阵与各平台打包脚本 |

### 关键设计原则

1. **GUI 不碰数据**：界面不直读 SQLite、不直读仓库目录，一切经 IPC；Agent 侧对所有参数重新校验（不信任客户端）。
2. **Agent 是唯一写入方**：进程启停、状态迁移、事件记录、环境变量写入都收敛在 Agent 进程内，避免多进程竞态。
3. **Manifest 驱动**：软件怎么启动、怎么停、健康检查端口、注入哪些环境变量，全部由包目录内的 `DevKit.toml` 声明，新增软件类型不改核心代码。
4. **仓库目录是事实来源**：`<repo>/sdk/<id>/<version>/`、`<repo>/services/<id>/<version>/`，数据库只是最近一次扫描的缓存。

---

## 3. 实现原理

### 3.1 包发现与注册

1. 扫描仓库根下 `sdk/` 与 `services/` 两个分类目录；每个子目录名即 `package.id`，其下按版本号建版本目录。
2. 读取包目录内 `DevKit.toml`（回退 `dev-kit.toml`）；**都没有时自动生成最小 Manifest 并写入包目录**（已存在的一律不覆盖，生成文件带 `# devkit:discovered` 标记）。
3. 解析入库：`packages`（包）+ `package_versions`（版本）。版本状态采用**单激活语义**——同包同时刻至多一个 `installed`（当前激活），其余为 `available`；首次扫描取版本号最大者激活。
4. 服务类包扫描时登记一条服务记录，指向当前激活版本；`switch_version` 可在版本间切换（须服务处于 Stopped）。

### 3.2 Manifest（TOML，schema_version = 1）

声明式描述一个包的全部行为：

```toml
[package]
id = "nginx"            # 禁 / \ NUL . .. 与 :
name = "Nginx"
category = "service"    # sdk | service
schema_version = 1

[[versions]]
version = "1.28.0"

[versions.service]
executable = "services/nginx/1.28.0/sbin/nginx"   # 必须带 <category>/<id>/<version>/ 前缀
working_directory = "services/nginx/1.28.0"
port = 8080

[versions.service.commands.start]
type = "process"        # process | signal | protocol | none
args = ["-g", "daemon off;"]   # 参数数组，不经 shell

[versions.service.health]      # tcp | http 探活
port = 8080
interval = 5
timeout = 2
failure_threshold = 3

[versions.environment]
variables = { NGINX_HOME = "services/nginx/1.28.0" }

[[versions.environment.path]]
path = "services/nginx/1.28.0/sbin"

[[versions.config_files]]
path = "services/nginx/1.28.0/conf/nginx.conf"
```

校验要点（全部强制）：路径必须带 `<category>/<id>/<version>/` 前缀、拒绝绝对路径与 `..`；端口按平台校验（Windows 拒 0，Linux/macOS 拒特权端口）；命令/参数数组不经 shell；未知字段宽松忽略，已知字段严格校验。

### 3.3 服务生命周期

- 状态机七态：`Stopped / Starting / Running / Reloading / Stopping / Failed / Unknown`，非法迁移拒绝。
- **启动**：进程创建成功 + 可选健康检查确认 → `Running`；失败 → `Failed`。
- **停止**：发一次优雅信号，后台最多等 30 秒；超时保持 `Stopping` 并记录 `grace_expired`，**不自动强杀**——强杀必须用户显式 `force_exit`。
- **进程身份核验**（安全底线）：启动时持久化进程身份（创建时间 + 映像路径 + 进程组/Job），任何信号/终止前核验；**身份无法确认的进程不得仅凭 PID 处置**（防 PID 复用误杀）。
- **状态 + 事件同事务**：状态变更与对应事件写入在同一 SQLite 事务内提交，崩溃不留分叉。
- 健康检查：tcp/http 按 Manifest 周期探活，连续失败达阈值写 `health_failed` 事件；意外退出由守护线程置 `Failed`。

### 3.4 IPC 协议

- 传输：Windows Named Pipe（DACL 仅当前用户）/ Unix Domain Socket（0600）。
- 帧格式：NDJSON，一条一行；请求/响应/事件三种信封，`request_id`（UUID v4）关联。
- 32 个方法，五组：`system.*`（ping/status/事件订阅/关闭）、`repository.*`、`package.*`（列表/激活版本/打开目录/帮助）、`service.*`（列表/启停重启 reload/事件/输出/批量/版本切换）、`environment.*` + `project.*`。
- 限额：单条 10 MiB、并发连接 8、普通请求 30 秒超时；订阅连接不受超时（事件推送用 `sequence` 游标增量拉取）。
- 错误模型：197 个稳定错误码（`<DOMAIN>.<REASON>`），错误对象含 severity / retryable / cause chain / 脱敏日志片段。

### 3.5 环境变量与项目环境

- **全局环境（User 作用域）**：把激活 SDK 版本声明的变量与 PATH 写入当前用户环境；PATH 去重、只移除 DevKit 托管条目、写入前备份到 `logs/application/user-env-backup.json`（ACL 收紧）。服务的 bin 目录**不进批量写入**，必须逐条确认后单独写入（防止把运行中服务的路径污染全局）。
- **项目环境**（`config/projects.json`，用户维护）：按项目保存一组变量 + PATH，可同时引用 **SDK 与 Service** 双方目录；切换项目时只保留目标项目的条目，重建 DevKit 管理的 PATH，不残留上一项目的值。路径相对 `repositories` 根，写入时自动转 `%DevKit_ROOT%` 前缀。

### 3.6 GUI（Slint）

- 页面：Dashboard（概览/最近事件/活动项目）、SDK、Services、Settings、About、项目环境、环境变量、帮助预览。
- 列表展示模型：**SDK / Services 每个 `package_id` 只一行**，版本切换用行内版本选择器（下拉），不按版本拆行。
- 托盘：按服务启停重启、打开主界面、退出；关窗默认隐藏到托盘（NFR）。
- 退出三选项：最小化到托盘 / **退出并保留服务（默认，Agent 驻留）** / 退出并停止全部服务。
- 通知：系统通知失败降级为应用内 toast；服务事件经订阅通道实时刷新列表。

### 3.7 安全设计

- IPC 端点仅当前用户可访问；Agent 不信任 GUI，全部参数路由层重校验（未知参数拒绝、UUID/枚举/范围）。
- 路径防穿越：包内路径词法校验 + 资源管理器打开只用 DB 记录拼接，非自由输入。
- 进程执行不经 shell，参数数组传递，无命令注入面。
- 日志脱敏：密码/token/secret/api_key 等敏感键值统一打码；错误响应不泄漏无关绝对路径。
- 首发禁止服务以管理员权限运行、禁止 System 环境变量作用域。

---

## 4. 当前进度

整体：核心链路端到端可用，**尚未达到发布标准**——P0 必修项未清零，GUI 部分交互未收敛。

### 已完成 ✅

- 七表 SQLite schema + 迁移；197 错误码体系
- IPC 基础设施（NDJSON、限额、DACL/0600、订阅推送、request_id 关联）
- Manifest 全量字段校验；扫描入库 + 自动注册 + 自动生成 Manifest（不覆盖已有）
- 服务生命周期主链路：启动 / 停止（30s 宽限）/ 重启 / force_exit / 批量三方法
- 健康检查（tcp/http）与事件记录；stdout/stderr 输出落盘
- SDK 单激活语义 + `package.activate_version`；服务 `switch_version`
- 环境变量：User 作用域写入、PATH 去重、托管条目备份、单条加入/移除
- 项目环境：projects.json 读取、切换、PATH 重建（可含 SDK + Service）
- 单实例（Windows 命名互斥体 / Unix 文件锁）+ 唤醒既有实例
- GUI 八页 + 托盘 + 关窗隐藏 + 通知降级 + 订阅刷新

### 进行中 / 待收敛 🟡

- **列表收敛（P1）**：SDK/Services 现仍按版本摊成多行，须合并为每 ID 单行 + 版本选择器
- GUI 待接：批量操作、事件查看、stdout/stderr 查看、reload、打开配置、退出三选项
- 项目环境示例与校验补充 SDK+Service 双类别口径

### 未开始 / 后置 ⬜

- P0 必修（发布门槛）：进程身份核验、事件 limit 上限 + 出站响应限额、扫描/reload 不持全局 DB 锁、日志脱敏补复合键名、状态+事件同事务
- Diagnostics 页（日志查询、平台诊断）；安装器/升级链路
- openEuler → 统信 → 麒麟适配；macOS 后置（P2）
- 归档导入、远程仓库已明确**移出范围**

### 范围外（明确不做）

远程仓库/下载安装、内置官方软件源、配置文件编辑与校验、容器编排、云端账号/团队协作、系统登录自启动注册、System 环境变量与管理员权限运行（首发禁止）。

---

## 5. 构建与运行

```bash
# 要求：Rust 1.100+（edition 2024），见 rust-toolchain.toml
cargo build --workspace          # 构建全部
cargo test  --workspace          # 单元 + 集成测试

# 运行（两个进程，GUI 会自动拉起 Agent）
cargo run -p dev-kit-agent       # 后台 Agent（先起）
cargo run -p dev-kit             # GUI
```

打包：`packaging/windows`、`packaging/linux`、`packaging/macos` 下各有平台脚本；CI 配置在 `ci/`。

## 6. 目录速览

```
DevKit/
├── crates/
│   ├── dev-kit-core/     # 领域模型、Manifest、SQLite、IPC、错误码、日志
│   ├── dev-kit-agent/    # IPC server、路由、运行时、扫描、监督器、状态机
│   └── dev-kit-gui/      # Slint UI、ViewModel、托盘、IPC 客户端
├── apps/
│   ├── dev-kit/          # GUI 入口
│   └── dev-kit-agent/    # Agent 入口
├── migrations/           # SQLite 迁移脚本
├── tests/                # unit / integration / e2e / security
├── ci/                   # CI 矩阵
└── packaging/            # windows / linux / macos 打包
```
