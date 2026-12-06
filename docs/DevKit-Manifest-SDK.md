# DevKit SDK 清单帮助（DevKit.toml）

本文说明 `category = "sdk"` 的包如何使用 `DevKit.toml` 描述版本、资产与环境变量。
字段以 `crates/dev-kit-core/src/manifest` 的校验实现为准，未知字段会被忽略。

---

## 1. 放置位置与目录布局

SDK 包必须放在仓库的 `sdk/` 子目录下，包目录名必须等于 `package.id`：

```
<仓库根>/sdk/<package-id>/
├── DevKit.toml                # 包级清单（发现入口）
├── <version>/                 # 版本目录，存在即视为已安装
│   └── DevKit.toml            # 可选：版本级清单
└── <version>/
```

- 仓库根默认是 Agent 安装目录下的 `repositories/`。
- 清单文件名为 `DevKit.toml`，也接受 `dev-kit.toml`。
- 清单必须是 UTF-8 编码的 TOML。
- Manifest 内的所有路径都**以仓库根为基准**（例如 `sdk/openjdk/21/bin`），不允许绝对路径、盘符或 `..`。

若包目录没有 `DevKit.toml`，DevKit 会按目录特征自动生成最小清单（见第 5 节）。

---

## 2. 字段总览

```toml
[package]
id = "openjdk"                 # 必填，等于目录名
name = "OpenJDK"               # 必填，界面展示名
category = "sdk"               # 必填，SDK 固定为 sdk
schema_version = 1             # 必填，当前仅支持 1

[[versions]]
version = "21"                 # 必填，版本号，等于版本目录名
bin_path = "bin"               # 可选，版本目录内要加入 PATH 的相对目录（如 bin、.）

[[versions.assets]]            # 可选，可重复
os = "windows"                 # 必填，具体系统名，精确匹配
arch = "x86_64"                # 可选，精确优先
url = "sdk/openjdk/21/jdk-21.zip"  # 必填，仓库根相对路径
archive_type = "zip"           # 必填，zip | tar | tar.gz
sha256 = "0123…（64 位十六进制）"   # 可选，出现即校验格式

[versions.environment]         # 可选：环境变量
JAVA_HOME = "sdk/openjdk/21"

[[versions.environment.path]]  # 可选：PATH 追加项，可重复
value = "sdk/openjdk/21/bin"

[[versions.config_files]]      # 可选，可重复
id = "jdk_conf"
name = "JDK Configuration"
path = "sdk/openjdk/21/conf/security/java.security"
```

---

## 3. 字段说明

### 3.1 `[package]`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | string | 是 | 非空，不含 `/`、`\`、NUL，不能是 `.` 或 `..`；必须与包目录名一致（Windows 忽略大小写） |
| `name` | string | 是 | 去除首尾空白后非空 |
| `category` | string | 是 | SDK 固定 `sdk`；与所在目录不一致报 `MANIFEST.CATEGORY_INVALID` |
| `schema_version` | 整数 | 是 | 仅支持 `1`，否则 `MANIFEST.SCHEMA_VERSION_UNSUPPORTED` |

### 3.2 `[[versions]]`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `version` | string | 是 | 非空，不含路径分隔符；同一清单内不能重复（`MANIFEST.VERSION_DUPLICATE`）；对应版本目录名 |
| `bin_path` | string | 否 | 版本目录内可直接加入 PATH 的相对目录（如 `bin`、`.`）；不允许绝对路径或 `..` |
| `assets` | array | 否 | 平台资产声明，当前仅登记不下载 |
| `environment` | table | 否 | 环境变量与 PATH 追加项 |
| `config_files` | array | 否 | 配置文件登记 |
| `service` | table | 否 | SDK 不使用；声明后同样按服务规则校验 |

### 3.3 `[[versions.assets]]`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `os` | string | 是 | 具体系统名（如 `windows`、`ubuntu`、`macos`），精确匹配，不做族匹配 |
| `arch` | string | 否 | 精确匹配优先；缺省视为回退候选 |
| `url` | string | 是 | 仓库根相对路径；不允许绝对路径或 `..` |
| `archive_type` | string | 是 | `zip` / `tar` / `tar.gz` |
| `sha256` | string | 否 | 若填写必须是 64 位十六进制 |

### 3.4 `[versions.environment]`

- `variables`：任意 `名称 = "值"` 形式，名称必须是合法环境变量名（字母、数字、下划线，不以数字开头）。
- `[[versions.environment.path]]`：每项必须有 `value`，值是以仓库根为基准、且必须位于 `sdk/<id>/<version>/` 内的相对路径，例如 `sdk/openjdk/21/bin`。

### 3.5 `[[versions.config_files]]`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | string | 是 | 非空，配置项标识 |
| `name` | string | 是 | 非空，展示名 |
| `path` | string | 是 | 必须位于当前版本目录 `sdk/<id>/<version>/` 之内，否则 `MANIFEST.CONFIG_PATH_INVALID` |

---

## 4. 环境变量如何出现在 Settings

Settings 的“环境变量”子项按下列规则汇总（界面只展示，不会自动写入系统环境）：

