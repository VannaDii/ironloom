# 配置 API

服务启动使用下文的显式基础设施配置。`RuntimeConfig` 仅用于显式 GitHub/SonarCloud 探测：`IRONLOOM_GITHUB_TOKEN`、`IRONLOOM_SONARCLOUD_TOKEN`、`IRONLOOM_SONARCLOUD_ORGANIZATION`、`IRONLOOM_SONARCLOUD_PROJECT_KEY`。四项均不可为空；它们不是全局提供方或服务启动要求。

Discord 控制、线程绑定、本地设置表单和静态应用生成已移除。没有 `/setup` 路由，也不会回退到加密设置文件。缺少必需的基础设施配置时拒绝启动。

镜像构建固定版本的 Flutter 网页客户端，并从 `/usr/share/ironloom/operator` 提供文件。`runtime.operatorAssetsRoot` 设置 `IRONLOOM_OPERATOR_ASSETS_ROOT`；省略该环境变量即可仅提供 API。配置的绝对目录和索引必须已存在且可读；启动不会创建它们。导航遵循 `runtime.publicUrl` 及部署前缀，支持根路径末尾有无斜杠两种形式。GET/HEAD 支持 MIME 类型和字节范围且不缓存；缺失文件和未知 API 路径返回 404。SPA 导航返回索引。规范路径包含检查拒绝目录穿越和符号链接逃逸。服务无需 root、额外能力或可写根文件系统；这不代表命令命名空间、GPU、Mac 或真实原生 relay 注册已通过验证。

依赖配置解析器区分明确的外部 URL 与托管选择；显式空 URL 无效，且不会回退到本地服务。托管选择要求绝对路径 `IRONLOOM_STATE_ROOT` 和加密密钥；托管 PostgreSQL 还要求 `IRONLOOM_MANAGED_DATABASE_ROOT`。托管 OpenFGA 配合外部 PostgreSQL 时，必须提供独立的 `IRONLOOM_OPENFGA_DATABASE_URL`。可选的绝对路径 `IRONLOOM_POSTGRES_BIN_DIR` 和 `IRONLOOM_OPENFGA_BIN` 用于选择已安装程序，不会下载二进制文件。完全外部的首次初始化不要求本地目录、密钥或节点身份。服务命令现已使用选定依赖的生命周期管理。

`serve` 和 `initialize` 命令现在管理选定依赖的生命周期。`Serve` 要求已有托管状态，绝不运行 `initdb` 或初始化架构。只有显式的新存储 `Initialize` 才能创建 PostgreSQL 集群并初始化 OpenFGA；随后由 `initialize` 命令仅初始化全新的 Ironloom 架构。仅初始化数据库时不会选择或启动 OpenFGA。加密凭据及私有的所有者、控制和使用者锁文件在重启后保留；操作系统锁由当前进程持有，进程退出时释放。托管 PostgreSQL 使用版本 18，默认给应用与 OpenFGA 分配独立角色和数据库；托管 OpenFGA 使用固定版本 1.23.0，并仅监听回环地址。显式选定的外部 OpenFGA 存储也可使用全新且独立拥有的架构：初始化器检查选定命名空间，拒绝 Ironloom、系统或非空架构，不清除其他数据。外部端点失败绝不回退到托管服务。附加实例绝不停止所有者；只有在没有其他本地或已观察到的 PostgreSQL 使用者时，关闭流程才停止精确识别的本次新建子进程，并保留恢复或归属不确定的进程。这些确定性测试不代表 Mac、原生中继或推理资格验证。 固定版本的初始化器支持显式 PostgreSQL URI 选择器 `options=-c search_path=<schema>`；不支持或被忽略的选择器会被拒绝。

要完整初始化原生服务，请省略 `IRONLOOM_DATABASE_URL`，或通过 `IRONLOOM_OPENFGA_DATABASE_URL` 显式选择托管授权存储。仅初始化外部数据库仍只需数据库 URL 和安装令牌，不会启动 OpenFGA。在 `serve` 打开托管状态之前，私有状态及数据库根目录必须与可写项目及模型根目录分离，包括嵌套路径和已有符号链接别名。启动不会创建工作根目录。关闭托管依赖之前会先结束传输任务并关闭数据库连接池，启动失败时也如此。重复初始化会拒绝已有安装，而不会重置它。提供方和引擎接线、完整工具执行及最终交付仍在开发中。

安装设置必须填写操作员的 Git 姓名和电子邮件。设置编辑器通过现有 Manage/CAS 命令保存该身份，项目设置不能覆盖它。计划显示精确身份及其实际变更版本，并将两者纳入哈希。更改姓名或邮件会使当前批准及新的 Git 操作准入失效，即使随后恢复旧值也不会恢复批准；无关设置不会改变该版本。受控源码提交和集成提交明确使用此身份作为作者和提交者，不回退到仓库或全局身份。已准入的操作保留原始身份和时间戳，用于观察和恢复。导入历史保持不变。新建空项目在原生准入前保存相同身份、实际变更版本及原操作时间，以未创建引用的 CAS 建立唯一的空树、无父提交基线。身份变化后即使恢复旧值也会阻止新准入；已准入操作保留原输入，导入历史不会被改写。
