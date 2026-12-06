-- DevKit SQLite schema v1
-- 时间字段统一 Unix 毫秒；实体主键统一 UUID v4 文本（A6）。

-- packages：SDK/工具包主表，登记每个包在某个来源下的稳定标识与展示信息。
CREATE TABLE IF NOT EXISTS packages (
    -- 主键，包的内部唯一 ID（UUID v4）
    id TEXT PRIMARY KEY,
    -- 来源（仓库）标识，用于区分同一包来自不同仓库
    source_id TEXT,
    -- 包标识字符串（Manifest 中的 package id），与 source_id 组合唯一
    package_id TEXT NOT NULL,
    -- 界面展示用名称
    display_name TEXT NOT NULL,
    -- 包分类（如 sdk / toolchain / service）
    category TEXT NOT NULL,
    -- 创建时间（Unix 毫秒）
    created_at INTEGER NOT NULL,
    -- 最近更新时间（Unix 毫秒）
    updated_at INTEGER NOT NULL,
    -- 同来源下包标识唯一，防止重复登记
    UNIQUE (source_id, package_id)
);

-- package_versions：包的具体版本记录，保存安装路径、来源与 Manifest 位置。
CREATE TABLE IF NOT EXISTS package_versions (
    -- 主键，版本记录的内部唯一 ID（UUID v4）
    id TEXT PRIMARY KEY,
    -- 领域模型中的 package_id 是 Manifest 包标识字符串，不是 packages.id；
    -- 关联关系由 packages.package_id 与 source_id 组合维护，此处不设外键。
    package_id TEXT NOT NULL,
    -- 版本号字符串（如 17.0.2）
    version TEXT NOT NULL,
    -- 适用平台（如 windows / linux / macos）
    platform TEXT NOT NULL,
    -- 适用架构（如 x64 / arm64）
    architecture TEXT NOT NULL,
    -- 解压后的安装目录路径
    install_path TEXT NOT NULL,
    -- 来源类型（如 repository / manual）
    source_type TEXT NOT NULL,
    -- 来源（仓库）标识
    source_id TEXT,
    -- Manifest 文件路径（DevKit.toml 等）
    manifest_path TEXT,
    -- 版本状态（如 available / broken）
    status TEXT NOT NULL,
    -- 同一包在同一平台架构下版本唯一
    UNIQUE (package_id, version, platform, architecture)
);

-- repositories：SDK/服务仓库目录表，记录扫描位置与最近一次扫描结果。
CREATE TABLE IF NOT EXISTS repositories (
    -- 主键，仓库唯一 ID（UUID v4）
    id TEXT PRIMARY KEY,
    -- 仓库展示名称
    name TEXT NOT NULL,
    -- 仓库目录的绝对路径
    location TEXT NOT NULL,
    -- 是否启用扫描（1 启用 / 0 停用）
    enabled INTEGER NOT NULL,
    -- 扫描状态（如 idle / scanning / done）
    scan_state TEXT NOT NULL,
    -- 最近扫描时间（Unix 毫秒）
    last_scan_at INTEGER,
    -- 最近扫描结果描述或错误信息
    last_scan_result TEXT,
    -- 该仓库发现的包数量
    package_count INTEGER NOT NULL DEFAULT 0,
    -- 记录创建时间（Unix 毫秒）
    created_at INTEGER NOT NULL
);

-- services：受管服务实例表，保存期望/观测状态与进程信息。
CREATE TABLE IF NOT EXISTS services (
    -- 主键，服务唯一 ID（UUID v4）
    id TEXT PRIMARY KEY,
    -- 服务所基于的包版本 ID，引用 package_versions，删除受限
    package_version_id TEXT NOT NULL REFERENCES package_versions(id) ON DELETE RESTRICT,
    -- 期望状态（如 Running / Stopped）
    desired_state TEXT NOT NULL,
    -- 实际观测状态（如 Running / Stopped / Failed）
    observed_state TEXT NOT NULL,
    -- 受管进程 PID，未运行时为空
    pid INTEGER,
    -- 进程启动时间（Unix 毫秒），用于识别 PID 复用
    process_started_at INTEGER,
    -- 进程身份标识（启动时间/命令行等组合指纹）
    process_identity TEXT,
    -- 最近一次退出码
    last_exit_code INTEGER,
    -- Manifest 中声明的服务端口
    manifest_port INTEGER,
    -- 健康检查结果 JSON 文本
    health_json TEXT,
    -- 最近更新时间（Unix 毫秒）
    updated_at INTEGER NOT NULL
);

