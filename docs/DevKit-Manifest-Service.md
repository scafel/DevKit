# DevKit 服务清单帮助（DevKit.toml）

本文说明 `category = "service"` 的包如何使用 `DevKit.toml` 描述版本、启动方式、健康检查与环境变量。
字段以 `crates/dev-kit-core/src/manifest` 的校验实现为准，未知字段会被忽略。

---

## 1. 放置位置与目录布局

服务包必须放在仓库的 `services/` 子目录下，包目录名必须等于 `package.id`：

```
<仓库根>/services/<package-id>/
├── DevKit.toml                # 包级清单（发现入口）
├── <version>/                 # 版本目录，存在即视为已安装
│   ├── DevKit.toml            # 可选：版本级清单
│   └── bin/
│       └── <executable>
└── <version>/
```

- 仓库根默认是 Agent 安装目录下的 `repositories/`。
- 清单文件名为 `DevKit.toml`，也接受 `dev-kit.toml`。
- 清单必须是 UTF-8 编码的 TOML。
- Manifest 内的所有路径都**以仓库根为基准**（例如 `services/nginx/1.28.0/sbin/nginx`），不允许绝对路径、盘符或 `..`。

若包目录没有 `DevKit.toml`，DevKit 会按目录特征自动生成最小清单（见第 6 节）。

---

## 2. 字段总览

```toml
[package]
id = "nginx"                   # 必填，等于目录名
name = "Nginx"                 # 必填，界面展示名
category = "service"           # 必填，服务固定为 service
schema_version = 1             # 必填，当前仅支持 1

[[versions]]
version = "1.28.0"             # 必填，版本号，等于版本目录名
bin_path = "bin"               # 可选，版本目录内要加入 PATH 的相对目录

[[versions.assets]]            # 可选，可重复
os = "windows"
arch = "x86_64"
url = "services/nginx/1.28.0/nginx-1.28.0-windows-x64.zip"
archive_type = "zip"
sha256 = "0123…（64 位十六进制）"

[versions.service]             # 服务定义（服务包必需）
executable = "services/nginx/1.28.0/nginx.exe"
working_directory = "services/nginx/1.28.0"
port = 8080

[versions.service.commands.start]
type = "process"
args = ["-g", "daemon off;"]

[versions.service.commands.reload]
type = "process"
executable = "services/nginx/1.28.0/nginx.exe"
args = ["-s", "reload"]

[versions.service.health]
type = "http"
port = 8080
path = "/healthz"
interval = 5
timeout = 2
failure_threshold = 3
startup_grace_ms = 60000

[versions.environment]         # 可选
NGINX_HOME = "services/nginx/1.28.0"

[[versions.environment.path]]
value = "services/nginx/1.28.0"

[[versions.config_files]]      # 可选，可重复
id = "nginx_conf"
name = "Nginx Configuration"
path = "services/nginx/1.28.0/conf/nginx.conf"
```

---

## 3. 字段说明

### 3.1 `[package]`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | string | 是 | 非空，不含 `/`、`\`、NUL，不能是 `.` 或 `..`；必须与包目录名一致（Windows 忽略大小写） |
| `name` | string | 是 | 去除首尾空白后非空 |
| `category` | string | 是 | 服务固定 `service`；与所在目录不一致报 `MANIFEST.CATEGORY_INVALID` |
| `schema_version` | 整数 | 是 | 仅支持 `1` |

### 3.2 `[[versions]]` 与 `[[versions.assets]]`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `version` | string | 是 | 非空，不含路径分隔符，清单内唯一；对应版本目录名 |
| `bin_path` | string | 否 | 版本目录内可直接加入 PATH 的相对目录（如 `bin`、`.`）；未声明时服务默认使用 `bin`（存在）或版本目录 |
| `assets[].os` | string | 是 | 具体系统名，精确匹配 |
| `assets[].arch` | string | 否 | 精确匹配优先，缺省为回退候选 |
| `assets[].url` | string | 是 | 仓库根相对路径 |
| `assets[].archive_type` | string | 是 | `zip` / `tar` / `tar.gz` |
| `assets[].sha256` | string | 否 | 64 位十六进制 |

### 3.3 `[versions.service]`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `executable` | string | 是 | 主可执行文件，必须位于 `services/<id>/<version>/` 内 |
| `working_directory` | string | 否 | 工作目录，必须在当前版本目录内 |
| `port` | 整数 | 否 | 监听端口，1–65535；Linux/macOS 下不得低于 1024（Agent 不提权） |
| `commands` | table | 否 | 启停/重载命令，支持的键见下 |
| `health` | table | 否 | 健康检查，未声明时按进程存活状态展示 |

### 3.4 `commands`

Agent 读取的命令键：

| 键 | 用途 |
|---|---|
| `start` | 启动命令；`process` 类型可省略 `executable`，默认使用 `versions.service.executable` |
| `reload` | 重载命令，供 `service.reload` 使用；未声明时该操作报 `SERVICE.RELOAD_UNSUPPORTED`。界面上的 Restart 固定为停止后重新启动，不依赖该命令 |