1. 首条固定为 `DevKit_ROOT = <DevKit 安装目录>\repositories`，作为其它变量路径的基准。
2. 对每个 SDK 包，取**已安装（installed）的最高版本**。
3. 若版本清单声明了 `environment.variables` / `environment.path`，逐项列出；位于 `repositories` 内的路径统一改写为 `%DevKit_ROOT%\...` 前缀。
4. 若版本清单声明了 `bin_path`，追加一条 `PATH = %DevKit_ROOT%\...\<bin_path>`；`bin_path = "."` 表示版本目录本身。所有包都按同一规则处理，没有内置特例。
5. 变量值里的相对路径会按仓库根解析；写入用户环境时带 `%DevKit_ROOT%` 的条目以可展开字符串（REG_EXPAND_SZ）保存。
6. 重复的 `(名称, 值)` 只保留一条。

需要 `JAVA_HOME` 等变量时，直接在清单的 `[versions.environment]` 中声明即可，例如：

```toml
[versions.environment]
JAVA_HOME = "sdk/openjdk/21"
```

SDK 页面右上角提供“帮助”，可在应用内直接查看本文档。

---

## 5. 自动发现与自动生成的清单

没有手写 `DevKit.toml` 时，DevKit 会扫描目录并生成最小清单。自动生成的清单首行带标记，每次扫描会按目录重建；手工创建的清单不会被覆盖。

| 首行标记 | 含义 |
|---|---|
| `# devkit:flat-layout` | 包目录本身即版本目录 |
| `# devkit:discovered-root=<子目录>` | 版本根在包目录下的指定子目录 |
| `# devkit:version-root=<版本>=<相对目录>` | 逐版本声明版本根（可多行） |
| `# devkit:discovered` | 按包目录下的版本子目录登记 |

SDK 的识别规则：

1. 包目录本身是 SDK 根 → 登记为一个版本，版本根为 `.`，版本号优先取目录内的版本声明（如 JDK 的 `release`），否则从目录名提取。
2. 包目录下一层子目录是 SDK 根 → 每个子目录登记为一个版本，版本根为该子目录名。
3. 其余情况把包目录下以数字开头的子目录名当作版本号登记。

“SDK 根”指满足任一特征的目录：JDK（`release` 或 `bin/java`）、Node（`node.exe` 或 `bin/node`）、存在含文件的 `bin/`（如 Maven、Gradle），或根目录直接放着可执行文件（如 `php.exe`、`python.exe`、`dotnet.exe`）。

例如 Node 与 PHP 按压缩包解压后的目录结构可直接被识别，无需手写清单：

```
repositories/sdk/node/
└── node-v20.11.0-win-x64/
    └── node.exe

repositories/sdk/php/
└── php-5.5.38-nts/
    ├── php.exe
    └── ext/
```

自动生成的清单会带上 `bin_path`：有 `bin/` 时为 `bin`，可执行文件在根目录时为 `.`。环境变量页据此列出 PATH（PHP 为 `%DevKit_ROOT%\sdk\php\php-5.5.38-nts`）。

在 SDK 页面点击“刷新”即可看到新增的版本。

---

## 6. 常见校验错误

| 错误码 | 常见原因 |
|---|---|
| `MANIFEST.PARSE_FAILED` | TOML 语法错误、字段类型不符 |
| `MANIFEST.SCHEMA_VERSION_UNSUPPORTED` | `schema_version` 不是 1 |
| `MANIFEST.CATEGORY_INVALID` | `category` 不是 `sdk`/`service`，或与目录不一致 |
| `MANIFEST.VERSION_DUPLICATE` | 同一清单内版本号重复 |
| `MANIFEST.PATH_ABSOLUTE` / `MANIFEST.PATH_TRAVERSAL` | 路径写成绝对路径或包含 `..` |
| `MANIFEST.PATH_ESCAPES_PACKAGE` | `environment.path`/`config_files.path` 不在当前版本目录内 |
| `MANIFEST.ENVIRONMENT_INVALID` | 环境变量名非法、值不是字符串、`path` 结构错误 |
| `REPOSITORY.PACKAGE_ID_MISMATCH` | 包目录名与 `package.id` 不一致 |
| `REPOSITORY.MANIFEST_MISSING` | 目录缺少 `DevKit.toml` 且无法自动发现 |

单个包校验失败只会把仓库降级为 `partial`，不影响其它包；错误详情见 Repositories 页的扫描结果。

---

## 7. 完整示例

```
repositories/
└── sdk/
    └── openjdk/
        ├── DevKit.toml
        ├── 17.0.0.1/
        ├── 21/
        └── 25/
```

```toml
[package]
id = "openjdk"
name = "OpenJDK"
category = "sdk"
schema_version = 1

[[versions]]
version = "21"

[[versions.assets]]
os = "windows"
arch = "x86_64"
url = "sdk/openjdk/21/jdk-21-windows-x64.zip"
archive_type = "zip"

[versions.environment]
JAVA_HOME = "sdk/openjdk/21"

[[versions.environment.path]]
value = "sdk/openjdk/21/bin"

[[versions.config_files]]
id = "java_security"
name = "java.security"
path = "sdk/openjdk/21/conf/security/java.security"

[[versions]]
version = "25"

[versions.environment]
JAVA_HOME = "sdk/openjdk/25"

[[versions.environment.path]]
value = "sdk/openjdk/25/bin"
```