-- service_events：服务事件流表，按序号记录状态变化与错误信息。
CREATE TABLE IF NOT EXISTS service_events (
    -- 主键，事件唯一 ID（UUID v4）
    id TEXT PRIMARY KEY,
    -- 全局递增序号，用于事件流排序与断点续读
    sequence INTEGER NOT NULL UNIQUE,
    -- 关联的服务 ID，服务删除时级联删除事件
    service_id TEXT NOT NULL REFERENCES services(id) ON DELETE CASCADE,
    -- 关联的包版本 ID（冗余保存便于查询）
    package_version_id TEXT NOT NULL,
    -- 事件类型（如 start / stop / exit / health）
    event_type TEXT NOT NULL,
    -- 事件严重级别（如 info / warn / error）
    severity TEXT NOT NULL,
    -- 事件发生时间（Unix 毫秒）
    timestamp INTEGER NOT NULL,
    -- 事件描述消息
    message TEXT NOT NULL,
    -- 进程退出码（仅退出类事件）
    exit_code INTEGER,
    -- 事件附加信息 JSON 文本
    details_json TEXT
);

-- 按服务 + 时间倒序索引：加速查询某服务最近事件
CREATE INDEX IF NOT EXISTS idx_service_events_service_time
    ON service_events (service_id, timestamp DESC);
-- 按序号索引：加速按事件序号增量读取
CREATE INDEX IF NOT EXISTS idx_service_events_sequence
    ON service_events (sequence);

-- environment_entries：环境变量条目表，记录各包版本要求写入的变量。
CREATE TABLE IF NOT EXISTS environment_entries (
    -- 主键，条目唯一 ID（UUID v4）
    id TEXT PRIMARY KEY,
    -- 关联的包版本 ID，包版本删除时级联删除条目
    package_version_id TEXT NOT NULL REFERENCES package_versions(id) ON DELETE CASCADE,
    -- 生效范围（如 user / process）
    scope TEXT NOT NULL,
    -- 变量名
    variable_name TEXT NOT NULL,
    -- 变量值
    value TEXT NOT NULL,
    -- 是否由本应用托管（1 是 / 0 否），决定切换时是否清理
    managed_by_app INTEGER NOT NULL,
    -- 记录创建时间（Unix 毫秒）
    created_at INTEGER NOT NULL
);

-- 按包版本 + 范围索引：加速查询某版本的环境变量集合
CREATE INDEX IF NOT EXISTS idx_environment_package
    ON environment_entries (package_version_id, scope);

-- operation_records：操作审计表，记录启动/停止/切换等操作及结果。
CREATE TABLE IF NOT EXISTS operation_records (
    -- 主键，操作记录唯一 ID（UUID v4）
    id TEXT PRIMARY KEY,
    -- 操作类型（如 start / stop / switch-version）
    operation_type TEXT NOT NULL,
    -- 操作状态（如 running / success / failed）
    status TEXT NOT NULL,
    -- 关联的服务 ID（非服务类操作可为空）
    service_id TEXT,
    -- 操作开始时间（Unix 毫秒）
    started_at INTEGER NOT NULL,
    -- 操作结束时间（Unix 毫秒）
    finished_at INTEGER,
    -- 错误码（失败时填写）
    error_code TEXT,
    -- 错误描述信息
    error_message TEXT
);

-- 按状态 + 开始时间倒序索引：加速查询最近操作与进行中操作
CREATE INDEX IF NOT EXISTS idx_operation_status
    ON operation_records (status, started_at DESC);