每个命令字段：

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `type` | string | 是 | `process` / `signal` / `protocol` / `none` |
| `executable` | string | 否 | 命令级可执行文件，覆盖版本级 `executable`；必须在版本目录内 |
| `args` | array | 否 | 字符串参数，不能包含 NUL |
| `signal` | string | 条件 | `signal` 类型必填：`terminate` / `kill` / `interrupt` |

### 3.5 `[versions.service.health]`

| 字段 | 类型 | 必填 | 默认 | 说明 |
|---|---|---|---|---|
| `type` | string | 是 | — | `tcp` / `http` |
| `port` | 整数 | 否 | 回退 `versions.service.port` | 两者都缺时报 `MANIFEST.HEALTH_CHECK_INVALID` |
| `path` | string | 否 | `/` | 仅 `http` 使用，必须以 `/` 开头 |
| `interval` | 整数 | 否 | `5` | 探测间隔（秒），必须大于 0 |
| `timeout` | 整数 | 否 | `2` | 单次超时（秒），必须大于 0 |
| `failure_threshold` | 整数 | 否 | `3` | 连续失败阈值，必须大于 0 |
| `startup_grace_ms` | 整数 | 否 | `60000` | 启动宽限期（毫秒） |

### 3.6 `[versions.environment]` 与 `[[versions.config_files]]`

- `environment.variables`：任意 `名称 = "值"`，名称必须是合法环境变量名。
- `environment.path[].value`：仓库根相对路径，且必须位于 `services/<id>/<version>/` 内。
- `config_files`：`id`、`name` 非空；`path` 必须位于当前版本目录内。

---

## 4. 环境变量如何出现在 Settings

Settings 的“环境变量”子项会为每个已登记的服务版本列出：

1. 首条固定为 `DevKit_ROOT = <DevKit 安装目录>\repositories`，作为其它变量路径的基准。
2. 清单声明的 `environment.variables` 与 `environment.path`；位于 `repositories` 内的路径统一改写为 `%DevKit_ROOT%\...` 前缀。
3. 服务目录本身的 PATH 项：清单声明了 `bin_path` 时使用 `%DevKit_ROOT%\services\<package-id>\<版本>\<bin_path>`；否则使用 `bin`（存在时）或版本目录。

界面只做展示与复制，不会自动写入系统环境；带 `%DevKit_ROOT%` 的条目在写入用户环境时以可展开字符串（REG_EXPAND_SZ）保存，其余重复的 `(名称, 值)` 只保留一条。

Services 页面右上角提供“帮助”，可在应用内直接查看本文档。

---

## 5. 服务页面上的操作

- **Start / Stop / Restart / Force**：按 `commands.start`、`commands.reload` 与服务进程管理执行。
- **打开目录**：用系统文件管理器打开该服务包所在目录（`repositories/services/<package-id>`）。

---

## 6. 自动发现与自动生成的清单

没有手写 `DevKit.toml` 时，DevKit 会扫描目录并生成最小清单，只登记版本，不猜测启动命令（因此服务需要能启动时，请补充 `[versions.service]`）。自动生成的清单首行带标记，每次扫描按目录重建；手工创建的清单不会被覆盖。

| 首行标记 | 含义 |
|---|---|
| `# devkit:discovered-root=<子目录>` | 版本根在包目录下的指定子目录 |
| `# devkit:version-root=<版本>=<相对目录>` | 逐版本声明版本根（可多行） |
| `# devkit:discovered` | 按包目录下的版本子目录登记 |
| `# devkit:flat-layout` | 包目录本身即版本目录 |

服务识别规则：

1. 子目录包含 `bin/` 且其中有文件 → 视为一个服务版本，版本根为该子目录。
2. 包目录本身包含 `bin/` 且有文件 → 包目录即服务版本，版本号取目录名。
3. 否则把包目录下的子目录名当作版本号登记。

---

## 7. 常见校验错误

| 错误码 | 常见原因 |
|---|---|
| `MANIFEST.PARSE_FAILED` | TOML 语法错误、字段类型不符 |
| `MANIFEST.SCHEMA_VERSION_UNSUPPORTED` | `schema_version` 不是 1 |
| `MANIFEST.CATEGORY_INVALID` | `category` 不是 `service`，或与目录不一致 |
| `MANIFEST.COMMAND_TYPE_UNSUPPORTED` | `commands.*.type` 取值非法 |
| `MANIFEST.COMMAND_EXECUTABLE_MISSING` | `process` 命令缺少可执行文件 |
| `MANIFEST.SIGNAL_UNSUPPORTED` | `signal` 不是 `terminate`/`kill`/`interrupt` |
| `MANIFEST.HEALTH_CHECK_INVALID` | 健康检查类型/端口/path/阈值非法 |
| `MANIFEST.PATH_ABSOLUTE` / `MANIFEST.PATH_TRAVERSAL` / `MANIFEST.PATH_ESCAPES_PACKAGE` | 路径越界 |
| `MANIFEST.CONFIG_PATH_INVALID` | `config_files.path` 不在版本目录内 |
| `REPOSITORY.PACKAGE_ID_MISMATCH` | 包目录名与 `package.id` 不一致 |

单个包校验失败只会把仓库降级为 `partial`，不影响其它包；错误详情见 Repositories 页的扫描结果。
